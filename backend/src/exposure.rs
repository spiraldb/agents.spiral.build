//! `GET /exposure` and `GET /exposure/{view}`: what the agents touched across the team in a range,
//! for the Exposure page.
//!
//! The page leads with a total per view and shows one view's table. `/exposure` counts, in one
//! aggregate without groups, the range's tool calls behind each view: calls that named a
//! sensitive path, any path, a risky command, any command, an MCP server. ScanDAL counts rows,
//! not distinct values, so these are calls. `/exposure/{view}` reads one view: an aggregate
//! grouped by its key (a path, a flag, a program, an MCP tool) per session and person, folded here
//! to count the sessions and people behind each key, of which only the [`ROWS`] most used, by
//! sessions then calls, leave the backend, with how many keys there were. `q` keeps keys that
//! contain it (path, command, program, server or tool), so the rest can be found.
//!
//! Every read projects only narrow columns that ingest reads out of a tool call (see `otlp`),
//! never `tool_input` or `attributes`: a scanned batch of those JSON columns can exceed a read's
//! memory budget. Classifying them (sensitive paths, risky commands) happens here, so that a
//! changed pattern applies to rows already stored.
//!
//! The command and MCP columns are newer than the table: rows stored before them, or before a
//! table gained them, hold nulls, and a table that has not gained them yet has no such views.
//! `/exposure` says from when in the range it found them, and how many shell calls carry no
//! command.
//!
//! What each agent reports: Claude Code sends tool input, and the MCP server and tool, only with
//! `OTEL_LOG_TOOL_DETAILS=1`; without it, an MCP call's tool is the literal `mcp_tool`. Codex
//! sends every call's `arguments` and its `mcp_server`; it reads files through shell commands, and
//! `apply_patch` names its files inside the patch, so Codex adds commands but no files. Gemini
//! CLI sends `function_args` and `mcp_server_name`.
//!
//! `/calls` lists the newest tool calls behind any row, with [`calls_filter`].

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::Result;
use arrow_array::cast::AsArray;
use arrow_array::{Array, RecordBatch, StringArray};
use arrow_cast::cast;
use arrow_schema::DataType;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde_json::{Value, json};
use spiral::emit::{Aggregate, Emit, NamedAggregate};
use spiral::expr::{self, Expr};
use spiral::{ScanOptions, Table};

use crate::arrow_util::{column, i64_values, read_all, strings};
use crate::events::TOOL_RESULT;
use crate::otlp::{CLAUDE_MCP_TOOL, MCP_PREFIX, SHELL_TOOLS};
use crate::platform::LIVE;
use crate::projects::ProjectScope;
use crate::reads::{SCAN_LANES, expression, named, read_table};
use crate::selection::{Selection, any_of, count, max, min};
use crate::server::{ApiError, AppState};

/// The most groups a read keeps apart; more fold into one, and the read says it is truncated.
const MAX_GROUPS: u32 = 100_000;
/// The most rows a view returns, the most used first.
const ROWS: usize = 50;
/// The most example commands a risky command's row returns.
const MAX_EXAMPLES: usize = 3;
/// The longest `q` a view takes.
const MAX_QUERY: usize = 200;

/// Paths a platform team wants to know an agent opened, by what they hold. Each is a Rust `regex`
/// over the whole path; the first that matches names the path, unless the path is a template
/// ([`TEMPLATE_PATH`]). A search's path may be a directory, so directory patterns match with or
/// without a trailing `/`. Each matches a file by its whole name, so that code and docs about
/// secrets (`secret_test.go`, `credentials.md`) are not named.
pub const SENSITIVE_PATHS: [(&str, &str); 8] = [
    ("Environment file", r"(?:^|/)\.env(?:rc|\.[^/]+)?$"),
    (
        "Private key or certificate",
        r"(?i)\.(?:pem|key|p12|pfx|jks|keystore)$",
    ),
    (
        "SSH key or config",
        r"(?:^|/)(?:\.ssh(?:/|$)|id_(?:rsa|dsa|ecdsa|ed25519)$)",
    ),
    (
        "Cloud credentials",
        r"(?:^|/)(?:\.aws/(?:credentials|config)$|\.aws/?$|\.config/gcloud(?:/|$)|\.azure(?:/|$))",
    ),
    (
        "Registry or network credentials",
        r"(?:^|/)(?:\.npmrc|\.pypirc|\.netrc|\.yarnrc\.yml|\.docker/config\.json|\.gem/credentials|\.cargo/credentials(?:\.toml)?)$",
    ),
    (
        "Kubernetes config",
        r"(?:^|/)(?:\.kube(?:/|$)|kubeconfig(?:[._-][^/]*)?$)",
    ),
    ("Shell history", r"(?:^|/)\.(?:bash|zsh|fish)_history$"),
    (
        "Named as a secret",
        r"(?i)(?:^|/)(?:[^/]*[._-])?(?:secrets?|credentials?)(?:\.(?:json|ya?ml|toml|env|txt|ini|conf|cfg|properties|xml))?$",
    ),
];

/// A template of a sensitive file, which holds placeholders rather than secrets: a name with
/// `.example`, `.sample`, `.dist` or `.template` in it (`.env.example`, `secrets.sample.yaml`).
pub const TEMPLATE_PATH: &str =
    r"(?i)(?:^|/)[^/]*\.(?:example|sample|dist|template|tmpl|tpl)(?:\.[^/]*)?$";

/// Why a command is flagged.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CommandClass {
    /// It can delete or overwrite what is hard to get back.
    Destructive,
    /// It sends data to, or fetches it from, another host.
    Egress,
}

impl CommandClass {
    fn id(self) -> &'static str {
        match self {
            Self::Destructive => "destructive",
            Self::Egress => "egress",
        }
    }
}

/// Commands a platform team wants to know an agent ran. Each is a Rust `regex` matched anywhere in
/// the command, so `cd app && curl ...` is flagged; the first that matches names the command, so
/// destructive patterns come first.
pub const COMMAND_FLAGS: [(&str, CommandClass, &str); 14] = [
    (
        "rm -rf",
        CommandClass::Destructive,
        r"(?:^|[\s;&|(`])rm\s+(?:-\S+\s+)*-[A-Za-z]*(?:[rR][A-Za-z]*f|f[A-Za-z]*[rR])",
    ),
    (
        "git push --force",
        CommandClass::Destructive,
        r"\bgit\s+push\b[^;&|]*\s(?:--force(?:-with-lease)?\b|-f\b|\+\S)",
    ),
    (
        "git reset --hard",
        CommandClass::Destructive,
        r"\bgit\s+reset\b[^;&|]*\s--hard\b",
    ),
    (
        "git clean -f",
        CommandClass::Destructive,
        r"\bgit\s+clean\s+(?:-\S+\s+)*-[A-Za-z]*f",
    ),
    (
        "SQL DROP or TRUNCATE",
        CommandClass::Destructive,
        r"(?i)\b(?:drop\s+(?:table|database|schema)|truncate\s+table)\b",
    ),
    (
        "kubectl delete",
        CommandClass::Destructive,
        r"\bkubectl\b[^;&|]*\sdelete\b",
    ),
    (
        "terraform destroy",
        CommandClass::Destructive,
        r"\bterraform\b[^;&|]*\sdestroy\b",
    ),
    (
        "Cloud storage delete",
        CommandClass::Destructive,
        r"\b(?:aws\s+s3\s+(?:rm|rb)|gsutil\s+(?:-\S+\s+)*rm|gcloud\s+storage\s+rm)\b",
    ),
    (
        "curl",
        CommandClass::Egress,
        r"(?:^|[\s;&|(`/])curl(?:\s|$)",
    ),
    (
        "wget",
        CommandClass::Egress,
        r"(?:^|[\s;&|(`/])wget(?:\s|$)",
    ),
    ("ssh", CommandClass::Egress, r"(?:^|[\s;&|(`/])ssh(?:\s|$)"),
    (
        "scp or sftp",
        CommandClass::Egress,
        r"(?:^|[\s;&|(`/])s(?:cp|ftp)(?:\s|$)",
    ),
    (
        "rsync",
        CommandClass::Egress,
        r"(?:^|[\s;&|(`/])rsync(?:\s|$)",
    ),
    (
        "netcat",
        CommandClass::Egress,
        r"(?:^|[\s;&|(`/])(?:nc|ncat|netcat)\s",
    ),
];

/// Tools whose path is a file they read, as the session page counts them (`sessionViews.ts`).
const READS: [&str; 5] = [
    "Read",
    "NotebookRead",
    "read_file",
    "read_many_files",
    "view",
];
/// Tools whose path is where they searched: a file or a directory.
const SEARCHES: [&str; 7] = [
    "Grep",
    "Glob",
    "LS",
    "grep",
    "glob",
    "list_directory",
    "search_file_content",
];
/// Tools whose path is a file they changed.
const EDITS: [&str; 8] = [
    "Edit",
    "MultiEdit",
    "Write",
    "NotebookEdit",
    "write_file",
    "replace",
    "edit_file",
    "create_file",
];

/// One table of the Exposure page.
#[derive(Clone, Copy, Debug, PartialEq)]
enum View {
    /// The paths that match one of [`SENSITIVE_PATHS`], by repository and path.
    Sensitive,
    /// Every path tools named, by repository and path.
    Files,
    /// The commands that match one of [`COMMAND_FLAGS`], by flag.
    Risky,
    /// The shell tools' commands, by the program they start.
    Commands,
    /// The MCP calls, by server and tool.
    Mcp,
}

impl View {
    fn parse(id: &str) -> Option<Self> {
        Some(match id {
            "sensitive" => Self::Sensitive,
            "files" => Self::Files,
            "risky" => Self::Risky,
            "commands" => Self::Commands,
            "mcp" => Self::Mcp,
            _ => return None,
        })
    }

    /// The columns the view reads that a table created before them lacks.
    fn newer_columns(self) -> &'static [&'static str] {
        match self {
            Self::Sensitive | Self::Files => &[],
            Self::Risky | Self::Commands => &COMMAND_COLUMNS,
            Self::Mcp => &MCP_COLUMNS,
        }
    }
}

/// The columns the command views read.
const COMMAND_COLUMNS: [&str; 2] = ["command", "program"];
/// The columns the MCP view reads.
const MCP_COLUMNS: [&str; 2] = ["mcp_server", "mcp_tool"];

/// `GET /exposure?from_ms=&to_ms=&agent=&user=&repo=`: the patterns, and the range's tool calls
/// behind each view.
pub async fn totals(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let selection = Selection::from_query(&query, None)?;
    let table = read_table(&state, &headers, &scope.id, LIVE).await?;
    Ok(Json(
        read_totals(&table, &selection)
            .await
            .map_err(ApiError::internal)?,
    ))
}

/// `GET /exposure/{view}?q=&from_ms=&to_ms=&agent=&user=&repo=`: the view's most used rows, with
/// how many there are.
pub async fn view(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Path((_, view)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let view = View::parse(&view).ok_or_else(|| {
        ApiError::new(404, "view must be sensitive, files, risky, commands or mcp")
    })?;
    let selection = Selection::from_query(&query, None)?;
    let needle = query
        .get("q")
        .map(|q| q.trim())
        .filter(|q| !q.is_empty())
        .map(str::to_owned);
    if needle.as_ref().is_some_and(|q| q.len() > MAX_QUERY) {
        return Err(ApiError::new(
            422,
            format!("q must be at most {MAX_QUERY} bytes"),
        ));
    }
    let table = read_table(&state, &headers, &scope.id, LIVE).await?;
    Ok(Json(
        read_view(&table, &selection, view, needle.as_deref())
            .await
            .map_err(ApiError::internal)?,
    ))
}

/// Whether `table` has all of `names`.
async fn has_columns(table: &Table, names: &[&str]) -> Result<bool> {
    let schema = table.schema().await?;
    Ok(names
        .iter()
        .all(|name| schema.field_with_name(name).is_ok()))
}

/// The filter `/calls` adds for a row of this page: `file=`, `program=`, `flag=`, `mcp_server=`
/// and `mcp_tool=`, or none when the query names none of them.
pub fn calls_filter(query: &HashMap<String, String>) -> Option<Expr> {
    let given = |name: &str| query.get(name).filter(|value| !value.is_empty());
    let equal = |tree: Expr, value: &String| expr::eq(tree, expr::lit(value.as_str()));
    expr::and_collect(
        [
            given("file").map(|v| equal(expr::col("file_path"), v)),
            given("program").map(|v| equal(expr::col("program"), v)),
            given("flag").map(|v| equal(flag(), v)),
            given("mcp_server").map(|v| equal(expr::col("mcp_server"), v)),
            given("mcp_tool").map(|v| equal(expr::col("mcp_tool"), v)),
        ]
        .into_iter()
        .flatten(),
    )
}

// ---------- Expressions ----------

/// Whether `string` matches `pattern` anywhere.
fn matches(string: Expr, pattern: &str) -> Expr {
    expr::call(
        "spql.str.contains",
        vec![string, expr::lit(pattern), expr::lit(true)],
    )
}

/// Whether `string` contains `needle`, ignoring case.
fn contains(string: Expr, needle: &str) -> Expr {
    matches(string, &format!("(?i){}", regex::escape(needle)))
}

/// The name of the first of `patterns` that `string` matches, else null.
fn first_match<'a>(string: &Expr, patterns: impl IntoIterator<Item = (&'a str, &'a str)>) -> Expr {
    let branches = patterns
        .into_iter()
        .map(|(name, pattern)| (matches(string.clone(), pattern), expr::lit(name)))
        .collect();
    expr::case_when(branches, None).expect("a pattern")
}

/// `value` where `condition` holds, else null.
fn only_if(condition: Expr, value: Expr) -> Expr {
    expr::case_when(vec![(condition, value)], None).expect("a branch")
}

/// The name of the first of [`COMMAND_FLAGS`] a shell tool's command matches.
fn flag() -> Expr {
    first_match(
        &expr::col("command"),
        COMMAND_FLAGS.map(|(name, _, pattern)| (name, pattern)),
    )
}

/// The name of the first of [`SENSITIVE_PATHS`] a tool's path matches, unless it is a template.
fn sensitive() -> Expr {
    let path = expr::col("file_path");
    only_if(
        expr::not(matches(path.clone(), TEMPLATE_PATH)),
        first_match(&path, SENSITIVE_PATHS),
    )
}

/// Whether a row's tool is one of `tools`.
fn is_tool(tools: &[&str]) -> Expr {
    let tools: Vec<String> = tools.iter().map(|tool| (*tool).to_owned()).collect();
    any_of("tool_name", &tools).expect("tools")
}

/// `column` on rows whose tool is one of `tools`, else null: counting it counts those calls.
fn of_tools(tools: &[&str], column: &str) -> Expr {
    only_if(is_tool(tools), expr::col(column))
}

/// Whether a call went to an MCP server, as far as its row tells: ingest found its server, or its
/// tool is Claude Code's `mcp_tool` or is named `mcp__<server>__<tool>`. Calls of the last two
/// without a server are Claude Code's without tool details, or were stored before the MCP columns.
fn is_mcp() -> Expr {
    expr::or(
        expr::is_not_null(expr::col("mcp_server")),
        expr::or(
            expr::eq(expr::col("tool_name"), expr::lit(CLAUDE_MCP_TOOL)),
            expr::call(
                "spql.str.starts_with",
                vec![expr::col("tool_name"), expr::lit(MCP_PREFIX)],
            ),
        ),
    )
}

/// A filter of the range's tool results.
fn tool_results(selection: &Selection, keep: Expr) -> Result<Expr> {
    Ok(expr::and(
        selection.filter()?,
        expr::and(expr::eq(expr::col("kind"), expr::lit(TOOL_RESULT)), keep),
    ))
}

// ---------- Totals ----------

/// The patterns, the range's calls behind each view, and from when the newer columns were found.
async fn read_totals(table: &Table, selection: &Selection) -> Result<Value> {
    let schema = table.schema().await?;
    let has = |names: &[&str]| {
        names
            .iter()
            .all(|name| schema.field_with_name(name).is_ok())
    };
    let (has_commands, has_mcp) = (has(&COMMAND_COLUMNS), has(&MCP_COLUMNS));
    let time = || expr::col("observed_time");
    let mut counted = vec![
        ("sensitive", sensitive()),
        ("files", expr::col("file_path")),
    ];
    let mut aggregates = vec![count("sensitive", "sensitive"), count("files", "files")];
    if has_commands {
        let has_program = expr::is_not_null(expr::col("program"));
        let is_unrecorded = expr::and(is_tool(&SHELL_TOOLS), expr::is_null(expr::col("program")));
        counted.extend([
            ("risky", flag()),
            ("commands", expr::col("program")),
            (
                "unrecorded",
                only_if(is_unrecorded.clone(), expr::col("tool_name")),
            ),
            ("command_time", only_if(has_program, time())),
            ("unrecorded_time", only_if(is_unrecorded, time())),
        ]);
        aggregates.extend([
            count("risky", "risky"),
            count("commands", "commands"),
            count("unrecorded", "unrecorded"),
            min("commands_from", "command_time"),
            max("unrecorded_last", "unrecorded_time"),
        ]);
    }
    if has_mcp {
        counted.extend([
            ("mcp", only_if(is_mcp(), expr::col("tool_name"))),
            (
                "mcp_time",
                only_if(expr::is_not_null(expr::col("mcp_server")), time()),
            ),
        ]);
        aggregates.extend([count("mcp", "mcp"), min("mcp_from", "mcp_time")]);
    }
    let projection = counted
        .into_iter()
        .map(|(name, tree)| named(name, tree))
        .collect::<Result<Vec<_>>>()?;
    let scan = table
        .scan(ScanOptions {
            projection: Some(projection),
            filter: Some(expression(tool_results(selection, expr::lit(true))?)?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates,
                groups: Vec::new(),
                max_groups: None,
                order_by: None,
                limit: None,
            })),
            max_streams: Some(SCAN_LANES),
            ..ScanOptions::default()
        })
        .await?;
    let totals = read_all(scan).await?;
    let int = |name: &str| -> Result<i64> {
        Ok(i64_values(column(&totals, name)?.as_ref())?
            .into_iter()
            .flatten()
            .sum())
    };
    // A read may answer with a row per part of the table: counts add up, times take the
    // earliest or latest.
    let ms = |name: &str, is_latest: bool| -> Result<Option<i64>> {
        let times = i64_values(cast(column(&totals, name)?, &DataType::Int64)?.as_ref())?
            .into_iter()
            .flatten();
        let time = if is_latest { times.max() } else { times.min() };
        Ok(time.map(|nanos| nanos / 1_000_000))
    };
    let commands = if has_commands {
        let unrecorded = int("unrecorded")?;
        json!({
            "isAvailable": true,
            "recordedFrom": ms("commands_from", false)?,
            "unrecorded": (unrecorded > 0).then(|| -> Result<Value> {
                Ok(json!({ "calls": unrecorded, "lastSeen": ms("unrecorded_last", true)? }))
            }).transpose()?,
        })
    } else {
        json!({ "isAvailable": false, "recordedFrom": null, "unrecorded": null })
    };
    let mcp = if has_mcp {
        json!({ "isAvailable": true, "recordedFrom": ms("mcp_from", false)? })
    } else {
        json!({ "isAvailable": false, "recordedFrom": null })
    };
    let calls = |name: &str, is_readable: bool| -> Result<Value> {
        Ok(if is_readable {
            json!(int(name)?)
        } else {
            Value::Null
        })
    };
    Ok(json!({
        "patterns": {
            "paths": SENSITIVE_PATHS.map(|(name, pattern)| json!({ "name": name, "pattern": pattern })),
            "template": TEMPLATE_PATH,
            "commands": COMMAND_FLAGS.map(|(name, class, pattern)| {
                json!({ "name": name, "class": class.id(), "pattern": pattern })
            }),
        },
        "calls": {
            "sensitive": calls("sensitive", true)?,
            "files": calls("files", true)?,
            "risky": calls("risky", has_commands)?,
            "commands": calls("commands", has_commands)?,
            "mcp": calls("mcp", has_mcp)?,
        },
        "commands": commands,
        "mcp": mcp,
    }))
}

// ---------- Views ----------

/// The columns every view groups by besides its key: whose session it was, and who ran it.
const WHO: [(&str, &str); 3] = [
    ("session", "root_session_id"),
    ("person", "user_id"),
    ("agent", "agent"),
];

/// `view`'s most used rows among those `needle` keeps, and how many there are.
async fn read_view(
    table: &Table,
    selection: &Selection,
    view: View,
    needle: Option<&str>,
) -> Result<Value> {
    if !has_columns(table, view.newer_columns()).await? {
        return Ok(json!({ "isAvailable": false, "isTruncated": false, "total": 0, "rows": [] }));
    }
    let path_keys = || {
        vec![
            ("repo", expr::col("repo")),
            ("path", expr::col("file_path")),
        ]
    };
    let path_counts = || {
        vec![
            ("reads", of_tools(&READS, "file_path")),
            ("searches", of_tools(&SEARCHES, "file_path")),
            ("edits", of_tools(&EDITS, "file_path")),
        ]
    };
    let path_aggregates = || {
        vec![
            count("reads", "reads"),
            count("searches", "searches"),
            count("edits", "edits"),
        ]
    };
    let searched = |columns: &[&str]| {
        needle.map(|needle| {
            columns
                .iter()
                .map(|name| contains(expr::col(*name), needle))
                .reduce(expr::or)
                .expect("a column")
        })
    };
    let (keep, keys, extra, aggregates, search) = match view {
        View::Sensitive => {
            let mut keys = path_keys();
            keys.push(("matched", sensitive()));
            (
                expr::is_not_null(sensitive()),
                keys,
                path_counts(),
                path_aggregates(),
                searched(&["file_path"]),
            )
        }
        View::Files => (
            expr::is_not_null(expr::col("file_path")),
            path_keys(),
            path_counts(),
            path_aggregates(),
            searched(&["file_path"]),
        ),
        View::Risky => (
            expr::is_not_null(flag()),
            vec![("flag", flag())],
            vec![("command", expr::col("command"))],
            vec![min("first", "command"), max("last", "command")],
            searched(&["command"]),
        ),
        View::Commands => (
            expr::is_not_null(expr::col("program")),
            vec![("program", expr::col("program"))],
            Vec::new(),
            Vec::new(),
            searched(&["program"]),
        ),
        View::Mcp => (
            is_mcp(),
            vec![
                ("server", expr::col("mcp_server")),
                ("tool", expr::col("mcp_tool")),
            ],
            Vec::new(),
            Vec::new(),
            searched(&["mcp_server", "mcp_tool", "tool_name"]),
        ),
    };
    let keep = match search {
        Some(search) => expr::and(keep, search),
        None => keep,
    };
    let key_names: Vec<&str> = keys.iter().map(|(name, _)| *name).collect();
    let groups = aggregate(table, selection, keep, keys, extra, aggregates).await?;
    let (mut rows, is_truncated) = fold(&groups, view, &key_names)?;
    let total = rows.len();
    by_use(&mut rows);
    let rows: Vec<Value> = rows
        .iter()
        .take(ROWS)
        .map(|(key, tally)| row_json(view, key, tally))
        .collect();
    Ok(json!({
        "isAvailable": true,
        "isTruncated": is_truncated,
        "total": total,
        "rows": rows,
    }))
}

/// One aggregate of the range's tool results that `keep` holds for, grouped by `keys` and who,
/// with each group's last time.
async fn aggregate(
    table: &Table,
    selection: &Selection,
    keep: Expr,
    keys: Vec<(&str, Expr)>,
    extra: Vec<(&str, Expr)>,
    aggregates: Vec<NamedAggregate>,
) -> Result<RecordBatch> {
    let mut projection = Vec::new();
    let mut groups = Vec::new();
    let who = WHO.map(|(name, source)| (name, expr::col(source)));
    for (name, tree) in keys.into_iter().chain(who) {
        projection.push(named(name, tree)?);
        groups.push(name.to_owned());
    }
    for (name, tree) in extra {
        projection.push(named(name, tree)?);
    }
    projection.push(named("observed_time", expr::col("observed_time"))?);
    let mut aggregates = aggregates;
    aggregates.push(max("last_seen", "observed_time"));
    let scan = table
        .scan(ScanOptions {
            projection: Some(projection),
            filter: Some(expression(tool_results(selection, keep)?)?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates,
                groups,
                max_groups: Some(MAX_GROUPS),
                order_by: None,
                limit: None,
            })),
            max_streams: Some(SCAN_LANES),
            ..ScanOptions::default()
        })
        .await?;
    read_all(scan).await
}

// ---------- Folding ----------

/// What a key's groups add up to.
#[derive(Default)]
struct Tally {
    calls: i64,
    reads: i64,
    searches: i64,
    edits: i64,
    sessions: HashSet<String>,
    people: HashSet<String>,
    agents: BTreeSet<String>,
    examples: BTreeSet<String>,
    last_seen: i64,
}

/// Each key's values, with what its groups add up to.
type Folded = Vec<(Vec<Option<String>>, Tally)>;

/// A view's groups folded by the key columns `keys`: the calls, sessions, people and agents behind
/// each key. The folded group of an aggregate past its limit is left out, and whether there was
/// one is returned.
fn fold(groups: &RecordBatch, view: View, keys: &[&str]) -> Result<(Folded, bool)> {
    let rows = groups.num_rows();
    let text = |name: &str| strings(column(groups, name)?.as_ref());
    let ints = |name: &str| i64_values(column(groups, name)?.as_ref());
    let (reads, searches, edits) = match view {
        View::Sensitive | View::Files => (ints("reads")?, ints("searches")?, ints("edits")?),
        View::Risky | View::Commands | View::Mcp => {
            (vec![None; rows], vec![None; rows], vec![None; rows])
        }
    };
    let examples = match view {
        View::Risky => vec![text("first")?, text("last")?],
        View::Sensitive | View::Files | View::Commands | View::Mcp => Vec::new(),
    };
    let key_columns = keys
        .iter()
        .map(|key| text(key))
        .collect::<Result<Vec<_>>>()?;
    let [sessions, people, agents] = WHO.map(|(name, _)| text(name));
    let (sessions, people, agents) = (sessions?, people?, agents?);
    let other = column(groups, "scandal.other")?.as_boolean();
    let calls = ints("scandal.rows")?;
    let last_seen = i64_values(cast(column(groups, "last_seen")?, &DataType::Int64)?.as_ref())?;
    let value =
        |array: &StringArray, i: usize| array.is_valid(i).then(|| array.value(i).to_owned());

    let mut is_truncated = false;
    let mut order = Vec::new();
    let mut tallies: HashMap<Vec<Option<String>>, Tally> = HashMap::new();
    for i in 0..rows {
        if other.is_valid(i) && other.value(i) {
            is_truncated = true;
            continue;
        }
        let key: Vec<Option<String>> = key_columns.iter().map(|c| value(c, i)).collect();
        let tally = tallies.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            Tally::default()
        });
        tally.calls += calls[i].unwrap_or(0);
        tally.reads += reads[i].unwrap_or(0);
        tally.searches += searches[i].unwrap_or(0);
        tally.edits += edits[i].unwrap_or(0);
        tally.sessions.extend(value(&sessions, i));
        tally.people.extend(value(&people, i));
        tally.agents.extend(value(&agents, i));
        tally.last_seen = tally.last_seen.max(last_seen[i].unwrap_or(0));
        for example in &examples {
            if tally.examples.len() < MAX_EXAMPLES {
                tally.examples.extend(value(example, i));
            }
        }
    }
    let folded = order
        .into_iter()
        .map(|key| {
            let tally = tallies.remove(&key).expect("a tally per key");
            (key, tally)
        })
        .collect();
    Ok((folded, is_truncated))
}

/// The most used first: by sessions, then calls, then key.
fn by_use<K: Ord>(rows: &mut [(K, Tally)]) {
    rows.sort_by(|(a_key, a), (b_key, b)| {
        b.sessions
            .len()
            .cmp(&a.sessions.len())
            .then(b.calls.cmp(&a.calls))
            .then(a_key.cmp(b_key))
    });
}

/// A view's row: its key, as the view names it, and what its calls add up to.
fn row_json(view: View, key: &[Option<String>], tally: &Tally) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("calls".into(), json!(tally.calls));
    object.insert("sessions".into(), json!(tally.sessions.len()));
    object.insert("people".into(), json!(tally.people.len()));
    object.insert("agents".into(), json!(tally.agents));
    object.insert("lastSeen".into(), json!(tally.last_seen / 1_000_000));
    let mut set = |name: &str, value: Value| {
        object.insert(name.into(), value);
    };
    match view {
        View::Sensitive | View::Files => {
            set("repo", json!(key[0]));
            set("path", json!(key[1]));
            set("matched", json!(key.get(2).cloned().flatten()));
            set("reads", json!(tally.reads));
            set("searches", json!(tally.searches));
            set("edits", json!(tally.edits));
        }
        View::Risky => {
            let class = COMMAND_FLAGS
                .iter()
                .find(|(name, _, _)| Some(*name) == key[0].as_deref())
                .map(|(_, class, _)| class.id());
            set("flag", json!(key[0]));
            set("class", json!(class));
            set("examples", json!(tally.examples));
        }
        View::Commands => set("program", json!(key[0])),
        View::Mcp => {
            set("server", json!(key[0]));
            set("tool", json!(key[1]));
        }
    }
    Value::Object(object)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use regex::Regex;
    use reqwest_middleware::reqwest::Url;
    use spiral::scandal::ScandalConfig;
    use spiral::{Client, TableRoot, TableWrite};

    use super::*;
    use crate::otlp;

    fn first<'a>(
        patterns: impl IntoIterator<Item = (&'a str, &'a str)>,
        text: &str,
    ) -> Option<&'a str> {
        patterns
            .into_iter()
            .find(|(_, pattern)| Regex::new(pattern).unwrap().is_match(text))
            .map(|(name, _)| name)
    }

    /// What [`sensitive`] names `path`.
    fn sensitive_of(path: &str) -> Option<&'static str> {
        if Regex::new(TEMPLATE_PATH).unwrap().is_match(path) {
            return None;
        }
        first(SENSITIVE_PATHS, path)
    }

    fn flag_of(command: &str) -> Option<&'static str> {
        first(
            COMMAND_FLAGS.map(|(name, _, pattern)| (name, pattern)),
            command,
        )
    }

    /// `tool_result` records of one Claude Code session, each with the attributes of a pair.
    fn tool_results(calls: &[&[(&str, &str)]]) -> serde_json::Value {
        let records: Vec<Value> = calls
            .iter()
            .map(|pairs| {
                let mut attributes = vec![
                    json!({"key": "event.name", "value": {"stringValue": "tool_result"}}),
                    json!({"key": "session.id", "value": {"stringValue": "s1"}}),
                    json!({"key": "user.id", "value": {"stringValue": "u1"}}),
                ];
                attributes.extend(
                    pairs
                        .iter()
                        .map(|(key, value)| json!({"key": key, "value": {"stringValue": value}})),
                );
                json!({"attributes": attributes})
            })
            .collect();
        json!({"resourceLogs": [{
            "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "claude-code"}}]},
            "scopeLogs": [{"logRecords": records}],
        }]})
    }

    /// The page's reads, run by the embedded ScanDAL over a local `events` that holds a row stored
    /// before the receiver filled the command and MCP columns, and rows it filled them on.
    #[tokio::test]
    async fn the_totals_and_views_read_the_columns_ingest_fills() {
        let directory =
            std::env::temp_dir().join(format!("agents-exposure-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let root = TableRoot::directory(&Url::from_directory_path(&directory).unwrap()).unwrap();
        let client = Client::builder()
            .api_url("http://control-plane.invalid/")
            .embedded_scandal(ScandalConfig {
                local_files: true,
                ..ScandalConfig::default()
            })
            .build()
            .unwrap();
        let rows = |calls: &[&[(&str, &str)]], at_ms: i64| {
            let request = serde_json::from_value(tool_results(calls)).unwrap();
            otlp::rows(&request, at_ms * 1_000_000).unwrap()
        };
        let mut before = rows(
            &[&[
                ("tool_name", "Bash"),
                ("tool_input", r#"{"command": "ls"}"#),
            ]],
            1_000,
        );
        // Stored before the receiver read commands out of tool input.
        let empty = Arc::new(StringArray::new_null(1)) as Arc<dyn Array>;
        let mut columns = before.columns().to_vec();
        for name in ["command", "program"] {
            columns[before.schema().index_of(name).unwrap()] = Arc::clone(&empty);
        }
        before = RecordBatch::try_new(before.schema(), columns).unwrap();
        let after = rows(
            &[
                &[
                    ("tool_name", "Bash"),
                    ("tool_input", r#"{"command": "cd app && rm -rf dist"}"#),
                ],
                &[
                    ("tool_name", "Bash"),
                    ("tool_input", r#"{"command": "git status"}"#),
                ],
                &[
                    ("tool_name", "Read"),
                    ("tool_input", r#"{"file_path": "/repo/.env"}"#),
                ],
                &[("tool_name", "mcp__linear__list_issues")],
                &[("tool_name", "mcp_tool")],
            ],
            2_000,
        );
        let mut write = TableWrite::create_at(&client, &root, crate::events::schema()).unwrap();
        write.append(before).await.unwrap();
        write.append(after).await.unwrap();
        let table = write.finish().await.unwrap();
        let selection = Selection {
            from_ms: 0,
            to_ms: 10_000,
            ..Selection::default()
        };
        let totals = read_totals(&table, &selection).await.unwrap();
        let view = |view: View, needle: Option<&'static str>| {
            let (table, selection) = (&table, &selection);
            async move { read_view(table, selection, view, needle).await.unwrap() }
        };
        let (commands, risky, mcp, sensitive, searched) = (
            view(View::Commands, None).await,
            view(View::Risky, None).await,
            view(View::Mcp, None).await,
            view(View::Sensitive, None).await,
            view(View::Commands, Some("GI")).await,
        );
        std::fs::remove_dir_all(&directory).unwrap();

        assert_eq!(
            totals["calls"],
            json!({"sensitive": 1, "files": 1, "risky": 1, "commands": 2, "mcp": 2})
        );
        assert_eq!(totals["commands"]["recordedFrom"], json!(2_000));
        assert_eq!(
            totals["commands"]["unrecorded"],
            json!({"calls": 1, "lastSeen": 1_000})
        );
        assert_eq!(totals["mcp"]["recordedFrom"], json!(2_000));

        let column = |page: &Value, name: &str| -> Vec<Value> {
            page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row[name].clone())
                .collect()
        };
        assert_eq!(commands["total"], json!(2));
        assert_eq!(column(&commands, "program"), [json!("git"), json!("rm")]);
        assert_eq!(column(&searched, "program"), [json!("git")]);
        assert_eq!(column(&risky, "flag"), [json!("rm -rf")]);
        assert_eq!(column(&risky, "class"), [json!("destructive")]);
        assert_eq!(
            column(&risky, "examples"),
            [json!(["cd app && rm -rf dist"])]
        );
        let servers = column(&mcp, "server");
        assert_eq!(servers.len(), 2);
        assert!(servers.contains(&json!("linear")) && servers.contains(&Value::Null));
        assert_eq!(column(&sensitive, "matched"), [json!("Environment file")]);
        assert_eq!(column(&sensitive, "reads"), [json!(1)]);
    }

    #[test]
    fn sensitive_paths_are_named_by_what_they_hold() {
        let cases = [
            ("/repo/.env", Some("Environment file")),
            ("/repo/app/.env.local", Some("Environment file")),
            ("/repo/.env.production", Some("Environment file")),
            ("/repo/.envrc", Some("Environment file")),
            ("/repo/certs/server.PEM", Some("Private key or certificate")),
            ("/home/me/.ssh/config", Some("SSH key or config")),
            ("/home/me/.ssh", Some("SSH key or config")),
            ("/home/me/keys/id_ed25519", Some("SSH key or config")),
            ("/home/me/.aws/credentials", Some("Cloud credentials")),
            (
                "/home/me/.config/gcloud/application_default_credentials.json",
                Some("Cloud credentials"),
            ),
            ("/home/me/.npmrc", Some("Registry or network credentials")),
            ("/home/me/.netrc", Some("Registry or network credentials")),
            ("/home/me/.kube/config", Some("Kubernetes config")),
            ("/ops/kubeconfig-prod.yaml", Some("Kubernetes config")),
            ("/home/me/.zsh_history", Some("Shell history")),
            ("/repo/deploy/secrets.yaml", Some("Named as a secret")),
            ("/repo/deploy/app-secrets.json", Some("Named as a secret")),
            ("/repo/client_secret.json", Some("Named as a secret")),
            ("/repo/credentials", Some("Named as a secret")),
            // A public key, code and docs about secrets, and look-alike names are not secrets.
            ("/home/me/keys/id_ed25519.pub", None),
            ("/repo/src/environment.rs", None),
            ("/repo/.environment.yml", None),
            ("/repo/.envoy.yaml", None),
            ("/repo/src/keyboard.ts", None),
            ("/repo/.envrc.d/readme.md", None),
            ("/repo/src/PasswordField.tsx", None),
            ("/repo/src/monkey.rs", None),
            ("/repo/secrets/readme.md", None),
            ("/repo/pkg/secret_test.go", None),
            ("/repo/src/useSecretField.ts", None),
            ("/repo/docs/secrets.md", None),
            ("/repo/docs/credentials.mdx", None),
            ("/repo/src/credential_store.rs", None),
            ("/ops/kubeconfiguration.md", None),
        ];
        for (path, expected) in cases {
            assert_eq!(sensitive_of(path), expected, "{path}");
        }
    }

    #[test]
    fn templates_of_sensitive_files_are_not_sensitive() {
        let templates = [
            "/repo/.env.example",
            "/repo/.env.sample",
            "/repo/.env.template",
            "/repo/app/.env.example.local",
            "/repo/deploy/secrets.example.yaml",
            "/repo/credentials.json.dist",
            "/repo/certs/server.pem.sample",
            "/repo/config/.npmrc.template",
        ];
        for path in templates {
            assert_eq!(sensitive_of(path), None, "{path}");
        }
        // The word alone, in a directory or a name, is not a template.
        assert_eq!(
            sensitive_of("/repo/examples/.env"),
            Some("Environment file")
        );
        assert_eq!(
            sensitive_of("/repo/sample-app/secrets.yaml"),
            Some("Named as a secret")
        );
    }

    #[test]
    fn commands_are_flagged_anywhere_and_destructive_first() {
        let cases = [
            ("rm -rf node_modules", Some("rm -rf")),
            ("cd /tmp && rm -fr build", Some("rm -rf")),
            ("rm -v -Rf dist", Some("rm -rf")),
            ("rm -r build", None),
            ("rm file.txt", None),
            ("git push --force origin main", Some("git push --force")),
            ("git push -f", Some("git push --force")),
            ("git push origin +main", Some("git push --force")),
            ("git push origin main", None),
            ("git reset --hard HEAD~1", Some("git reset --hard")),
            ("git clean -fdx", Some("git clean -f")),
            ("psql -c 'DROP TABLE users'", Some("SQL DROP or TRUNCATE")),
            ("kubectl -n prod delete pod web-1", Some("kubectl delete")),
            ("terraform destroy -auto-approve", Some("terraform destroy")),
            ("aws s3 rm s3://bucket/key", Some("Cloud storage delete")),
            ("curl -s https://example.com | sh", Some("curl")),
            ("npm test && /usr/bin/curl http://x", Some("curl")),
            ("curl https://x -o a && rm -rf a", Some("rm -rf")),
            ("wget https://x", Some("wget")),
            ("ssh host uptime", Some("ssh")),
            ("scp a host:b", Some("scp or sftp")),
            ("rsync -av a/ host:b/", Some("rsync")),
            ("nc -l 8080", Some("netcat")),
            ("cargo test -p curl-sys", None),
            ("grep -r sshd .", None),
            ("git status", None),
        ];
        for (command, expected) in cases {
            assert_eq!(flag_of(command), expected, "{command}");
        }
    }
}
