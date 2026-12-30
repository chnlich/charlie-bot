//! The arithmetic that prices token counts at a [`ListPrice`] row: the base rates, the long-prompt tier and the charge
//! of each token category.

use super::{ListPrice, PriceError, TokenCounts};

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
  /// `tokens` at these rates, in millionths of a USD: input, cache read, output, five-minute and one-hour cache write.
  /// A category the request uses with no rate is an error naming `model`.
  fn charges(self, model: &str, tokens: &TokenCounts) -> Result<[f64; 5], PriceError> {
    let write_5m = tokens.cache_write - tokens.cache_write_1h;
    Ok([
      tokens.input * self.input,
      tokens.cache_read * self.cache_read,
      tokens.output * self.output,
      charge(model, "cache write", write_5m, self.cache_write)?,
      charge(model, "one-hour cache write", tokens.cache_write_1h, self.cache_write_1h)?,
    ])
  }

  fn usd(self, model: &str, tokens: &TokenCounts) -> Result<f64, PriceError> {
    Ok(self.charges(model, tokens)?.iter().sum::<f64>() / 1_000_000.0)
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
    self.request_rates(&tokens).usd(self.model, &tokens)
  }

  /// The USD of `tokens` by kind: input, cache read, cache write and output. A `whole` run row takes the rates of
  /// [`Self::base_usd`], and one request those of [`Self::usd`].
  pub fn usd_by_kind(&self, tokens: TokenCounts, whole: bool) -> Result<[f64; 4], PriceError> {
    let rates = if whole { self.base() } else { self.request_rates(&tokens) };
    let [input, cache_read, output, write_5m, write_1h] = rates.charges(self.model, &tokens)?;
    Ok([input, cache_read, write_5m + write_1h, output].map(|charge| charge / 1_000_000.0))
  }

  fn request_rates(&self, tokens: &TokenCounts) -> Rates {
    let prompt = tokens.input + tokens.cache_read + tokens.cache_write;
    match &self.long_prompt {
      Some(tier) if prompt > tier.above_tokens => Rates {
        input: tier.input,
        cache_read: tier.cache_read,
        cache_write: tier.cache_write,
        cache_write_1h: tier.cache_write_1h,
        output: tier.output,
      },
      _ => self.base(),
    }
  }
}
