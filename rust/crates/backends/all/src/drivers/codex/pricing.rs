//! Codex token cost in USD, priced from the shared API list-price table in `charliebot_core::list_price`.

use charliebot_core::list_price::{self, PriceError, TokenCounts};
use serde_json::{Map, Value};

use super::usage_fields;

/// The cost of one usage object of `model`. A model the table cannot price is an error that names the model.
pub fn calculate_codex_usage_cost_usd(
  model: &str,
  usage: &Map<String, Value>,
) -> anyhow::Result<f64> {
  let input = number(usage, usage_fields::INPUT_TOKENS)?;
  let cached = number(usage, usage_fields::CACHED_INPUT_TOKENS)?;
  let output = number(usage, usage_fields::OUTPUT_TOKENS)?;
  Ok(cost_usd(model, input, cached, output)?)
}

/// The cost of one request's token counts. `input` includes the cached tokens, so the uncached part is `input - cached`.
/// Codex has no cache-write tokens.
pub fn cost_usd(model: &str, input: f64, cached: f64, output: f64) -> Result<f64, PriceError> {
  list_price::usd_of(
    model,
    TokenCounts {
      input: input - cached,
      cache_read: cached,
      cache_write: 0.0,
      cache_write_1h: 0.0,
      output,
    },
  )
}

fn number(usage: &Map<String, Value>, key: &str) -> anyhow::Result<f64> {
  match usage.get(key) {
    None => Ok(0.0),
    Some(Value::Number(number)) => number
      .as_f64()
      .ok_or_else(|| anyhow::anyhow!("codex usage {key} must be a number, got {number}")),
    Some(other) => anyhow::bail!("codex usage {key} must be a number, got {other}"),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn cached_input_is_billed_at_the_cached_rate() {
    let usage = json!({"input_tokens": 1000, "cached_input_tokens": 400, "output_tokens": 20});
    let cost = calculate_codex_usage_cost_usd("gpt-5.5", usage.as_object().unwrap()).unwrap();
    assert!((cost - 0.0038).abs() < 1e-12);
  }

  #[test]
  fn a_request_over_272000_input_tokens_pays_the_long_tier() {
    // gpt-6.2-astra: 400,000 cached and 600,000 uncached input tokens at the long tier's $16 and $0.80, and 1,000,000
    // output tokens at its $60.
    let usage =
      json!({"input_tokens": 1000000, "cached_input_tokens": 400000, "output_tokens": 1000000});
    let astra =
      calculate_codex_usage_cost_usd("gpt-6.2-astra", usage.as_object().unwrap()).unwrap();
    assert!((astra - (600000.0 * 16.0 + 400000.0 * 0.80 + 1000000.0 * 60.0) / 1e6).abs() < 1e-9);
  }

  #[test]
  fn gpt_6_3_astra_prices_both_context_tiers_by_request_prompt() {
    // Standard: $8 input, $0.40 cached, $40 output. Long tier over 272,000 input tokens: $16, $0.80, $60.
    // Short request: 150,000 uncached at $8 = $1.20, 50,000 cached at $0.40 = $0.02, 1,000,000 output at $40 = $40.00.
    let short =
      json!({"input_tokens": 200000, "cached_input_tokens": 50000, "output_tokens": 1000000});
    let cost = calculate_codex_usage_cost_usd("gpt-6.3-astra", short.as_object().unwrap()).unwrap();
    assert!((cost - 41.22).abs() < 1e-9, "{cost}");
    // Long request: 300,000 uncached at $16 = $4.80, 100,000 cached at $0.80 = $0.08, 1,000,000 output at $60 = $60.00.
    let long =
      json!({"input_tokens": 400000, "cached_input_tokens": 100000, "output_tokens": 1000000});
    let cost = calculate_codex_usage_cost_usd("gpt-6.3-astra", long.as_object().unwrap()).unwrap();
    assert!((cost - 64.88).abs() < 1e-9, "{cost}");
  }

  #[test]
  fn a_request_at_or_under_272000_input_tokens_pays_the_base_rate() {
    let usage = json!({"input_tokens": 272000, "cached_input_tokens": 0, "output_tokens": 1000000});
    let sol = calculate_codex_usage_cost_usd("gpt-6.2-sol", usage.as_object().unwrap()).unwrap();
    assert!((sol - (272000.0 * 2.00 + 1000000.0 * 10.00) / 1e6).abs() < 1e-9);
  }

  #[test]
  fn codex_auto_review_is_priced() {
    assert!(cost_usd("codex-auto-review", 1000.0, 0.0, 10.0).is_ok());
  }

  #[test]
  fn an_unpriced_model_is_an_error_naming_the_model() {
    let error = cost_usd("gpt-unknown", 1.0, 0.0, 0.0).unwrap_err();
    assert_eq!(error, PriceError::NoRow { model: "gpt-unknown".to_string() });
    assert!(cost_usd("GPT-5.5", 1.0, 0.0, 0.0).is_ok());
  }
}
