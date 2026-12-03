//! `status`: what `events` holds on `main`, how its folds have gone, and whether it is
//! whole.
//!
//! Rows show up here only once a fold has appended them. Each batch is one segment, so the folded
//! batches run from 0 without a gap, and no observation is there twice.

use std::collections::HashSet;

use anyhow::Result;
use spiral::{Client, ScanOptions};

use crate::arrow_util::{column, i64_values, read_all, strings};
use crate::platform::{FOLD, LIVE, main_head, task_counts};

/// Whether the folded batches are whole: no gap and no repeated observation.
pub struct Integrity {
    pub missing: i64,
    pub repeated: usize,
}

pub async fn status(client: &Client, project: &str) -> Result<Integrity> {
    let table = main_head(client, project).await?.table(LIVE).await?;
    let scan = table
        .scan(ScanOptions {
            columns: Some(vec!["batch_seq".to_owned(), "event_id".to_owned()]),
            ..ScanOptions::default()
        })
        .await?;
    let splits = scan.splits().len();
    let rows = read_all(scan).await?;
    let tasks = task_counts(client, project, &table, FOLD.0).await?;
    let folds = if tasks.is_empty() {
        "none".to_owned()
    } else {
        tasks
            .iter()
            .map(|(status, n)| format!("{n} {status}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    println!(
        "{LIVE}: {} rows in {splits} splits; folds: {folds}",
        thousands(rows.num_rows() as i64)
    );
    if rows.num_rows() == 0 {
        return Ok(Integrity {
            missing: 0,
            repeated: 0,
        });
    }
    let batches: HashSet<i64> = i64_values(column(&rows, "batch_seq")?.as_ref())?
        .into_iter()
        .flatten()
        .collect();
    let newest = batches.iter().copied().max().unwrap_or(-1);
    let ids = strings(column(&rows, "event_id")?.as_ref())?;
    // Distinct non-null IDs, as `pc.count_distinct` counts them.
    let distinct: HashSet<&str> = ids.iter().flatten().collect();
    let repeated = rows.num_rows() - distinct.len();
    let missing = newest + 1 - batches.len() as i64;
    println!(
        "batches 0-{newest}: {} present, {} missing; {} repeated IDs",
        thousands(batches.len() as i64),
        thousands(missing),
        thousands(repeated as i64)
    );
    Ok(Integrity { missing, repeated })
}

fn thousands(value: i64) -> String {
    let digits = value.unsigned_abs().to_string();
    let mut grouped = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    if value < 0 {
        format!("-{grouped}")
    } else {
        grouped
    }
}
