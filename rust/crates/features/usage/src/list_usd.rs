//! The list-price USD of the usage ledger's counted rows, priced one row at a time. A Claude transcript row, a thread
//! result and a Codex request are one API request each, so a long-prompt tier applies to that request's own prompt, and
//! each cache write costs the rate of its own duration. A charlie-bot `run:` row holds one run's usage, which can span
//! several requests. It is priced as one request, so a long-prompt tier applies to the run's total prompt. Every tier
//! rate is at least its base rate, so that price is an upper bound on the run's requests priced one by one. An ACP
//! run record carries one cache-write total with no duration, so its cache writes are priced at the five-minute rate.
//! A page figure is a sum over rows, so the windows are priced here, record by record, and not from the tokens a group
//! sums to.

use std::collections::HashMap;

use charliebot_core::list_price::{self, PriceError, TokenCounts};
use rusqlite::Connection;

use crate::pacific::Week;
use crate::sql;

/// One account's list-price figure in one window: the sum over its requests, or the first request's error.
pub(crate) type UsdFigure = Result<f64, PriceError>;

/// The figures of one window, keyed by source, then model, then account.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct UsdMap(HashMap<String, HashMap<String, HashMap<String, UsdFigure>>>);

impl UsdMap {
  /// The figure of `source`, `model` and `account` in this window, or `None` when the window holds no row of them.
  pub(crate) fn figure(&self, source: &str, model: &str, account: &str) -> Option<&UsdFigure> {
    self.0.get(source)?.get(model)?.get(account)
  }

  /// The slot of `source`, `model` and `account`, created at zero dollars when it is new.
  fn slot(&mut self, source: &str, model: &str, account: &str) -> &mut UsdFigure {
    if !self.0.contains_key(source) {
      self.0.insert(source.to_string(), HashMap::new());
    }
    let models = self.0.get_mut(source).expect("the source was inserted above");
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
  fn add(slot: &mut UsdFigure, request: &UsdFigure) {
    match (&mut *slot, request) {
      (Ok(sum), Ok(usd)) => *sum += usd,
      (Ok(_), Err(error)) => *slot = Err(error.clone()),
      (Err(_), _) => {}
    }
  }
}

/// The figures of the page's windows: all time, the last Pacific week, the week before it, and this week to date.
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

/// Prices every counted row once and adds each row's figure to the windows it falls in. A row of an unsplit input
/// adds zero: its row reads as unsplit on the page and its figure is never shown.
pub(crate) fn price_page(conn: &Connection, week: &Week, previous: &Week, to_date: &Week) -> anyhow::Result<WindowUsd> {
  let windows = [
    Bounds { lo: None, hi: None },
    Bounds::of_week(week),
    Bounds::of_week(previous),
    Bounds { lo: Some(Week::utc_text(to_date.start)), hi: Some(Week::utc_text(to_date.end)) },
  ];
  let mut maps = [UsdMap::default(), UsdMap::default(), UsdMap::default(), UsdMap::default()];
  let mut statement = conn.prepare(&sql::priced_rows_sql())?;
  let mut rows = statement.query([])?;
  while let Some(row) = rows.next()? {
    let source: String = row.get(0)?;
    let model: String = row.get(1)?;
    let account: String = row.get(2)?;
    let ts: String = row.get(3)?;
    let in_unsplit: i64 = row.get(8)?;
    let request = if in_unsplit > 0 {
      Ok(0.0)
    } else {
      list_price::usd_of(
        &model,
        TokenCounts {
          input: row.get::<_, i64>(4)? as f64,
          cache_write: row.get::<_, i64>(5)? as f64,
          cache_write_1h: row.get::<_, i64>(6)? as f64,
          cache_read: row.get::<_, i64>(7)? as f64,
          output: row.get::<_, i64>(9)? as f64,
        },
      )
    };
    for (bounds, map) in windows.iter().zip(maps.iter_mut()) {
      if bounds.holds(&ts) {
        UsdMap::add(map.slot(&source, &model, &account), &request);
      }
    }
  }
  let [all, week, previous, to_date] = maps;
  Ok(WindowUsd { all, week, previous, to_date })
}

/// The figures of `rows` with each account's counts priced as one request. Tests build rows by hand and have no ledger
/// to read the requests from.
#[cfg(test)]
pub(crate) fn one_request_each(rows: &[crate::ledger::LedgerRow]) -> UsdMap {
  let mut map = UsdMap::default();
  for row in rows {
    for account in &row.accounts {
      let request = if account.in_unsplit.as_f64() > 0.0 {
        Ok(0.0)
      } else {
        list_price::usd_of(
          &row.model,
          TokenCounts {
            input: account.in_fresh.as_f64(),
            cache_read: account.cache_read.as_f64(),
            cache_write: account.cache_write.as_f64(),
            cache_write_1h: 0.0,
            output: account.output.as_f64(),
          },
        )
      };
      UsdMap::add(map.slot(&row.source, &row.model, &account.name), &request);
    }
  }
  map
}

#[cfg(test)]
mod tests {
  use super::*;

  fn error(model: &str) -> UsdFigure {
    Err(PriceError::NoRow { model: model.to_string() })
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
    let week = Bounds { lo: Some("2026-11-22T08:00:00".to_string()), hi: Some("2026-11-29T08:00:00".to_string()) };
    assert!(week.holds("2026-11-22T08:00:00"));
    assert!(!week.holds("2026-11-29T08:00:00"));
    assert!(Bounds { lo: None, hi: None }.holds(""));
  }
}
