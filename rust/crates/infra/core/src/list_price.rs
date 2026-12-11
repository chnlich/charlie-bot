//! API list prices: the standard per-token rates, in USD per million tokens, of the models the usage ledger and the
//! Codex backend name. This module owns every per-token rate in the repository.
//!
//! A row holds the provider's published standard list rate. Promotions and free-period rates are excluded, even when
//! in effect on the `read_on` day, as are off-peak discounts and batch or flex tiers. Where a provider prices a long
//! prompt higher, the row carries that tier as `long_prompt`. The usage page picks the tier for each call from the
//! call's own prompt length, which the ledger's input, cache-write and cache-read columns give.
//!
//! The ledger keeps four token categories: uncached input, cache read (the provider's cached input), cache write and
//! output. A row's comment states the rule for a category the ledger merges with another the provider prices
//! differently.

/// One model's standard rates, USD per million tokens.
pub struct ListPrice {
  /// The model name as the ledger spells it, in lower case.
  pub model: &'static str,
  /// Uncached input.
  pub input: f64,
  /// Cache read: the provider's cached-input rate.
  pub cache_read: f64,
  /// Cache write, or `None` when the provider publishes no cache-write rate.
  pub cache_write: Option<f64>,
  /// The 1-hour cache-write rate, or `None` when the provider prices writes by TTL nowhere but the 5-minute rate.
  pub cache_write_1h: Option<f64>,
  /// Output, reasoning tokens included where the provider bills them as output.
  pub output: f64,
  /// The rates of a call whose prompt is longer than the tier's threshold, for a model that prices such a prompt
  /// higher.
  pub long_prompt: Option<LongPrompt>,
  /// The page the rates were read from.
  pub source_url: &'static str,
  /// The day the page was read, as `YYYY-MM-DD`.
  pub read_on: &'static str,
}

/// The long-prompt tier: the rates of a call whose prompt (input, cache read and cache write together) is over `above`
/// tokens. Each field has the meaning of the same field of `ListPrice`.
pub struct LongPrompt {
  /// The threshold in tokens. A prompt of exactly this many tokens pays the base rates.
  pub above: f64,
  pub input: f64,
  pub cache_read: f64,
  pub cache_write: Option<f64>,
  pub cache_write_1h: Option<f64>,
  pub output: f64,
}

/// The token counts of one model, in tokens.
pub struct TokenCounts {
  /// Uncached input.
  pub input: f64,
  /// Cache read.
  pub cache_read: f64,
  /// Cache write.
  pub cache_write: f64,
  /// Output.
  pub output: f64,
}

/// One call's tokens. `cache_write_1h` is the part of `cache_write` written to the 1-hour cache; the rest is 5-minute.
#[derive(Clone, Copy, Debug)]
pub struct CallTokens {
  pub input: f64,
  pub cache_read: f64,
  pub cache_write: f64,
  pub cache_write_1h: f64,
  pub output: f64,
}

impl CallTokens {
  /// The call's prompt length: every input token it sent, cache reads and cache writes included.
  pub fn prompt(&self) -> f64 {
    self.input + self.cache_write + self.cache_read
  }
}

/// The rates one call pays: the base rates, or the long-prompt tier's when the call's prompt is over its threshold.
struct Rates {
  input: f64,
  cache_read: f64,
  cache_write: Option<f64>,
  cache_write_1h: Option<f64>,
  output: f64,
}

impl ListPrice {
  /// The USD of `tokens` at the base rates, with every cache write at the 5-minute rate, or `None` when cache writes
  /// are counted and the row has no cache-write rate. Codex sessions price through this, at the base tier.
  pub fn usd(&self, tokens: TokenCounts) -> Option<f64> {
    self.usd_at(
      false,
      &CallTokens {
        input: tokens.input,
        cache_read: tokens.cache_read,
        cache_write: tokens.cache_write,
        cache_write_1h: 0.0,
        output: tokens.output,
      },
    )
  }

  /// The USD of one call, at the tier its prompt length selects, with its 1-hour cache writes at the 1-hour rate.
  pub fn call_usd(&self, call: &CallTokens) -> Option<f64> {
    self.usd_at(self.is_long_prompt(call.prompt()), call)
  }

  /// Whether a call with this prompt length pays the long-prompt tier.
  pub fn is_long_prompt(&self, prompt: f64) -> bool {
    self.long_prompt.as_ref().is_some_and(|tier| prompt > tier.above)
  }

  /// The USD of `tokens` at the long-prompt tier when `long` is set, else at the base rates. `tokens` may be the sum of
  /// several calls that pay the same tier, since the price is linear in each category. `None` when a category the
  /// tokens use has no published rate in that tier.
  pub fn usd_at(&self, long: bool, tokens: &CallTokens) -> Option<f64> {
    let rates = self.rates_for(long);
    let cache_write_5m = tokens.cache_write - tokens.cache_write_1h;
    let cache_write_5m_rate = priced_or_absent(rates.cache_write, cache_write_5m)?;
    let cache_write_1h_rate = priced_or_absent(rates.cache_write_1h, tokens.cache_write_1h)?;
    let dollars = tokens.input * rates.input
      + tokens.cache_read * rates.cache_read
      + cache_write_5m * cache_write_5m_rate
      + tokens.cache_write_1h * cache_write_1h_rate
      + tokens.output * rates.output;
    Some(dollars / 1_000_000.0)
  }

  fn rates_for(&self, long: bool) -> Rates {
    match &self.long_prompt {
      Some(tier) if long => Rates {
        input: tier.input,
        cache_read: tier.cache_read,
        cache_write: tier.cache_write,
        cache_write_1h: tier.cache_write_1h,
        output: tier.output,
      },
      _ => Rates {
        input: self.input,
        cache_read: self.cache_read,
        cache_write: self.cache_write,
        cache_write_1h: self.cache_write_1h,
        output: self.output,
      },
    }
  }
}

/// The USD rate a write category is priced at: `0` when the call writes none of it, else the published rate, or `None`
/// when the call writes some and the tier publishes no rate for it.
fn priced_or_absent(rate: Option<f64>, written: f64) -> Option<f64> {
  match rate {
    Some(rate) => Some(rate),
    None if written == 0.0 => Some(0.0),
    None => None,
  }
}

/// The row of `model`, matched on its lower-case name or a known ledger alias.
pub fn lookup(model: &str) -> Option<&'static ListPrice> {
  let lowered = model.to_lowercase();
  let name = ALIASES.iter().find(|(alias, _)| *alias == lowered).map_or(lowered.as_str(), |(_, name)| *name);
  LIST_PRICES.iter().find(|price| price.model == name)
}

/// The model names the price table lists, in table order. A tool that needs the names the ledger owns reads them here.
pub fn price_models() -> impl Iterator<Item = &'static str> {
  LIST_PRICES.iter().map(|price| price.model)
}

// These are model spellings, not prefix rules: a new version or effort name must be verified before it shares a rate.
const ALIASES: &[(&str, &str)] = &[
  ("swe-2-max", "swe-2"),
  ("swe-2-1-max", "swe-2-1"),
  ("gemini-4-argon-high", "gemini-4-argon"),
  ("gemini-4-hydrogen-high", "gemini-4-hydrogen"),
  ("gemini-4-neon-high", "gemini-4-neon"),
  ("gemini-3.8-flash-high", "gemini-3.8-flash"),
  ("deepseek-v4-1-flash-1017-max", "deepseek-flash"),
  ("deepseek-v4.1-flash", "deepseek-flash"),
];

const ANTHROPIC: &str = "https://platform.claude.com/docs/en/about-claude/pricing";
const GOOGLE: &str = "https://aistudio.google.com/docs/pricing";
const DEEPSEEK: &str = "https://api-docs.deepseek.com/quick_start/pricing";
const ZHIPU: &str = "https://docs.z.ai/guides/overview/pricing";
const OPENAI: &str = "https://developers.openai.com/api/docs/pricing";
const KIMI: &str = "https://platform.kimi.ai/docs/pricing/chat";
const DEVIN: &str = "https://docs.devin.ai/desktop/models";
/// The day of the 2026-12-10 read of each provider page whose rows match the page: Anthropic, OpenAI, Google, DeepSeek,
/// Zhipu and Devin.
const READ_ON: &str = "2026-12-10";
/// The read day of a row the 2026-12-10 read did not confirm: its page did not render (Kimi), or the page's current
/// rate differs from the row's (Gemini 3.8 Flash, whose row holds the rate from 2027-01-01).
const READ_ON_UNCONFIRMED: &str = "2026-11-19";

/// The long-prompt threshold of OpenAI's models with a long-context rate: 272,000 input tokens.
const OPENAI_LONG_CONTEXT: f64 = 272_000.0;

/// Every priced model. A ledger model with no row reads N/A on the usage page. `lookup` is the table's only reader
/// outside this module.
///
/// Anthropic: the ledger splits each cache write into its 5-minute and 1-hour part, so the 1-hour part is priced at
/// the 1-hour rate. A row whose transcript split is unknown is listed as unpriced on the usage page, not priced.
/// Claude Haiku 5.5 prices a prompt over 100,000 tokens (its prompt counts every input token, cache reads and writes
/// included) at the long-prompt tier.
///
/// OpenAI: the ledger merges the 30-minute and 12-hour cache writes, so the 30-minute rate is used where one is
/// published. A model with a long-context tier prices a prompt over 272,000 input tokens at that tier.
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
  // Claude Sonnet 5 is a separate model from Sonnet 5.5: its cache hits are 0.1 times the input rate, not 0.05.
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
  // The base tier is a prompt of up to 100,000 tokens; the long tier is a prompt over that.
  ListPrice {
    model: "claude-haiku-5-5",
    input: 0.10,
    cache_read: 0.01,
    cache_write: Some(0.125),
    cache_write_1h: Some(0.20),
    output: 0.50,
    long_prompt: Some(LongPrompt {
      above: 100_000.0,
      input: 0.50,
      cache_read: 0.05,
      cache_write: Some(0.625),
      cache_write_1h: Some(1.00),
      output: 2.50,
    }),
    source_url: ANTHROPIC,
    read_on: READ_ON,
  },
  // Google's standard paid tier has one input rate. Flash's introductory price ends 2026-12-31; Argon and
  // Carbon's ends 2026-11-30. Context-cache storage is excluded, and no cache-write rate is published.
  ListPrice {
    model: "gemini-3.8-flash",
    input: 1.50,
    cache_read: 0.15,
    cache_write: None,
    cache_write_1h: None,
    output: 7.50,
    long_prompt: None,
    source_url: GOOGLE,
    read_on: READ_ON_UNCONFIRMED,
  },
  ListPrice {
    model: "gemini-4-argon",
    input: 4.00,
    cache_read: 0.20,
    cache_write: None,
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
    cache_write: None,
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
    cache_write: None,
    cache_write_1h: None,
    output: 7.50,
    long_prompt: None,
    source_url: GOOGLE,
    read_on: READ_ON,
  },
  // Neon's Standard paid tier, the one input rate the page gives it. Caching is implicit only, so cache reads are
  // priced at the cached-input rate, and no cache-write rate is published.
  ListPrice {
    model: "gemini-4-neon",
    input: 3.00,
    cache_read: 0.15,
    cache_write: None,
    cache_write_1h: None,
    output: 15.00,
    long_prompt: None,
    source_url: GOOGLE,
    read_on: READ_ON,
  },
  // DeepSeek's peak-hour rates, which the page gives as its standard rates. Off-peak rates are half these and are not
  // used.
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
  // The page gives no date. Its rates are the table's.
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
  // The 2026-12-10 read could not render this page's table, so its rates are the table's as last read on 2026-11-19.
  ListPrice {
    model: "kimi-k3.1-pro",
    input: 2.00,
    cache_read: 0.20,
    cache_write: Some(2.00),
    cache_write_1h: None,
    output: 10.00,
    long_prompt: None,
    source_url: KIMI,
    read_on: READ_ON_UNCONFIRMED,
  },
  // OpenAI's Standard rates. Each row's short rates apply to a prompt up to 272,000 input tokens; its long rates
  // apply to a longer prompt, per the page's long-context column. The Batch, Flex, Fast and Ultrafast rates are not
  // used.
  ListPrice {
    model: "gpt-6.2-astra",
    input: 8.00,
    cache_read: 0.40,
    cache_write: Some(10.00),
    cache_write_1h: None,
    output: 40.00,
    long_prompt: Some(openai_long_prompt(16.00, 0.80, None, 60.00)),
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
    long_prompt: Some(openai_long_prompt(4.00, 0.20, None, 15.00)),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-6-astra",
    input: 10.00,
    cache_read: 1.00,
    cache_write: None,
    cache_write_1h: None,
    output: 50.00,
    long_prompt: Some(openai_long_prompt(20.00, 2.00, None, 75.00)),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-6-luna",
    input: 0.10,
    cache_read: 0.01,
    cache_write: None,
    cache_write_1h: None,
    output: 0.50,
    long_prompt: Some(openai_long_prompt(0.20, 0.02, None, 0.75)),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-6-sol",
    input: 2.00,
    cache_read: 0.20,
    cache_write: None,
    cache_write_1h: None,
    output: 10.00,
    long_prompt: Some(openai_long_prompt(4.00, 0.40, None, 15.00)),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-6.1-sol",
    input: 2.00,
    cache_read: 0.10,
    cache_write: None,
    cache_write_1h: None,
    output: 10.00,
    long_prompt: Some(openai_long_prompt(4.00, 0.20, None, 15.00)),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  // OpenAI publishes 30-minute and 12-hour writes separately; the ledger merges them, so use the 30-minute rate.
  ListPrice {
    model: "gpt-6.1-terra",
    input: 1.00,
    cache_read: 0.05,
    cache_write: Some(1.25),
    cache_write_1h: None,
    output: 5.00,
    long_prompt: Some(openai_long_prompt(2.00, 0.10, None, 7.50)),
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
    long_prompt: Some(openai_long_prompt(10.00, 1.00, None, 45.00)),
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
    long_prompt: Some(openai_long_prompt(5.00, 0.50, None, 22.50)),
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
  // gpt-5.6-sol's standard rate is its base rate on the 2026-12-10 read; its 2026-11-19 promotion has ended.
  ListPrice {
    model: "gpt-5.6-sol",
    input: 5.00,
    cache_read: 0.50,
    cache_write: None,
    cache_write_1h: None,
    output: 30.00,
    long_prompt: Some(openai_long_prompt(10.00, 1.00, None, 45.00)),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-5.6-terra",
    input: 2.00,
    cache_read: 0.20,
    cache_write: None,
    cache_write_1h: None,
    output: 12.00,
    long_prompt: Some(openai_long_prompt(4.00, 0.40, None, 18.00)),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  ListPrice {
    model: "gpt-5.6-luna",
    input: 0.20,
    cache_read: 0.02,
    cache_write: None,
    cache_write_1h: None,
    output: 1.20,
    long_prompt: Some(openai_long_prompt(0.40, 0.04, None, 1.80)),
    source_url: OPENAI,
    read_on: READ_ON,
  },
  // SWE-2.1's list rate after its promotional periods. Devin publishes no cache-write rate for SWE-2.1.
  ListPrice {
    model: "swe-2-1",
    input: 2.00,
    cache_read: 0.20,
    cache_write: None,
    cache_write_1h: None,
    output: 10.00,
    long_prompt: None,
    source_url: DEVIN,
    read_on: READ_ON,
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
    read_on: READ_ON,
  },
  // Devin's rates after the SWE-2 Flash free period, which ends 2026-12-04 18:00 UTC. The three SWE-2 Flash variants
  // share them.
  ListPrice {
    model: "swe-2-flash-medium",
    input: 0.10,
    cache_read: 0.01,
    cache_write: Some(0.125),
    cache_write_1h: None,
    output: 0.50,
    long_prompt: None,
    source_url: DEVIN,
    read_on: READ_ON,
  },
];

/// The long-context tier of an OpenAI model at the page's `Long context` rates, with the threshold
/// `OPENAI_LONG_CONTEXT`.
const fn openai_long_prompt(input: f64, cache_read: f64, cache_write: Option<f64>, output: f64) -> LongPrompt {
  LongPrompt { above: OPENAI_LONG_CONTEXT, input, cache_read, cache_write, cache_write_1h: None, output }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn each_model_has_one_row() {
    let mut names: Vec<&str> = LIST_PRICES.iter().map(|price| price.model).collect();
    names.sort_unstable();
    let distinct = names.len();
    names.dedup();
    assert_eq!(names.len(), distinct, "a model name appears in two rows, so the lookup would shadow one of them");
  }

  #[test]
  fn ledger_aliases_resolve_to_their_published_model() {
    for (alias, model) in ALIASES {
      assert!(std::ptr::eq(lookup(alias).unwrap(), lookup(model).unwrap()), "{alias}");
    }
    assert!(lookup("gemini-4-argon-unknown").is_none());
  }

  #[test]
  fn new_list_prices_use_published_rates() {
    for (name, input, read, write, output) in [
      ("gpt-6.1-terra", 1.0, 0.05, Some(1.25), 5.0),
      ("swe-2-max", 3.0, 0.30, None, 15.0),
      ("swe-2-1-max", 2.0, 0.20, None, 10.0),
      ("gemini-4-argon-high", 4.0, 0.20, None, 20.0),
      ("gemini-4-neon-high", 3.0, 0.15, None, 15.0),
      ("gemini-3.8-flash-high", 1.5, 0.15, None, 7.5),
      ("gpt-6.2-astra", 8.0, 0.40, Some(10.0), 40.0),
      ("gpt-6.2-sol", 2.0, 0.10, Some(2.5), 10.0),
      ("gpt-6-sol", 2.0, 0.20, None, 10.0),
      ("gpt-5.6-terra", 2.0, 0.20, None, 12.0),
      ("gpt-5.6-luna", 0.2, 0.02, None, 1.2),
      ("claude-opus-5", 5.0, 0.50, Some(6.25), 25.0),
      ("gemini-4-neon", 3.0, 0.15, None, 15.0),
    ] {
      let price = lookup(name).unwrap();
      assert_eq!((price.input, price.cache_read, price.cache_write, price.output), (input, read, write, output));
    }
  }

  #[test]
  fn models_without_a_published_cache_read_rate_have_no_row() {
    assert!(lookup("gpt-5.5-pro").is_none());
    assert!(lookup("gpt-5.4-pro").is_none());
  }

  #[test]
  fn every_tiered_openai_model_names_its_long_context_rates() {
    for name in [
      "gpt-6.2-astra",
      "gpt-6.2-sol",
      "gpt-6-astra",
      "gpt-6-luna",
      "gpt-6-sol",
      "gpt-6.1-sol",
      "gpt-6.1-terra",
      "gpt-5.5",
      "gpt-5.4",
      "gpt-5.6-sol",
      "gpt-5.6-terra",
      "gpt-5.6-luna",
    ] {
      let tier = lookup(name).unwrap().long_prompt.as_ref().unwrap_or_else(|| panic!("{name} has no long tier"));
      assert_eq!(tier.above, 272_000.0, "{name}");
    }
  }

  #[test]
  fn a_prompt_of_exactly_the_threshold_pays_the_base_tier() {
    let haiku = lookup("claude-haiku-5-5").unwrap();
    assert!(!haiku.is_long_prompt(100_000.0));
    assert!(haiku.is_long_prompt(100_001.0));
    let at =
      |prompt: f64| CallTokens { input: prompt, cache_read: 0.0, cache_write: 0.0, cache_write_1h: 0.0, output: 0.0 };
    let base = haiku.call_usd(&at(100_000.0)).unwrap();
    assert_eq!(base, 100_000.0 * 0.10 / 1_000_000.0);
    let long = haiku.call_usd(&at(100_001.0)).unwrap();
    assert_eq!(long, 100_001.0 * 0.50 / 1_000_000.0);
  }

  #[test]
  fn a_call_writes_its_one_hour_part_at_the_one_hour_rate() {
    // The worked example of the usage plan: prompt 109,190 tokens, of which 9,840 are a 1-hour cache write.
    let haiku = lookup("claude-haiku-5-5").unwrap();
    let call =
      CallTokens { input: 2.0, cache_read: 99_348.0, cache_write: 9_840.0, cache_write_1h: 9_840.0, output: 1_115.0 };
    let usd = haiku.call_usd(&call).unwrap();
    assert!((usd - 0.0175959).abs() < 1e-12, "{usd}");
    let five_minute = CallTokens { cache_write_1h: 0.0, ..call };
    let usd = haiku.call_usd(&five_minute).unwrap();
    assert!((usd - 0.0139059).abs() < 1e-12, "{usd}");
  }

  #[test]
  fn the_base_tier_pays_the_base_rates_for_a_call_without_a_long_tier() {
    let mini = lookup("gpt-5.4-mini").unwrap();
    let call = CallTokens { input: 1_000_000.0, cache_read: 0.0, cache_write: 0.0, cache_write_1h: 0.0, output: 0.0 };
    assert_eq!(mini.call_usd(&call), Some(0.75));
  }

  #[test]
  fn claude_sonnet_5_cache_hits_pay_its_own_rate_not_sonnet_5_5s() {
    // Vendor page, read 2026-12-10: Claude Sonnet 5 cache hits $0.20 per million, Sonnet 5.5 $0.10.
    let sonnet_5 = lookup("claude-sonnet-5").unwrap();
    let sonnet_5_5 = lookup("claude-sonnet-5-5").unwrap();
    assert_eq!(sonnet_5.cache_read, 0.20);
    assert_eq!(sonnet_5_5.cache_read, 0.10);
    let hits = CallTokens { input: 0.0, cache_read: 1_000_000.0, cache_write: 0.0, cache_write_1h: 0.0, output: 0.0 };
    assert_eq!(sonnet_5.call_usd(&hits), Some(0.20));
    assert_eq!(sonnet_5_5.call_usd(&hits), Some(0.10));
  }

  #[test]
  fn an_openai_request_pays_the_long_tier_only_over_272000_prompt_tokens() {
    // Vendor page, read 2026-12-10: gpt-5.5 input $5 per million at up to 272K, $10 over 272K.
    let gpt_5_5 = lookup("gpt-5.5").unwrap();
    let at =
      |prompt: f64| CallTokens { input: prompt, cache_read: 0.0, cache_write: 0.0, cache_write_1h: 0.0, output: 0.0 };
    assert!(!gpt_5_5.is_long_prompt(272_000.0));
    assert!(gpt_5_5.is_long_prompt(272_001.0));
    assert_eq!(gpt_5_5.call_usd(&at(272_000.0)), Some(272_000.0 * 5.00 / 1_000_000.0));
    assert_eq!(gpt_5_5.call_usd(&at(272_001.0)), Some(272_001.0 * 10.00 / 1_000_000.0));
  }
}
