//! What the Sessions and Usage pages read: the rows of `events`
//! observed in a time range, of one agent when the page picks one, and how those reads count.
//!
//! Every read is bounded by `observed_time`. The table is sorted by session and every fold's file
//! holds most live sessions, so the time bound is what skips older files.

use std::collections::HashMap;

use anyhow::Result;
use arrow_array::cast::AsArray;
use arrow_array::{Array, RecordBatch};
use serde_json::Value;
use spiral::emit::{AggregateFunction, ColumnAggregate, CountAggregate, NamedAggregate};
use spiral::expr::{self, Expr};

use crate::arrow_util::{column, without};
use crate::events::SESSION;
use crate::reads::{json_columns, timestamp_literal};
use crate::server::{ApiError, query_int};

const NS_PER_MS: i64 = 1_000_000;
/// The range a read takes when it names none.
const DEFAULT_SPAN_MS: i64 = 15 * 60_000;
/// Bucket widths in seconds of a range up to an hour, up to a day and longer. The two wider ones
/// are multiples of the rollups' grain, so ranges longer than an hour read rollups.
const HOUR_BUCKET_SECONDS: u64 = 30;
const DAY_BUCKET_SECONDS: u64 = 600;
const LONG_BUCKET_SECONDS: u64 = 4 * 3_600;
/// The most buckets a range longer than a day is cut into: 30 days of 4 h buckets.
const MAX_BUCKETS: u64 = 180;

/// Rows observed from `from_ms` up to, not including, `to_ms`, and of `agent`, the person `user`
/// and the repository `repo` when they are given. Agents put the person and the repository on
/// every row of a session, so their rows are the whole of that person's or repository's sessions.
#[derive(Clone, Debug, Default)]
pub struct Selection {
    pub from_ms: i64,
    pub to_ms: i64,
    pub agent: Option<String>,
    pub user: Option<String>,
    pub repo: Option<String>,
}

impl Selection {
    /// `from_ms`, `to_ms`, `agent`, `user` and `repo` from a query. The range ends now and spans `default_span_ms`
    /// unless the query says otherwise.
    pub fn from_query(
        query: &HashMap<String, String>,
        default_span_ms: Option<i64>,
    ) -> Result<Self, ApiError> {
        let to_ms = query_int(query, "to_ms", chrono::Utc::now().timestamp_millis())?;
        let from_ms = query_int(
            query,
            "from_ms",
            to_ms - default_span_ms.unwrap_or(DEFAULT_SPAN_MS),
        )?;
        if from_ms >= to_ms {
            return Err(ApiError::new(422, "from_ms must be before to_ms"));
        }
        let named = |name: &str| query.get(name).filter(|value| !value.is_empty()).cloned();
        Ok(Self {
            from_ms,
            to_ms,
            agent: named("agent"),
            user: named("user"),
            repo: named("repo"),
        })
    }

    /// The rows the selection keeps.
    pub fn filter(&self) -> Result<Expr> {
        self.filter_from("observed_time", self.from_ms)
    }

    /// The rows the selection keeps, with `time` from `from_ms` up to the selection's end in
    /// place of its range: a rollup's rows by their bucket.
    pub fn filter_from(&self, time: &str, from_ms: i64) -> Result<Expr> {
        let in_range = expr::and(
            expr::gt_eq(
                expr::col(time),
                timestamp_literal(from_ms.saturating_mul(NS_PER_MS))?,
            ),
            expr::lt(
                expr::col(time),
                timestamp_literal(self.to_ms.saturating_mul(NS_PER_MS))?,
            ),
        );
        let equal = |column: &str, value: &Option<String>| {
            value
                .as_deref()
                .map(|value| expr::eq(expr::col(column), expr::lit(value)))
        };
        let terms = [
            Some(in_range),
            equal("agent", &self.agent),
            equal("user_id", &self.user),
            equal("repo", &self.repo),
        ];
        Ok(expr::and_collect(terms.into_iter().flatten()).expect("a time range"))
    }

    /// The bucket width, in seconds: 30 s for a range of up to an hour, 10 min for one of up to a
    /// day and 4 h for a longer one, widened past 30 days to the whole multiple of 4 h that cuts
    /// it into at most `MAX_BUCKETS`.
    pub fn bucket_seconds(&self) -> u64 {
        let span_seconds = (self.to_ms - self.from_ms).unsigned_abs().div_ceil(1_000);
        if span_seconds <= 3_600 {
            HOUR_BUCKET_SECONDS
        } else if span_seconds <= 86_400 {
            DAY_BUCKET_SECONDS
        } else {
            LONG_BUCKET_SECONDS * span_seconds.div_ceil(LONG_BUCKET_SECONDS * MAX_BUCKETS)
        }
    }
}

/// A row's own usage in `column`: the replay's `session` rows repeat their session's totals, so
/// they count none.
pub fn usage(column: &str) -> Expr {
    when(expr::not_eq(expr::col("kind"), expr::lit(SESSION)), column)
}

/// A row that counts as a model request: one, other than a session's totals, that reports tokens.
/// Agents report each request's usage once, on the request itself (`api_request`) or on the first
/// row of the message the model returned, so these rows count requests whatever an agent calls
/// them.
pub fn llm_call() -> Expr {
    expr::and(
        expr::not_eq(expr::col("kind"), expr::lit(SESSION)),
        expr::or(
            expr::gt(expr::col("input_tokens"), expr::lit(0i64)),
            expr::gt(expr::col("output_tokens"), expr::lit(0i64)),
        ),
    )
}

/// `column` on rows that `condition` holds for, else null: counting it counts those rows.
pub fn when(condition: Expr, column: &str) -> Expr {
    expr::case_when(vec![(condition, expr::col(column))], None).expect("one branch")
}

/// `column` on rows of `kind`, else null: counting it counts the rows of that kind.
pub fn on_kind(kind: &str, column: &str) -> Expr {
    when(expr::eq(expr::col("kind"), expr::lit(kind)), column)
}

/// Whether `column` equals any of `values`, as a balanced disjunction.
pub fn any_of(column: &str, values: &[String]) -> Option<Expr> {
    let mut terms: Vec<Expr> = values
        .iter()
        .map(|value| expr::eq(expr::col(column), expr::lit(value.as_str())))
        .collect();
    while terms.len() > 1 {
        let mut pairs = Vec::with_capacity(terms.len().div_ceil(2));
        let mut rest = terms.into_iter();
        while let Some(left) = rest.next() {
            pairs.push(match rest.next() {
                Some(right) => expr::or(left, right),
                None => left,
            });
        }
        terms = pairs;
    }
    terms.pop()
}

pub fn sum(name: &str, column: &str) -> NamedAggregate {
    aggregate(name, AggregateFunction::Sum(column_of(column)))
}

pub fn min(name: &str, column: &str) -> NamedAggregate {
    aggregate(name, AggregateFunction::Min(column_of(column)))
}

pub fn max(name: &str, column: &str) -> NamedAggregate {
    aggregate(name, AggregateFunction::Max(column_of(column)))
}

/// How many rows have a value in `column`.
pub fn count(name: &str, column: &str) -> NamedAggregate {
    aggregate(
        name,
        AggregateFunction::Count(CountAggregate {
            column: Some(column.to_owned()),
        }),
    )
}

fn aggregate(name: &str, function: AggregateFunction) -> NamedAggregate {
    NamedAggregate {
        name: name.to_owned(),
        function,
        filter: None,
    }
}

fn column_of(column: &str) -> ColumnAggregate {
    ColumnAggregate {
        column: column.to_owned(),
    }
}

/// Whether an aggregate folded the groups past its limit into one row.
pub fn is_truncated(groups: &RecordBatch) -> Result<bool> {
    let other = column(groups, "scandal.other")?.as_boolean();
    Ok((0..other.len()).any(|i| other.is_valid(i) && other.value(i)))
}

/// An aggregate's groups as JSON columns, each group's row count as `rows`.
pub fn groups_json(groups: &RecordBatch) -> Result<Value> {
    let mut columns = json_columns(&without(groups, "scandal.other")?)?;
    if let Some(map) = columns.as_object_mut()
        && let Some(rows) = map.remove("scandal.rows")
    {
        map.insert("rows".to_owned(), rows);
    }
    Ok(columns)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(span_ms: i64) -> Selection {
        Selection {
            from_ms: 0,
            to_ms: span_ms,
            ..Selection::default()
        }
    }

    #[test]
    fn ranges_take_the_bucket_width_of_their_length() {
        const HOUR_MS: i64 = 3_600_000;
        const DAY_MS: i64 = 24 * HOUR_MS;
        assert_eq!(range(15 * 60_000).bucket_seconds(), 30);
        assert_eq!(range(HOUR_MS).bucket_seconds(), 30);
        assert_eq!(range(HOUR_MS + 1_000).bucket_seconds(), 600);
        assert_eq!(range(DAY_MS).bucket_seconds(), 600);
        assert_eq!(range(7 * DAY_MS).bucket_seconds(), 4 * 3_600);
        assert_eq!(range(30 * DAY_MS).bucket_seconds(), 4 * 3_600);
        assert_eq!(range(90 * DAY_MS).bucket_seconds(), 12 * 3_600);
    }
}
