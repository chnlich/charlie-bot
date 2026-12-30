//! API list prices: the standard per-token rates, in USD per million tokens, of the models the usage ledger and the
//! Codex backend name. This module owns every per-token rate in the repository.
//!
//! A row holds the provider's published standard list rate. Promotions and free-period rates are excluded, even when
//! in effect on the `read_on` day, as are off-peak discounts and batch or flex tiers.
//!
//! A provider that prices a long prompt higher gives its row a `long_prompt` tier. The tier applies to each request on
//! its own, by the request's prompt: the uncached input, the cache reads and the cache writes together. A request whose
//! prompt is over the tier's `above_tokens` pays the tier's rates; any other request pays the base rates.
//!
//! The ledger keeps four token categories and splits cache writes by duration. `cache_write` counts every cache write,
//! and `cache_write_1h` counts the part written with a one-hour duration; the rest were written for five minutes.

mod rates;

use std::fmt::{self, Display, Formatter};

use crate::model_name::{canonical_model, model_leaf};

/// One model's standard rates, USD per million tokens.
#[derive(Debug)]
pub struct ListPrice {
  /// The model name as the ledger spells it, in lower case.
  pub model: &'static str,
  /// Uncached input.
  pub input: f64,
  /// Cache read: the provider's cached-input rate.
  pub cache_read: f64,
  /// The five-minute cache write, or `None` when the provider publishes no cache-write rate.
  pub cache_write: Option<f64>,
  /// The one-hour cache write, or `None` when the provider publishes no one-hour rate.
  pub cache_write_1h: Option<f64>,
  /// Output, reasoning tokens included where the provider bills them as output.
  pub output: f64,
  /// The rates of a request whose prompt is over a threshold, or `None` when the provider prices every prompt alike.
  pub long_prompt: Option<LongPrompt>,
  /// The page the rates were read from.
  pub source_url: &'static str,
  /// The day the page was read, as `YYYY-MM-DD`.
  pub read_on: &'static str,
}

/// The rates of a request whose prompt is over `above_tokens` tokens. Every field has the meaning of the same field of
/// [`ListPrice`].
#[derive(Debug)]
pub struct LongPrompt {
  pub above_tokens: f64,
  pub input: f64,
  pub cache_read: f64,
  pub cache_write: Option<f64>,
  pub cache_write_1h: Option<f64>,
  pub output: f64,
}

/// The token counts of one request, in tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TokenCounts {
  /// Uncached input.
  pub input: f64,
  /// Cache read.
  pub cache_read: f64,
  /// Every cache write, of either duration.
  pub cache_write: f64,
  /// The cache writes whose duration is one hour. The rest of `cache_write` was written for five minutes.
  pub cache_write_1h: f64,
  /// Output.
  pub output: f64,
}

/// Why a request has no USD figure. Its message names the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PriceError {
  /// The table has no row for the model.
  NoRow { model: String },
  /// The model's row has no rate for a category the request uses.
  NoRate { model: String, category: &'static str },
}

impl Display for PriceError {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    match self {
      PriceError::NoRow { model } => {
        write!(f, "model {model} has no list price in the price table")
      }
      PriceError::NoRate { model, category } => {
        write!(f, "model {model} has no {category} rate in the price table")
      }
    }
  }
}

impl std::error::Error for PriceError {}

/// The USD of one request of `model`. A model with no row is an error naming the model, never a zero.
pub fn usd_of(model: &str, tokens: TokenCounts) -> Result<f64, PriceError> {
  match lookup(model) {
    Some(price) => price.usd(tokens),
    None => Err(PriceError::NoRow { model: model.to_string() }),
  }
}

/// The row of `model`, matched on the name the usage page groups it by ([`canonical_model`]), a known ledger alias,
/// or that name minus one trailing effort suffix. An effort suffix never leaves a priced model without a price, but a
/// new version still finds no row: `gemini-5-neon-high` and `swe-3-max` return `None`.
pub fn lookup(model: &str) -> Option<&'static ListPrice> {
  let folded = canonical_model(model);
  priced(&folded).or_else(|| {
    EFFORT_SUFFIXES.iter().filter_map(|suffix| folded.strip_suffix(suffix)).find_map(priced)
  })
}

/// The row `name` resolves to: a ledger alias first, then the row of the name it names.
fn priced(name: &str) -> Option<&'static ListPrice> {
  let name = ALIASES.iter().find(|(alias, _)| *alias == name).map_or(name, |(_, name)| *name);
  LIST_PRICES.iter().find(|price| price.model == name)
}

/// Whether the use that the ledger records under `model` was free or ran on self-hosted weights. It counts at the public
/// price of the same model, and the usage charts say how much of their cost it is. The provider suffix does not decide:
/// `Kimi-K3 (amd-kimi-k3)` ran on self-hosted weights, so the checks read the model leaf, and the Devin tiers the name
/// the usage page groups the row by.
pub fn is_converted(model: &str) -> bool {
  let name = model_leaf(model);
  SELF_HOSTED.contains(&name) || name.ends_with("-free") || devin_free_tier(&canonical_model(model))
}

/// The ledger spellings of self-hosted models. The case decides: a self-hosted model goes by the name of its weights,
/// and `glm-5.3-flash` in lower case is the vendor's paid API.
const SELF_HOSTED: &[&str] = &[
  "DeepSeek-V4-Flash-0731",
  "GLM-5.2-NVFP4",
  "GLM-5.3-Flash",
  "zai-org/GLM-5.3-Flash",
  "Kimi-K3",
  "moonshotai/Kimi-K3",
];

/// The Devin tiers that Devin's paid plans run free, by the family each effort spelling strips to. Bare `swe-2` is the
/// paid row and stays paid.
const DEVIN_FREE_BASES: &[&str] = &["swe-2", "swe-2-1", "swe-2-flash"];

/// Whether `name` is a Devin free tier: one of [`DEVIN_FREE_BASES`] under one trailing [`EFFORT_SUFFIXES`] suffix.
fn devin_free_tier(name: &str) -> bool {
  EFFORT_SUFFIXES
    .iter()
    .filter_map(|suffix| name.strip_suffix(suffix))
    .any(|base| DEVIN_FREE_BASES.contains(&base))
}

/// The whole table, its aliases, the effort suffixes and the converted spellings as text. Two builds that give the
/// same text price every request alike under the same pricing code, so a caller that keeps priced figures can tell
/// when a rate moved.
pub fn table_text() -> String {
  format!("{LIST_PRICES:?}{ALIASES:?}{SELF_HOSTED:?}{EFFORT_SUFFIXES:?}{DEVIN_FREE_BASES:?}")
}

/// The model names the price table lists, in table order. A tool that needs the names the ledger owns reads them here.
pub fn price_models() -> impl Iterator<Item = &'static str> {
  LIST_PRICES.iter().map(|price| price.model)
}

// These are model spellings, not prefix rules: a spelling that is not an effort variant must be verified before it
// shares a rate. An effort suffix needs no entry: `lookup` strips one trailing `-low`, `-medium`, `-high`, `-xhigh` or
// `-max` and retries, so `gemini-4-neon-high` and `swe-2-flash-max` find their base rows.
const ALIASES: &[(&str, &str)] = &[
  ("deepseek-v4-1-flash-1017-max", "deepseek-flash"),
  ("deepseek-v4.1-flash", "deepseek-flash"),
  ("deepseek-v4.1-flash-free", "deepseek-flash"),
  ("glm-5.2-nvfp4", "glm-5.2"),
  ("glm-5.3-flash-free", "glm-5.3-flash"),
];

/// The effort suffixes a ledger model name can carry. `lookup` and [`devin_free_tier`] read this one list, and
/// [`table_text`] fingerprints it, so a change to it reprices the stored snapshots.
const EFFORT_SUFFIXES: &[&str] = &["-low", "-medium", "-high", "-xhigh", "-max"];

const ANTHROPIC: &str = "https://platform.claude.com/docs/en/about-claude/pricing";
const GOOGLE: &str = "https://aistudio.google.com/docs/pricing";
const DEEPSEEK: &str = "https://api-docs.deepseek.com/quick_start/pricing";
const ZHIPU: &str = "https://docs.z.ai/guides/overview/pricing";
const OPENAI: &str = "https://developers.openai.com/api/docs/pricing";
const KIMI: &str = "https://platform.kimi.ai/docs/pricing/chat";
const DEVIN: &str = "https://docs.devin.ai/desktop/models";
/// The day the rows that cite the Anthropic, Google, DeepSeek, Z.ai and OpenAI pages were read.
const READ_ON: &str = "2026-12-10";
/// The day the Kimi and Devin rows were last read. Their pages were not read again on 2026-12-10.
const LAST_READ_ON: &str = "2026-11-19";

/// Every priced model. A ledger model with no row is listed by name on the usage page's not-counted line and adds nothing
/// to its totals. A model with a row but no rate for a category it uses fails the usage page with an error that names
/// it. `lookup` is the table's only reader outside this module.
///
/// Anthropic: a cache write is priced by its duration. A five-minute write is 1.25 times the base input rate and a
/// one-hour write is 2 times it, and the two rates are in each row. Claude Haiku 5.5 prices a request whose prompt is
/// over 100,000 tokens at its long-prompt tier. Cache reads on Claude Fable 5.x are 0.025 times the input rate, on Opus
/// 5.6, Opus 5.5, Sonnet 5.6 and Sonnet 5.5 0.05 times, and on the other models 0.1 times.
static LIST_PRICES: &[ListPrice] = &[
  ListPrice {
    model: "claude-fable-5-2",
    input: 8.00,
    cache_read: 0.20,
    cache_write: Some(10.00),
    cache_write_1h: Some(16.00),
    output: 40.00,
    long_prompt: None,
    source_url: ANTHROPIC,
    read_on: READ_ON,
  },
  ListPrice {
    model: "claude-fable-5-1",
    input: 10.00,
    cache_read: 0.25,
    cache_write: Some(12.50),
    cache_write_1h: Some(20.00),
    output: 50.00,
    long_prompt: None,
    source_url: ANTHROPIC,
    read_on: READ_ON,
  },
  ListPrice {
    model: "claude-fable-5",
    input: 10.00,
    cache_read: 1.00,
    cache_write: Some(12.50),
    cache_write_1h: Some(20.00),
    output: 50.00,
    long_prompt: None,
    source_url: ANTHROPIC,
    read_on: READ_ON,
  },
  // Claude Opus 5.6 is a separate model from Opus 5.5; the page publishes the same rates for each.
  ListPrice {
    model: "claude-opus-5-6",
    input: 4.00,
    cache_read: 0.20,
    cache_write: Some(5.00),
    cache_write_1h: Some(8.00),
    output: 20.00,
    long_prompt: None,
    source_url: ANTHROPIC,
    read_on: "2026-12-21",
  },
  ListPrice {
    model: "claude-opus-5-5",
    input: 4.00,
    cache_read: 0.20,
    cache_write: Some(5.00),
    cache_write_1h: Some(8.00),
    output: 20.00,
    long_prompt: None,
    source_url: ANTHROPIC,
    read_on: READ_ON,
  },
  // Claude Opus 5 is a separate model from Opus 5.5, with its own published rates.
  ListPrice {
    model: "claude-opus-5",
    input: 5.00,
    cache_read: 0.50,
    cache_write: Some(6.25),
    cache_write_1h: Some(10.00),
    output: 25.00,
    long_prompt: None,
    source_url: ANTHROPIC,
    read_on: READ_ON,
  },
  ListPrice {
    model: "claude-opus-4-8",
    input: 5.00,
    cache_read: 0.50,
    cache_write: Some(6.25),
    cache_write_1h: Some(10.00),
    output: 25.00,
    long_prompt: None,
    source_url: ANTHROPIC,
    read_on: READ_ON,
  },
  ListPrice {
    model: "claude-opus-4-7",
    input: 5.00,
    cache_read: 0.50,
    cache_write: Some(6.25),
    cache_write_1h: Some(10.00),
    output: 25.00,
    long_prompt: None,
    source_url: ANTHROPIC,
    read_on: "2026-12-30",
  },
  ListPrice {
    model: "claude-opus-4-6",
    input: 5.00,
    cache_read: 0.50,
    cache_write: Some(6.25),
    cache_write_1h: Some(10.00),
    output: 25.00,
    long_prompt: None,
    source_url: ANTHROPIC,
    read_on: READ_ON,
  },
  // Claude Sonnet 5.6 is a separate model from Sonnet 5.5; the page publishes the same rates for each.
  ListPrice {
    model: "claude-sonnet-5-6",
    input: 2.00,
    cache_read: 0.10,
    cache_write: Some(2.50),
    cache_write_1h: Some(4.00),
    output: 10.00,
    long_prompt: None,
    source_url: ANTHROPIC,
    read_on: "2026-12-21",
  },
  ListPrice {
    model: "claude-sonnet-5-5",
    input: 2.00,
    cache_read: 0.10,
    cache_write: Some(2.50),
    cache_write_1h: Some(4.00),
    output: 10.00,
    long_prompt: None,
    source_url: ANTHROPIC,
    read_on: READ_ON,
  },
  // Claude Sonnet 5 is a separate model from Sonnet 5.5. Its cache hits are 0.1 times the input rate, not 0.05.
  ListPrice {
    model: "claude-sonnet-5",
    input: 2.00,
    cache_read: 0.20,
    cache_write: Some(2.50),
    cache_write_1h: Some(4.00),
    output: 10.00,
    long_prompt: None,
    source_url: ANTHROPIC,
    read_on: READ_ON,
  },
  ListPrice {
    model: "claude-sonnet-4-6",
    input: 3.00,
    cache_read: 0.30,
    cache_write: Some(3.75),
    cache_write_1h: Some(6.00),
    output: 15.00,
    long_prompt: None,
    source_url: ANTHROPIC,
    read_on: READ_ON,
  },
  // Claude Haiku 5.5 for prompts over 100,000 tokens. Each request is priced on its own: a request whose prompt (its
  // uncached input, cache reads and cache writes) is over the threshold pays these rates, even when part of it is a
  // cache hit.
  ListPrice {
    model: "claude-haiku-5-5",
    input: 0.10,
    cache_read: 0.01,
    cache_write: Some(0.125),
    cache_write_1h: Some(0.20),
    output: 0.50,
    long_prompt: Some(LongPrompt {
      above_tokens: 100_000.0,
      input: 0.50,
      cache_read: 0.05,
      cache_write: Some(0.625),
      cache_write_1h: Some(1.00),
      output: 2.50,
    }),
    source_url: ANTHROPIC,
    read_on: READ_ON,
  },
  // The dated API id of Claude Haiku 4.5, as the ledger spells it. Its rates are the vendor's Claude Haiku 4.5 row.
  ListPrice {
    model: "claude-haiku-4-5-20251001",
    input: 1.00,
    cache_read: 0.10,
    cache_write: Some(1.25),
    cache_write_1h: Some(2.00),
    output: 5.00,
    long_prompt: None,
    source_url: ANTHROPIC,
    read_on: READ_ON,
  },
  // Google's standard paid tier has one input rate. Google publishes no cache-write rate for Gemini 3.8 Flash;
  // context-cache storage is excluded. Gemini 3.8 Flash's page lists 0.75 / 0.075 / 3.75 through 2026-12-31 and
  // 1.50 / 0.15 / 7.50 from 2027-01-01, with no promotion wording. The row keeps the 2027-01-01 rate, so its priced
  // days before 2027-01-01 are charged at twice the page's rate.
  ListPrice {
    model: "gemini-3.8-flash",
    input: 1.50,
    cache_read: 0.15,
    cache_write: None,
    cache_write_1h: None,
    output: 7.50,
    long_prompt: None,
    source_url: GOOGLE,
    read_on: READ_ON,
  },
  // The Gemini 4 rows cache implicitly, so a cache read is priced at 0.05 times the input rate. From 2027-01-12 Google
  // bills an implicit cache write at 1.25 times the input rate; the ledger assigns those tokens to `cache_write` only
  // from that day (`gemini_implicit_cache`), so a row written before it has no cache write to price.
  // Gemini 4 Argon is deprecated; from 2026-12-15 its requests route to Gemini 4 Carbon at Carbon's rates.
  ListPrice {
    model: "gemini-4-argon",
    input: 4.00,
    cache_read: 0.20,
    cache_write: Some(5.00),
    cache_write_1h: None,
    output: 20.00,
    long_prompt: None,
    source_url: GOOGLE,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gemini-4-carbon",
    input: 4.00,
    cache_read: 0.20,
    cache_write: Some(5.00),
    cache_write_1h: None,
    output: 20.00,
    long_prompt: None,
    source_url: GOOGLE,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gemini-4-hydrogen",
    input: 1.50,
    cache_read: 0.075,
    cache_write: Some(1.875),
    cache_write_1h: None,
    output: 7.50,
    long_prompt: None,
    source_url: GOOGLE,
    read_on: READ_ON,
  },
  // Neon's Standard paid tier.
  ListPrice {
    model: "gemini-4-neon",
    input: 3.00,
    cache_read: 0.15,
    cache_write: Some(3.75),
    cache_write_1h: None,
    output: 15.00,
    long_prompt: None,
    source_url: GOOGLE,
    read_on: READ_ON,
  },
  // Google's January 2027 write charge covers Gemini 4. The caching table lists Helium's read discount
  // without identifying Helium as a model subject to that charge.
  ListPrice {
    model: "gemini-helium",
    input: 1.50,
    cache_read: 0.075,
    cache_write: None,
    cache_write_1h: None,
    output: 7.50,
    long_prompt: None,
    source_url: GOOGLE,
    read_on: "2026-12-30",
  },
  // The Antigravity option slug. The vendor publishes no model id for it, so these rates are gemini-3.8-flash's, the
  // assumed model: five runs of 2026-09-03 and 09-04 recorded the option type and no model, on the Gemini Flash option.
  ListPrice {
    model: "agy-antigravity",
    input: 1.50,
    cache_read: 0.15,
    cache_write: None,
    cache_write_1h: None,
    output: 7.50,
    long_prompt: None,
    source_url: GOOGLE,
    read_on: "2026-12-30",
  },
  // DeepSeek's peak-hour rates, the higher of the page's two. Off-peak rates are half these and are not used.
  ListPrice {
    model: "deepseek-flash",
    input: 0.30,
    cache_read: 0.006,
    cache_write: None,
    cache_write_1h: None,
    output: 1.20,
    long_prompt: None,
    source_url: DEEPSEEK,
    read_on: READ_ON,
  },
  // DeepSeek V4 Flash 0731 cost this flat rate until 2026-08-16 16:00 UTC, and about two thirds of its use lies before
  // that. From then on the peak rates were 0.44 uncached input, 0.014 cache read and 1.32 output
  // (https://web.archive.org/web/20260824171826/https://api-docs.deepseek.com/quick_start/pricing/).
  ListPrice {
    model: "deepseek-v4-flash-0731",
    input: 0.14,
    cache_read: 0.0028,
    cache_write: None,
    cache_write_1h: None,
    output: 0.28,
    long_prompt: None,
    source_url: "https://web.archive.org/web/20260803104702/https://api-docs.deepseek.com/quick_start/pricing/",
    read_on: "2026-12-29",
  },
  ListPrice {
    model: "glm-5.2",
    input: 1.40,
    cache_read: 0.26,
    cache_write: None,
    cache_write_1h: None,
    output: 4.40,
    long_prompt: None,
    source_url: ZHIPU,
    read_on: "2026-12-29",
  },
  ListPrice {
    model: "glm-5.3",
    input: 1.40,
    cache_read: 0.26,
    cache_write: None,
    cache_write_1h: None,
    output: 4.40,
    long_prompt: None,
    source_url: ZHIPU,
    read_on: READ_ON,
  },
  ListPrice {
    model: "glm-5.3-flash",
    input: 0.15,
    cache_read: 0.03,
    cache_write: None,
    cache_write_1h: None,
    output: 0.50,
    long_prompt: None,
    source_url: ZHIPU,
    read_on: READ_ON,
  },
  // Not re-read on 2026-12-10: the vendor's rate tables did not render. The page says K3 cache writes are priced by
  // their TTL tier, which this row does not model; its one-hour rate is unset, so a one-hour write is an error.
  ListPrice {
    model: "kimi-k3.1-pro",
    input: 2.00,
    cache_read: 0.20,
    cache_write: Some(2.00),
    cache_write_1h: None,
    output: 10.00,
    long_prompt: None,
    source_url: KIMI,
    read_on: LAST_READ_ON,
  },
  ListPrice {
    model: "kimi-k3",
    input: 3.00,
    cache_read: 0.30,
    cache_write: None,
    cache_write_1h: None,
    output: 15.00,
    long_prompt: None,
    source_url: "https://web.archive.org/web/20260909000432/https://platform.kimi.ai/docs/pricing/chat-k3",
    read_on: "2026-12-29",
  },
  // Xiaomi MiMo's overseas pay-as-you-go rate; its cache write is free for a limited time, so the row has no rate.
  ListPrice {
    model: "mimo-v2.6-flash",
    input: 0.14,
    cache_read: 0.0028,
    cache_write: None,
    cache_write_1h: None,
    output: 0.28,
    long_prompt: None,
    source_url: "https://mimo.mi.com/docs/en-US/price/pay-as-you-go",
    read_on: "2026-12-30",
  },
  // Alibaba's Singapore International rate for qwen3.8-flash; its explicit cache creation is the cache-write rate.
  ListPrice {
    model: "qwen3.8-flash",
    input: 0.15,
    cache_read: 0.016,
    cache_write: Some(0.20),
    cache_write_1h: None,
    output: 0.47,
    long_prompt: None,
    source_url: "https://www.alibabacloud.com/help/en/model-studio/qwen3-8-flash",
    read_on: "2026-12-30",
  },
  // LongCat publishes one rate for LongCat-2.5, marked limited-time; the ledger's `-free` spelling takes it.
  ListPrice {
    model: "longcat-2.5-preview-free",
    input: 0.30,
    cache_read: 0.006,
    cache_write: None,
    cache_write_1h: None,
    output: 1.20,
    long_prompt: None,
    source_url: "https://longcat.chat/platform/docs/pricing/longcat-2.5",
    read_on: "2026-12-30",
  },
  // space-bunny-free is MiniMax M3.1 Flash behind OpenRouter's stealth name, so it takes that model's pay-as-you-go
  // rates (https://openrouter.ai/stealth/space-bunny-alpha).
  ListPrice {
    model: "space-bunny-free",
    input: 0.15,
    cache_read: 0.015,
    cache_write: None,
    cache_write_1h: None,
    output: 0.60,
    long_prompt: None,
    source_url: "https://platform.minimax.io/docs/guides/pricing-paygo",
    read_on: "2026-12-30",
  },
  // OpenAI's Standard rates. The ledger merges OpenAI's 30-minute and 12-hour cache writes, so each row carries the
  // 30-minute rate. Each row with a long-context tier gives it for prompts over 272,000 input tokens. OpenAI's page
  // does not say whether the threshold applies per request or per session; these rows apply it per request.
  ListPrice {
    model: "gpt-6.3-astra",
    input: 8.00,
    cache_read: 0.40,
    cache_write: Some(10.00),
    cache_write_1h: None,
    output: 40.00,
    long_prompt: Some(LongPrompt {
      above_tokens: 272_000.0,
      input: 16.00,
      cache_read: 0.80,
      cache_write: Some(20.00),
      cache_write_1h: None,
      output: 60.00,
    }),
    source_url: OPENAI,
    read_on: "2026-12-11",
  },
  ListPrice {
    model: "gpt-6.2-astra",
    input: 8.00,
    cache_read: 0.40,
    cache_write: Some(10.00),
    cache_write_1h: None,
    output: 40.00,
    long_prompt: Some(LongPrompt {
      above_tokens: 272_000.0,
      input: 16.00,
      cache_read: 0.80,
      cache_write: Some(20.00),
      cache_write_1h: None,
      output: 60.00,
    }),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-6.2-sol",
    input: 2.00,
    cache_read: 0.10,
    cache_write: Some(2.50),
    cache_write_1h: None,
    output: 10.00,
    long_prompt: Some(LongPrompt {
      above_tokens: 272_000.0,
      input: 4.00,
      cache_read: 0.20,
      cache_write: Some(5.00),
      cache_write_1h: None,
      output: 15.00,
    }),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-6-astra",
    input: 10.00,
    cache_read: 1.00,
    cache_write: Some(12.50),
    cache_write_1h: None,
    output: 50.00,
    long_prompt: Some(LongPrompt {
      above_tokens: 272_000.0,
      input: 20.00,
      cache_read: 2.00,
      cache_write: Some(25.00),
      cache_write_1h: None,
      output: 75.00,
    }),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-6-luna",
    input: 0.10,
    cache_read: 0.01,
    cache_write: Some(0.125),
    cache_write_1h: None,
    output: 0.50,
    long_prompt: Some(LongPrompt {
      above_tokens: 272_000.0,
      input: 0.20,
      cache_read: 0.02,
      cache_write: Some(0.25),
      cache_write_1h: None,
      output: 0.75,
    }),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-6-sol",
    input: 2.00,
    cache_read: 0.20,
    cache_write: Some(2.50),
    cache_write_1h: None,
    output: 10.00,
    long_prompt: Some(LongPrompt {
      above_tokens: 272_000.0,
      input: 4.00,
      cache_read: 0.40,
      cache_write: Some(5.00),
      cache_write_1h: None,
      output: 15.00,
    }),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-6.1-sol",
    input: 2.00,
    cache_read: 0.10,
    cache_write: Some(2.50),
    cache_write_1h: None,
    output: 10.00,
    long_prompt: Some(LongPrompt {
      above_tokens: 272_000.0,
      input: 4.00,
      cache_read: 0.20,
      cache_write: Some(5.00),
      cache_write_1h: None,
      output: 15.00,
    }),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-6.1-terra",
    input: 1.00,
    cache_read: 0.05,
    cache_write: Some(1.25),
    cache_write_1h: None,
    output: 5.00,
    long_prompt: Some(LongPrompt {
      above_tokens: 272_000.0,
      input: 2.00,
      cache_read: 0.10,
      cache_write: Some(2.50),
      cache_write_1h: None,
      output: 7.50,
    }),
    source_url: "https://developers.openai.com/api/docs/models/gpt-6.1-terra",
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-5.5",
    input: 5.00,
    cache_read: 0.50,
    cache_write: None,
    cache_write_1h: None,
    output: 30.00,
    long_prompt: Some(LongPrompt {
      above_tokens: 272_000.0,
      input: 10.00,
      cache_read: 1.00,
      cache_write: None,
      cache_write_1h: None,
      output: 45.00,
    }),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-5.4",
    input: 2.50,
    cache_read: 0.25,
    cache_write: None,
    cache_write_1h: None,
    output: 15.00,
    long_prompt: Some(LongPrompt {
      above_tokens: 272_000.0,
      input: 5.00,
      cache_read: 0.50,
      cache_write: None,
      cache_write_1h: None,
      output: 22.50,
    }),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-5.4-mini",
    input: 0.75,
    cache_read: 0.075,
    cache_write: None,
    cache_write_1h: None,
    output: 4.50,
    long_prompt: None,
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-5.3-codex",
    input: 1.75,
    cache_read: 0.175,
    cache_write: None,
    cache_write_1h: None,
    output: 14.00,
    long_prompt: None,
    source_url: OPENAI,
    read_on: READ_ON,
  },
  // The Codex reviewer's model slug. The vendor publishes no model id for it, so these rates are gpt-6-luna's, the
  // assumed reviewer model; the ledger records no model behind it.
  ListPrice {
    model: "codex-auto-review",
    input: 0.10,
    cache_read: 0.01,
    cache_write: Some(0.125),
    cache_write_1h: None,
    output: 0.50,
    long_prompt: Some(LongPrompt {
      above_tokens: 272_000.0,
      input: 0.20,
      cache_read: 0.02,
      cache_write: Some(0.25),
      cache_write_1h: None,
      output: 0.75,
    }),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  // The gpt-5.6 rows, re-read on 2026-12-10. gpt-5.6-sol's promotion is no longer listed.
  ListPrice {
    model: "gpt-5.6-sol",
    input: 5.00,
    cache_read: 0.50,
    cache_write: Some(6.25),
    cache_write_1h: None,
    output: 30.00,
    long_prompt: Some(LongPrompt {
      above_tokens: 272_000.0,
      input: 10.00,
      cache_read: 1.00,
      cache_write: Some(12.50),
      cache_write_1h: None,
      output: 45.00,
    }),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-5.6-terra",
    input: 2.00,
    cache_read: 0.20,
    cache_write: Some(2.50),
    cache_write_1h: None,
    output: 12.00,
    long_prompt: Some(LongPrompt {
      above_tokens: 272_000.0,
      input: 4.00,
      cache_read: 0.40,
      cache_write: Some(5.00),
      cache_write_1h: None,
      output: 18.00,
    }),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-5.6-luna",
    input: 0.20,
    cache_read: 0.02,
    cache_write: Some(0.25),
    cache_write_1h: None,
    output: 1.20,
    long_prompt: Some(LongPrompt {
      above_tokens: 272_000.0,
      input: 0.40,
      cache_read: 0.04,
      cache_write: Some(0.50),
      cache_write_1h: None,
      output: 1.80,
    }),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  // SWE-2.1's list rate after the promotion; Devin publishes no cache-write rate for it. Its effort spellings are free
  // on Devin's paid plans and count as converted use.
  ListPrice {
    model: "swe-2-1",
    input: 2.00,
    cache_read: 0.20,
    cache_write: None,
    cache_write_1h: None,
    output: 10.00,
    long_prompt: None,
    source_url: DEVIN,
    read_on: "2026-12-30",
  },
  // SWE-2's list rate; Devin publishes no cache-write rate for it. Bare `swe-2` stays paid where its effort spellings
  // are free on the paid plans.
  ListPrice {
    model: "swe-2",
    input: 3.00,
    cache_read: 0.30,
    cache_write: None,
    cache_write_1h: None,
    output: 15.00,
    long_prompt: None,
    source_url: DEVIN,
    read_on: "2026-12-30",
  },
  // SWE-2 Flash's list rate, free with no end date on Devin's paid plans; its effort spellings count as converted use.
  ListPrice {
    model: "swe-2-flash",
    input: 0.10,
    cache_read: 0.01,
    cache_write: Some(0.125),
    cache_write_1h: None,
    output: 0.50,
    long_prompt: None,
    source_url: DEVIN,
    read_on: "2026-12-30",
  },
];

#[cfg(test)]
mod tests;
