//! The Devin SWE-2 tiers that Devin's Teams catalog marks `Free` price to $0, under their own spellings.

use charliebot_core::list_price::{TokenCounts, usd_of};

#[test]
fn the_free_devin_tiers_and_their_aliases_price_to_zero() {
  let every_kind = TokenCounts {
    input: 1_000_000.0,
    cache_read: 1_000_000.0,
    cache_write: 1_000_000.0,
    cache_write_1h: 0.0,
    output: 1_000_000.0,
  };
  for model in [
    "swe-2-1",
    "swe-2-1-medium",
    "swe-2-1-low",
    "swe-2-1-high",
    "swe-2-1-xhigh",
    "swe-2-1-max",
    "swe-2-high",
    "swe-2-medium",
    "swe-2-max",
    "swe-2-flash-medium",
    "swe-2-flash-high",
    "swe-2-flash-max",
  ] {
    let usd = usd_of(model, every_kind).expect("the table prices each free Devin tier");
    assert!(usd.abs() < 1e-9, "{model} priced {usd}, expected 0");
  }
}
