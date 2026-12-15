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
use spiral::emit::{
    AggregateFunction, ApproxCountDistinctAggregate, ColumnAggregate, CountAggregate,
    NamedAggregate,
};
use spiral::expr::{self, Expr};

use crate::arrow_util::{column, without};
use crate::events::SESSION;
use crate::reads::{json_columns, timestamp_literal};
use crate::rollups::GRAINS;
use crate::server::{ApiError, query_int};

const NS_PER_MS: i64 = 1_000_000;
/// The range a read takes when it names none.
const DEFAULT_SPAN_MS: i64 = 15 * 60_000;
/// The most buckets a range longer than a day is cut into: 30 days of 4 h buckets.
const MAX_BUCKETS: u64 = 180;
const HOUR_SECONDS: u64 = 3_600;
const DAY_SECONDS: u64 = 86_400;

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
        let in_range = in_range(time, from_ms, self.to_ms)?;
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

    /// The bucket width, in seconds, of a rollup tier: 30 s for a range of up to an hour, 10 min
    /// for one of up to a day and 4 h for a longer one, widened past 30 days to the whole
    /// multiple of 4 h that cuts it into at most `MAX_BUCKETS`.
    pub fn bucket_seconds(&self) -> u64 {
        let span_seconds = (self.to_ms - self.from_ms).unsigned_abs().div_ceil(1_000);
        let [short, medium, long] = GRAINS.map(|grain| grain.seconds);
        if span_seconds <= HOUR_SECONDS {
            short
        } else if span_seconds <= DAY_SECONDS {
            medium
        } else {
            long * span_seconds.div_ceil(long * MAX_BUCKETS)
        }
    }

    /// The selection's buckets of `bucket_seconds`, from the one its start falls in, split evenly
    /// into the fewest runs of at most `most_per_run` buckets, or into one run without a most.
    pub fn bucket_runs(&self, bucket_seconds: u64, most_per_run: Option<u64>) -> Vec<BucketRun> {
        let width_ms = (bucket_seconds * 1_000) as i64;
        let start_ms = self.from_ms.div_euclid(width_ms) * width_ms;
        let buckets = (self.to_ms - start_ms)
            .unsigned_abs()
            .div_ceil(width_ms.unsigned_abs());
        let runs = most_per_run.map_or(1, |most| buckets.div_ceil(most.max(1)));
        let per_run = buckets.div_ceil(runs.max(1));
        let edge = |bucket: u64| start_ms + bucket.min(buckets) as i64 * width_ms;
        (0..runs)
            .map(|run| BucketRun {
                from_ms: edge(run * per_run),
                to_ms: edge((run + 1) * per_run),
            })
            .filter(|run| run.from_ms < run.to_ms)
            .collect()
    }
}

/// A read's buckets that start from `from_ms` up to, not including, `to_ms`, both whole multiples
/// of its bucket width, so no group keyed by bucket spans two runs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BucketRun {
    pub from_ms: i64,
    pub to_ms: i64,
}

impl BucketRun {
    /// `filter` narrowed to the rows whose `time` falls in the run's buckets.
    pub fn narrow(self, filter: Expr, time: &str) -> Result<Expr> {
        Ok(expr::and(filter, in_range(time, self.from_ms, self.to_ms)?))
    }

    /// The run's buckets of `bucket_seconds` split into two runs, or `None` for a single bucket.
    pub fn halves(self, bucket_seconds: u64) -> Option<(Self, Self)> {
        let width_ms = (bucket_seconds * 1_000) as i64;
        let buckets = (self.to_ms - self.from_ms) / width_ms;
        (buckets > 1).then(|| {
            let middle_ms = self.from_ms + buckets / 2 * width_ms;
            let early = Self {
                to_ms: middle_ms,
                ..self
            };
            let late = Self {
                from_ms: middle_ms,
                ..self
            };
            (early, late)
        })
    }
}

/// Rows whose `time` is from `from_ms` up to, not including, `to_ms`.
fn in_range(time: &str, from_ms: i64, to_ms: i64) -> Result<Expr> {
    Ok(expr::and(
        expr::gt_eq(
            expr::col(time),
            timestamp_literal(from_ms.saturating_mul(NS_PER_MS))?,
        ),
        expr::lt(
            expr::col(time),
            timestamp_literal(to_ms.saturating_mul(NS_PER_MS))?,
        ),
    ))
}

/// Whether `string` matches the regular expression `pattern` anywhere.
pub fn matches(string: Expr, pattern: &str) -> Expr {
    expr::call(
        "spql.str.contains",
        vec![string, expr::lit(pattern), expr::lit(true)],
    )
}

/// Whether `string` contains `needle`, ignoring case.
pub fn contains(string: Expr, needle: &str) -> Expr {
    matches(string, &format!("(?i){}", regex::escape(needle)))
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

/// The estimated number of distinct non-null values of `column`, from a HyperLogLog sketch at
/// ScanDAL's default precision: a relative standard error of 1.6%, nearly exact below 384.
pub fn distinct(name: &str, column: &str) -> NamedAggregate {
    aggregate(
        name,
        AggregateFunction::ApproxCountDistinct(ApproxCountDistinctAggregate {
            column: column.to_owned(),
            precision: None,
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
    fn ranges_take_the_bucket_width_of_a_rollup_tier() {
        const HOUR_MS: i64 = 3_600_000;
        const DAY_MS: i64 = 24 * HOUR_MS;
        assert_eq!(range(15 * 60_000).bucket_seconds(), 30);
        assert_eq!(range(HOUR_MS).bucket_seconds(), 30);
        assert_eq!(range(HOUR_MS + 1_000).bucket_seconds(), 600);
        assert_eq!(range(6 * HOUR_MS).bucket_seconds(), 600);
        assert_eq!(range(DAY_MS).bucket_seconds(), 600);
        assert_eq!(range(7 * DAY_MS).bucket_seconds(), 4 * 3_600);
        assert_eq!(range(30 * DAY_MS).bucket_seconds(), 4 * 3_600);
        assert_eq!(range(90 * DAY_MS).bucket_seconds(), 12 * 3_600);
    }

    #[test]
    fn runs_split_a_range_s_buckets_evenly() {
        // An hour starting 10 s into a bucket covers 121 buckets of 30 s.
        let hour = Selection {
            from_ms: 10_000,
            to_ms: 3_610_000,
            ..Selection::default()
        };
        let edges: Vec<_> = hour
            .bucket_runs(30, Some(30))
            .iter()
            .map(|run| (run.from_ms / 30_000, run.to_ms / 30_000))
            .collect();
        assert_eq!(edges, [(0, 25), (25, 50), (50, 75), (75, 100), (100, 121)]);
        let last = BucketRun {
            from_ms: 100 * 30_000,
            to_ms: 121 * 30_000,
        };
        let (early, late) = last.halves(30).expect("21 buckets");
        assert_eq!((early.to_ms, late.from_ms), (110 * 30_000, 110 * 30_000));
        let one_bucket = BucketRun {
            from_ms: 120 * 30_000,
            ..last
        };
        assert_eq!(one_bucket.halves(30), None);
        assert_eq!(
            hour.bucket_runs(30, None),
            [BucketRun {
                from_ms: 0,
                to_ms: 121 * 30_000
            }]
        );
    }
}
