//! The list-price USD of the usage ledger's counted rows, priced one request at a time. A per-call row (a Claude
//! transcript row, a thread result, a Codex request, a `call:` row of a split run) is one request, so a long-prompt tier
//! applies to its own prompt, and each cache write costs the rate of its own duration. A whole row holds several
//! requests: a charlie-bot `run:` row or a `thread:` row. Its requests are not priced one by one, so it takes the base
//! rate. Three kinds of row are listed apart from the total, with their count and USD: a whole row of an OpenAI tiered
//! model, a run that `--keep-whole` keeps whole, and a per-call Claude row whose 1-hour split the ledger does not hold
//! (it is listed at the five-minute rate). A fourth kind is a row of a model with no list price: it is listed by model
//! name with its row count, and its USD cell reads that no price exists. An ACP run record carries one cache-write total
//! with no duration, so its cache writes are priced at the five-minute rate. A page figure is a sum over rows, so the
//! windows are priced here, row by row, and not from the tokens a group sums to.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Context;
use charliebot_core::list_price::{self, PriceError, TokenCounts};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::calendar::Week;
use crate::curves::{Builder, Cost, CurveRow};
use crate::price_chunks::{self, CountedRow};
use crate::record_id::{self, RUN_PREFIX};
use crate::sql::{self, KEEP_WHOLE_PREFIX};

/// The event a model with no list price is logged under, once per page build.
const NO_LIST_PRICE_EVENT: &str = "usage_model_without_list_price";

/// One account's list-price figure in one window: the sum over its requests, or the first request's error.
pub(crate) type UsdFigure = Result<f64, PriceError>;

/// Rows kept out of a window's total: how many, and their USD at the rate that prices them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Listed {
  pub rows: i64,
  pub usd: f64,
}

impl Listed {
  fn add(&mut self, rows: i64, usd: f64) {
    self.rows += rows;
    self.usd += usd;
  }

  pub(crate) fn absorb(&mut self, other: Listed) {
    self.add(other.rows, other.usd);
  }
}

/// Why a row is listed apart from its window's total.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
  /// A per-call Claude row whose 1-hour split the ledger does not hold.
  UnknownSplit,
  /// A whole row of an OpenAI tiered model.
  TieredWhole,
  /// A run that `--keep-whole` keeps whole.
  KeptWhole,
}

/// The rows one window keeps out of its total, by why, and the rows of each model with no list price.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Unlisted {
  pub unknown_split: Listed,
  pub tiered_whole: Listed,
  pub kept_whole: Listed,
  /// The rows of each model the table has no list price for, by model name. These rows have no USD figure.
  pub no_price: BTreeMap<String, i64>,
}

impl Unlisted {
  /// The rows of every kind, for the page's not-counted line. The rows of a model with no list price count here, and
  /// add no USD.
  pub(crate) fn total(&self) -> Listed {
    let mut total = Listed::default();
    total.absorb(self.unknown_split);
    total.absorb(self.tiered_whole);
    total.absorb(self.kept_whole);
    total.rows += self.no_price.values().sum::<i64>();
    total
  }

  fn add_no_price(&mut self, model: &str) {
    *self.no_price.entry(model.to_string()).or_default() += 1;
  }

  fn add(&mut self, why: Why, usd: f64) {
    let listed = match why {
      Why::UnknownSplit => &mut self.unknown_split,
      Why::TieredWhole => &mut self.tiered_whole,
      Why::KeptWhole => &mut self.kept_whole,
    };
    listed.add(1, usd);
  }
}

/// The figures of one window, keyed by source, then model, then account, and the rows listed apart from its total.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct UsdMap {
  adjustments: HashMap<(String, String, String), (i64, i64)>,
  models: HashMap<String, HashMap<String, HashMap<String, UsdFigure>>>,
  pub(crate) unlisted: Unlisted,
}

impl UsdMap {
  /// Removes and returns what the whole-run rows of `source`, `model` and `account` add to the row count: the extra
  /// calls, and the runs with no call count.
  pub(crate) fn take_call_adjustment(
    &mut self,
    source: &str,
    model: &str,
    account: &str,
  ) -> Option<(i64, i64)> {
    self.adjustments.remove(&(source.to_string(), model.to_string(), account.to_string()))
  }

  /// The figure of `source`, `model` and `account` in this window, or `None` when the window holds no row of them.
  pub(crate) fn figure(&self, source: &str, model: &str, account: &str) -> Option<&UsdFigure> {
    self.models.get(source)?.get(model)?.get(account)
  }

  /// Every figure of the window, as (source, model, account, figure).
  pub(crate) fn figures(&self) -> impl Iterator<Item = (&str, &str, &str, &UsdFigure)> {
    self.models.iter().flat_map(|(source, models)| {
      models.iter().flat_map(move |(model, accounts)| {
        accounts
          .iter()
          .map(move |(account, figure)| (source.as_str(), model.as_str(), account.as_str(), figure))
      })
    })
  }

  /// The slot of `source`, `model` and `account`, created at zero dollars when it is new.
  pub(crate) fn slot(&mut self, source: &str, model: &str, account: &str) -> &mut UsdFigure {
    if !self.models.contains_key(source) {
      self.models.insert(source.to_string(), HashMap::new());
    }
    let models = self.models.get_mut(source).expect("the source was inserted above");
    if !models.contains_key(model) {
      models.insert(model.to_string(), HashMap::new());
    }
    let accounts = models.get_mut(model).expect("the model was inserted above");
    if !accounts.contains_key(account) {
      accounts.insert(account.to_string(), Ok(0.0));
    }
    accounts.get_mut(account).expect("the account was inserted above")
  }

  /// Adds one request's figure to a slot. The first error of a slot stays, and a later request adds nothing to it.
  pub(crate) fn add(slot: &mut UsdFigure, request: &UsdFigure) {
    match (&mut *slot, request) {
      (Ok(sum), Ok(usd)) => *sum += usd,
      (Ok(_), Err(error)) => *slot = Err(error.clone()),
      (Err(_), _) => {}
    }
  }
}

/// The figures of the page's windows: all time, the last calendar week, the week before it, and this week to date.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct WindowUsd {
  pub all: UsdMap,
  pub week: UsdMap,
  pub previous: UsdMap,
  pub to_date: UsdMap,
}

/// One window's UTC bounds as stamps: a row counts when `lo <= ts < hi`, and a missing bound is open.
struct Bounds {
  lo: Option<String>,
  hi: Option<String>,
}

impl Bounds {
  fn holds(&self, ts: &str) -> bool {
    self.lo.as_deref().is_none_or(|lo| ts >= lo) && self.hi.as_deref().is_none_or(|hi| ts < hi)
  }

  fn of_week(week: &Week) -> Bounds {
    Bounds { lo: Some(Week::utc_text(week.start)), hi: Some(Week::utc_text(week.end)) }
  }
}

impl CountedRow {
  fn is_whole(&self) -> bool {
    record_id::is_whole(&self.record_id)
  }

  fn feed(&self, curves: &mut Builder, placed: &Placed) {
    let cost = match placed {
      Placed::Total(Ok(usd)) => Cost::Usd(*usd),
      Placed::Listed(_, usd) | Placed::Unsplit(Ok(usd)) => Cost::Listed(*usd),
      Placed::Total(Err(error)) | Placed::Unsplit(Err(error)) => match error {
        PriceError::NoRate { category, .. } => Cost::NoRate(category),
        PriceError::NoRow { .. } => Cost::NoPrice,
      },
      Placed::Unpriced => Cost::NoPrice,
    };
    let row = CurveRow {
      record_id: &self.record_id,
      model: &self.model,
      ts: &self.ts,
      tokens: self.in_fresh + self.cache_write + self.cache_read + self.in_unsplit + self.output,
      output: self.output,
    };
    curves.add(&row, &cost);
  }

  /// The row's tokens. An unknown 1-hour split reads as zero here; `place` decides whether that is listed.
  fn tokens(&self) -> TokenCounts {
    TokenCounts {
      input: self.in_fresh as f64,
      cache_write: self.cache_write as f64,
      cache_write_1h: self.cache_write_1h.unwrap_or(0) as f64,
      cache_read: self.cache_read as f64,
      output: self.output as f64,
    }
  }
}

/// Where a counted row's figure goes: into the window's total at its request's figure, or listed apart from it.
enum Placed {
  Total(UsdFigure),
  Listed(Why, f64),
  /// A row whose input is not split: zero in the window's total, and on the charts its lowest price that fits.
  Unsplit(UsdFigure),
  /// A row of a model with no list price: no USD, and listed by model name.
  Unpriced,
}

/// Places one counted row. A row of a model with no list price is `Unpriced`, whatever its input. A row whose input is
/// unsplit is `Unsplit`, with that input priced at the cache-read rate, the lowest that fits. A listed row whose rate is missing is an error, so the page never shows a partial figure.
fn place(row: &CountedRow, kept: &HashSet<String>) -> Placed {
  let Some(price) = list_price::lookup(&row.model) else {
    return Placed::Unpriced;
  };
  let mut tokens = row.tokens();
  if row.in_unsplit > 0 {
    tokens.cache_read += row.in_unsplit as f64;
    let usd = if row.is_whole() { price.base_usd(tokens) } else { price.usd(tokens) };
    return Placed::Unsplit(usd);
  }
  let claude = price.cache_write_1h.is_some();
  // An unknown split is listed whether the row is whole or per call; `tokens` already reads it as zero.
  let unknown_split = claude && row.cache_write > 0 && row.cache_write_1h.is_none();
  if row.is_whole() {
    let base = price.base_usd(tokens);
    if kept.contains(&row.record_id) {
      return listed(Why::KeptWhole, base);
    }
    if unknown_split {
      return listed(Why::UnknownSplit, base);
    }
    if price.long_prompt.is_some() && !claude {
      return listed(Why::TieredWhole, base);
    }
    return Placed::Total(base);
  }
  if unknown_split {
    return listed(Why::UnknownSplit, price.usd(tokens));
  }
  Placed::Total(price.usd(tokens))
}

fn listed(why: Why, usd: UsdFigure) -> Placed {
  match usd {
    Ok(usd) => Placed::Listed(why, usd),
    Err(error) => Placed::Total(Err(error)),
  }
}

/// The records of runs that `--keep-whole` keeps whole, under their `run:` record ids.
fn kept_whole_records(conn: &Connection) -> anyhow::Result<HashSet<String>> {
  let mut statement = conn.prepare("SELECT key FROM ledger_meta WHERE key LIKE 'keep_whole:%'")?;
  let keys = statement.query_map([], |row| row.get::<_, String>(0))?;
  let mut kept = HashSet::new();
  for key in keys {
    let key = key?;
    let run = key
      .strip_prefix(KEEP_WHOLE_PREFIX)
      .with_context(|| format!("ledger key {key:?} lacks the keep-whole prefix"))?;
    kept.insert(format!("{RUN_PREFIX}{run}"));
  }
  Ok(kept)
}

/// Prices every counted row once, adds each row's figure to the windows it falls in, and feeds the row to the curves.
/// Returns the figures and the number of rows priced.
pub(crate) fn price_page(
  conn: &Connection,
  week: &Week,
  previous: &Week,
  to_date: &Week,
  mut curves: Option<&mut Builder>,
) -> anyhow::Result<(WindowUsd, u64)> {
  let windows = [
    Bounds { lo: None, hi: None },
    Bounds::of_week(week),
    Bounds::of_week(previous),
    Bounds { lo: Some(Week::utc_text(to_date.start)), hi: Some(Week::utc_text(to_date.end)) },
  ];
  let kept = kept_whole_records(conn)?;
  let mut maps = [UsdMap::default(), UsdMap::default(), UsdMap::default(), UsdMap::default()];
  let mut unpriced_models = BTreeSet::new();
  if let Some(curves) = curves.as_deref_mut()
    && let Some(first) =
      conn.query_row(&sql::first_capture_sql(), [], |row| row.get::<_, String>(0)).optional()?
  {
    curves.captured_at(&first);
  }
  let mut priced = 0;
  price_chunks::for_each(conn, |counted| {
    priced += 1;
    let placed = place(counted, &kept);
    if let Some(curves) = curves.as_deref_mut() {
      counted.feed(curves, &placed);
    }
    if matches!(placed, Placed::Unpriced) {
      unpriced_models.insert(counted.model.clone());
    }
    for (bounds, map) in windows.iter().zip(maps.iter_mut()) {
      if !bounds.holds(&counted.ts) {
        continue;
      }
      if !counted.record_id.is_empty() {
        let key = (counted.source.clone(), counted.model.clone(), counted.account.clone());
        let (extra, unknown) = map.adjustments.entry(key).or_default();
        match counted.calls {
          Some(n) => *extra += n - 1,
          None => *unknown += 1,
        }
      }
      match &placed {
        Placed::Total(request) => {
          UsdMap::add(map.slot(&counted.source, &counted.model, &counted.account), request);
        }
        Placed::Unsplit(_) => {
          UsdMap::add(map.slot(&counted.source, &counted.model, &counted.account), &Ok(0.0));
        }
        Placed::Listed(why, usd) => {
          // The group exists in the window at zero, so its row reads a figure while the listed rows stay apart.
          map.slot(&counted.source, &counted.model, &counted.account);
          map.unlisted.add(*why, *usd);
        }
        Placed::Unpriced => {
          // The group's cell reads that no price exists, and the model is listed apart with its rows.
          let no_price = PriceError::NoRow { model: counted.model.clone() };
          UsdMap::add(map.slot(&counted.source, &counted.model, &counted.account), &Err(no_price));
          map.unlisted.add_no_price(&counted.model);
        }
      }
    }
  })?;
  for model in &unpriced_models {
    tracing::warn!(model = %model, "{}", NO_LIST_PRICE_EVENT);
  }
  let [all, week, previous, to_date] = maps;
  Ok((WindowUsd { all, week, previous, to_date }, priced))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::curves::Curves;
  use crate::first_screen::compact_usd;
  use serde_json::Value;

  fn error(model: &str) -> UsdFigure {
    Err(PriceError::NoRow { model: model.to_string() })
  }

  fn row(record_id: &str, model: &str) -> CountedRow {
    CountedRow {
      calls: None,
      record_id: record_id.to_string(),
      source: "Claude Code".to_string(),
      model: model.to_string(),
      account: "main".to_string(),
      ts: "2026-11-30T12:00:00".to_string(),
      in_fresh: 0,
      cache_write: 0,
      cache_write_1h: Some(0),
      cache_read: 0,
      in_unsplit: 0,
      output: 0,
    }
  }

  /// Haiku 5.5's list rates per million tokens: base 0.10 input and 0.50 output, long tier (prompt over 100,000 tokens)
  /// 0.50 input and 2.50 output. Its 5-minute cache write is 0.125 and its 1-hour one 0.20 at the base tier.
  fn priced(placed: Placed) -> Result<(), String> {
    match placed {
      Placed::Total(Ok(_)) => Ok(()),
      Placed::Total(Err(error)) => Err(error.to_string()),
      Placed::Listed(why, _) => Err(format!("listed as {why:?}")),
      Placed::Unsplit(_) => Err("placed as unsplit".to_string()),
      Placed::Unpriced => Err("listed as unpriced".to_string()),
    }
  }

  fn total_usd(placed: Placed) -> f64 {
    match placed {
      Placed::Total(Ok(usd)) => usd,
      Placed::Total(Err(error)) => panic!("expected a figure, got {error}"),
      Placed::Listed(why, _) => panic!("expected a total, got {why:?}"),
      Placed::Unsplit(_) => panic!("expected a total, got an unsplit row"),
      Placed::Unpriced => panic!("expected a total, got an unpriced row"),
    }
  }

  #[test]
  fn a_failed_request_fails_its_slot_and_a_later_request_does_not_mend_it() {
    let mut slot: UsdFigure = Ok(0.0);
    UsdMap::add(&mut slot, &Ok(1.5));
    UsdMap::add(&mut slot, &error("model-a"));
    UsdMap::add(&mut slot, &Ok(2.0));
    assert_eq!(slot, error("model-a"));
  }

  #[test]
  fn requests_of_one_account_sum_and_other_accounts_stay_apart() {
    let mut map = UsdMap::default();
    UsdMap::add(map.slot("Claude Code", "claude-opus-5-5", "main"), &Ok(1.0));
    UsdMap::add(map.slot("Claude Code", "claude-opus-5-5", "main"), &Ok(2.0));
    UsdMap::add(map.slot("Claude Code", "claude-opus-5-5", "other"), &Ok(4.0));
    assert_eq!(map.figure("Claude Code", "claude-opus-5-5", "main"), Some(&Ok(3.0)));
    assert_eq!(map.figure("Claude Code", "claude-opus-5-5", "other"), Some(&Ok(4.0)));
    assert_eq!(map.figure("Claude Code", "claude-opus-5-5", "absent"), None);
  }

  #[test]
  fn a_bound_holds_its_lower_stamp_and_not_its_upper_one() {
    let week = Bounds {
      lo: Some("2026-11-22T08:00:00".to_string()),
      hi: Some("2026-11-29T08:00:00".to_string()),
    };
    assert!(week.holds("2026-11-22T08:00:00"));
    assert!(!week.holds("2026-11-29T08:00:00"));
    assert!(Bounds { lo: None, hi: None }.holds(""));
  }

  #[test]
  fn a_per_call_request_at_the_threshold_pays_the_base_tier_and_one_token_more_pays_the_long_tier()
  {
    let mut at = row("claude:m1", "claude-haiku-5-5");
    at.in_fresh = 100_000;
    assert!(
      (total_usd(place(&at, &HashSet::new())) - 100_000.0 * 0.10 / 1_000_000.0).abs() < 1e-12
    );
    let mut over = row("claude:m2", "claude-haiku-5-5");
    over.in_fresh = 100_001;
    assert!(
      (total_usd(place(&over, &HashSet::new())) - 100_001.0 * 0.50 / 1_000_000.0).abs() < 1e-12
    );
  }

  #[test]
  fn a_one_hour_write_prices_at_the_one_hour_rate_and_a_five_minute_write_at_its_own() {
    // 100,000 tokens of cache write: the prompt is at the threshold, so the base tier applies.
    let mut hour = row("claude:h", "claude-haiku-5-5");
    hour.cache_write = 100_000;
    hour.cache_write_1h = Some(100_000);
    assert!(
      (total_usd(place(&hour, &HashSet::new())) - 100_000.0 * 0.20 / 1_000_000.0).abs() < 1e-12
    );
    let mut five = row("claude:f", "claude-haiku-5-5");
    five.cache_write = 100_000;
    five.cache_write_1h = Some(0);
    assert!(
      (total_usd(place(&five, &HashSet::new())) - 100_000.0 * 0.125 / 1_000_000.0).abs() < 1e-12
    );
  }

  #[test]
  fn a_per_call_claude_row_whose_split_is_unknown_is_listed_at_the_five_minute_rate() {
    let mut unknown = row("claude:u", "claude-haiku-5-5");
    unknown.cache_write = 100_000;
    unknown.cache_write_1h = None;
    match place(&unknown, &HashSet::new()) {
      Placed::Listed(Why::UnknownSplit, usd) => {
        assert!((usd - 100_000.0 * 0.125 / 1_000_000.0).abs() < 1e-12)
      }
      other => panic!("expected an unknown-split listing, got {:?}", priced(other)),
    }
  }

  #[test]
  fn a_whole_claude_run_whose_split_is_unknown_is_listed_at_the_five_minute_rate() {
    let mut run = row("run:u", "claude-haiku-5-5");
    run.cache_write = 100_000;
    run.cache_write_1h = None;
    match place(&run, &HashSet::new()) {
      Placed::Listed(Why::UnknownSplit, usd) => {
        assert!((usd - 100_000.0 * 0.125 / 1_000_000.0).abs() < 1e-12)
      }
      other => panic!("expected an unknown-split listing, got {:?}", priced(other)),
    }
  }

  #[test]
  fn a_whole_claude_run_prices_at_base_and_a_kept_run_is_listed() {
    let mut run = row("run:r1", "claude-haiku-5-5");
    run.in_fresh = 200_000;
    assert!(
      (total_usd(place(&run, &HashSet::new())) - 200_000.0 * 0.10 / 1_000_000.0).abs() < 1e-12
    );
    let kept: HashSet<String> = ["run:r1".to_string()].into_iter().collect();
    assert!(matches!(place(&run, &kept), Placed::Listed(Why::KeptWhole, _)));
  }

  #[test]
  fn a_whole_openai_row_of_a_tiered_model_is_listed_apart_from_the_total() {
    let mut turns = row("thread:s/t/1", "gpt-6-luna");
    turns.in_fresh = 300_000;
    turns.cache_write_1h = None;
    assert!(matches!(place(&turns, &HashSet::new()), Placed::Listed(Why::TieredWhole, _)));
  }

  #[test]
  fn a_model_with_no_list_price_is_unpriced_whatever_its_input() {
    let mut unpriced = row("master:s/1", "no-such-model");
    assert!(matches!(place(&unpriced, &HashSet::new()), Placed::Unpriced));
    unpriced.in_unsplit = 5;
    assert!(matches!(place(&unpriced, &HashSet::new()), Placed::Unpriced));
  }

  /// The charts of `rows`, one bucket each of September 2026, as the page's script gets them.
  fn charted(rows: &[CountedRow]) -> (Curves, Value) {
    charliebot_core::instance_zone::install("America/Los_Angeles");
    let end = "2026-09-20T19:00:00Z".parse().expect("a stamp");
    let mut builder = Builder::ending(end).expect("the ranges");
    for row in rows {
      row.feed(&mut builder, &place(row, &HashSet::new()));
    }
    let curves = builder.finish().expect("the curves");
    let context = crate::curves_view::context(&curves).expect("the context builds");
    (curves, context)
  }

  /// One call of a million output tokens.
  fn call(model: &str) -> CountedRow {
    let mut call = row("claude:c", model);
    call.ts = "2026-09-10T12:00:00".to_string();
    call.output = 1_000_000;
    call
  }

  #[test]
  fn only_the_moving_name_has_no_price_and_free_and_self_hosted_use_is_converted() {
    // The ledger's spellings and each one's output rate, converted or paid.
    let spellings = [
      ("DeepSeek-V4-Flash-0731", 0.28, true),
      ("GLM-5.2-NVFP4", 4.40, true),
      ("GLM-5.3-Flash", 0.50, true),
      ("zai-org/GLM-5.3-Flash", 0.50, true),
      ("glm-5.3-flash", 0.50, false),
      ("glm-5.3-flash-free", 0.50, true),
      ("Kimi-K3", 15.00, true),
      ("moonshotai/Kimi-K3", 15.00, true),
      ("deepseek-v4.1-flash-free", 1.20, true),
    ];
    let mut rows = spellings.map(|(model, ..)| call(model)).into_iter().collect::<Vec<_>>();
    rows.push(call("litellm/GLM-latest"));
    // One Kimi call also has unsplit input, at the cache-read rate.
    rows[6].in_unsplit = 1_000_000;
    let (curves, context) = charted(&rows);
    let total = spellings.iter().map(|(_, rate, _)| rate).sum::<f64>() + 0.30;
    let converted = total - 0.50;
    for (range, curve) in curves.ranges.iter().enumerate().skip(2) {
      let points = curve.points.iter().flatten();
      let usd = points.clone().map(|point| point.usd + point.floor).sum::<f64>();
      assert!((usd - total).abs() < 1e-9, "range {range}: {usd}");
      let sum = points.map(|point| point.converted).sum::<f64>();
      assert!((sum - converted).abs() < 1e-9, "range {range}: {sum}");
      assert_eq!(curve.no_price.models.keys().collect::<Vec<_>>(), ["GLM-latest"]);
      assert!(curve.no_rate.is_empty());
      assert_eq!(context[range]["usd_total"], format!("\u{2265}{}", compact_usd(total)));
    }
  }

  #[test]
  fn a_bucket_holds_the_exact_cost_of_a_split_row_and_the_lowest_price_of_an_unsplit_one() {
    // Kimi K3: $3 input, $0.30 cache read, $15 output per million.
    let mut split = call("kimi-k3");
    split.in_fresh = 1_000_000;
    let mut unsplit = call("kimi-k3");
    unsplit.in_unsplit = 1_000_000;
    let (curves, _) = charted(&[split, unsplit]);
    let point = curves.ranges[4].points.iter().flatten().next().expect("a bucket");
    assert!((point.usd - 18.0).abs() < 1e-9 && (point.floor - 15.3).abs() < 1e-9, "{point:?}");
    assert_eq!(point.converted, 0.0);
  }

  #[test]
  fn a_priced_model_that_lacks_a_rate_is_left_out_for_that_rate_and_not_as_unpriced() {
    let mut write = call("kimi-k3");
    write.cache_write = 10;
    let (curves, context) = charted(&[write]);
    let monthly = &curves.ranges[4];
    assert!(monthly.no_price.models.is_empty());
    assert_eq!(monthly.no_rate.keys().collect::<Vec<_>>(), ["cache write"]);
    let note = context[4]["cost_notes"][0].as_str().expect("a note");
    assert!(note.contains("cache-write") && !note.contains("list price"), "{note}");
  }

  #[test]
  fn a_row_with_unsplit_input_is_placed_apart_from_the_window_total() {
    let mut priced = row("claude:u1", "claude-haiku-5-5");
    priced.in_unsplit = 5;
    assert!(matches!(place(&priced, &HashSet::new()), Placed::Unsplit(Ok(_))));
  }
}
