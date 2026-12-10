//! `GET /exposure`: what the agents touched across the team in a range, for the Exposure page.
//!
//! Three reads of the range's tool results, each an aggregate whose groups are one key (a file, a
//! command's program, an MCP tool) per session and person, so that the backend can count the
//! sessions and people behind each key: ScanDAL counts rows, not distinct values. Only the groups
//! leave ScanDAL.
//!
//! - **Files**: the `file_path` that ingest takes from a tool's input (`file_path`,
//!   `absolute_path` or `path`), by repository, with how often tools read, searched and edited
//!   it. Paths that match [`SENSITIVE_PATHS`] are read apart, so a range with more paths than one
//!   read keeps can never fold them away.
//! - **Commands**: the shell tools' commands ([`SHELL_TOOLS`]), by the program they start, and
//!   the commands that match one of [`COMMAND_FLAGS`] anywhere in them.
//! - **MCP**: the MCP server and tool each call went to, wherever the agent reports them.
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

/// The program a command starts, its first capture: past `cd <dir> &&` steps, `sudo`, `env` and
/// the like, and variable assignments, without its directory.
pub const PROGRAM: &str = r"^\s*(?:cd\s+[^;&|]*?\s*(?:&&|;)\s*)*(?:(?:sudo|env|time|nohup|exec|command|nice)\s+(?:-\S+\s+)*|[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*(?:[^\s;&|]*/)?([^\s;&|()<>/]+)";
/// The script of a command given as an argument list that runs a shell, `["bash", "-lc", "..."]`,
/// its first capture.
const ARRAY_SCRIPT: &str = r#"(?s)^\[\s*"(?:[^"]*/)?(?:ba|z)?sh"\s*,\s*"-l?c"\s*,\s*"(.*)"\s*\]$"#;
/// The program of a command given as an argument list that runs no shell, its first capture.
const ARRAY_PROGRAM: &str = r#"^\[\s*"([^"]*)""#;

/// The tools that run a shell command: Claude Code's, Codex's and Gemini CLI's.
pub const SHELL_TOOLS: [&str; 7] = [
    "Bash",
    "PowerShell",
    "exec_command",
    "shell_command",
    "shell",
    "local_shell",
    "run_shell_command",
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

/// An MCP tool named `mcp__<server>__<tool>`, as Claude Code names them to the model and in its
/// settings: the server, then the tool, are its captures.
pub const MCP_NAME: &str = r"^mcp__(.+?)__(.+)$";

/// Claude Code's tool name for an MCP call when it keeps the server and tool back.
const CLAUDE_MCP_TOOL: &str = "mcp_tool";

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
    let (files, sensitive, commands, mcp) = futures::try_join!(
        files(table, selection, false),
        files(table, selection, true),
        commands(table, selection),
        mcp(table, selection),
    )?;
    Ok(json!({
        "patterns": {
            "paths": SENSITIVE_PATHS.map(|(name, pattern)| json!({ "name": name, "pattern": pattern })),
            "commands": COMMAND_FLAGS.map(|(name, class, pattern)| {
                json!({ "name": name, "class": class.id(), "pattern": pattern })
            }),
        },
        "files": files_json(&files, &sensitive)?,
        "commands": commands_json(&commands)?,
        "mcp": mcp_json(&mcp)?,
    }))
}

/// The filter `/calls` adds for a row of this page: `file=`, `program=`, `flag=`, `mcp_server=`
/// and `mcp_tool=`, or none when the query names none of them.
pub fn calls_filter(query: &HashMap<String, String>) -> Option<Expr> {
    let given = |name: &str| query.get(name).filter(|value| !value.is_empty());
    let equal = |tree: Expr, value: &String| expr::eq(tree, expr::lit(value.as_str()));
    expr::and_collect(
        [
            given("file").map(|v| equal(expr::col("file_path"), v)),
            given("program").map(|v| equal(program(), v)),
            given("flag").map(|v| equal(flag(), v)),
            given("mcp_server").map(|v| equal(mcp_server(), v)),
            given("mcp_tool").map(|v| equal(mcp_tool(), v)),
        ]
        .into_iter()
        .flatten(),
    )
}

// ---------- Expressions ----------

fn call(id: &str, arguments: Vec<Expr>) -> Expr {
    expr::call(id, arguments)
}

/// Member `key` of the JSON object in `json`, as text; null when it is missing or `json` is not
/// JSON, which agents' free-form arguments can be.
fn json_get(json: Expr, key: &str) -> Expr {
    call(
        "spql.json.get",
        vec![json, expr::lit(key), expr::lit("coerce")],
    )
}

/// Capture `group` of `pattern`'s first match in `string`.
fn extract(string: Expr, pattern: &str, group: i64) -> Expr {
    call(
        "spql.str.extract",
        vec![string, expr::lit(pattern), expr::lit(group)],
    )
}

/// Whether `string` matches `pattern` anywhere.
fn matches(string: Expr, pattern: &str) -> Expr {
    call(
        "spql.str.contains",
        vec![string, expr::lit(pattern), expr::lit(true)],
    )
}

/// The first of `values` that is not null.
fn coalesce(mut values: Vec<Expr>) -> Expr {
    let last = values.pop().expect("a value");
    let branches = values
        .into_iter()
        .map(|value| (expr::is_not_null(value.clone()), value))
        .collect::<Vec<_>>();
    if branches.is_empty() {
        return last;
    }
    expr::case_when(branches, Some(last)).expect("a branch")
}

/// The name of the first of `patterns` that `string` matches, else null.
fn first_match<'a>(string: &Expr, patterns: impl IntoIterator<Item = (&'a str, &'a str)>) -> Expr {
    let branches = patterns
        .into_iter()
        .map(|(name, pattern)| (matches(string.clone(), pattern), expr::lit(name)))
        .collect();
    expr::case_when(branches, None).expect("a pattern")
}

/// A shell tool's command as the shell reads it. Claude Code and Gemini CLI name it `command`,
/// Claude Code's `tool_parameters`, which ingest keeps when it sends no `tool_input`,
/// `full_command`, and Codex's `exec_command` `cmd`; Codex's older `shell` gives an argument list, whose script is
/// the one it passes to `bash -lc`, or else only its program.
pub fn command() -> Expr {
    let input = expr::col("tool_input");
    let given = coalesce(vec![
        json_get(input.clone(), "command"),
        json_get(input.clone(), "full_command"),
        json_get(input, "cmd"),
    ]);
    let script = expr::case_when(
        vec![(
            call("spql.str.starts_with", vec![given.clone(), expr::lit("[")]),
            coalesce(vec![
                extract(given.clone(), ARRAY_SCRIPT, 1),
                extract(given.clone(), ARRAY_PROGRAM, 1),
            ]),
        )],
        Some(given),
    )
    .expect("a branch");
    let shell_tools = SHELL_TOOLS.map(str::to_owned);
    expr::case_when(
        vec![(
            any_of("tool_name", &shell_tools).expect("shell tools"),
            script,
        )],
        None,
    )
    .expect("a branch")
}

/// The program a shell tool's command starts.
fn program() -> Expr {
    extract(command(), PROGRAM, 1)
}

/// The name of the first of [`COMMAND_FLAGS`] a shell tool's command matches.
fn flag() -> Expr {
    first_match(
        &command(),
        COMMAND_FLAGS.map(|(name, _, pattern)| (name, pattern)),
    )
}

/// The name of the first of [`SENSITIVE_PATHS`] a tool's path matches.
fn sensitive() -> Expr {
    first_match(&expr::col("file_path"), SENSITIVE_PATHS)
}

/// Claude Code's `tool_parameters`, the JSON text that names an MCP call's server and tool.
fn claude_parameters() -> Expr {
    json_get(expr::col("attributes"), "tool_parameters")
}

/// The MCP server a call went to: Claude Code's `mcp_server_name` in `tool_parameters`, Gemini
/// CLI's `mcp_server_name`, Codex's `mcp_server`, which is empty for its own tools, or the server
/// a tool named `mcp__<server>__<tool>` names.
fn mcp_server() -> Expr {
    let codex = json_get(expr::col("attributes"), "mcp_server");
    coalesce(vec![
        json_get(claude_parameters(), "mcp_server_name"),
        json_get(expr::col("attributes"), "mcp_server_name"),
        expr::case_when(
            vec![(expr::not_eq(codex.clone(), expr::lit("")), codex)],
            None,
        )
        .expect("a branch"),
        extract(expr::col("tool_name"), MCP_NAME, 1),
    ])
}

/// The MCP tool a call ran: Claude Code's `mcp_tool_name`, the tool an `mcp__<server>__<tool>`
/// name names, else the tool's own name.
fn mcp_tool() -> Expr {
    coalesce(vec![
        json_get(claude_parameters(), "mcp_tool_name"),
        extract(expr::col("tool_name"), MCP_NAME, 2),
        expr::col("tool_name"),
    ])
}

/// `column` on rows whose tool is one of `tools`, else null: counting it counts those calls.
fn of_tools(tools: &[&str], column: &str) -> Expr {
    let tools: Vec<String> = tools.iter().map(|tool| (*tool).to_owned()).collect();
    expr::case_when(
        vec![(
            any_of("tool_name", &tools).expect("tools"),
            expr::col(column),
        )],
        None,
    )
    .expect("a branch")
}

// ---------- Reads ----------

/// The columns every section groups by besides its key: whose session it was, and who ran it.
const WHO: [(&str, &str); 3] = [
    ("session", "root_session_id"),
    ("person", "user_id"),
    ("agent", "agent"),
];

/// One aggregate of the range's tool results that `keep` holds for, grouped by `keys` and who.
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

/// The shell tools' commands, by program, flag and who, with the least and greatest command of
/// each group as examples.
async fn commands(table: &Table, selection: &Selection) -> Result<RecordBatch> {
    aggregate(
        table,
        selection,
        expr::is_not_null(command()),
        vec![("program", program()), ("flag", flag())],
        vec![("command", command())],
        vec![min("first", "command"), max("last", "command")],
    )
    .await
}

/// The MCP calls, by server, tool and who. Claude Code's calls without the server name count
/// under no server.
async fn mcp(table: &Table, selection: &Selection) -> Result<RecordBatch> {
    let keep = expr::or(
        expr::is_not_null(mcp_server()),
        expr::eq(expr::col("tool_name"), expr::lit(CLAUDE_MCP_TOOL)),
    );
    aggregate(
        table,
        selection,
        keep,
        vec![("server", mcp_server()), ("tool", mcp_tool())],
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
    Commands,
    /// Nothing besides the calls.
    Mcp,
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
        Section::Commands | Section::Mcp => (vec![None; rows], vec![None; rows], vec![None; rows]),
    };
    let examples = match section {
        Section::Commands => vec![text("first")?, text("last")?],
        Section::Files | Section::Mcp => Vec::new(),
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

fn commands_json(groups: &RecordBatch) -> Result<Value> {
    let (by_program, is_truncated) = fold(groups, Section::Commands, &["program"])?;
    let (by_flag, _) = fold(groups, Section::Commands, &["flag"])?;
    let row = |name: &str, key: &Option<String>, tally: &Tally| {
        let mut object = tally.json();
        object.insert(name.into(), json!(key));
        object.insert("examples".into(), json!(tally.examples));
        Value::Object(object)
    };
    let mut programs = by_program;
    by_use(&mut programs);
    let program_count = programs.len();
    let mut flags: Vec<_> = by_flag
        .into_iter()
        .filter(|(key, _)| key[0].is_some())
        .collect();
    by_use(&mut flags);
    Ok(json!({
        "isTruncated": is_truncated,
        "programCount": program_count,
        "programs": programs.iter().take(MAX_ROWS).map(|(key, tally)| row("program", &key[0], tally)).collect::<Vec<_>>(),
        "flagged": flags.iter().map(|(key, tally)| row("flag", &key[0], tally)).collect::<Vec<_>>(),
    }))
}

fn mcp_json(groups: &RecordBatch) -> Result<Value> {
    let (mut tools, is_truncated) = fold(groups, Section::Mcp, &["server", "tool"])?;
    by_use(&mut tools);
    let tools: Vec<Value> = tools
        .iter()
        .take(MAX_ROWS)
        .map(|(key, tally)| {
            let mut object = tally.json();
            object.insert("server".into(), json!(key[0]));
            // Claude Code's `mcp_tool` names no tool.
            let tool = key[1].as_deref().filter(|tool| *tool != CLAUDE_MCP_TOOL);
            object.insert("tool".into(), json!(tool));
            Value::Object(object)
        })
        .collect();
    Ok(json!({ "isTruncated": is_truncated, "tools": tools }))
}

#[cfg(test)]
mod tests {
    use regex::Regex;

    use super::*;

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

    fn program_of(command: &str) -> Option<String> {
        Regex::new(PROGRAM)
            .unwrap()
            .captures(command)
            .and_then(|captures| captures.get(1))
            .map(|program| program.as_str().to_owned())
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

    #[test]
    fn a_command_is_counted_by_the_program_it_starts() {
        let cases = [
            ("git status", "git"),
            ("  npm run build", "npm"),
            ("cd app && npm test", "npm"),
            ("cd /a/b; cd c && cargo +ohm test", "cargo"),
            ("sudo -E apt-get install jq", "apt-get"),
            ("FOO=1 BAR=x python3 -m pytest", "python3"),
            ("env RUST_LOG=debug cargo run", "cargo"),
            ("/usr/bin/curl -s x", "curl"),
            ("./gradlew build", "gradlew"),
            ("ls|wc -l", "ls"),
        ];
        for (command, expected) in cases {
            assert_eq!(program_of(command).as_deref(), Some(expected), "{command}");
        }
    }

    #[test]
    fn an_mcp_tool_name_names_its_server_then_its_tool() {
        let name = Regex::new(MCP_NAME).unwrap();
        let parts = |tool: &str| {
            name.captures(tool)
                .map(|c| (c[1].to_owned(), c[2].to_owned()))
        };
        assert_eq!(
            parts("mcp__linear__create_issue"),
            Some(("linear".into(), "create_issue".into()))
        );
        assert_eq!(
            parts("mcp__claude_ai_Linear__list_issues"),
            Some(("claude_ai_Linear".into(), "list_issues".into()))
        );
        assert_eq!(parts("mcp_tool"), None);
        assert_eq!(parts("Bash"), None);
    }

    #[test]
    fn an_argument_list_yields_the_script_its_shell_runs() {
        let script = Regex::new(ARRAY_SCRIPT).unwrap();
        let list = r#"["bash", "-lc", "cd app && npm test"]"#;
        assert_eq!(&script.captures(list).unwrap()[1], "cd app && npm test");
        let plain = r#"["git", "status"]"#;
        assert!(script.captures(plain).is_none());
        let program = Regex::new(ARRAY_PROGRAM).unwrap();
        assert_eq!(&program.captures(plain).unwrap()[1], "git");
    }
}
