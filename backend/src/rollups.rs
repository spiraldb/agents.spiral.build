//! Rollups of `events`: totals per time bucket that Spiral keeps current as folds append rows.
//!
//! A read of a range would otherwise add up every event in it: a day of the demo's replay is
//! hundreds of millions of rows, and even its last 15 minutes are millions. Each rollup holds
//! partial totals per bucket and key, which a refresh Task appends for the rows each fold adds.
//! Every rollup is kept at each of the [`GRAINS`], the bucket widths a range is cut into
//! ([`Selection::bucket_seconds`]), so a read of any range adds up one row per bucket and key of
//! the tier its buckets are a multiple of ([`usable`]).
//!
//! - [`ACTIVITY`]: the Usage page's groups (agent, kind, model, tool, failure) per bucket.
//! - [`PEOPLE_ACTIVITY`]: the same per person and repository, for its breakdowns and filters.
//! - [`SESSIONS`]: each session's figures per bucket and model, for the session list.
//! - [`SESSION_DETAILS`]: each session's tool calls per bucket and tool, and its titles and
//!   first prompt, for the rows of a page of the list.
//!
//! Reads scan a rollup's partial rows with the same aggregates as their reads of `events`,
//! adding counts and sums, taking the least or greatest of minimums and maximums, so they keep
//! those reads' group limit and its `scandal.other` row; `scandal.rows` counts partial rows
//! there, so every rollup counts its source rows as `rows`. A read starts at the bucket its
//! range's start falls in, up to a grain before it, and misses the rows folds appended since the
//! rollup's last refresh.
//!
//! `setup` creates them for the demo with a user's token, which their refresh Triggers need. A
//! tenant's installation cannot create Triggers, so tenant Projects have none and read `events`.

use std::collections::HashMap;

use anyhow::Result;
use arrow_array::RecordBatch;
use axum::http::HeaderMap;
use futures::future::join_all;
use spiral::emit::{AggregateFunction, NamedAggregate, ROWS_COLUMN};
use spiral::expr::{self, Expr};
use spiral::{BranchHead, NamedExpression, Rollup, RollupAggregate, RollupDeclaration};

use crate::arrow_util::without;
use crate::auth::Auth;
use crate::conversations::is_error;
use crate::events::{PROMPT, RESPONSE, SESSION, TOOL_RESULT};
use crate::log;
use crate::platform::LIVE;
use crate::reads::{expression, named};
use crate::selection::{Selection, llm_call};

/// A tier of rollups: every rollup at one bucket width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grain {
    pub seconds: u64,
    /// What its rollups' names end in.
    suffix: &'static str,
}

/// The tiers, narrowest first: a range of up to an hour reads the first, of up to a day the
/// second and a longer one the third.
pub const GRAINS: [Grain; 3] = [
    Grain {
        seconds: 30,
        suffix: "30s",
    },
    Grain {
        seconds: 600,
        suffix: "10m",
    },
    Grain {
        seconds: 4 * 3_600,
        suffix: "4h",
    },
];

impl Grain {
    /// The tier a read of `selection` takes: the widest whose grain its buckets are a multiple of.
    pub fn of(selection: &Selection) -> Self {
        let bucket_seconds = selection.bucket_seconds();
        GRAINS
            .into_iter()
            .rev()
            .find(|grain| bucket_seconds.is_multiple_of(grain.seconds))
            .unwrap_or(GRAINS[0])
    }

    /// The name of rollup `rollup` in this tier.
    pub fn name(self, rollup: &str) -> String {
        format!("{rollup}_{}", self.suffix)
    }
}

// Each tier names its rollups after these with its suffix.
pub const ACTIVITY: &str = "activity_rollup";
pub const PEOPLE_ACTIVITY: &str = "people_activity_rollup";
pub const SESSIONS: &str = "session_rollup";
pub const SESSION_DETAILS: &str = "session_detail_rollup";

/// The five-minute rollups the tiers replaced, under the bare names.
const REPLACED: [&str; 4] = [ACTIVITY, PEOPLE_ACTIVITY, SESSIONS, SESSION_DETAILS];

/// Characters of a title or first prompt the details rollup keeps: twice what the list shows, so
/// that the list, which collapses runs of whitespace before it clips, still clips nearly every
/// long text where a read of `events` would.
const TEXT_CHARS: i64 = 480;

/// Token columns the activity and session rollups add up.
pub const TOKENS: [&str; 4] = [
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
];

/// Every rollup of `events` in every tier, by name.
pub fn declarations() -> Result<Vec<(String, RollupDeclaration)>> {
    let mut declarations = Vec::new();
    for grain in GRAINS {
        declarations.extend([
            (grain.name(ACTIVITY), activity(grain, false)?),
            (grain.name(PEOPLE_ACTIVITY), activity(grain, true)?),
            (grain.name(SESSIONS), sessions(grain)?),
            (grain.name(SESSION_DETAILS), session_details(grain)?),
        ]);
    }
    Ok(declarations)
}

/// The rollups `setup` creates and their Triggers, where missing, at `head` of `main`, after
/// dropping the five-minute rollups they replace.
pub async fn ensure(head: BranchHead) -> Result<()> {
    let head = drop_named(head, REPLACED.map(str::to_owned)).await?;
    let events = head.table(LIVE).await?;
    for (name, declaration) in declarations()? {
        if head.rollup(&name).await.is_ok() {
            log!("kept the rollup '{name}'");
            continue;
        }
        head.create_rollup(&name, &events, declaration).await?;
        log!("created the rollup '{name}' and its refresh Trigger");
    }
    Ok(())
}

/// Drop every rollup of `events`, the five-minute ones the tiers replaced included, and their
/// refresh Triggers, from `head` on.
pub async fn drop_all(head: BranchHead) -> Result<()> {
    let names = declarations()?.into_iter().map(|(name, _)| name);
    drop_named(head, REPLACED.map(str::to_owned).into_iter().chain(names)).await?;
    Ok(())
}

/// Drop those of the rollups `names` that exist, and their refresh Triggers, from `head` on, and
/// return the head after the last drop.
async fn drop_named(
    mut head: BranchHead,
    names: impl IntoIterator<Item = String>,
) -> Result<BranchHead> {
    for name in names {
        if let Ok(rollup) = head.rollup(&name).await {
            head = rollup.drop(&head).await?;
            log!("dropped the rollup '{name}'");
        }
    }
    Ok(head)
}

/// Whether a request's reads may use rollups. An administrator can ask for `rollups=off` to
/// compare a page's reads of `events` with its reads of rollups; anyone else's is ignored.
pub async fn allowed(auth: &Auth, headers: &HeaderMap, query: &HashMap<String, String>) -> bool {
    query.get("rollups").map(String::as_str) != Some("off") || auth.admin(headers).await.is_err()
}

/// Rollups `names`, in the tier a read of `selection` takes, at `head` when the request allows
/// them ([`allowed`]) and every one has aggregated rows. Otherwise the read adds up `events`, as
/// it does in a Project without rollups.
pub async fn usable<const N: usize>(
    head: &BranchHead,
    names: [&str; N],
    selection: &Selection,
    allow_rollups: bool,
) -> Option<[Rollup; N]> {
    if !allow_rollups {
        return None;
    }
    let grain = Grain::of(selection);
    let opened =
        join_all(names.map(|name| async move { head.rollup(&grain.name(name)).await })).await;
    let rollups: Vec<Rollup> = opened
        .into_iter()
        .filter_map(Result::ok)
        .filter(|rollup| rollup.progress().source_version.is_some())
        .collect();
    rollups.try_into().ok()
}

/// The partial rows of `selection`: those of its buckets, from the one its start falls in, and
/// of its agent, person and repository. Every rollup a read filters by person or repository
/// keys them.
pub fn selected(selection: &Selection) -> Result<Expr> {
    let grain_ms = Grain::of(selection).seconds as i64 * 1_000;
    let from_ms = selection.from_ms.div_euclid(grain_ms) * grain_ms;
    selection.filter_from("bucket", from_ms)
}

/// A partial row's bucket widened to `seconds`, a multiple of its tier's grain.
pub fn bucket_of(seconds: u64) -> Expr {
    expr::call(
        "spql.dt.floor",
        vec![expr::col("bucket"), expr::lit(format!("{seconds}s"))],
    )
}

/// The value and the ordering of the stored arg state `state`, as projection columns, and its
/// merge as the aggregate `state`: the value whose ordering is greatest, or least.
pub fn arg_merge(state: &str, greatest: bool) -> Result<(Vec<NamedExpression>, NamedAggregate)> {
    let (value, by) = (format!("{state}.value"), format!("{state}.by"));
    let projection = vec![
        named(&value, expr::get_item("value", expr::col(state)))?,
        named(&by, expr::get_item("by", expr::col(state)))?,
    ];
    let function = match greatest {
        true => AggregateFunction::arg_max(&value, &by),
        false => AggregateFunction::arg_min(&value, &by),
    };
    Ok((projection, NamedAggregate::new(state, function)))
}

/// A merged scan's groups without `scandal.rows`, which counts partial rows; `rows` counts the
/// source rows.
pub fn without_partial_rows(groups: &RecordBatch) -> Result<RecordBatch> {
    without(groups, ROWS_COLUMN)
}

/// The bucket of a row: its arrival, floored to `grain`.
fn bucket(grain: Grain) -> Expr {
    expr::call(
        "spql.dt.floor",
        vec![
            expr::col("observed_time"),
            expr::lit(format!("{}s", grain.seconds)),
        ],
    )
}

/// Source column `name` as the key of the same name.
fn column(name: &str) -> Result<NamedExpression> {
    named(name, expr::col(name))
}

fn kind_is(kind: &str) -> Expr {
    expr::eq(expr::col("kind"), expr::lit(kind))
}

/// The Usage page's groups per bucket: agent, kind, failure, model and the tool of a tool
/// result, and with `per_person` the person and repository too.
fn activity(grain: Grain, per_person: bool) -> Result<RollupDeclaration> {
    let tool = expr::case_when(vec![(kind_is(TOOL_RESULT), expr::col("tool_name"))], None)
        .expect("one branch");
    let mut keys = vec![
        named("bucket", bucket(grain))?,
        column("agent")?,
        column("kind")?,
        column("tool_failed")?,
        column("model")?,
        named("tool_name", tool)?,
    ];
    if per_person {
        keys.extend([column("user_id")?, column("repo")?]);
    }
    let mut aggregates = vec![
        RollupAggregate::count("rows"),
        RollupAggregate::count("llm_calls").filter(expression(llm_call())?),
        RollupAggregate::sum("duration_ms", expression(expr::col("duration_ms"))?),
        RollupAggregate::count("timed")
            .filter(expression(expr::is_not_null(expr::col("duration_ms")))?),
        RollupAggregate::max("max_duration_ms", expression(expr::col("duration_ms"))?),
    ];
    // The replay's `session` rows repeat their session's totals, so they count no tokens.
    let own_usage = expression(expr::not_eq(expr::col("kind"), expr::lit(SESSION)))?;
    for column in TOKENS {
        aggregates.push(
            RollupAggregate::sum(column, expression(expr::col(column))?).filter(own_usage.clone()),
        );
    }
    Ok(RollupDeclaration {
        keys,
        aggregates,
        filter: None,
    })
}

/// When a row happened: the agent's own time, as an export's rows share their arrival, else its
/// arrival.
fn happened() -> Expr {
    expr::case_when(
        vec![(
            expr::is_not_null(expr::col("event_time")),
            expr::col("event_time"),
        )],
        Some(expr::col("observed_time")),
    )
    .expect("one branch")
}

fn clipped(column: &str) -> Expr {
    expr::call(
        "spql.str.substr",
        vec![expr::col(column), expr::lit(1i64), expr::lit(TEXT_CHARS)],
    )
}

/// Each session's figures per bucket and model: its rows, when they arrived and happened, its
/// prompts, responses, model requests, tool calls and errors, and each model's tokens.
fn sessions(grain: Grain) -> Result<RollupDeclaration> {
    let tokens = TOKENS.iter().map(|column| {
        Ok(
            RollupAggregate::sum(*column, expression(expr::col(*column))?)
                .filter(expression(llm_call())?),
        )
    });
    let mut aggregates = vec![
        RollupAggregate::count("rows"),
        RollupAggregate::min("first_seen", expression(expr::col("observed_time"))?),
        RollupAggregate::max("last_seen", expression(expr::col("observed_time"))?),
        RollupAggregate::min("started_at", expression(expr::col("event_time"))?),
        RollupAggregate::max("ended_at", expression(expr::col("event_time"))?),
        RollupAggregate::count("prompts").filter(expression(kind_is(PROMPT))?),
        RollupAggregate::count("responses").filter(expression(kind_is(RESPONSE))?),
        RollupAggregate::count("llm_calls").filter(expression(llm_call())?),
        RollupAggregate::count("tool_calls").filter(expression(kind_is(TOOL_RESULT))?),
        RollupAggregate::count("errors").filter(expression(is_error())?),
    ];
    aggregates.extend(tokens.collect::<Result<Vec<_>>>()?);
    Ok(RollupDeclaration {
        keys: vec![
            named("bucket", bucket(grain))?,
            column("root_session_id")?,
            column("agent")?,
            column("user_id")?,
            column("repo")?,
            column("model")?,
        ],
        aggregates,
        filter: None,
    })
}

/// Each session's tool calls and failed calls per bucket and tool, and under no tool its newest
/// title and its first top-level prompt: the rows a page of the session list shows besides its
/// figures.
fn session_details(grain: Grain) -> Result<RollupDeclaration> {
    let tool_result = kind_is(TOOL_RESULT);
    let has_title = expr::is_not_null(expr::col("ai_title"));
    let top_level_prompt = expr::and(
        kind_is(PROMPT),
        expr::is_null(expr::col("parent_session_id")),
    );
    let failed = expr::and(
        tool_result.clone(),
        expr::eq(expr::col("tool_failed"), expr::lit(true)),
    );
    let tool = expr::case_when(vec![(tool_result.clone(), expr::col("tool_name"))], None)
        .expect("one branch");
    Ok(RollupDeclaration {
        keys: vec![
            named("bucket", bucket(grain))?,
            column("root_session_id")?,
            named("tool_name", tool)?,
        ],
        aggregates: vec![
            RollupAggregate::count("calls").filter(expression(tool_result.clone())?),
            RollupAggregate::count("failures").filter(expression(failed)?),
            RollupAggregate::arg_max(
                "title",
                expression(clipped("ai_title"))?,
                expression(happened())?,
            )
            .filter(expression(has_title.clone())?),
            RollupAggregate::arg_min(
                "first_prompt",
                expression(clipped("prompt_text"))?,
                expression(happened())?,
            )
            .filter(expression(top_level_prompt.clone())?),
        ],
        filter: Some(expression(expr::or(
            tool_result,
            expr::or(has_title, top_level_prompt),
        ))?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_reads_the_tier_of_its_buckets() {
        let tier = |span_ms: i64| {
            Grain::of(&Selection {
                from_ms: 0,
                to_ms: span_ms,
                ..Selection::default()
            })
        };
        assert_eq!(tier(15 * 60_000).name(SESSIONS), "session_rollup_30s");
        assert_eq!(tier(24 * 3_600_000).name(SESSIONS), "session_rollup_10m");
        assert_eq!(tier(30 * 86_400_000).name(SESSIONS), "session_rollup_4h");
        // Past 30 days, buckets widen to a multiple of 4 h and still read that tier.
        assert_eq!(tier(90 * 86_400_000), GRAINS[2]);
    }
}
