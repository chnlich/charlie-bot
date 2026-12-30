//! The Devin SWE-2 tiers price at their family's list rates under every effort spelling, and the effort spellings of
//! the tiers Devin's paid plans run free count as converted use.

use charliebot_core::list_price::{TokenCounts, is_converted, usd_of};

/// One call of a million tokens each of uncached input, cache read and output, with no cache write: the SWE-2 and
/// SWE-2.1 rows publish no cache-write rate.
const CALL: TokenCounts = TokenCounts {
  input: 1_000_000.0,
  cache_read: 1_000_000.0,
  cache_write: 0.0,
  cache_write_1h: 0.0,
  output: 1_000_000.0,
};

#[test]
fn the_devin_tiers_price_at_their_list_rates_under_every_effort_spelling() {
  for (family, usd) in [
    ("swe-2", 3.00 + 0.30 + 15.00),
    ("swe-2-1", 2.00 + 0.20 + 10.00),
    ("swe-2-flash", 0.10 + 0.01 + 0.50),
  ] {
    for suffix in ["", "-low", "-medium", "-high", "-xhigh", "-max"] {
      let model = format!("{family}{suffix}");
      let priced = usd_of(&model, CALL).expect("the table prices each Devin tier spelling");
      assert!((priced - usd).abs() < 1e-9, "{model} priced {priced}, expected {usd}");
    }
  }
}

#[test]
fn the_free_tiers_count_as_converted_and_bare_swe_2_stays_paid() {
  for family in ["swe-2", "swe-2-1", "swe-2-flash"] {
    for suffix in ["-low", "-medium", "-high", "-xhigh", "-max"] {
      let model = format!("{family}{suffix}");
      assert!(is_converted(&model), "{model}");
    }
  }
  assert!(!is_converted("swe-2") && !is_converted("swe-2-1") && !is_converted("swe-2-flash"));
}
