//! The usage page's API list-price equivalent: a week's merged rows priced at their rows of the shared table
//! (`charliebot_core::list_price`). A model with no row, or with a ledger category its row cannot price, carries the
//! reason instead of a USD figure: its tokens leave the week's total and are counted apart. A model whose price depends
//! on the call is priced per call by the window's buckets (`long_prompt`), and the rows it keeps out of the total are
//! listed with their count and USD.

use anyhow::anyhow;
use charliebot_core::list_price::{self, TokenCounts};

use crate::count::Count;
use crate::long_prompt::{Listed, UsdWindow, per_call_priced};
use crate::page_rows::{PageRow, canonical_model, group_thousands};

/// One week's list-price figures.
pub(crate) struct WeekUsd {
  /// The list-price equivalent of the priced models, in USD.
  pub usd: f64,
  /// The tokens of the priced models.
  pub priced_tokens: Count,
  /// The tokens of the models whose price the ledger cannot calculate.
  pub left_out_tokens: Count,
}

impl WeekUsd {
  fn of(rows: &[PageRow], window: &UsdWindow) -> anyhow::Result<WeekUsd> {
    let mut week = WeekUsd { usd: 0.0, priced_tokens: Count::Int(0), left_out_tokens: Count::Int(0) };
    for row in rows {
      match row_usd(row, window)? {
        Some(usd) => {
          week.usd += usd;
          week.priced_tokens = week.priced_tokens.add(row.total, "page priced tokens")?;
        }
        None => week.left_out_tokens = week.left_out_tokens.add(row.total, "page left-out tokens")?,
      }
    }
    Ok(week)
  }
}

/// The rows a week keeps out of its total, each with its count and USD: the per-call rows whose 1-hour split is
/// unknown, the whole rows of a tiered model, and the whole rows a `--keep-whole` run names.
#[derive(Default)]
pub(crate) struct Unlisted {
  pub unknown_split: Listed,
  pub tiered_whole: Listed,
  pub kept_whole: Listed,
}

impl Unlisted {
  /// The rows one window keeps out of its total, from the window's priced models.
  pub fn of(window: &UsdWindow) -> Unlisted {
    let mut unlisted = Unlisted::default();
    for model in window.values() {
      unlisted.unknown_split.absorb(model.unknown_split);
      unlisted.tiered_whole.absorb(model.tiered_whole);
      unlisted.kept_whole.absorb(model.kept_whole);
    }
    unlisted
  }

  /// The rows kept out of the total, and their USD.
  pub fn total(&self) -> Listed {
    let mut total = Listed::default();
    total.absorb(self.unknown_split);
    total.absorb(self.tiered_whole);
    total.absorb(self.kept_whole);
    total
  }
}

/// The last Pacific week and the week before it, priced.
pub(crate) struct UsdWeeks {
  pub last: WeekUsd,
  pub previous: WeekUsd,
}

impl UsdWeeks {
  /// The figures of the two weeks' merged rows.
  pub fn of(
    last_rows: &[PageRow],
    previous_rows: &[PageRow],
    last_window: &UsdWindow,
    previous_window: &UsdWindow,
  ) -> anyhow::Result<UsdWeeks> {
    Ok(UsdWeeks { last: WeekUsd::of(last_rows, last_window)?, previous: WeekUsd::of(previous_rows, previous_window)? })
  }

  /// The change from the week before in USD, or `None` when the week before has no priced tokens to measure against.
  pub fn change(&self) -> Option<f64> {
    (self.previous.priced_tokens.as_f64() != 0.0).then_some(self.last.usd - self.previous.usd)
  }

  /// The change from the week before as a percent of it, or `None` when the week before has no priced tokens.
  pub fn change_percent(&self) -> Option<f64> {
    self.change().map(|change| change / self.previous.usd * 100.0)
  }
}

/// Why a row has no list-price equivalent.
pub(crate) enum RowUsd {
  Priced(f64),
  NoPublishedPrice,
  UnsplitInput,
  UnpricedCacheWrite,
}

impl RowUsd {
  pub(crate) fn usd(&self) -> Option<f64> {
    match self {
      RowUsd::Priced(usd) => Some(*usd),
      _ => None,
    }
  }

  /// The machine-readable reason the payload carries when `usd` is null.
  pub(crate) fn reason(&self) -> Option<&'static str> {
    match self {
      RowUsd::Priced(_) => None,
      RowUsd::NoPublishedPrice => Some("no_published_price"),
      RowUsd::UnsplitInput => Some("unsplit_input"),
      RowUsd::UnpricedCacheWrite => Some("unpriced_cache_write"),
    }
  }
}

/// A row's list-price classification. The ledger's `in_unsplit` input has no split into uncached and cached input, so
/// a row that holds any cannot be priced. A model priced per call takes its figure from the window's buckets; a row of
/// such a model that the window holds no bucket for is an error, since the aggregate and the rows disagree.
pub(crate) fn price_row(row: &PageRow, window: &UsdWindow) -> anyhow::Result<RowUsd> {
  let Some(price) = list_price::lookup(&row.model) else {
    return Ok(RowUsd::NoPublishedPrice);
  };
  if row.in_unsplit.as_f64() > 0.0 {
    return Ok(RowUsd::UnsplitInput);
  }
  if per_call_priced(price) {
    let model = window
      .get(&canonical_model(&row.model))
      .ok_or_else(|| anyhow!("{}: the window holds no per-call bucket for a row of it", row.model))?;
    return Ok(if model.unpriced { RowUsd::UnpricedCacheWrite } else { RowUsd::Priced(model.usd) });
  }
  if row.cache_write.as_f64() > 0.0 && price.cache_write.is_none() {
    return Ok(RowUsd::UnpricedCacheWrite);
  }
  let usd = price
    .usd(TokenCounts {
      input: row.in_fresh.as_f64(),
      cache_read: row.cache_read.as_f64(),
      cache_write: row.cache_write.as_f64(),
      output: row.output.as_f64(),
    })
    .expect("the priced categories cover every case the classification admits");
  Ok(RowUsd::Priced(usd))
}

/// A row's list-price equivalent in USD, or `None` when the row reads its reason instead.
pub(crate) fn row_usd(row: &PageRow, window: &UsdWindow) -> anyhow::Result<Option<f64>> {
  Ok(price_row(row, window)?.usd())
}

/// A dollar amount with two decimals and comma groups, such as `$1,234.56`.
pub(crate) fn text(usd: f64) -> String {
  let cents = (usd * 100.0).round() as i64;
  format!("${}.{:02}", group_thousands(Count::Int(cents / 100)), cents % 100)
}

/// A signed change in dollars, such as `+$12.34` or `-$12.34`.
pub(crate) fn signed_text(change: f64) -> String {
  let sign = if change < 0.0 { "-" } else { "+" };
  format!("{sign}{}", text(change.abs()))
}
