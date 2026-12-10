use charliebot_registry::usage::{CLAUDE_CODE_SOURCE, RecordKind, UsageRecord};

use super::{UsdWindow, window_usd};
use crate::count::Count;
use crate::ledger::UsageLedger;
use crate::page_rows::PageRow;
use crate::run_split::mark_keep_whole;
use crate::usd::price_row;

const LO: &str = "2026-01-01T00:00:00";
const HI: &str = "2027-01-01T00:00:00";
const TS: &str = "2026-01-10T08:00:00+00:00";
const HAIKU: &str = "claude-haiku-5-5";
const GPT: &str = "gpt-5.5";

fn call(record_id: &str, kind: RecordKind, model: &str, sessions: &[&str]) -> UsageRecord {
  UsageRecord {
    record_id: record_id.to_string(),
    kind,
    source: CLAUDE_CODE_SOURCE.to_string(),
    model: model.to_string(),
    account: "acct-a".to_string(),
    ts: TS.to_string(),
    in_fresh: 0,
    cache_write: 0,
    cache_write_1h: None,
    cache_read: 0,
    in_unsplit: 0,
    output: 0,
    sessions: sessions.iter().map(|session| (*session).to_string()).collect(),
  }
}

/// Haiku 5.5's list rates per million tokens: base tier 0.10 input and 0.50 output, long tier (above 100,000 prompt
/// tokens) 0.50 input and 2.50 output. Its 5-minute cache write is 0.125 and its 1-hour cache write 0.20 at the base
/// tier.
fn usd(tokens: &[(f64, f64)]) -> f64 {
  tokens.iter().map(|(count, rate)| count * rate).sum::<f64>() / 1_000_000.0
}

#[test]
fn a_call_at_the_threshold_pays_the_base_tier_and_one_token_more_pays_the_long_tier() {
  let mut ledger = UsageLedger::in_memory().unwrap();
  let at = UsageRecord { in_fresh: 100_000, output: 1_000, ..call("claude:at", RecordKind::Native, HAIKU, &["s-a"]) };
  let over = UsageRecord { in_fresh: 100_001, ..call("claude:over", RecordKind::Native, HAIKU, &["s-a"]) };
  ledger.record_file("host-a", "/logs/a.jsonl", "sig-a", &[at, over]).unwrap();
  let window = window_usd(ledger.conn(), LO, HI).unwrap();
  let haiku = &window[HAIKU];
  let expected = usd(&[(100_000.0, 0.10), (1_000.0, 0.50)]) + usd(&[(100_001.0, 0.50)]);
  assert!((haiku.usd - expected).abs() < 1e-12, "usd {} != {expected}", haiku.usd);
  assert!(!haiku.unpriced);
  assert_eq!(haiku.unknown_split.rows, 0);
}

#[test]
fn a_one_hour_split_prices_at_the_one_hour_rate_and_an_unknown_split_is_listed_at_the_five_minute_rate() {
  let mut ledger = UsageLedger::in_memory().unwrap();
  let known = UsageRecord {
    cache_write: 1_000,
    cache_write_1h: Some(400),
    ..call("claude:known", RecordKind::Native, HAIKU, &["s-a"])
  };
  let unknown = UsageRecord { cache_write: 1_000, ..call("claude:unknown", RecordKind::Native, HAIKU, &["s-a"]) };
  ledger.record_file("host-a", "/logs/a.jsonl", "sig-a", &[known, unknown]).unwrap();
  let window = window_usd(ledger.conn(), LO, HI).unwrap();
  let haiku = &window[HAIKU];
  assert!((haiku.usd - usd(&[(600.0, 0.125), (400.0, 0.20)])).abs() < 1e-12, "usd {}", haiku.usd);
  assert_eq!(haiku.unknown_split.rows, 1);
  assert!((haiku.unknown_split.usd - usd(&[(1_000.0, 0.125)])).abs() < 1e-12);
  assert!(!haiku.unpriced);
}

#[test]
fn a_whole_claude_run_prices_at_base_a_kept_run_is_listed_and_an_openai_whole_run_is_listed_apart() {
  let mut ledger = UsageLedger::in_memory().unwrap();
  let priced =
    UsageRecord { in_fresh: 1_000, output: 100, ..call("run:r-priced", RecordKind::Fallback, HAIKU, &["s-b"]) };
  let kept = UsageRecord { in_fresh: 2_000, ..call("run:r-kept", RecordKind::Fallback, HAIKU, &["s-c"]) };
  let openai = UsageRecord { in_fresh: 1_000, output: 100, ..call("run:r-gpt", RecordKind::Fallback, GPT, &["s-d"]) };
  ledger.record_file("host-a", "/logs/a.jsonl", "sig-a", &[priced, kept, openai]).unwrap();
  mark_keep_whole(&ledger, &["r-kept".to_string()]).unwrap();
  let window = window_usd(ledger.conn(), LO, HI).unwrap();

  let haiku = &window[HAIKU];
  assert!((haiku.usd - usd(&[(1_000.0, 0.10), (100.0, 0.50)])).abs() < 1e-12, "usd {}", haiku.usd);
  assert_eq!((haiku.kept_whole.rows, haiku.tiered_whole.rows), (1, 0));
  assert!((haiku.kept_whole.usd - usd(&[(2_000.0, 0.10)])).abs() < 1e-12);
  assert!(!haiku.unpriced);

  let gpt = &window[GPT];
  assert_eq!(gpt.usd, 0.0);
  assert_eq!((gpt.tiered_whole.rows, gpt.kept_whole.rows), (1, 0));
  assert!((gpt.tiered_whole.usd - usd(&[(1_000.0, 5.0), (100.0, 30.0)])).abs() < 1e-12);
}

#[test]
fn a_call_in_a_category_without_a_published_rate_marks_its_model_unpriced() {
  let mut ledger = UsageLedger::in_memory().unwrap();
  let cached =
    UsageRecord { in_fresh: 10, cache_write: 500, ..call("thread:cached", RecordKind::Fallback, GPT, &["s-e"]) };
  ledger.record_file("host-a", "/logs/a.jsonl", "sig-a", &[cached]).unwrap();
  let window = window_usd(ledger.conn(), LO, HI).unwrap();
  assert!(window[GPT].unpriced);
}

/// A row of a per-call model that the window holds no bucket for has no figure the page may show as zero: the row's
/// aggregate and its rows disagree, so the page fails.
#[test]
fn a_per_call_row_without_a_window_bucket_fails_the_page_rather_than_pricing_at_zero() {
  let row = PageRow {
    model: HAIKU.to_string(),
    calls: 1,
    in_fresh: Count::Int(1),
    cache_write: Count::Int(0),
    cache_read: Count::Int(0),
    in_unsplit: Count::Int(0),
    output: Count::Int(1),
    total: Count::Int(2),
    fallback_output: Count::Int(0),
    accounts: Vec::new(),
    segments: Vec::new(),
    window: String::new(),
  };
  let Err(error) = price_row(&row, &UsdWindow::new()) else {
    panic!("a per-call row without a window bucket priced");
  };
  assert!(format!("{error:#}").contains("no per-call bucket"), "{error:#}");
}
