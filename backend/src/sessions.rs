//! Sessions as `session_updates` aggregates them: the Sessions list, a session's header, and the
//! sessions the Live page and Insights show.
//!
//! The list reads the sessions active in a window, filters, sorts and pages them here, and sends
//! one page: what a page sends grows with the page, not with the sessions running.

use std::array;
use std::collections::{HashMap, HashSet};

use anyhow::Result;
use arrow_array::cast::AsArray;
use arrow_array::types::Float64Type;
use arrow_array::{Array, RecordBatch};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde_json::{Value, json};
use spiral::emit::{Aggregate, AggregateFunction, ColumnAggregate, Emit, NamedAggregate};
use spiral::expr::{self, Expr};
use spiral::{ScanOptions, Table};

use crate::arrow_util::{column, i64_values, read_all, strings};
use crate::platform::SESSIONS;
use crate::projects::ProjectScope;
use crate::reads::{expression, timestamp_literal, user_table};
use crate::rollup::untimed;
use crate::server::{ApiError, AppState, query_int};
use crate::snapshot::admit;

/// The most sessions one aggregate keeps apart; more fold into one row without a session.
const MAX_SESSIONS: u32 = 100_000;
/// The most sessions a page of the list holds.
const PAGE: usize = 300;
/// The most values a filter offers, most sessions first.
const MAX_OPTIONS: usize = 100;
const NS_PER_MS: i64 = 1_000_000;

/// A session as its rollup rows add up.
#[derive(Clone, Debug, Default)]
pub struct Session {
    pub id: String,
    pub parent: Option<String>,
    pub source: Option<String>,
    pub agent_type: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub repo: Option<String>,
    pub user: Option<String>,
    pub first_at: i64,
    pub last_at: i64,
    /// The latest state and when it began.
    pub state: Option<(i64, String)>,
    pub events: i64,
    pub tool_calls: i64,
    pub llm_turns: i64,
    pub errors: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub prompt: Option<String>,
    pub ai_title: Option<String>,
    pub ended_at: Option<i64>,
    pub success: Option<f64>,
    pub persona: Option<String>,
    pub agent_share: Option<f64>,
    /// The newest batch the rows came from.
    pub batch: i64,
}

impl Session {
    pub fn json(&self) -> Value {
        let ms = |ns: i64| ns.div_euclid(NS_PER_MS);
        json!({
            "id": self.id,
            "parentId": self.parent,
            "sourceSessionId": self.source,
            "agentType": self.agent_type,
            "harness": self.harness,
            "model": self.model,
            "repo": self.repo,
            "user": self.user,
            "firstSeen": ms(self.first_at),
            "lastSeen": ms(self.last_at),
            "state": self.state.as_ref().map(|(_, kind)| kind),
            "stateAt": self.state.as_ref().map(|(at, _)| ms(*at)),
            "events": self.events,
            "toolCalls": self.tool_calls,
            "llmTurns": self.llm_turns,
            "errors": self.errors,
            "tokensIn": self.input_tokens,
            "tokensOut": self.output_tokens,
            "firstPrompt": self.prompt,
            "aiTitle": self.ai_title,
            "outcome": self.ended_at.map(|ended| json!({
                "endedAt": ms(ended),
                "success": self.success,
                "persona": self.persona,
                "agentShare": self.agent_share,
            })),
        })
    }

    /// What the list's search matches: the title or first prompt, and the session's names.
    fn matches(&self, query: &str) -> bool {
        [
            self.ai_title.as_deref(),
            self.prompt.as_deref(),
            self.repo.as_deref(),
            self.model.as_deref(),
            Some(self.id.as_str()),
            self.agent_type.as_deref(),
            self.user.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|value| value.to_lowercase().contains(query))
    }
}

/// Rollup rows observed at or after `since_ms`.
pub fn active_since(since_ms: i64) -> Result<Expr> {
    Ok(expr::gt_eq(
        expr::col("last_at"),
        timestamp_literal(since_ms.saturating_mul(NS_PER_MS))?,
    ))
}

/// Rows of session `id` and of the subagents it started, whose IDs extend its own with `:`. The
/// table is sorted by session, so the range skips other sessions' files.
pub fn session_and_subagents(id: &str) -> Expr {
    expr::or(
        expr::eq(expr::col("session_id"), expr::lit(id)),
        expr::and(
            expr::gt_eq(expr::col("session_id"), expr::lit(format!("{id}:"))),
            expr::lt(expr::col("session_id"), expr::lit(format!("{id};"))),
        ),
    )
}

/// The sessions of `session_updates` rows that `filter` keeps, each its rows added up.
pub async fn sessions(table: &Table, filter: Expr) -> Result<Vec<Session>> {
    Ok(tallies_where(table, filter)
        .await?
        .iter()
        .map(Tally::session)
        .collect())
}

/// The `session_updates` rows that `filter` keeps, added up by session.
pub async fn tallies_where(table: &Table, filter: Expr) -> Result<Vec<Tally>> {
    use AggregateFunction::{Max, Min, Sum};
    let aggregate =
        |name: &str, function: fn(ColumnAggregate) -> AggregateFunction, column: &str| {
            NamedAggregate {
                name: name.to_owned(),
                function: function(ColumnAggregate {
                    column: column.to_owned(),
                }),
            }
        };
    let mut aggregates = vec![
        aggregate("batch_seq", Max, "batch_seq"),
        aggregate("parent_session_id", Max, "parent_session_id"),
        aggregate("source_session_id", Max, "source_session_id"),
        aggregate("agent_type", Max, "agent_type"),
        aggregate("harness", Min, "harness"),
        aggregate("model", Max, "model"),
        aggregate("repo_id", Max, "repo_id"),
        aggregate("user_id", Max, "user_id"),
        aggregate("first_at", Min, "first_at"),
        aggregate("last_at", Max, "last_at"),
        aggregate("state", Max, "state"),
        aggregate("prompt", Min, "prompt"),
        aggregate("ai_title", Max, "ai_title"),
        aggregate("ended_at", Max, "ended_at"),
        aggregate("success", Max, "success"),
        aggregate("persona", Max, "persona"),
        aggregate("agent_share", Max, "agent_share"),
    ];
    for count in [
        "events",
        "tool_calls",
        "llm_turns",
        "errors",
        "input_tokens",
        "output_tokens",
    ] {
        aggregates.push(aggregate(count, Sum, count));
    }
    let scan = table
        .scan(ScanOptions {
            filter: Some(expression(filter)?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates,
                groups: vec!["session_id".to_owned()],
                max_groups: Some(MAX_SESSIONS),
            })),
            ..ScanOptions::default()
        })
        .await?;
    tallies(&read_all(scan).await?)
}

/// One session's `session_updates` rows added up as the aggregate adds them. The state, prompt and
/// title keep the time that leads them, so adding more rows picks what the aggregate would.
#[derive(Clone, Debug, Default)]
pub struct Tally {
    pub id: String,
    parent: Option<String>,
    source: Option<String>,
    agent_type: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    repo: Option<String>,
    user: Option<String>,
    pub first_at: i64,
    pub last_at: i64,
    state: Option<String>,
    /// Events, tool calls, model turns, errors, input and output tokens.
    counts: [i64; 6],
    prompt: Option<String>,
    ai_title: Option<String>,
    ended_at: Option<i64>,
    success: Option<f64>,
    persona: Option<String>,
    agent_share: Option<f64>,
    /// The newest batch the rows came from.
    pub batch: i64,
}

impl Tally {
    /// Adds `other`'s rows: the sums, minimums and maximums the aggregate takes, nulls ignored.
    pub fn add(&mut self, other: &Tally) {
        let max = |mine: &mut Option<String>, theirs: &Option<String>| {
            if *theirs > *mine {
                mine.clone_from(theirs);
            }
        };
        let min = |mine: &mut Option<String>, theirs: &Option<String>| {
            if theirs.is_some() && (mine.is_none() || *theirs < *mine) {
                mine.clone_from(theirs);
            }
        };
        let max_real = |mine: &mut Option<f64>, theirs: Option<f64>| {
            if let Some(value) = theirs
                && mine.is_none_or(|m| value > m)
            {
                *mine = Some(value);
            }
        };
        max(&mut self.parent, &other.parent);
        max(&mut self.source, &other.source);
        max(&mut self.agent_type, &other.agent_type);
        min(&mut self.harness, &other.harness);
        max(&mut self.model, &other.model);
        max(&mut self.repo, &other.repo);
        max(&mut self.user, &other.user);
        self.first_at = self.first_at.min(other.first_at);
        self.last_at = self.last_at.max(other.last_at);
        max(&mut self.state, &other.state);
        for (mine, theirs) in self.counts.iter_mut().zip(other.counts) {
            *mine += theirs;
        }
        min(&mut self.prompt, &other.prompt);
        max(&mut self.ai_title, &other.ai_title);
        self.ended_at = self.ended_at.max(other.ended_at);
        max_real(&mut self.success, other.success);
        max(&mut self.persona, &other.persona);
        max_real(&mut self.agent_share, other.agent_share);
        self.batch = self.batch.max(other.batch);
    }

    /// Whether the session is a top-level one that has not ended.
    pub fn is_open_top_level(&self) -> bool {
        self.parent.is_none() && self.ended_at.is_none()
    }

    /// The session the rows tell of.
    pub fn session(&self) -> Session {
        Session {
            id: self.id.clone(),
            parent: self.parent.clone(),
            source: self.source.clone(),
            agent_type: self.agent_type.clone(),
            harness: self.harness.clone(),
            model: self.model.clone(),
            repo: self.repo.clone(),
            user: self.user.clone(),
            first_at: self.first_at,
            last_at: self.last_at,
            state: self.state.as_deref().map(|state| {
                let (at, kind) = untimed(state);
                (at, kind.to_owned())
            }),
            events: self.counts[0],
            tool_calls: self.counts[1],
            llm_turns: self.counts[2],
            errors: self.counts[3],
            input_tokens: self.counts[4],
            output_tokens: self.counts[5],
            prompt: self.prompt.as_deref().map(|p| untimed(p).1.to_owned()),
            ai_title: self.ai_title.as_deref().map(|t| untimed(t).1.to_owned()),
            ended_at: self.ended_at,
            success: self.success,
            persona: self.persona.clone(),
            agent_share: self.agent_share,
            batch: self.batch,
        }
    }
}

/// `rows` as tallies: rows the aggregate added up, or `session_updates`'s own, whose columns have
/// the same names.
pub fn tallies(rows: &RecordBatch) -> Result<Vec<Tally>> {
    let text = |name: &str| strings(column(rows, name)?.as_ref());
    let number = |name: &str| i64_values(column(rows, name)?.as_ref());
    let real = |name: &str| -> Result<Vec<Option<f64>>> {
        let values = arrow_cast::cast(column(rows, name)?, &arrow_schema::DataType::Float64)?;
        Ok(values.as_primitive::<Float64Type>().iter().collect())
    };
    let ids = text("session_id")?;
    let (parents, sources, agent_types, harnesses, models, repos, users) = (
        text("parent_session_id")?,
        text("source_session_id")?,
        text("agent_type")?,
        text("harness")?,
        text("model")?,
        text("repo_id")?,
        text("user_id")?,
    );
    let (states, prompts, titles, personas) = (
        text("state")?,
        text("prompt")?,
        text("ai_title")?,
        text("persona")?,
    );
    let (batches, first, last, ended) = (
        number("batch_seq")?,
        number("first_at")?,
        number("last_at")?,
        number("ended_at")?,
    );
    let counts: Vec<Vec<Option<i64>>> = [
        "events",
        "tool_calls",
        "llm_turns",
        "errors",
        "input_tokens",
        "output_tokens",
    ]
    .into_iter()
    .map(number)
    .collect::<Result<_>>()?;
    let (success, share) = (real("success")?, real("agent_share")?);
    let get = |array: &arrow_array::StringArray, i: usize| {
        (!array.is_null(i)).then(|| array.value(i).to_owned())
    };
    let mut tallies = Vec::with_capacity(rows.num_rows());
    for i in 0..rows.num_rows() {
        // Sessions past the aggregate's cap fold into one row without a session.
        let Some(id) = get(&ids, i) else { continue };
        tallies.push(Tally {
            id,
            parent: get(&parents, i),
            source: get(&sources, i),
            agent_type: get(&agent_types, i),
            harness: get(&harnesses, i),
            model: get(&models, i),
            repo: get(&repos, i),
            user: get(&users, i),
            first_at: first[i].unwrap_or(0),
            last_at: last[i].unwrap_or(0),
            state: get(&states, i),
            counts: array::from_fn(|c| counts[c][i].unwrap_or(0)),
            prompt: get(&prompts, i),
            ai_title: get(&titles, i),
            ended_at: ended[i],
            success: success[i],
            persona: get(&personas, i),
            agent_share: share[i],
            batch: batches[i].unwrap_or(-1),
        });
    }
    Ok(tallies)
}

/// `session_updates`, read with the signed-in user's own credential.
pub async fn rollup_table(
    state: &AppState,
    headers: &HeaderMap,
    project: &str,
) -> Result<Table, ApiError> {
    user_table(state, headers, project, SESSIONS).await
}

/// What a session came to, as the list's outcome filter offers it.
fn outcome_matches(session: &Session, outcome: &str) -> bool {
    match outcome {
        "working" => session.ended_at.is_none(),
        "ended" => session.ended_at.is_some(),
        "high" => session.success.is_some_and(|s| s >= 80.0),
        "low" => session.success.is_some_and(|s| s < 50.0),
        _ => true,
    }
}

/// The values of `field` among `sessions`, most sessions first.
fn options(sessions: &[&Session], field: SessionField) -> Vec<Value> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for session in sessions {
        if let Some(value) = field(session) {
            *counts.entry(value).or_default() += 1;
        }
    }
    let mut counted: Vec<_> = counts.into_iter().collect();
    counted.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    counted
        .into_iter()
        .take(MAX_OPTIONS)
        .map(|(value, count)| json!([value, count]))
        .collect()
}

/// The filters a list page can pick one value of, by URL parameter.
/// A value of a session that a filter picks.
type SessionField = fn(&Session) -> Option<&str>;

const FACETS: [(&str, SessionField); 5] = [
    ("agent", |s| s.harness.as_deref()),
    ("repo", |s| s.repo.as_deref()),
    ("user", |s| s.user.as_deref()),
    ("model", |s| s.model.as_deref()),
    ("persona", |s| s.persona.as_deref()),
];

/// `GET /api/sessions?since_ms=&q=&agent=&repo=&user=&model=&persona=&outcome=&subagents=&offset=`:
/// the sessions active since `since_ms`, newest activity first, filtered, one page of them, each
/// with its subagents; and each filter's values.
pub async fn list(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let since_ms = query_int(&query, "since_ms", 0)?;
    let offset = query_int(&query, "offset", 0)?.max(0) as usize;
    let param = |name: &str| query.get(name).map(String::as_str).unwrap_or_default();
    let held = scope
        .is_demo
        .then(|| state.snapshot.sessions_since(since_ms))
        .flatten();
    let all = match held {
        Some(all) => {
            admit(&state, &headers, &[SESSIONS]).await?;
            all
        }
        None => {
            let table = rollup_table(&state, &headers, &scope.id).await?;
            sessions(&table, active_since(since_ms).map_err(ApiError::internal)?)
                .await
                .map_err(ApiError::internal)?
        }
    };

    let mut subagents: HashMap<&str, Vec<&Session>> = HashMap::new();
    let mut roots: Vec<&Session> = Vec::new();
    for session in &all {
        match &session.parent {
            Some(parent) => subagents.entry(parent.as_str()).or_default().push(session),
            None => roots.push(session),
        }
    }
    for children in subagents.values_mut() {
        children.sort_unstable_by_key(|s| s.first_at);
    }
    roots.sort_unstable_by(|a, b| b.last_at.cmp(&a.last_at).then(a.id.cmp(&b.id)));
    let facets: serde_json::Map<String, Value> = FACETS
        .iter()
        .map(|(name, field)| ((*name).to_owned(), Value::Array(options(&roots, *field))))
        .collect();

    let search = param("q").trim().to_lowercase();
    let chosen: Vec<_> = FACETS
        .iter()
        .filter(|(name, _)| !param(name).is_empty())
        .map(|(name, field)| (param(name), *field))
        .collect();
    let with_subagents = param("subagents") == "1";
    let outcome = param("outcome");
    let mut matching = Vec::new();
    for root in &roots {
        if !chosen
            .iter()
            .all(|(wanted, field)| field(root) == Some(*wanted))
            || !outcome_matches(root, outcome)
        {
            continue;
        }
        let children = subagents
            .get(root.id.as_str())
            .map_or(&[][..], Vec::as_slice);
        if with_subagents && children.is_empty() {
            continue;
        }
        let child_matches = !search.is_empty() && children.iter().any(|c| c.matches(&search));
        if !search.is_empty() && !root.matches(&search) && !child_matches {
            continue;
        }
        matching.push((*root, children, child_matches));
    }
    let rows: Vec<Value> = matching
        .iter()
        .skip(offset)
        .take(PAGE)
        .map(|(root, children, open)| {
            json!({
                "session": root.json(),
                "subagents": children.iter().map(|c| c.json()).collect::<Vec<_>>(),
                "isOpen": open,
            })
        })
        .collect();
    Ok(Json(json!({
        "sessions": roots.len(),
        "subagents": all.len() - roots.len(),
        "matching": matching.len(),
        "offset": offset,
        "page": PAGE,
        "rows": rows,
        "facets": facets,
    })))
}

/// `GET /api/sessions/{id}/summary`: the session, its parent if it is a subagent, and the
/// subagents it started; `session` is null when no rollup holds it yet.
pub async fn summary(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Path((_, session_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    if scope.is_demo
        && let Some(family) = state.snapshot.family(&session_id)
    {
        admit(&state, &headers, &[SESSIONS]).await?;
        return Ok(Json(json!({
            "session": family.session.json(),
            "parent": family.parent.as_ref().map(Session::json),
            "subagents": family.subagents.iter().map(Session::json).collect::<Vec<_>>(),
        })));
    }
    let table = rollup_table(&state, &headers, &scope.id).await?;
    let found = sessions(&table, session_and_subagents(&session_id))
        .await
        .map_err(ApiError::internal)?;
    let session = found.iter().find(|s| s.id == session_id);
    let mut subagents: Vec<&Session> = found
        .iter()
        .filter(|s| s.parent.as_deref() == Some(session_id.as_str()))
        .collect();
    subagents.sort_unstable_by_key(|s| s.first_at);
    let parent = match session.and_then(|s| s.parent.clone()) {
        Some(parent) => sessions(
            &table,
            expr::eq(expr::col("session_id"), expr::lit(parent.as_str())),
        )
        .await
        .map_err(ApiError::internal)?
        .into_iter()
        .next(),
        None => None,
    };
    Ok(Json(json!({
        "session": session.map(Session::json),
        "parent": parent.as_ref().map(Session::json),
        "subagents": subagents.iter().map(|s| s.json()).collect::<Vec<_>>(),
    })))
}

/// The sessions `ids` names, as `{id: session}`, for pages that show sessions they found
/// elsewhere, such as search results.
pub async fn by_id(table: &Table, ids: &HashSet<String>) -> Result<serde_json::Map<String, Value>> {
    let Some(filter) = ids
        .iter()
        .map(|id| expr::eq(expr::col("session_id"), expr::lit(id.as_str())))
        .reduce(expr::or)
    else {
        return Ok(serde_json::Map::new());
    };
    Ok(sessions(table, filter)
        .await?
        .into_iter()
        .map(|s| (s.id.clone(), s.json()))
        .collect())
}

#[cfg(test)]
impl Tally {
    /// A `session_updates` row of session `id` in `batch`: `events` events, the last at `at_ms`.
    pub fn row(id: &str, batch: i64, at_ms: i64, events: i64) -> Tally {
        Tally {
            id: id.to_owned(),
            first_at: at_ms * NS_PER_MS,
            last_at: at_ms * NS_PER_MS,
            counts: [events, 0, 0, 0, 0, 0],
            batch,
            ..Tally::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::rollup::timed;

    use super::*;

    #[test]
    fn tallies_add_up_as_the_aggregate_does() {
        let mut first = Tally {
            state: Some(timed(2, "tool")),
            prompt: Some(timed(1, "first")),
            success: Some(40.0),
            ..Tally::row("s", 1, 10, 3)
        };
        let second = Tally {
            harness: Some("claude-code".to_owned()),
            state: Some(timed(1, "prompt")),
            prompt: Some(timed(5, "later")),
            ai_title: Some(timed(5, "Title")),
            ..Tally::row("s", 2, 20, 4)
        };
        first.add(&second);
        let session = first.session();
        assert_eq!(session.events, 7);
        assert_eq!(
            (session.first_at, session.last_at),
            (10_000_000, 20_000_000)
        );
        assert_eq!(session.batch, 2);
        assert_eq!(session.state, Some((2, "tool".to_owned())));
        assert_eq!(session.prompt.as_deref(), Some("first"));
        assert_eq!(session.ai_title.as_deref(), Some("Title"));
        assert_eq!(session.harness.as_deref(), Some("claude-code"));
        assert_eq!(session.success, Some(40.0));
    }
}
