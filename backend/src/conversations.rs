//! Conversations: a top-level agent session and the subagents it started, the rows that share a
//! `root_session_id`.
//!
//! `GET /conversations` lists the conversations with rows in a time range, a page at a time. One
//! read ranks the conversations by the order's measure alone, the latest by the range's newest
//! rows; then four small reads, filtered to the page's conversations, add up each one's rows, its
//! title, the tools it used and its estimated cost (`prices`). Adding up every figure of every conversation in a busy range would
//! cost many times the ranking. `GET /conversations/{id}` reads one
//! conversation's rows for its transcript and timeline.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use arrow_array::{Array, RecordBatch, UInt32Array};
use arrow_select::take::take_record_batch;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde_json::{Value, json};
use spiral::emit::{Aggregate, Emit, NamedAggregate, SortKey, TopK};
use spiral::expr::{self, Expr};
use spiral::{ScanOptions, Table};

use crate::arrow_util::{column, i64_values, read_all, strings};
use crate::events::{API_ERROR, PROMPT, RESPONSE, TOOL_RESULT};
use crate::outcomes::session_outcome;
use crate::platform::LIVE;
use crate::prices::{estimate, tokens_of};
use crate::projects::ProjectScope;
use crate::reads::{expression, json_columns, named, read_table};
use crate::selection::{
    Selection, any_of, count, groups_json, is_truncated, llm_call, max, min, on_kind, sum, usage,
    when,
};
use crate::server::{ApiError, AppState, query_int};

/// The most conversations a ranking keeps apart; more fold into one row.
const MAX_CONVERSATIONS: u32 = 100_000;
/// The newest rows a page of the latest conversations reads, per conversation it may list.
const ROWS_PER_CONVERSATION: usize = 80;
/// The most newest rows the latest conversations read.
const MOST_LATEST_ROWS: usize = 50_000;
/// Conversations a page of the list holds.
const PAGE: usize = 50;
/// Characters of a title or first prompt the list sends.
const TITLE_CHARS: usize = 240;
/// How far back a conversation's read reaches when the page names no start.
const CONVERSATION_SPAN_MS: i64 = 24 * 3_600_000;
/// Token columns each conversation adds up, as rows' own usage.
const TOKENS: [&str; 4] = [
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
];
/// The columns a conversation's transcript and timeline read.
const CONVERSATION_COLUMNS: [&str; 27] = [
    "observed_time",
    "event_time",
    "duration_ms",
    "agent",
    "agent_type",
    "session_id",
    "parent_session_id",
    "prompt_id",
    "sequence",
    "kind",
    "event_name",
    "tool_name",
    "tool_call_id",
    "tool_failed",
    "tool_input",
    "tool_output",
    "model",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "cost_usd",
    "prompt_text",
    "response_text",
    "user_id",
    "repo",
    "file_path",
];

/// How the list orders conversations, most first.
#[derive(Clone, Copy, Debug)]
enum Order {
    /// The newest rows first.
    Recent,
    /// Failed tool calls and model requests.
    Errors,
    /// Input and output tokens.
    Tokens,
    /// Estimated cost: each model's tokens at its list prices.
    Cost,
    /// From the first event to the last.
    Longest,
}

impl Order {
    fn parse(value: Option<&str>) -> Result<Self, ApiError> {
        Ok(match value.unwrap_or("recent") {
            "recent" => Self::Recent,
            "errors" => Self::Errors,
            "tokens" => Self::Tokens,
            "cost" => Self::Cost,
            "longest" => Self::Longest,
            other => return Err(ApiError::new(422, format!("unknown order {other}"))),
        })
    }

    /// The rows the order's measure counts, beyond the selection's: errors count failed rows,
    /// tokens and cost the rows that report a model request's usage.
    fn rows(self) -> Option<Expr> {
        match self {
            Self::Recent | Self::Longest => None,
            Self::Errors => Some(is_error()),
            Self::Tokens | Self::Cost => Some(llm_call()),
        }
    }

    /// The group columns besides the conversation, the columns the order's measure reads and how
    /// each group adds them up. Errors count rows, which every aggregate does; cost adds up each
    /// model's tokens apart, to price them.
    fn measure(
        self,
    ) -> (
        &'static [&'static str],
        &'static [&'static str],
        Vec<NamedAggregate>,
    ) {
        match self {
            Self::Recent => (
                &[],
                &["observed_time"],
                vec![max("last_seen", "observed_time")],
            ),
            Self::Errors => (&[], &[], vec![]),
            Self::Tokens => (
                &[],
                &["input_tokens", "output_tokens"],
                vec![
                    sum("input_tokens", "input_tokens"),
                    sum("output_tokens", "output_tokens"),
                ],
            ),
            Self::Cost => (
                &["model"],
                &TOKENS,
                TOKENS.iter().map(|column| sum(column, column)).collect(),
            ),
            Self::Longest => (
                &[],
                &["observed_time", "event_time"],
                vec![
                    min("first_seen", "observed_time"),
                    max("last_seen", "observed_time"),
                    min("started_at", "event_time"),
                    max("ended_at", "event_time"),
                ],
            ),
        }
    }

    /// Each conversation's measure from `groups`, the measure's aggregate.
    fn keys(self, groups: &RecordBatch) -> Result<HashMap<String, f64>> {
        let ids = strings(column(groups, "root_session_id")?.as_ref())?;
        let ints =
            |name: &str| -> Result<Vec<Option<i64>>> { i64_values(column(groups, name)?.as_ref()) };
        let per_group: Vec<f64> = match self {
            Self::Recent => ints("last_seen")?
                .into_iter()
                .map(|v| v.map_or(f64::NEG_INFINITY, |v| v as f64))
                .collect(),
            Self::Errors => ints("scandal.rows")?
                .into_iter()
                .map(|v| v.unwrap_or(0) as f64)
                .collect(),
            Self::Tokens => ints("input_tokens")?
                .into_iter()
                .zip(ints("output_tokens")?)
                .map(|(input, output)| (input.unwrap_or(0) + output.unwrap_or(0)) as f64)
                .collect(),
            // An unpriced model's tokens add nothing: the order ranks what can be estimated.
            Self::Cost => {
                let (models, tokens) = tokens_of(groups)?;
                models
                    .iter()
                    .zip(tokens)
                    .map(|(model, tokens)| estimate(model.as_deref(), tokens).unwrap_or(0.0))
                    .collect()
            }
            // As the list reads a duration: by the agent's own times when it reports them.
            Self::Longest => {
                let (first, last) = (ints("first_seen")?, ints("last_seen")?);
                let (started, ended) = (ints("started_at")?, ints("ended_at")?);
                (0..groups.num_rows())
                    .map(|i| match (started[i].or(first[i]), ended[i].or(last[i])) {
                        (Some(start), Some(end)) => (end - start) as f64,
                        _ => f64::NEG_INFINITY,
                    })
                    .collect()
            }
        };
        let mut keys: HashMap<String, f64> = HashMap::new();
        for (i, key) in per_group.into_iter().enumerate() {
            if ids.is_valid(i) {
                *keys.entry(ids.value(i).to_owned()).or_insert(0.0) += key;
            }
        }
        Ok(keys)
    }
}

/// A failed tool or model request.
pub(crate) fn is_error() -> Expr {
    expr::or(
        expr::eq(expr::col("tool_failed"), expr::lit(true)),
        expr::eq(expr::col("kind"), expr::lit(API_ERROR)),
    )
}

/// `GET /conversations?from_ms=&to_ms=&agent=&user=&repo=&order=&offset=`: a page of the
/// conversations with rows in the range, of the agent, person and repository when the query names
/// them, in `order` (`recent`, `errors`, `tokens`, `cost` or `longest`), each added up over those
/// rows, with its title, first prompt, tools and estimated cost.
pub async fn list(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let selection = Selection::from_query(&query, None)?;
    let order = Order::parse(query.get("order").map(String::as_str))?;
    let offset = usize::try_from(query_int(&query, "offset", 0)?.max(0)).unwrap_or(0);
    let table = read_table(&state, &headers, &scope.id, LIVE).await?;
    Ok(Json(
        read_page(&table, &selection, order, offset)
            .await
            .map_err(ApiError::internal)?,
    ))
}

/// The conversations of one page, in order, and what the list knows of the rest.
pub(crate) struct Pick {
    pub(crate) ids: Vec<String>,
    /// How many conversations the order ranks, when the read that picked the page counted them.
    pub(crate) total: Option<usize>,
    pub(crate) has_more: bool,
    /// Whether the ranking folded conversations past its limit into one row.
    pub(crate) is_truncated: bool,
}

/// The page of conversations at `offset` in `order`, as `/conversations` answers.
async fn read_page(
    table: &Table,
    selection: &Selection,
    order: Order,
    offset: usize,
) -> Result<Value> {
    let pick = match order {
        Order::Recent => latest(table, selection, offset).await?,
        _ => ranked(table, selection, order, offset).await?,
    };
    let ids = &pick.ids;
    let columns = if ids.is_empty() {
        json!({})
    } else {
        let (page, titles, tools, costs) = tokio::try_join!(
            summaries(table, selection, ids),
            titles(table, selection, ids),
            tools(table, selection, ids),
            costs(table, selection, ids)
        )?;
        let mut columns = groups_json(&page)?;
        let map = columns.as_object_mut().expect("columns are an object");
        let (title, first_prompt): (Vec<Value>, Vec<Value>) = ids
            .iter()
            .map(|id| {
                let found = titles.get(id);
                (
                    json!(found.and_then(|t| t.title.clone())),
                    json!(found.and_then(|t| t.first_prompt.clone())),
                )
            })
            .unzip();
        map.insert("title".to_owned(), Value::Array(title));
        map.insert("first_prompt".to_owned(), Value::Array(first_prompt));
        // The summaries list only the page's conversations found again, in the page's order.
        let found = strings(column(&page, "root_session_id")?.as_ref())?;
        let (cost, unpriced): (Vec<Value>, Vec<Value>) = (0..page.num_rows())
            .map(|i| {
                let cost = found
                    .is_valid(i)
                    .then(|| costs.get(found.value(i)))
                    .flatten()
                    .copied()
                    .unwrap_or_default();
                (json!(cost.estimated_usd), json!(cost.unpriced_tokens))
            })
            .unzip();
        map.insert("estimated_cost_usd".to_owned(), Value::Array(cost));
        map.insert("unpriced_tokens".to_owned(), Value::Array(unpriced));
        map.insert(
            "tools".to_owned(),
            Value::Array(
                ids.iter()
                    .map(|id| tools.get(id).cloned().unwrap_or_else(|| json!([])))
                    .collect(),
            ),
        );
        columns
    };
    Ok(json!({
        "total": pick.total,
        "offset": offset,
        "pageSize": PAGE,
        "hasMore": pick.has_more,
        "isTruncated": pick.is_truncated,
        "conversations": columns,
    }))
}

/// The page at `offset` of the conversations whose rows arrived last: those of the range's newest
/// rows, in the order their newest rows arrived. A conversation that wrote most of those rows
/// leaves too few others among them; the page is then ranked by every conversation's last row.
pub(crate) async fn latest(table: &Table, selection: &Selection, offset: usize) -> Result<Pick> {
    let wanted = offset + PAGE + 1;
    let k = (wanted * ROWS_PER_CONVERSATION).min(MOST_LATEST_ROWS);
    let scan = table
        .scan(ScanOptions {
            columns: Some(vec![
                "root_session_id".to_owned(),
                "observed_time".to_owned(),
            ]),
            filter: Some(expression(selection.filter()?)?),
            emit: Some(Emit::TopK(TopK {
                k: u32::try_from(k)?,
                keys: vec![SortKey {
                    column: "observed_time".to_owned(),
                    descending: Some(true),
                    nulls_first: None,
                }],
            })),
            ..ScanOptions::default()
        })
        .await?;
    let rows = read_all(scan).await?;
    let ids = strings(column(&rows, "root_session_id")?.as_ref())?;
    let times = i64_values(column(&rows, "observed_time")?.as_ref())?;
    let mut newest_first: Vec<usize> = (0..rows.num_rows()).filter(|i| ids.is_valid(*i)).collect();
    newest_first.sort_by_key(|i| Reverse(times[*i]));
    let mut seen = HashSet::new();
    let distinct: Vec<&str> = newest_first
        .into_iter()
        .map(|i| ids.value(i))
        .filter(|id| seen.insert(*id))
        .collect();
    let has_every_row = rows.num_rows() < k;
    if !has_every_row && distinct.len() < wanted {
        return ranked(table, selection, Order::Recent, offset).await;
    }
    Ok(Pick {
        ids: distinct
            .iter()
            .skip(offset)
            .take(PAGE)
            .map(|id| (*id).to_owned())
            .collect(),
        total: has_every_row.then_some(distinct.len()),
        has_more: distinct.len() > offset + PAGE,
        is_truncated: false,
    })
}

/// The page at `offset` of the conversations in `order`, ranked by an aggregate of the order's
/// measure alone: the conversations' other figures would cost far more to add up for every one.
async fn ranked(table: &Table, selection: &Selection, order: Order, offset: usize) -> Result<Pick> {
    let filter = match order.rows() {
        Some(rows) => expr::and(selection.filter()?, rows),
        None => selection.filter()?,
    };
    let (by, columns, aggregates) = order.measure();
    let mut projection = vec![named("root_session_id", expr::col("root_session_id"))?];
    let mut groups = vec!["root_session_id".to_owned()];
    for name in by {
        projection.push(named(name, expr::col(*name))?);
        groups.push((*name).to_owned());
    }
    for name in columns {
        let value = if TOKENS.contains(name) {
            usage(name)
        } else {
            expr::col(*name)
        };
        projection.push(named(name, value)?);
    }
    let scan = table
        .scan(ScanOptions {
            projection: Some(projection),
            filter: Some(expression(filter)?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates,
                groups,
                max_groups: Some(MAX_CONVERSATIONS),
            })),
            ..ScanOptions::default()
        })
        .await?;
    let groups = read_all(scan).await?;
    let mut ranking: Vec<(String, f64)> = order.keys(&groups)?.into_iter().collect();
    ranking.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(Pick {
        ids: ranking
            .iter()
            .skip(offset)
            .take(PAGE)
            .map(|(id, _)| id.clone())
            .collect(),
        total: Some(ranking.len()),
        has_more: ranking.len() > offset + PAGE,
        is_truncated: is_truncated(&groups)?,
    })
}

/// The conversations `ids`, each added up over its rows in the selection, in the order of `ids`.
async fn summaries(table: &Table, selection: &Selection, ids: &[String]) -> Result<RecordBatch> {
    let of_page = any_of("root_session_id", ids).context("a page names its conversations")?;
    let mut projection = vec![
        named("root_session_id", expr::col("root_session_id"))?,
        named("observed_time", expr::col("observed_time"))?,
        named("event_time", expr::col("event_time"))?,
        named("agent", expr::col("agent"))?,
        named("user_id", expr::col("user_id"))?,
        named("repo", expr::col("repo"))?,
        named("prompts", on_kind(PROMPT, "kind"))?,
        named("responses", on_kind(RESPONSE, "kind"))?,
        named("llm_calls", when(llm_call(), "kind"))?,
        named("tool_calls", on_kind(TOOL_RESULT, "kind"))?,
        named("errors", when(is_error(), "kind"))?,
    ];
    for column in TOKENS {
        projection.push(named(column, usage(column))?);
    }
    let mut aggregates = vec![
        min("first_seen", "observed_time"),
        max("last_seen", "observed_time"),
        min("started_at", "event_time"),
        max("ended_at", "event_time"),
        min("agent", "agent"),
        max("user_id", "user_id"),
        max("repo", "repo"),
        count("prompts", "prompts"),
        count("responses", "responses"),
        count("llm_calls", "llm_calls"),
        count("tool_calls", "tool_calls"),
        count("errors", "errors"),
    ];
    aggregates.extend(TOKENS.iter().map(|column| sum(column, column)));
    let scan = table
        .scan(ScanOptions {
            projection: Some(projection),
            filter: Some(expression(expr::and(selection.filter()?, of_page))?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates,
                groups: vec!["root_session_id".to_owned()],
                max_groups: Some(MAX_CONVERSATIONS),
            })),
            ..ScanOptions::default()
        })
        .await?;
    let groups = read_all(scan).await?;
    let found = strings(column(&groups, "root_session_id")?.as_ref())?;
    let row_of: HashMap<&str, u32> = (0..groups.num_rows())
        .filter(|i| found.is_valid(*i))
        .map(|i| (found.value(i), i as u32))
        .collect();
    let in_order: UInt32Array = ids
        .iter()
        .filter_map(|id| row_of.get(id.as_str()).copied())
        .collect();
    Ok(take_record_batch(&groups, &in_order)?)
}

/// A conversation's estimated cost: its priced models' tokens at their list prices, none when
/// every token it used is of an unpriced model, and how many tokens that leaves out.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Cost {
    estimated_usd: Option<f64>,
    unpriced_tokens: i64,
}

/// The estimated costs of conversations `ids`, from their rows in the selection.
async fn costs(
    table: &Table,
    selection: &Selection,
    ids: &[String],
) -> Result<HashMap<String, Cost>> {
    let of_page = any_of("root_session_id", ids).context("a page names its conversations")?;
    let mut projection = vec![
        named("root_session_id", expr::col("root_session_id"))?,
        named("model", expr::col("model"))?,
    ];
    for column in TOKENS {
        projection.push(named(column, usage(column))?);
    }
    let scan = table
        .scan(ScanOptions {
            projection: Some(projection),
            filter: Some(expression(expr::and(
                expr::and(selection.filter()?, of_page),
                llm_call(),
            ))?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates: TOKENS.iter().map(|column| sum(column, column)).collect(),
                groups: vec!["root_session_id".to_owned(), "model".to_owned()],
                max_groups: Some(MAX_CONVERSATIONS),
            })),
            ..ScanOptions::default()
        })
        .await?;
    costs_of(&read_all(scan).await?)
}

/// Each conversation's cost from `groups`, a group per conversation and model.
fn costs_of(groups: &RecordBatch) -> Result<HashMap<String, Cost>> {
    let ids = strings(column(groups, "root_session_id")?.as_ref())?;
    let (models, tokens) = tokens_of(groups)?;
    let mut costs: HashMap<String, Cost> = HashMap::new();
    for (i, (model, tokens)) in models.iter().zip(tokens).enumerate() {
        if ids.is_null(i) {
            continue;
        }
        let cost = costs.entry(ids.value(i).to_owned()).or_default();
        match estimate(model.as_deref(), tokens) {
            Some(usd) => cost.estimated_usd = Some(cost.estimated_usd.unwrap_or(0.0) + usd),
            None => cost.unpriced_tokens += tokens.total(),
        }
    }
    Ok(costs)
}

/// What a conversation is called: its newest AI title and its first top-level prompt.
#[derive(Default)]
pub(crate) struct Title {
    pub(crate) title: Option<String>,
    pub(crate) title_at: i64,
    pub(crate) first_prompt: Option<String>,
    pub(crate) prompt_at: i64,
}

/// The titles of conversations `ids`, from their rows in the selection.
pub(crate) async fn titles(
    table: &Table,
    selection: &Selection,
    ids: &[String],
) -> Result<HashMap<String, Title>> {
    let Some(in_page) = any_of("root_session_id", ids) else {
        return Ok(HashMap::new());
    };
    let top_level_prompt = expr::and(
        expr::eq(expr::col("kind"), expr::lit(PROMPT)),
        expr::is_null(expr::col("parent_session_id")),
    );
    let scan = table
        .scan(ScanOptions {
            columns: Some(
                [
                    "root_session_id",
                    "observed_time",
                    "event_time",
                    "kind",
                    "prompt_text",
                    "ai_title",
                ]
                .map(str::to_owned)
                .to_vec(),
            ),
            filter: Some(expression(expr::and(
                expr::and(selection.filter()?, in_page),
                expr::or(top_level_prompt, expr::is_not_null(expr::col("ai_title"))),
            ))?),
            ..ScanOptions::default()
        })
        .await?;
    let rows = read_all(scan).await?;
    let roots = strings(column(&rows, "root_session_id")?.as_ref())?;
    let observed = i64_values(column(&rows, "observed_time")?.as_ref())?;
    let happened = i64_values(column(&rows, "event_time")?.as_ref())?;
    let kinds = strings(column(&rows, "kind")?.as_ref())?;
    let prompts = strings(column(&rows, "prompt_text")?.as_ref())?;
    let ai_titles = strings(column(&rows, "ai_title")?.as_ref())?;
    let mut titles: HashMap<String, Title> = HashMap::new();
    for i in 0..rows.num_rows() {
        if roots.is_null(i) {
            continue;
        }
        // An export's rows share their arrival, so the agent's own time orders them.
        let at = happened[i].or(observed[i]).unwrap_or(0);
        let title = titles.entry(roots.value(i).to_owned()).or_default();
        if ai_titles.is_valid(i) && (title.title.is_none() || at >= title.title_at) {
            title.title = Some(clipped(ai_titles.value(i)));
            title.title_at = at;
        }
        if kinds.is_valid(i)
            && kinds.value(i) == PROMPT
            && prompts.is_valid(i)
            && (title.first_prompt.is_none() || at < title.prompt_at)
        {
            title.first_prompt = Some(clipped(prompts.value(i)));
            title.prompt_at = at;
        }
    }
    Ok(titles)
}

/// The tools conversations `ids` used in the selection, each with its calls and failures, most
/// used first.
async fn tools(
    table: &Table,
    selection: &Selection,
    ids: &[String],
) -> Result<HashMap<String, Value>> {
    let Some(in_page) = any_of("root_session_id", ids) else {
        return Ok(HashMap::new());
    };
    let failed = expr::case_when(
        vec![(
            expr::eq(expr::col("tool_failed"), expr::lit(true)),
            expr::col("kind"),
        )],
        None,
    )
    .expect("one branch");
    let scan = table
        .scan(ScanOptions {
            projection: Some(vec![
                named("root_session_id", expr::col("root_session_id"))?,
                named("tool_name", expr::col("tool_name"))?,
                named("failed", failed)?,
            ]),
            filter: Some(expression(expr::and(
                expr::and(selection.filter()?, in_page),
                expr::eq(expr::col("kind"), expr::lit(TOOL_RESULT)),
            ))?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates: vec![count("failures", "failed")],
                groups: vec!["root_session_id".to_owned(), "tool_name".to_owned()],
                max_groups: Some(MAX_CONVERSATIONS),
            })),
            ..ScanOptions::default()
        })
        .await?;
    let rows = read_all(scan).await?;
    let roots = strings(column(&rows, "root_session_id")?.as_ref())?;
    let names = strings(column(&rows, "tool_name")?.as_ref())?;
    let calls = i64_values(column(&rows, "scandal.rows")?.as_ref())?;
    let failures = i64_values(column(&rows, "failures")?.as_ref())?;
    let mut used: HashMap<String, Vec<(String, i64, i64)>> = HashMap::new();
    for i in 0..rows.num_rows() {
        if roots.is_null(i) || names.is_null(i) {
            continue;
        }
        used.entry(roots.value(i).to_owned()).or_default().push((
            names.value(i).to_owned(),
            calls[i].unwrap_or(0),
            failures[i].unwrap_or(0),
        ));
    }
    Ok(used
        .into_iter()
        .map(|(root, mut tools)| {
            tools.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let tools = tools
                .into_iter()
                .map(|(name, calls, failures)| json!({ "name": name, "calls": calls, "failures": failures }))
                .collect();
            (root, Value::Array(tools))
        })
        .collect())
}

fn clipped(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(TITLE_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}

/// `GET /conversations/{id}?from_ms=&to_ms=`: the conversation's rows in the range, a day back
/// from now unless the page names one, and its outcome once it ended.
pub async fn conversation(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Path((_, conversation_id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    // A conversation is read whole: the list's agent, person and repository picked it.
    let selection = Selection {
        agent: None,
        user: None,
        repo: None,
        ..Selection::from_query(&query, Some(CONVERSATION_SPAN_MS))?
    };
    let table = read_table(&state, &headers, &scope.id, LIVE).await?;
    Ok(Json(
        read_conversation(&table, &selection, &conversation_id)
            .await
            .map_err(ApiError::internal)?,
    ))
}

/// Conversation `id`'s rows in the selection and its outcome, as `/conversations/{id}` answers.
async fn read_conversation(table: &Table, selection: &Selection, id: &str) -> Result<Value> {
    let observed = selection.filter()?;
    let in_conversation = |column: &str| -> Expr {
        expr::and(observed.clone(), expr::eq(expr::col(column), expr::lit(id)))
    };
    let scan = table
        .scan(ScanOptions {
            columns: Some(CONVERSATION_COLUMNS.map(str::to_owned).to_vec()),
            filter: Some(expression(in_conversation("root_session_id"))?),
            ..ScanOptions::default()
        })
        .await?;
    let (rows, outcome) = tokio::try_join!(
        read_all(scan),
        session_outcome(table, in_conversation("session_id"), 0..u64::MAX),
    )?;
    Ok(json!({
        "rows": json_columns(&rows)?,
        "outcome": outcome,
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::{Int64Array, StringArray};

    use super::*;

    #[test]
    fn a_conversation_costs_its_priced_models_and_counts_the_rest_apart() {
        let tokens = |values: [i64; 3]| Arc::new(Int64Array::from(values.to_vec())) as _;
        let groups = RecordBatch::try_from_iter([
            (
                "root_session_id",
                Arc::new(StringArray::from(vec!["a", "a", "b"])) as _,
            ),
            (
                "model",
                Arc::new(StringArray::from(vec![
                    Some("claude-opus-4-5-20251101"),
                    Some("in-house-model"),
                    None,
                ])) as _,
            ),
            ("input_tokens", tokens([1_000_000, 10, 7])),
            ("output_tokens", tokens([0, 5, 0])),
            ("cache_read_tokens", tokens([0, 0, 0])),
            ("cache_write_tokens", tokens([0, 0, 0])),
        ])
        .unwrap();
        let costs = costs_of(&groups).unwrap();
        assert_eq!(
            costs["a"],
            Cost {
                estimated_usd: Some(5.0),
                unpriced_tokens: 15
            }
        );
        assert_eq!(
            costs["b"],
            Cost {
                estimated_usd: None,
                unpriced_tokens: 7
            }
        );
    }
}
