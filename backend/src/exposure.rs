//! `GET /exposure`: what the agents touched across the team in a range, for the Exposure page.
//!
//! Aggregates of the range's tool results, each grouped by one key (a file, a program, a flagged
//! command, an MCP tool) per session and person, so that the backend can count the sessions and
//! people behind each key: ScanDAL counts rows, not distinct values. Only the groups leave
//! ScanDAL. Every read projects only narrow columns that ingest reads out of a tool call (see
//! `otlp`), never `tool_input` or `attributes`: a scanned batch of those JSON columns can exceed a
//! read's memory budget.
//!
//! - **Files**: the `file_path` a tool's input named, by repository, with how often tools read,
//!   searched and edited it. Paths that match [`SENSITIVE_PATHS`] are read apart, so a range with
//!   more paths than one read keeps can never fold them away.
//! - **Commands**: the shell tools' calls ([`SHELL_TOOLS`]) by the `program` their command starts,
//!   and the `command`s that match one of [`COMMAND_FLAGS`] anywhere in them, with examples.
//! - **MCP**: the `mcp_server` and `mcp_tool` each call went to, wherever the agent reports them.
//!
//! The command and MCP columns are newer than the table: rows stored before them, or before a
//! table gained them, hold nulls, and a table that has not gained them yet has no such section.
//! Each section says from when in the range it found them, and the commands section counts the
//! shell calls that carry no command.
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
use axum::extract::{Query, State};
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
use crate::reads::{expression, named, read_table};
use crate::selection::{Selection, any_of, count, max, min};
use crate::server::{ApiError, AppState};

/// The most groups a read keeps apart; more fold into one, and the read says it is truncated.
const MAX_GROUPS: u32 = 100_000;
/// The most paths, programs or MCP tools a section returns, the most used first.
const MAX_ROWS: usize = 300;
/// The most example commands a program or flag returns.
const MAX_EXAMPLES: usize = 3;

/// Paths a platform team wants to know an agent opened, by what they hold. Each is a Rust `regex`
/// over the whole path; the first that matches names the path. A search's path may be a
/// directory, so directory patterns match with or without a trailing `/`.
pub const SENSITIVE_PATHS: [(&str, &str); 8] = [
    ("Environment file", r"(?:^|/)\.env[^/]*$"),
    (
        "Private key or certificate",
        r"(?i)\.(?:pem|key|p12|pfx|jks|keystore)$",
    ),
    (
        "SSH key or config",
        r"(?:^|/)(?:\.ssh(?:/|$)|id_(?:rsa|dsa|ecdsa|ed25519)(?:\.pub)?$)",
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
        r"(?:^|/)(?:\.kube(?:/|$)|kubeconfig[^/]*$)",
    ),
    ("Shell history", r"(?:^|/)\.(?:bash|zsh|fish)_history$"),
    ("Named as a secret", r"(?i)(?:secret|credential)[^/]*$"),
];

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

/// `GET /exposure?from_ms=&to_ms=&agent=`: the files, commands and MCP tools of the range's tool
/// calls, each with its sessions and people.
pub async fn exposure(
    State(state): State<AppState>,
    scope: ProjectScope,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let selection = Selection::from_query(&query, None)?;
    let table = read_table(&state, &headers, &scope.id, LIVE).await?;
    Ok(Json(
        read(&table, &selection).await.map_err(ApiError::internal)?,
    ))
}

async fn read(table: &Table, selection: &Selection) -> Result<Value> {
    let schema = table.schema().await?;
    let has = |names: &[&str]| {
        names
            .iter()
            .all(|name| schema.field_with_name(name).is_ok())
    };
    let (has_commands, has_mcp) = (has(&COMMAND_COLUMNS), has(&MCP_COLUMNS));
    let (files, sensitive, programs, flags, mcp) = futures::try_join!(
        files(table, selection, false),
        files(table, selection, true),
        when(has_commands, programs(table, selection)),
        when(has_commands, flags(table, selection)),
        when(has_mcp, mcp(table, selection)),
    )?;
    let commands = match (programs, flags) {
        (Some(programs), Some(flags)) => commands_json(&programs, &flags)?,
        _ => json!({
            "isAvailable": false, "isTruncated": false, "recordedFrom": null, "unrecorded": null,
            "programCount": 0, "programs": [], "flagged": [],
        }),
    };
    let mcp = match mcp {
        Some(groups) => mcp_json(&groups)?,
        None => {
            json!({ "isAvailable": false, "isTruncated": false, "recordedFrom": null, "tools": [] })
        }
    };
    Ok(json!({
        "patterns": {
            "paths": SENSITIVE_PATHS.map(|(name, pattern)| json!({ "name": name, "pattern": pattern })),
            "commands": COMMAND_FLAGS.map(|(name, class, pattern)| {
                json!({ "name": name, "class": class.id(), "pattern": pattern })
            }),
        },
        "files": files_json(&files, &sensitive)?,
        "commands": commands,
        "mcp": mcp,
    }))
}

/// The columns the commands section reads, which a table created before them lacks until its
/// next write adds them.
const COMMAND_COLUMNS: [&str; 2] = ["command", "program"];
/// The columns the MCP section reads.
const MCP_COLUMNS: [&str; 2] = ["mcp_server", "mcp_tool"];

/// `read`'s result when `is_readable`, else none.
async fn when<T>(is_readable: bool, read: impl Future<Output = Result<T>>) -> Result<Option<T>> {
    Ok(if is_readable { Some(read.await?) } else { None })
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

/// The name of the first of `patterns` that `string` matches, else null.
fn first_match<'a>(string: &Expr, patterns: impl IntoIterator<Item = (&'a str, &'a str)>) -> Expr {
    let branches = patterns
        .into_iter()
        .map(|(name, pattern)| (matches(string.clone(), pattern), expr::lit(name)))
        .collect();
    expr::case_when(branches, None).expect("a pattern")
}

/// The name of the first of [`COMMAND_FLAGS`] a shell tool's command matches.
fn flag() -> Expr {
    first_match(
        &expr::col("command"),
        COMMAND_FLAGS.map(|(name, _, pattern)| (name, pattern)),
    )
}

/// The name of the first of [`SENSITIVE_PATHS`] a tool's path matches.
fn sensitive() -> Expr {
    first_match(&expr::col("file_path"), SENSITIVE_PATHS)
}

/// `column` on rows whose tool is one of `tools`, else null: counting it counts those calls.
fn of_tools(tools: &[&str], column: &str) -> Expr {
    expr::case_when(vec![(is_tool(tools), expr::col(column))], None).expect("a branch")
}

/// Whether a row's tool is one of `tools`.
fn is_tool(tools: &[&str]) -> Expr {
    let tools: Vec<String> = tools.iter().map(|tool| (*tool).to_owned()).collect();
    any_of("tool_name", &tools).expect("tools")
}

// ---------- Reads ----------

/// The columns every section groups by besides its key: whose session it was, and who ran it.
const WHO: [(&str, &str); 3] = [
    ("session", "root_session_id"),
    ("person", "user_id"),
    ("agent", "agent"),
];

/// One aggregate of the range's tool results that `keep` holds for, grouped by `keys` and who,
/// with each group's first and last time.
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
    aggregates.push(min("first_seen", "observed_time"));
    aggregates.push(max("last_seen", "observed_time"));
    let filter = expr::and(
        selection.filter()?,
        expr::and(expr::eq(expr::col("kind"), expr::lit(TOOL_RESULT)), keep),
    );
    let scan = table
        .scan(ScanOptions {
            projection: Some(projection),
            filter: Some(expression(filter)?),
            emit: Some(Emit::Aggregate(Aggregate {
                aggregates,
                groups,
                max_groups: Some(MAX_GROUPS),
            })),
            ..ScanOptions::default()
        })
        .await?;
    read_all(scan).await
}

/// The paths tools named, by repository, path and who; with `is_sensitive`, only the paths that
/// match one of [`SENSITIVE_PATHS`], each with the pattern's name.
async fn files(table: &Table, selection: &Selection, is_sensitive: bool) -> Result<RecordBatch> {
    let mut keys = vec![
        ("repo", expr::col("repo")),
        ("path", expr::col("file_path")),
    ];
    let keep = if is_sensitive {
        keys.push(("pattern", sensitive()));
        expr::is_not_null(sensitive())
    } else {
        expr::is_not_null(expr::col("file_path"))
    };
    aggregate(
        table,
        selection,
        keep,
        keys,
        vec![
            ("reads", of_tools(&READS, "file_path")),
            ("searches", of_tools(&SEARCHES, "file_path")),
            ("edits", of_tools(&EDITS, "file_path")),
        ],
        vec![
            count("reads", "reads"),
            count("searches", "searches"),
            count("edits", "edits"),
        ],
    )
    .await
}

/// The shell tools' calls by the program their command starts and who. The calls without a
/// command group under no program.
async fn programs(table: &Table, selection: &Selection) -> Result<RecordBatch> {
    aggregate(
        table,
        selection,
        is_tool(&SHELL_TOOLS),
        vec![("program", expr::col("program"))],
        Vec::new(),
        Vec::new(),
    )
    .await
}

/// The commands that match one of [`COMMAND_FLAGS`], by flag and who, with the least and greatest
/// command of each group as examples.
async fn flags(table: &Table, selection: &Selection) -> Result<RecordBatch> {
    aggregate(
        table,
        selection,
        expr::is_not_null(flag()),
        vec![("flag", flag())],
        vec![("command", expr::col("command"))],
        vec![min("first", "command"), max("last", "command")],
    )
    .await
}

/// The MCP calls, by server, tool and who. Calls whose server ingest did not find count under no
/// server: Claude Code's without tool details, and calls stored before the MCP columns.
async fn mcp(table: &Table, selection: &Selection) -> Result<RecordBatch> {
    let keep = expr::or(
        expr::is_not_null(expr::col("mcp_server")),
        expr::or(
            expr::eq(expr::col("tool_name"), expr::lit(CLAUDE_MCP_TOOL)),
            expr::call(
                "spql.str.starts_with",
                vec![expr::col("tool_name"), expr::lit(MCP_PREFIX)],
            ),
        ),
    );
    aggregate(
        table,
        selection,
        keep,
        vec![
            ("server", expr::col("mcp_server")),
            ("tool", expr::col("mcp_tool")),
        ],
        Vec::new(),
        Vec::new(),
    )
    .await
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
    first_seen: Option<i64>,
    last_seen: i64,
}

impl Tally {
    fn json(&self) -> serde_json::Map<String, Value> {
        let mut object = serde_json::Map::new();
        object.insert("calls".into(), json!(self.calls));
        object.insert("sessions".into(), json!(self.sessions.len()));
        object.insert("people".into(), json!(self.people.len()));
        object.insert("agents".into(), json!(self.agents));
        object.insert("lastSeen".into(), json!(self.last_seen / 1_000_000));
        object
    }
}

/// Each key's values, with what its groups add up to.
type Folded = Vec<(Vec<Option<String>>, Tally)>;

/// Which section's aggregate a fold reads, and so which columns it adds up besides the calls.
#[derive(Clone, Copy)]
enum Section {
    /// How often tools read, searched and edited a path.
    Files,
    /// The least and greatest command of each group, as examples.
    Flags,
    /// Nothing besides the calls: programs and MCP tools.
    Calls,
}

/// An aggregate's groups folded by the key columns `keys`: the calls, sessions, people and agents
/// behind each key. The folded group of an aggregate past its limit is left out, and whether there
/// was one is returned.
fn fold(groups: &RecordBatch, section: Section, keys: &[&str]) -> Result<(Folded, bool)> {
    let rows = groups.num_rows();
    let text = |name: &str| strings(column(groups, name)?.as_ref());
    let ints = |name: &str| i64_values(column(groups, name)?.as_ref());
    let (reads, searches, edits) = match section {
        Section::Files => (ints("reads")?, ints("searches")?, ints("edits")?),
        Section::Flags | Section::Calls => (vec![None; rows], vec![None; rows], vec![None; rows]),
    };
    let examples = match section {
        Section::Flags => vec![text("first")?, text("last")?],
        Section::Files | Section::Calls => Vec::new(),
    };
    let key_columns = keys
        .iter()
        .map(|key| text(key))
        .collect::<Result<Vec<_>>>()?;
    let [sessions, people, agents] = WHO.map(|(name, _)| text(name));
    let (sessions, people, agents) = (sessions?, people?, agents?);
    let other = column(groups, "scandal.other")?.as_boolean();
    let calls = ints("scandal.rows")?;
    let times = |name: &str| i64_values(cast(column(groups, name)?, &DataType::Int64)?.as_ref());
    let (first_seen, last_seen) = (times("first_seen")?, times("last_seen")?);
    let value =
        |array: &StringArray, i: usize| array.is_valid(i).then(|| array.value(i).to_owned());

    let mut is_truncated = false;
    let mut order = Vec::new();
    let mut tallies: HashMap<Vec<Option<String>>, Tally> = HashMap::new();
    for i in 0..groups.num_rows() {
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
        if let Some(first) = first_seen[i] {
            tally.first_seen = Some(tally.first_seen.map_or(first, |seen| seen.min(first)));
        }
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

fn files_json(all: &RecordBatch, sensitive: &RecordBatch) -> Result<Value> {
    let (sensitive, is_sensitive_truncated) =
        fold(sensitive, Section::Files, &["repo", "path", "pattern"])?;
    let (all, is_truncated) = fold(all, Section::Files, &["repo", "path"])?;
    let flagged: HashSet<(Option<String>, Option<String>)> = sensitive
        .iter()
        .map(|(key, _)| (key[0].clone(), key[1].clone()))
        .collect();
    let path_json = |key: &[Option<String>], tally: &Tally, pattern: Option<&String>| {
        let mut object = tally.json();
        object.insert("repo".into(), json!(key[0]));
        object.insert("path".into(), json!(key[1]));
        object.insert("sensitive".into(), json!(pattern));
        object.insert("reads".into(), json!(tally.reads));
        object.insert("searches".into(), json!(tally.searches));
        object.insert("edits".into(), json!(tally.edits));
        Value::Object(object)
    };
    let mut sensitive = sensitive;
    by_use(&mut sensitive);
    let mut others: Vec<_> = all
        .into_iter()
        .filter(|(key, _)| !flagged.contains(&(key[0].clone(), key[1].clone())))
        .collect();
    let path_count = flagged.len() + others.len();
    by_use(&mut others);
    let paths: Vec<Value> = sensitive
        .iter()
        .take(MAX_ROWS)
        .map(|(key, tally)| path_json(key, tally, key[2].as_ref()))
        .chain(
            others
                .iter()
                .take(MAX_ROWS)
                .map(|(key, tally)| path_json(key, tally, None)),
        )
        .collect();
    Ok(json!({
        "isTruncated": is_truncated || is_sensitive_truncated,
        "pathCount": path_count,
        "paths": paths,
    }))
}

/// The earliest time, in milliseconds, of the groups whose key has a value: from when in the range
/// the section's columns were filled.
fn recorded_from(rows: &Folded) -> Option<i64> {
    rows.iter()
        .filter(|(key, _)| key[0].is_some())
        .filter_map(|(_, tally)| tally.first_seen)
        .min()
        .map(|nanos| nanos / 1_000_000)
}

fn commands_json(programs: &RecordBatch, flags: &RecordBatch) -> Result<Value> {
    let (by_program, is_truncated) = fold(programs, Section::Calls, &["program"])?;
    let (by_flag, is_flag_truncated) = fold(flags, Section::Flags, &["flag"])?;
    let recorded_from = recorded_from(&by_program);
    let (mut programs, unrecorded): (Vec<_>, Vec<_>) = by_program
        .into_iter()
        .partition(|(key, _)| key[0].is_some());
    by_use(&mut programs);
    let program_count = programs.len();
    let mut flags = by_flag;
    by_use(&mut flags);
    let unrecorded = unrecorded
        .first()
        .map(|(_, tally)| json!({ "calls": tally.calls, "lastSeen": tally.last_seen / 1_000_000 }));
    let row = |name: &str, key: &Option<String>, tally: &Tally| {
        let mut object = tally.json();
        object.insert(name.into(), json!(key));
        Value::Object(object)
    };
    Ok(json!({
        "isAvailable": true,
        "isTruncated": is_truncated || is_flag_truncated,
        "recordedFrom": recorded_from,
        "unrecorded": unrecorded,
        "programCount": program_count,
        "programs": programs.iter().take(MAX_ROWS).map(|(key, tally)| row("program", &key[0], tally)).collect::<Vec<_>>(),
        "flagged": flags.iter().map(|(key, tally)| {
            let mut object = row("flag", &key[0], tally);
            object["examples"] = json!(tally.examples);
            object
        }).collect::<Vec<_>>(),
    }))
}

fn mcp_json(groups: &RecordBatch) -> Result<Value> {
    let (mut tools, is_truncated) = fold(groups, Section::Calls, &["server", "tool"])?;
    let recorded_from = recorded_from(&tools);
    by_use(&mut tools);
    let tools: Vec<Value> = tools
        .iter()
        .take(MAX_ROWS)
        .map(|(key, tally)| {
            let mut object = tally.json();
            object.insert("server".into(), json!(key[0]));
            object.insert("tool".into(), json!(key[1]));
            Value::Object(object)
        })
        .collect();
    Ok(json!({
        "isAvailable": true,
        "isTruncated": is_truncated,
        "recordedFrom": recorded_from,
        "tools": tools,
    }))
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
    async fn the_sections_read_the_columns_ingest_fills() {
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
        let page = read(&table, &selection).await.unwrap();
        std::fs::remove_dir_all(&directory).unwrap();

        let commands = &page["commands"];
        assert_eq!(commands["isAvailable"], json!(true));
        assert_eq!(commands["recordedFrom"], json!(2_000));
        assert_eq!(
            commands["unrecorded"],
            json!({"calls": 1, "lastSeen": 1_000})
        );
        let programs: Vec<&Value> = commands["programs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| &p["program"])
            .collect();
        assert_eq!(programs, [&json!("git"), &json!("rm")]);
        assert_eq!(commands["flagged"][0]["flag"], json!("rm -rf"));
        assert_eq!(
            commands["flagged"][0]["examples"],
            json!(["cd app && rm -rf dist"])
        );
        let tools: Vec<(&Value, &Value)> = page["mcp"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| (&t["server"], &t["tool"]))
            .collect();
        assert_eq!(tools.len(), 2);
        assert!(tools.contains(&(&json!("linear"), &json!("list_issues"))));
        assert!(tools.contains(&(&Value::Null, &Value::Null)));
        assert_eq!(
            page["files"]["paths"][0]["sensitive"],
            json!("Environment file")
        );
    }

    #[test]
    fn sensitive_paths_are_named_by_what_they_hold() {
        let cases = [
            ("/repo/.env", Some("Environment file")),
            ("/repo/app/.env.local", Some("Environment file")),
            ("/repo/certs/server.PEM", Some("Private key or certificate")),
            ("/home/me/.ssh/config", Some("SSH key or config")),
            ("/home/me/.ssh", Some("SSH key or config")),
            ("/home/me/keys/id_ed25519.pub", Some("SSH key or config")),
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
            ("/repo/src/environment.rs", None),
            ("/repo/src/keyboard.ts", None),
            ("/repo/.envrc", Some("Environment file")),
            ("/repo/.envrc.d/readme.md", None),
            ("/repo/src/PasswordField.tsx", None),
            ("/repo/src/monkey.rs", None),
            ("/repo/secrets/readme.md", None),
        ];
        for (path, expected) in cases {
            assert_eq!(first(SENSITIVE_PATHS, path), expected, "{path}");
        }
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
