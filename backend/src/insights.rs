//! Questions across sessions: what agents do, where they fail, what users ask, which files they
//! touch, and where a phrase was used.
//!
//! Each route reads one window of `observations_live` (rows observed since `since_ms`) with the
//! user's credential, and lets the scan do the work: filters skip rows, `spql.json.get` reads a
//! field of SWE-chat's JSON `attributes` or a tool's input inside the scan, and aggregates count
//! groups, so only counts and matches leave ScanDAL.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, anyhow};
use arrow_array::Array;
use axum::Json;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use futures::future::try_join_all;
use serde_json::{Value, json};
use spiral::emit::{Aggregate, Emit, SortKey, TopK};
use spiral::expr::{self, Expr};
use spiral::{ScanOptions, Table};

use crate::arrow_util::{column, i64_values, read_all, strings};
use crate::engine::content;
use crate::platform::{LIVE, SESSIONS};
use crate::reads::{expression, named, timestamp_literal, user_table};
use crate::server::{ApiError, AppState, query_int};
use crate::sessions::{Session, active_since, by_id, rollup_table, sessions};
use crate::snapshot::admit;

/// Groups an insight keeps; a window has far fewer distinct tools, categories or files.
const MAX_GROUPS: u32 = 50_000;
/// Files the files insight returns, most touched first.
const TOP_FILES: usize = 40;
/// Matches a search returns, newest first.
const MAX_MATCHES: u32 = 60;
/// Characters of context a match shows on each side.
const SNIPPET_CONTEXT: usize = 90;

pub(crate) fn since(since_ms: i64) -> Result<Expr> {
    Ok(expr::gt_eq(
        expr::col("observed_time"),
        timestamp_literal(since_ms.wrapping_mul(1_000_000))?,
    ))
}

/// A top-level member of the JSON text in `column`, as text; null when the text is not JSON.
fn json_member(json: Expr, key: &str) -> Expr {
    expr::call(
        "spql.json.get",
        vec![json, expr::lit(key), expr::lit("coerce")],
    )
}

/// The JSON text SWE-chat wraps a payload in, `{"content": ...}`, unwrapped.
fn payload(column: &str) -> Expr {
    json_member(expr::col(column), "content")
}

pub(crate) fn all(terms: impl IntoIterator<Item = Expr>) -> Expr {
    expr::and_collect(terms).expect("at least one term")
}

/// Counts the rows `filter` keeps per distinct value of each `(name, expression)` group.
pub(crate) async fn count_by(
    table: &Table,
    filter: Expr,
    groups: Vec<(&str, Expr)>,
    max_groups: u32,
) -> Result<arrow_array::RecordBatch> {
    let projection = groups
        .iter()
        .map(|(name, tree)| named(name, tree.clone()))
        .collect::<Result<Vec<_>>>()?;
    let scan = table
        .scan(ScanOptions {
            projection: Some(projection),
            filter: Some(expression(filter)?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates: Vec::new(),
                groups: groups.iter().map(|(name, _)| (*name).to_owned()).collect(),
                max_groups: Some(max_groups),
            })),
            ..ScanOptions::default()
        })
        .await?;
    read_all(scan).await
}

/// Each group's values and how many rows had them.
pub(crate) type Counted = Vec<(Vec<Option<String>>, i64)>;

/// One count the Insights page shows: the rows it keeps within a window, and what it groups
/// them by.
pub(crate) struct Count {
    pub filter: Expr,
    pub groups: Vec<(&'static str, Expr)>,
}

/// The Insights page's counts: tool calls by tool, failed tool results by tool, Bash commands by
/// category, top-level prompts by intent and pushback, and file reads and changes by repository,
/// file and tool.
pub(crate) fn counts() -> [Count; 5] {
    let is_tool = || expr::eq(expr::col("type"), expr::lit("TOOL"));
    let named_tool = |name: &str| expr::eq(expr::col("name"), expr::lit(name));
    [
        Count {
            filter: is_tool(),
            groups: vec![("name", expr::col("name"))],
        },
        Count {
            filter: all([
                expr::eq(expr::col("event_name"), expr::lit("tool_result")),
                is_failure(),
            ]),
            groups: vec![("name", expr::col("name"))],
        },
        Count {
            filter: all([is_tool(), named_tool("Bash")]),
            groups: vec![(
                "category",
                json_member(expr::col("attributes"), "bash_category"),
            )],
        },
        Count {
            filter: all([
                named_tool("user_prompt"),
                expr::is_null(expr::col("parent_session_id")),
            ]),
            groups: vec![
                (
                    "intent",
                    json_member(expr::col("attributes"), "prompt_intent"),
                ),
                (
                    "pushback",
                    json_member(expr::col("attributes"), "prompt_pushback"),
                ),
            ],
        },
        Count {
            filter: all([
                is_tool(),
                expr::or(
                    expr::or(named_tool("Read"), named_tool("Edit")),
                    named_tool("Write"),
                ),
            ]),
            groups: vec![
                ("repo", expr::col("repo_id")),
                ("file", json_member(payload("input"), "file_path")),
                ("tool", expr::col("name")),
            ],
        },
    ]
}

/// Each of the Insights page's counts over the rows `window` keeps.
async fn count_window(table: &Table, window: &Expr) -> Result<[Counted; 5]> {
    let reads = counts().map(|count| async move {
        let names: Vec<&str> = count.groups.iter().map(|(name, _)| *name).collect();
        let filter = all([window.clone(), count.filter]);
        counted(
            &count_by(table, filter, count.groups, MAX_GROUPS).await?,
            &names,
        )
    });
    let counted = try_join_all(reads).await?;
    counted
        .try_into()
        .map_err(|_| anyhow!("five counts were read"))
}

/// The text values and counts of a `count_by` result, one entry per group.
pub(crate) fn counted(batch: &arrow_array::RecordBatch, names: &[&str]) -> Result<Counted> {
    let columns = names
        .iter()
        .map(|name| strings(column(batch, name)?.as_ref()))
        .collect::<Result<Vec<_>>>()?;
    let counts = i64_values(column(batch, "scandal.rows")?.as_ref())?;
    Ok((0..batch.num_rows())
        .map(|i| {
            let values = columns
                .iter()
                .map(|c| c.is_valid(i).then(|| c.value(i).to_owned()))
                .collect();
            (values, counts[i].unwrap_or(0))
        })
        .collect())
}

/// Whether a tool result reports a failure: a tool error, or a command's nonzero exit code.
pub(crate) fn is_failure() -> Expr {
    let output = payload("output");
    expr::or(
        expr::call(
            "spql.str.starts_with",
            vec![output.clone(), expr::lit("<tool_use_error>")],
        ),
        expr::call(
            "spql.str.contains",
            vec![output, expr::lit("^Exit code [1-9]"), expr::lit(true)],
        ),
    )
}

/// What agents did in a window: tool calls and failures per tool, Bash commands by category,
/// prompts by intent and pushback, and the files tools read and changed most.
///
/// The backend's counts and snapshot answer the windows they hold; others read the tables.
pub async fn insights(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let since_ms = query_int(&query, "since_ms", 0)?;
    if let Some(counted) = state.insight_counts.counted(since_ms)
        && let Some(window_sessions) = state.snapshot.sessions_since(since_ms)
    {
        admit(&state, &headers, &[LIVE, SESSIONS]).await?;
        return Ok(Json(respond(counted, &window_sessions)));
    }
    let (table, rollup) = tokio::try_join!(
        user_table(&state, &headers, LIVE),
        rollup_table(&state, &headers)
    )?;
    let read = async {
        let window = since(since_ms)?;
        let (window_sessions, counted) = tokio::try_join!(
            sessions(&rollup, active_since(since_ms)?),
            count_window(&table, &window),
        )?;
        Ok::<_, anyhow::Error>(respond(counted, &window_sessions))
    };
    Ok(Json(read.await.map_err(ApiError::internal)?))
}

/// The Insights page's answer from its counts and the sessions with rows in the window.
fn respond(
    [tools, failures, bash, prompts, files]: [Counted; 5],
    window_sessions: &[Session],
) -> Value {
    let failed: HashMap<Option<String>, i64> = failures
        .into_iter()
        .map(|(mut values, count)| (values.remove(0), count))
        .collect();
    let tools: Vec<Value> = tools
        .into_iter()
        .map(|(values, calls)| {
            let name = values.into_iter().next().flatten();
            // A subagent's results are `tool_result` rows; their failures count apart.
            let failures = failed.get(&name).copied().unwrap_or(0);
            json!({ "name": name, "calls": calls, "failures": failures })
        })
        .collect();
    let bash: Vec<Value> = bash
        .into_iter()
        .map(|(values, count)| json!({ "category": values[0], "count": count }))
        .collect();
    let prompts: Vec<Value> = prompts
        .into_iter()
        .map(
            |(values, count)| json!({ "intent": values[0], "pushback": values[1], "count": count }),
        )
        .collect();
    json!({
        "tools": tools,
        "subagentFailures": failed.get(&Some("tool_result".to_owned())).copied().unwrap_or(0),
        "bash": bash,
        "prompts": prompts,
        "files": top_files(files),
        "outcomes": outcomes(window_sessions),
    })
}

/// What the window's sessions came to: each ended session's score, user persona and model, and
/// whether it started subagents; and the subagents by type, most first.
fn outcomes(window: &[Session]) -> Value {
    let parents: HashSet<&str> = window.iter().filter_map(|s| s.parent.as_deref()).collect();
    let ended: Vec<Value> = window
        .iter()
        .filter(|s| s.parent.is_none() && s.success.is_some())
        .map(|s| {
            json!({
                "success": s.success,
                "persona": s.persona,
                "model": s.model,
                "usedSubagents": parents.contains(s.id.as_str()),
            })
        })
        .collect();
    let mut types: HashMap<&str, i64> = HashMap::new();
    for subagent in window.iter().filter(|s| s.parent.is_some()) {
        *types
            .entry(subagent.agent_type.as_deref().unwrap_or("Unknown"))
            .or_default() += 1;
    }
    let mut types: Vec<_> = types.into_iter().collect();
    types.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    json!({
        "ended": ended,
        "subagentTypes": types.into_iter().take(10).map(|(t, n)| json!({ "type": t, "count": n })).collect::<Vec<_>>(),
    })
}

/// The files touched most, with how often tools read and changed each.
fn top_files(groups: Vec<(Vec<Option<String>>, i64)>) -> Vec<Value> {
    let mut files: HashMap<(Option<String>, String), (i64, i64)> = HashMap::new();
    for (values, count) in groups {
        let [repo, file, tool] = <[Option<String>; 3]>::try_from(values).unwrap_or_default();
        let Some(file) = file else { continue };
        let touches = files.entry((repo, file)).or_default();
        if tool.as_deref() == Some("Read") {
            touches.0 += count;
        } else {
            touches.1 += count;
        }
    }
    let mut files: Vec<_> = files.into_iter().collect();
    files.sort_by_key(|(_, (reads, changes))| std::cmp::Reverse(reads + changes));
    files
        .into_iter()
        .take(TOP_FILES)
        .map(|((repo, file), (reads, changes))| json!({ "repo": repo, "file": file, "reads": reads, "changes": changes }))
        .collect()
}

/// `text` as a regular expression that matches it literally.
fn literal_pattern(text: &str) -> String {
    let mut pattern = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(c) {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern
}

/// A tool's input as a reader would write it: a JSON object's members as `name: value`, with
/// string values unescaped; other text as it is.
fn readable(text: &str) -> String {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(members)) => members
            .iter()
            .map(|(name, value)| match value {
                Value::String(value) => format!("{name}: {value}"),
                other => format!("{name}: {other}"),
            })
            .collect::<Vec<_>>()
            .join("; "),
        _ => text.to_owned(),
    }
}

/// The part of `text` around the first case-insensitive match of `needle`, on one line.
fn snippet(text: &str, needle: &str) -> String {
    let lower = text.to_lowercase();
    let at = lower
        .find(&needle.to_lowercase())
        .filter(|_| lower.len() == text.len())
        .unwrap_or(0);
    let start = text[..at]
        .char_indices()
        .rev()
        .nth(SNIPPET_CONTEXT)
        .map_or(0, |(i, _)| i);
    let end = text[at..]
        .char_indices()
        .nth(needle.chars().count() + SNIPPET_CONTEXT)
        .map_or(text.len(), |(i, _)| at + i);
    let line = text[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < text.len() { "…" } else { "" };
    format!("{prefix}{line}{suffix}")
}

/// Prompts and tool calls observed since `since_ms` whose text contains `q`, ignoring case,
/// newest first: what a prompt said, or a tool's input such as a command or a file path.
pub async fn search(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let since_ms = query_int(&query, "since_ms", 0)?;
    let q = query
        .get("q")
        .map(|q| q.trim().to_owned())
        .unwrap_or_default();
    if q.chars().count() < 2 {
        return Err(ApiError::new(422, "Search for at least two characters."));
    }
    let (table, rollup) = tokio::try_join!(
        user_table(&state, &headers, LIVE),
        rollup_table(&state, &headers)
    )?;
    let read = async {
        let pattern = format!("(?i){}", literal_pattern(&q));
        let contains = |column: &str| {
            expr::call(
                "spql.str.contains",
                vec![
                    expr::col(column),
                    expr::lit(pattern.as_str()),
                    expr::lit(true),
                ],
            )
        };
        let filter = all([
            since(since_ms)?,
            expr::or(
                all([
                    expr::eq(expr::col("name"), expr::lit("user_prompt")),
                    contains("prompt_text"),
                ]),
                all([
                    expr::eq(expr::col("type"), expr::lit("TOOL")),
                    contains("input"),
                ]),
            ),
        ]);
        let scan = table
            .scan(ScanOptions {
                columns: Some(
                    [
                        "session_id",
                        "observed_time",
                        "type",
                        "name",
                        "prompt_text",
                        "input",
                    ]
                    .map(str::to_owned)
                    .to_vec(),
                ),
                filter: Some(expression(filter)?),
                emit: Some(Emit::TopK(TopK {
                    k: MAX_MATCHES,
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
        let sessions = strings(column(&rows, "session_id")?.as_ref())?;
        let times = i64_values(column(&rows, "observed_time")?.as_ref())?;
        let names = strings(column(&rows, "name")?.as_ref())?;
        let prompts = strings(column(&rows, "prompt_text")?.as_ref())?;
        let inputs = strings(column(&rows, "input")?.as_ref())?;
        let mut matches: Vec<(i64, Value)> = (0..rows.num_rows())
            .map(|i| {
                let text = if prompts.is_valid(i) {
                    prompts.value(i).to_owned()
                } else {
                    readable(
                        &content(inputs.is_valid(i).then(|| inputs.value(i)))
                            .unwrap_or_else(|| inputs.value(i).to_owned()),
                    )
                };
                let at = times[i].map_or(0, |ns| ns / 1_000_000);
                let found = json!({
                    "sessionId": sessions.is_valid(i).then(|| sessions.value(i)),
                    "at": at,
                    "name": names.is_valid(i).then(|| names.value(i)),
                    "snippet": snippet(&text, &q),
                });
                (at, found)
            })
            .collect();
        matches.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        let ids: HashSet<String> = matches
            .iter()
            .filter_map(|(_, m)| m["sessionId"].as_str().map(str::to_owned))
            .collect();
        let found = by_id(&rollup, &ids).await?;
        Ok::<_, anyhow::Error>(json!({
            "matches": matches.into_iter().map(|(_, m)| m).collect::<Vec<_>>(),
            "sessions": found,
        }))
    };
    Ok(Json(read.await.map_err(ApiError::internal)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_text_literally() {
        assert_eq!(literal_pattern("a.b(c)"), r"a\.b\(c\)");
        assert_eq!(literal_pattern("git push -f"), r"git push \-f");
    }

    #[test]
    fn tool_inputs_read_as_members() {
        assert_eq!(
            readable(r#"{"command": "git push\n--force", "timeout": 5}"#),
            "command: git push\n--force; timeout: 5"
        );
        assert_eq!(readable("not json"), "not json");
    }

    #[test]
    fn snippets_center_the_match() {
        let text = format!("{} needle {}", "x ".repeat(200), "y ".repeat(200));
        let cut = snippet(&text, "NEEDLE");
        assert!(cut.starts_with('…') && cut.ends_with('…'));
        assert!(cut.contains("needle"));
        assert_eq!(snippet("short text", "text"), "short text");
    }
}
