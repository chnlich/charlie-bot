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
fn claude_5_6_models_have_their_published_rates() {
  for (model, input, cache_read, cache_write, cache_write_1h, output) in [
    ("claude-opus-5-6", 4.00, 0.20, Some(5.00), Some(8.00), 20.00),
    ("claude-sonnet-5-6", 2.00, 0.10, Some(2.50), Some(4.00), 10.00),
  ] {
    let price = lookup(model).unwrap();
    assert_eq!(
      (price.input, price.cache_read, price.cache_write, price.cache_write_1h, price.output),
      (input, cache_read, cache_write, cache_write_1h, output)
    );
    assert!(price.long_prompt.is_none());
  }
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
fn the_rows_read_on_2026_12_30_hold_their_pages_rates() {
  for (name, input, read, write, write_1h, output) in [
    ("swe-2-flash", 0.10, 0.01, Some(0.125), None, 0.50),
    ("swe-2-1", 2.00, 0.20, None, None, 10.00),
    ("swe-2", 3.00, 0.30, None, None, 15.00),
    ("gemini-helium", 1.50, 0.075, None, None, 7.50),
    ("claude-opus-4-7", 5.00, 0.50, Some(6.25), Some(10.00), 25.00),
    ("mimo-v2.6-flash", 0.14, 0.0028, None, None, 0.28),
    ("qwen3.8-flash", 0.15, 0.016, Some(0.20), None, 0.47),
    ("longcat-2.5-preview-free", 0.30, 0.006, None, None, 1.20),
    ("space-bunny-free", 0.15, 0.015, None, None, 0.60),
    ("agy-antigravity", 1.50, 0.15, None, None, 7.50),
  ] {
    let price = lookup(name).expect("the table prices the row");
    assert_eq!(price.model, name, "{name} resolves to its own row");
    assert_eq!(
      (price.input, price.cache_read, price.cache_write, price.cache_write_1h, price.output),
      (input, read, write, write_1h, output),
      "{name}"
    );
    assert_eq!(price.read_on, "2026-12-30", "{name}");
  }
}

#[test]
fn an_effort_suffix_finds_the_base_rows_and_only_a_whole_suffix() {
  // Each priced base finds its row through one trailing effort suffix, by the same pointer.
  for (spelling, base) in [
    ("claude-opus-5-5-high", "claude-opus-5-5"),
    ("claude-opus-5-5-medium", "claude-opus-5-5"),
    ("gemini-4-neon-low", "gemini-4-neon"),
    ("gemini-4-neon-medium", "gemini-4-neon"),
    ("gemini-helium-high", "gemini-helium"),
    ("swe-2-max", "swe-2"),
    ("swe-2-1-xhigh", "swe-2-1"),
    ("swe-2-flash-max", "swe-2-flash"),
    // An alias still wins over the suffix rule.
    ("deepseek-v4-1-flash-1017-max", "deepseek-flash"),
  ] {
    assert!(std::ptr::eq(lookup(spelling).unwrap(), lookup(base).unwrap()), "{spelling}");
  }
  // A new version finds no row, and a suffix that is not a whole dash segment is not an effort suffix.
  for name in ["gemini-5-neon-high", "swe-3-max", "gemini-4-neonhigh", "swe-2-maximal"] {
    assert!(lookup(name).is_none(), "{name}");
  }
}

#[test]
fn every_ledger_spelling_has_a_row_and_prices_a_call() {
  // The spellings the usage ledger records, each with a row whose input, cache-read and output rates are above zero
  // and a USD figure for a call of a million tokens each of uncached input, cache read and output.
  let call = tokens(1_000_000.0, 1_000_000.0, 0.0, 0.0, 1_000_000.0);
  for name in [
    "swe-2-flash-max",
    "swe-2-1-max",
    "swe-2-max",
    "gemini-helium-medium",
    "gemini-helium-high",
    "claude-opus-4-7",
    "claude-opus-5-5-medium",
    "claude-opus-5-5-high",
    "gemini-4-neon-low",
    "Kimi-K3 (lab-demo-01)",
    "agy-antigravity",
    "space-bunny-free",
    "longcat-2.5-preview-free",
    "mimo-v2.6-flash",
    "qwen3.8-flash",
  ] {
    let price = lookup(name).unwrap_or_else(|| panic!("{name} has a row"));
    for rate in [price.input, price.cache_read, price.output] {
      assert!(rate.is_finite() && rate > 0.0, "{name} rate {rate}");
    }
    assert!(usd_of(name, call).is_ok(), "{name} prices the call");
  }
}

#[test]
fn no_row_has_a_zero_input_cache_read_or_output_rate() {
  for price in LIST_PRICES {
    for (field, rate) in
      [("input", price.input), ("cache read", price.cache_read), ("output", price.output)]
    {
      assert!(rate.is_finite() && rate > 0.0, "{} {field} rate {rate}", price.model);
    }
  }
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
    ("claude-opus-5-6", 4.0, 0.20, Some(5.0), 20.0),
    ("claude-sonnet-5-6", 2.0, 0.10, Some(2.5), 10.0),
  ] {
    let price = lookup(name).unwrap();
    assert_eq!(
      (price.input, price.cache_read, price.cache_write, price.output),
      (input, read, write, output)
    );
  }
}

#[test]
fn each_model_priced_from_its_public_page_costs_its_published_rates() {
  // One call of a million tokens each of uncached input, cache read and output.
  let call = tokens(1e6, 1e6, 0.0, 0.0, 1e6);
  for (names, usd) in [
    (
      &["Kimi-K3", "moonshotai/Kimi-K3", "Kimi-K3 (some-provider)", "KIMI-K3"][..],
      3.00 + 0.30 + 15.00,
    ),
    (&["glm-5.2", "GLM-5.2-NVFP4"][..], 1.40 + 0.26 + 4.40),
    (&["deepseek-v4-flash-0731", "DeepSeek-V4-Flash-0731"][..], 0.14 + 0.0028 + 0.28),
    (&["glm-5.3-flash", "zai-org/GLM-5.3-Flash", "glm-5.3-flash-free"][..], 0.15 + 0.03 + 0.50),
    (&["deepseek-flash", "deepseek-v4.1-flash-free"][..], 0.30 + 0.006 + 1.20),
  ] {
    for name in names {
      close(usd_of(name, call).unwrap(), usd);
    }
  }
  assert!(lookup("litellm/GLM-latest").is_none());
}

#[test]
fn the_ledger_spelling_decides_which_use_is_converted() {
  assert!(is_converted("GLM-5.3-Flash") && is_converted("moonshotai/Kimi-K3"));
  assert!(is_converted("glm-5.3-flash-free"));
  assert!(!is_converted("glm-5.3-flash") && !is_converted("kimi-k3"));
  // The provider suffix does not hide self-hosted weights.
  assert!(is_converted("Kimi-K3 (lab-demo-01)"));
  // Every effort spelling of the Devin tiers that the paid plans run free counts as converted; bare `swe-2` stays
  // paid.
  for base in ["swe-2", "swe-2-1", "swe-2-flash"] {
    for suffix in ["low", "medium", "high", "xhigh", "max"] {
      let spelling = format!("{base}-{suffix}");
      assert!(is_converted(&spelling), "{spelling}");
    }
  }
  assert!(!is_converted("swe-2"));
}
