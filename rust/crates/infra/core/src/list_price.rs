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

use std::fmt::{self, Display, Formatter};

/// One model's standard rates, USD per million tokens.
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

/// One set of rates, the base rates or a long-prompt tier's.
#[derive(Clone, Copy)]
struct Rates {
  input: f64,
  cache_read: f64,
  cache_write: Option<f64>,
  cache_write_1h: Option<f64>,
  output: f64,
}

impl Rates {
  /// The USD of `tokens` at these rates. A category the request uses with no rate is an error naming `model`.
  fn usd(self, model: &str, tokens: &TokenCounts) -> Result<f64, PriceError> {
    let write_5m = tokens.cache_write - tokens.cache_write_1h;
    let dollars = tokens.input * self.input
      + tokens.cache_read * self.cache_read
      + tokens.output * self.output
      + charge(model, "cache write", write_5m, self.cache_write)?
      + charge(model, "one-hour cache write", tokens.cache_write_1h, self.cache_write_1h)?;
    Ok(dollars / 1_000_000.0)
  }
}

/// The dollars of `tokens` at `rate`. Zero tokens need no rate; any other count needs one.
fn charge(
  model: &str,
  category: &'static str,
  tokens: f64,
  rate: Option<f64>,
) -> Result<f64, PriceError> {
  match (tokens > 0.0, rate) {
    (false, _) => Ok(0.0),
    (true, Some(rate)) => Ok(tokens * rate),
    (true, None) => Err(PriceError::NoRate { model: model.to_string(), category }),
  }
}

impl ListPrice {
  fn base(&self) -> Rates {
    Rates {
      input: self.input,
      cache_read: self.cache_read,
      cache_write: self.cache_write,
      cache_write_1h: self.cache_write_1h,
      output: self.output,
    }
  }

  /// The USD of `tokens` at this row's base rates, whatever the prompt length. A whole run row holds the requests of a
  /// run, which are not priced one by one, so it takes the base rate.
  pub fn base_usd(&self, tokens: TokenCounts) -> Result<f64, PriceError> {
    self.base().usd(self.model, &tokens)
  }

  /// The USD of one request's `tokens` at this row's rates. The request's prompt picks the long-prompt tier when the row
  /// has one and the prompt is over its threshold. A category the request uses with no rate is an error.
  pub fn usd(&self, tokens: TokenCounts) -> Result<f64, PriceError> {
    let prompt = tokens.input + tokens.cache_read + tokens.cache_write;
    let rates = match &self.long_prompt {
      Some(tier) if prompt > tier.above_tokens => Rates {
        input: tier.input,
        cache_read: tier.cache_read,
        cache_write: tier.cache_write,
        cache_write_1h: tier.cache_write_1h,
        output: tier.output,
      },
      _ => self.base(),
    };
    rates.usd(self.model, &tokens)
  }
}

/// The USD of one request of `model`. A model with no row is an error naming the model, never a zero.
pub fn usd_of(model: &str, tokens: TokenCounts) -> Result<f64, PriceError> {
  match lookup(model) {
    Some(price) => price.usd(tokens),
    None => Err(PriceError::NoRow { model: model.to_string() }),
  }
}

/// The row of `model`, matched on its lower-case name or a known ledger alias.
pub fn lookup(model: &str) -> Option<&'static ListPrice> {
  let lowered = model.to_lowercase();
  let name =
    ALIASES.iter().find(|(alias, _)| *alias == lowered).map_or(lowered.as_str(), |(_, name)| *name);
  LIST_PRICES.iter().find(|price| price.model == name)
}

/// The model names the price table lists, in table order. A tool that needs the names the ledger owns reads them here.
pub fn price_models() -> impl Iterator<Item = &'static str> {
  LIST_PRICES.iter().map(|price| price.model)
}

// These are model spellings, not prefix rules: a new version or effort name must be verified before it shares a rate.
const ALIASES: &[(&str, &str)] = &[
  ("swe-2-medium", "swe-2-high"),
  ("swe-2-max", "swe-2-high"),
  ("swe-2-1-medium", "swe-2-1"),
  ("swe-2-1-low", "swe-2-1"),
  ("swe-2-1-high", "swe-2-1"),
  ("swe-2-1-xhigh", "swe-2-1"),
  ("swe-2-1-max", "swe-2-1"),
  ("gemini-4-argon-high", "gemini-4-argon"),
  ("gemini-4-hydrogen-high", "gemini-4-hydrogen"),
  ("gemini-4-neon-high", "gemini-4-neon"),
  ("gemini-3.8-flash-high", "gemini-3.8-flash"),
  ("deepseek-v4-1-flash-1017-max", "deepseek-flash"),
  ("deepseek-v4.1-flash", "deepseek-flash"),
  ("swe-2-flash-high", "swe-2-flash-medium"),
  ("swe-2-flash-max", "swe-2-flash-medium"),
];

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
/// 5.5 and Sonnet 5.5 0.05 times, and on the other models 0.1 times.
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
  // SWE-2.1's base-to-max tiers are free in Devin's Teams catalog (read 2026-12-18); lightning and priority are not.
  ListPrice {
    model: "swe-2-1",
    input: 0.0,
    cache_read: 0.0,
    cache_write: Some(0.0),
    cache_write_1h: None,
    output: 0.0,
    long_prompt: None,
    source_url: DEVIN,
    read_on: "2026-12-18",
  },
  // SWE-2's list rate after the free period. Devin publishes no cache-write rate for SWE-2.
  ListPrice {
    model: "swe-2",
    input: 3.00,
    cache_read: 0.30,
    cache_write: None,
    cache_write_1h: None,
    output: 15.00,
    long_prompt: None,
    source_url: DEVIN,
    read_on: LAST_READ_ON,
  },
  // SWE-2 High, Medium and Max are free in Devin's Teams catalog (read 2026-12-18); bare `swe-2` keeps its paid row.
  ListPrice {
    model: "swe-2-high",
    input: 0.0,
    cache_read: 0.0,
    cache_write: Some(0.0),
    cache_write_1h: None,
    output: 0.0,
    long_prompt: None,
    source_url: DEVIN,
    read_on: "2026-12-18",
  },
  // SWE-2 Flash Medium, High and Max are free in Devin's Teams catalog (read 2026-12-18).
  ListPrice {
    model: "swe-2-flash-medium",
    input: 0.0,
    cache_read: 0.0,
    cache_write: Some(0.0),
    cache_write_1h: None,
    output: 0.0,
    long_prompt: None,
    source_url: DEVIN,
    read_on: "2026-12-18",
  },
];

#[cfg(test)]
mod tests {
  use super::*;

  fn tokens(
    input: f64,
    cache_read: f64,
    cache_write: f64,
    cache_write_1h: f64,
    output: f64,
  ) -> TokenCounts {
    TokenCounts { input, cache_read, cache_write, cache_write_1h, output }
  }

  fn close(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-9, "{actual} != {expected}");
  }

  #[test]
  fn each_model_has_one_row() {
    let mut names: Vec<&str> = LIST_PRICES.iter().map(|price| price.model).collect();
    names.sort_unstable();
    let distinct = names.len();
    names.dedup();
    assert_eq!(
      names.len(),
      distinct,
      "a model name appears in two rows, so the lookup would shadow one of them"
    );
  }

  #[test]
  fn ledger_aliases_resolve_to_their_published_model() {
    for (alias, model) in ALIASES {
      assert!(std::ptr::eq(lookup(alias).unwrap(), lookup(model).unwrap()), "{alias}");
    }
    assert!(lookup("gemini-4-argon-unknown").is_none());
  }

  #[test]
  fn a_one_hour_cache_write_costs_its_one_hour_rate() {
    // Opus 5.5: 1,000,000 one-hour writes at $8 per million.
    let price = lookup("claude-opus-5-5").unwrap();
    close(price.usd(tokens(0.0, 0.0, 1_000_000.0, 1_000_000.0, 0.0)).unwrap(), 8.0);
  }

  #[test]
  fn a_five_minute_cache_write_costs_its_five_minute_rate() {
    // Opus 5.5: 1,000,000 five-minute writes at $5 per million.
    let price = lookup("claude-opus-5-5").unwrap();
    close(price.usd(tokens(0.0, 0.0, 1_000_000.0, 0.0, 0.0)).unwrap(), 5.0);
  }

  #[test]
  fn a_mixed_cache_write_splits_by_its_duration() {
    // Opus 5.5: 400,000 five-minute writes at $5 and 600,000 one-hour writes at $8.
    let price = lookup("claude-opus-5-5").unwrap();
    close(price.usd(tokens(0.0, 0.0, 1_000_000.0, 600_000.0, 0.0)).unwrap(), 2.0 + 4.8);
  }

  #[test]
  fn haiku_prices_a_prompt_just_under_100000_tokens_at_the_base_rate() {
    let price = lookup("claude-haiku-5-5").unwrap();
    // 99,999 uncached input and 1 cache read make a 100,000-token prompt: not over the threshold.
    let usd = price.usd(tokens(99_999.0, 1.0, 0.0, 0.0, 0.0)).unwrap();
    close(usd, (99_999.0 * 0.10 + 0.01) / 1_000_000.0);
  }

  #[test]
  fn haiku_prices_a_prompt_just_over_100000_tokens_at_the_long_tier() {
    let price = lookup("claude-haiku-5-5").unwrap();
    // 100,001 uncached input tokens: over the threshold, so every rate is the long-prompt rate.
    let usd = price.usd(tokens(100_001.0, 0.0, 0.0, 0.0, 1.0)).unwrap();
    close(usd, (100_001.0 * 0.50 + 2.50) / 1_000_000.0);
  }

  #[test]
  fn a_haiku_prompt_counts_its_cache_reads_and_writes_toward_the_threshold() {
    let price = lookup("claude-haiku-5-5").unwrap();
    // 1 uncached input, 60,000 cache reads and 40,000 five-minute writes: a 100,001-token prompt, so the long tier
    // applies even though most of the prompt is a cache hit.
    let usd = price.usd(tokens(1.0, 60_000.0, 40_000.0, 0.0, 0.0)).unwrap();
    close(usd, (0.50 + 60_000.0 * 0.05 + 40_000.0 * 0.625) / 1_000_000.0);
  }

  #[test]
  fn claude_sonnet_5_cache_reads_cost_the_vendor_rate_not_the_sonnet_5_5_rate() {
    let sonnet_5 = lookup("claude-sonnet-5").unwrap();
    close(sonnet_5.usd(tokens(0.0, 1_000_000.0, 0.0, 0.0, 0.0)).unwrap(), 0.20);
    let sonnet_5_5 = lookup("claude-sonnet-5-5").unwrap();
    close(sonnet_5_5.usd(tokens(0.0, 1_000_000.0, 0.0, 0.0, 0.0)).unwrap(), 0.10);
  }

  #[test]
  fn an_openai_request_over_272000_input_tokens_pays_the_long_tier() {
    let price = lookup("gpt-6.2-sol").unwrap();
    // 272,001 input tokens: over the threshold, so input is $4 per million and output $15.
    let over = price.usd(tokens(272_001.0, 0.0, 0.0, 0.0, 1_000_000.0)).unwrap();
    close(over, (272_001.0 * 4.00 + 1_000_000.0 * 15.00) / 1_000_000.0);
  }

  #[test]
  fn an_openai_request_at_272000_input_tokens_pays_the_base_rate() {
    let price = lookup("gpt-6.2-sol").unwrap();
    let at = price.usd(tokens(272_000.0, 0.0, 0.0, 0.0, 1_000_000.0)).unwrap();
    close(at, (272_000.0 * 2.00 + 1_000_000.0 * 10.00) / 1_000_000.0);
  }

  #[test]
  fn a_gpt_6_sol_cache_write_costs_its_published_rate_at_each_prompt_tier() {
    let price = lookup("gpt-6-sol").unwrap();
    // 100,000 cache writes at $2.50 per million: the prompt is under the threshold, so the base tier applies.
    close(price.usd(tokens(0.0, 0.0, 100_000.0, 0.0, 0.0)).unwrap(), 0.25);
    // 272,001 input tokens and 1,000,000 cache writes: over the threshold, so the writes are $5.00 per million.
    let over = price.usd(tokens(272_001.0, 0.0, 1_000_000.0, 0.0, 0.0)).unwrap();
    close(over, (272_001.0 * 4.00 + 1_000_000.0 * 5.00) / 1_000_000.0);
  }

  #[test]
  fn codex_auto_review_has_a_row_and_is_priced_as_its_stated_basis() {
    let review = lookup("codex-auto-review").expect("codex-auto-review has a row");
    let luna = lookup("gpt-6-luna").unwrap();
    let counts = tokens(1_000_000.0, 500_000.0, 0.0, 0.0, 100_000.0);
    assert_eq!(review.usd(counts).unwrap(), luna.usd(counts).unwrap());
  }

  #[test]
  fn a_model_with_no_row_is_an_error_naming_the_model() {
    let error = usd_of("gpt-unknown-model", tokens(1.0, 0.0, 0.0, 0.0, 0.0)).unwrap_err();
    assert_eq!(error, PriceError::NoRow { model: "gpt-unknown-model".to_string() });
    assert!(error.to_string().contains("gpt-unknown-model"), "{error}");
  }

  #[test]
  fn a_cache_write_with_no_rate_is_an_error_naming_the_model() {
    let error = usd_of("deepseek-flash", tokens(0.0, 0.0, 1.0, 0.0, 0.0)).unwrap_err();
    assert_eq!(
      error,
      PriceError::NoRate { model: "deepseek-flash".to_string(), category: "cache write" }
    );
    assert!(error.to_string().contains("deepseek-flash"), "{error}");
  }

  #[test]
  fn gemini_4_cache_writes_cost_one_and_a_quarter_times_the_input_rate() {
    // Per million tokens: fresh input at 1.0 times, cache reads at 0.05 times, cache writes at 1.25 times.
    for (model, input) in
      [("gemini-4-neon", 3.00), ("gemini-4-hydrogen", 1.50), ("gemini-4-carbon", 4.00)]
    {
      let price = lookup(model).unwrap();
      close(price.usd(tokens(1_000_000.0, 0.0, 0.0, 0.0, 0.0)).unwrap(), input);
      close(price.usd(tokens(0.0, 1_000_000.0, 0.0, 0.0, 0.0)).unwrap(), input * 0.05);
      close(price.usd(tokens(0.0, 0.0, 1_000_000.0, 0.0, 0.0)).unwrap(), input * 1.25);
    }
  }

  #[test]
  fn a_one_hour_write_with_no_one_hour_rate_is_an_error() {
    let error = usd_of("kimi-k3.1-pro", tokens(0.0, 0.0, 1.0, 1.0, 0.0)).unwrap_err();
    assert_eq!(
      error,
      PriceError::NoRate { model: "kimi-k3.1-pro".to_string(), category: "one-hour cache write" }
    );
  }

  #[test]
  fn swe_2_flash_max_gives_the_rates_of_swe_2_flash_medium() {
    let max = lookup("swe-2-flash-max").expect("the table prices swe-2-flash-max");
    let medium = lookup("swe-2-flash-medium").expect("the table prices swe-2-flash-medium");
    assert_eq!(max.model, medium.model);
    assert_eq!(
      (max.input, max.cache_read, max.cache_write, max.cache_write_1h, max.output),
      (0.0, 0.0, Some(0.0), None, 0.0)
    );
  }

  #[test]
  fn new_list_prices_use_published_rates() {
    for (name, input, read, write, output) in [
      ("gpt-6.1-terra", 1.0, 0.05, Some(1.25), 5.0),
      ("gemini-4-argon-high", 4.0, 0.20, Some(5.0), 20.0),
      ("gemini-4-neon-high", 3.0, 0.15, Some(3.75), 15.0),
      ("gemini-3.8-flash-high", 1.5, 0.15, None, 7.5),
      ("gpt-6.3-astra", 8.0, 0.40, Some(10.0), 40.0),
      ("gpt-6.2-astra", 8.0, 0.40, Some(10.0), 40.0),
      ("gpt-6.2-sol", 2.0, 0.10, Some(2.5), 10.0),
      ("gpt-6-sol", 2.0, 0.20, Some(2.5), 10.0),
      ("claude-opus-5", 5.0, 0.50, Some(6.25), 25.0),
      ("gemini-4-neon", 3.0, 0.15, Some(3.75), 15.0),
      ("gemini-4-hydrogen", 1.5, 0.075, Some(1.875), 7.5),
      ("gemini-4-carbon", 4.0, 0.20, Some(5.0), 20.0),
      ("gpt-5.6-terra", 2.0, 0.20, Some(2.5), 12.0),
      ("gpt-5.6-luna", 0.2, 0.02, Some(0.25), 1.2),
    ] {
      let price = lookup(name).unwrap();
      assert_eq!(
        (price.input, price.cache_read, price.cache_write, price.output),
        (input, read, write, output)
      );
    }
  }
}
