//! List prices of the models agents report, to estimate what their tokens cost.
//!
//! An estimate is each token type times its model's list price: input, output (which includes
//! reasoning), cache reads and cache writes, as `events` counts them. A model is priced only when
//! the table below names it exactly, after the forms an agent may add around a model ID: a
//! provider path (`openai/gpt-5`), a release date (`claude-sonnet-4-5-20250929`, the dated IDs
//! before the 4.6 generation) and Claude Code's context-window suffix (`[1m]`). Any other model is
//! unpriced: its tokens count as unpriced rather than at a guessed rate, and the pages show what
//! share of tokens that leaves out.
//!
//! What the estimate assumes:
//!
//! - **List prices**, Standard tier, global routing: no batch, priority, fast-mode or data-residency
//!   rates, and no negotiated discount.
//! - **Cache writes at the 5-minute rate** for Claude, the rate Claude Code's prompt cache pays by
//!   default. OpenAI and Google publish no cache-write rate, and their agents report no cache
//!   writes; were one reported, it is priced as input, which is how those providers bill it.
//! - **Short-context rates.** Some models price a request by its prompt's length: Claude Haiku 5.5
//!   above 100,000 tokens, GPT-5.4 and later above 272,000, Gemini 3.1 Pro above 200,000. The pages
//!   add tokens up over many requests, which loses each request's length, so those requests are
//!   estimated at the lower rate and the estimate is a floor for them.
//!
//! Sources, checked on [`CHECKED`]:
//! - Anthropic: <https://platform.claude.com/docs/en/about-claude/pricing>
//! - OpenAI: <https://developers.openai.com/api/docs/pricing>, and each Codex model's page under
//!   <https://developers.openai.com/api/docs/models> for the Codex models the pricing page omits
//! - Google: <https://aistudio.google.com/docs/pricing>

use std::sync::Arc;

use anyhow::Result;
use arrow_array::{Array, Float64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema};

use crate::arrow_util::{column, i64_values, strings};

/// The column [`with_estimated_cost`] adds.
pub const ESTIMATED_COST: &str = "estimated_cost_usd";

/// When the prices below were checked against their sources.
pub const CHECKED: &str = "2026-12-09";

/// A model's list prices, in US dollars per million tokens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

/// One model request's tokens, or many added up, as `events` counts them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tokens {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
}

impl Tokens {
    /// Every token of every type.
    pub fn total(self) -> i64 {
        self.input + self.output + self.cache_read + self.cache_write
    }
}

impl Price {
    /// What `tokens` cost at these prices, in US dollars.
    pub fn cost(self, tokens: Tokens) -> f64 {
        (tokens.input as f64 * self.input
            + tokens.output as f64 * self.output
            + tokens.cache_read as f64 * self.cache_read
            + tokens.cache_write as f64 * self.cache_write)
            / 1_000_000.0
    }
}

/// Anthropic's prices: cache writes at 1.25 times input, the 5-minute rate.
const fn claude(input: f64, output: f64, cache_read: f64) -> Price {
    Price {
        input,
        output,
        cache_read,
        cache_write: input * 1.25,
    }
}

/// OpenAI's and Google's prices, which bill cached input when it is read and charge no more to
/// write it.
const fn cached_input(input: f64, output: f64, cache_read: f64) -> Price {
    Price {
        input,
        output,
        cache_read,
        cache_write: input,
    }
}

/// Every priced model by its ID. The pricing pages name models, not IDs: the IDs of Claude Fable
/// 5.2, Opus 5.5, Sonnet 5.5 and Haiku 5.5 are from Anthropic's models overview, and the other
/// Claude IDs follow its pattern (`claude-<line>-<major>[-<minor>]`, dated before 4.6). An ID that
/// is wrong leaves its model unpriced, never priced as another.
const PRICES: &[(&str, Price)] = &[
    // Anthropic.
    ("claude-fable-5-2", claude(8.0, 40.0, 0.20)),
    ("claude-mythos-5-2", claude(8.0, 40.0, 0.20)),
    ("claude-fable-5-1", claude(10.0, 50.0, 0.25)),
    ("claude-mythos-5-1", claude(10.0, 50.0, 0.25)),
    ("claude-fable-5", claude(10.0, 50.0, 1.0)),
    ("claude-mythos-5", claude(10.0, 50.0, 1.0)),
    ("claude-opus-5-5", claude(4.0, 20.0, 0.20)),
    ("claude-opus-5", claude(5.0, 25.0, 0.50)),
    ("claude-opus-4-8", claude(5.0, 25.0, 0.50)),
    ("claude-opus-4-7", claude(5.0, 25.0, 0.50)),
    ("claude-opus-4-6", claude(5.0, 25.0, 0.50)),
    ("claude-opus-4-5", claude(5.0, 25.0, 0.50)),
    ("claude-opus-4-1", claude(15.0, 75.0, 1.50)),
    ("claude-opus-4", claude(15.0, 75.0, 1.50)),
    ("claude-sonnet-5-5", claude(2.0, 10.0, 0.10)),
    ("claude-sonnet-5", claude(2.0, 10.0, 0.20)),
    ("claude-sonnet-4-6", claude(3.0, 15.0, 0.30)),
    ("claude-sonnet-4-5", claude(3.0, 15.0, 0.30)),
    ("claude-sonnet-4", claude(3.0, 15.0, 0.30)),
    ("claude-haiku-5-5", claude(0.10, 0.50, 0.01)),
    ("claude-haiku-4-5", claude(1.0, 5.0, 0.10)),
    // OpenAI.
    ("gpt-6.2-astra", cached_input(8.0, 40.0, 0.40)),
    ("gpt-6.2-sol", cached_input(2.0, 10.0, 0.10)),
    ("gpt-6-astra", cached_input(10.0, 50.0, 1.0)),
    ("gpt-6.1-sol", cached_input(2.0, 10.0, 0.10)),
    ("gpt-6.1-terra", cached_input(1.0, 5.0, 0.05)),
    ("gpt-6-luna", cached_input(0.10, 0.50, 0.01)),
    ("gpt-6-sol", cached_input(2.0, 10.0, 0.20)),
    ("gpt-5.6-sol", cached_input(5.0, 30.0, 0.50)),
    ("gpt-5.6-terra", cached_input(2.0, 12.0, 0.20)),
    ("gpt-5.6-luna", cached_input(0.20, 1.20, 0.02)),
    ("gpt-5.5", cached_input(5.0, 30.0, 0.50)),
    ("gpt-5.4", cached_input(2.50, 15.0, 0.25)),
    ("gpt-5.4-mini", cached_input(0.75, 4.50, 0.075)),
    ("gpt-5.4-nano", cached_input(0.20, 1.25, 0.02)),
    ("gpt-5.3-codex", cached_input(1.75, 14.0, 0.175)),
    ("gpt-5.2", cached_input(1.75, 14.0, 0.175)),
    ("gpt-5.2-codex", cached_input(1.75, 14.0, 0.175)),
    ("gpt-5.1", cached_input(1.25, 10.0, 0.125)),
    ("gpt-5.1-codex", cached_input(1.25, 10.0, 0.125)),
    ("gpt-5.1-codex-max", cached_input(1.25, 10.0, 0.125)),
    ("gpt-5.1-codex-mini", cached_input(0.25, 2.0, 0.025)),
    ("gpt-5", cached_input(1.25, 10.0, 0.125)),
    ("gpt-5-codex", cached_input(1.25, 10.0, 0.125)),
    ("gpt-5-mini", cached_input(0.25, 2.0, 0.025)),
    ("gpt-5-nano", cached_input(0.05, 0.40, 0.005)),
    ("gpt-4.1", cached_input(2.0, 8.0, 0.50)),
    ("o3", cached_input(2.0, 8.0, 0.50)),
    // Google.
    // Both double from 2027-01-01: $1.50 input, $7.50 output, $0.15 cache reads.
    ("gemini-3.8-flash", cached_input(0.75, 3.75, 0.075)),
    ("gemini-3.6-flash", cached_input(0.75, 3.75, 0.075)),
    ("gemini-3.5-flash-lite", cached_input(0.30, 2.50, 0.03)),
    ("gemini-3.1-pro-preview", cached_input(2.0, 12.0, 0.20)),
    ("gemini-3.1-flash-lite", cached_input(0.25, 1.50, 0.025)),
    ("gemini-3-flash-preview", cached_input(0.50, 3.0, 0.05)),
    ("gemini-2.5-flash-lite", cached_input(0.10, 0.40, 0.01)),
];

/// The list prices of `model`, or none for a model the table does not name.
pub fn price_of(model: &str) -> Option<Price> {
    let id = model_id(model);
    PRICES
        .iter()
        .find(|(name, _)| *name == id)
        .map(|(_, price)| *price)
}

/// `model` without a provider path, Claude Code's context-window suffix and a release date.
fn model_id(model: &str) -> &str {
    let id = model.rsplit('/').next().unwrap_or(model);
    let id = id.strip_suffix("[1m]").unwrap_or(id);
    match id.rsplit_once('-') {
        Some((head, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => id,
    }
}

/// Each model's tokens in `groups`, an aggregate's groups with a `model` column and the four
/// token columns added up.
pub fn tokens_of(groups: &RecordBatch) -> Result<(Vec<Option<String>>, Vec<Tokens>)> {
    let models = strings(column(groups, "model")?.as_ref())?;
    let ints = |name: &str| i64_values(column(groups, name)?.as_ref());
    let (input, output) = (ints("input_tokens")?, ints("output_tokens")?);
    let (read, write) = (ints("cache_read_tokens")?, ints("cache_write_tokens")?);
    let tokens = (0..groups.num_rows())
        .map(|i| Tokens {
            input: input[i].unwrap_or(0),
            output: output[i].unwrap_or(0),
            cache_read: read[i].unwrap_or(0),
            cache_write: write[i].unwrap_or(0),
        })
        .collect();
    let models = (0..groups.num_rows())
        .map(|i| models.is_valid(i).then(|| models.value(i).to_owned()))
        .collect();
    Ok((models, tokens))
}

/// What `tokens` of `model` cost: none when the model is unpriced and the tokens are not all 0.
pub fn estimate(model: Option<&str>, tokens: Tokens) -> Option<f64> {
    if tokens.total() == 0 {
        return Some(0.0);
    }
    model.and_then(price_of).map(|price| price.cost(tokens))
}

/// `groups` with [`ESTIMATED_COST`], each group's tokens at its model's prices: null for a group
/// whose model is unpriced, so a reader can count its tokens apart.
pub fn with_estimated_cost(groups: &RecordBatch) -> Result<RecordBatch> {
    let (models, tokens) = tokens_of(groups)?;
    let costs: Float64Array = models
        .iter()
        .zip(tokens)
        .map(|(model, tokens)| estimate(model.as_deref(), tokens))
        .collect();
    let mut fields = groups.schema().fields().to_vec();
    fields.push(Arc::new(Field::new(
        ESTIMATED_COST,
        DataType::Float64,
        true,
    )));
    let mut columns = groups.columns().to_vec();
    columns.push(Arc::new(costs));
    Ok(RecordBatch::try_new(
        Arc::new(Schema::new(fields)),
        columns,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_are_priced_by_their_exact_id_without_date_provider_or_window() {
        let sonnet = price_of("claude-sonnet-4-5").unwrap();
        assert_eq!(price_of("claude-sonnet-4-5-20250929"), Some(sonnet));
        assert_eq!(price_of("anthropic/claude-sonnet-4-5"), Some(sonnet));
        assert_eq!(price_of("claude-opus-4-6[1m]"), price_of("claude-opus-4-6"));
        assert_eq!(price_of("gpt-5-codex"), price_of("gpt-5"));
        for unpriced in [
            "<synthetic>",
            "claude-sonnet",
            "gpt-5-codex-latest",
            "claude-3-5-sonnet-20241022",
        ] {
            assert_eq!(price_of(unpriced), None, "{unpriced}");
        }
    }

    #[test]
    fn a_cost_adds_up_each_token_type_at_its_price() {
        let price = price_of("claude-opus-4-5").unwrap();
        let tokens = Tokens {
            input: 1_000_000,
            output: 100_000,
            cache_read: 2_000_000,
            cache_write: 400_000,
        };
        // 5 + 2.5 + 1 + 2.5
        assert!((price.cost(tokens) - 11.0).abs() < 1e-9);
    }
}
