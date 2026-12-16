//! The usage page's API list-price equivalent: a week's merged rows, each priced from its requests at the shared table
//! (`charliebot_core::list_price`, through `list_usd`). A row whose input is unsplit carries the reason instead of a USD
//! figure, and its tokens leave the week's total and are counted apart. A row of a model with no list price carries the
//! reason too, and adds nothing to the total; the page lists its model under not-counted. A row whose model has a price
//! but no rate for a category it uses is an error naming the model: the week's total stops there.

use charliebot_core::list_price::PriceError;

use crate::count::Count;
use crate::page_rows::{PageRow, group_thousands};

/// One week's list-price figures.
pub(crate) struct WeekUsd {
  /// The list-price equivalent of the priced models, in USD.
  pub usd: f64,
  /// The tokens of rows whose input is unsplit or whose model has no list price.
  pub left_out_tokens: Count,
}

impl WeekUsd {
  fn of(rows: &[PageRow]) -> anyhow::Result<WeekUsd> {
    let mut week = WeekUsd { usd: 0.0, left_out_tokens: Count::Int(0) };
    for row in rows {
      match price_row(row) {
        RowUsd::Priced(usd) => {
          week.usd += usd;
        }
        RowUsd::UnsplitInput => {
          week.left_out_tokens = week.left_out_tokens.add(row.total, "page left-out tokens")?
        }
        // A model with no list price adds no USD; the page lists its model and tokens as not-counted.
        RowUsd::Unpriced(PriceError::NoRow { .. }) => {
          week.left_out_tokens = week.left_out_tokens.add(row.total, "page left-out tokens")?
        }
        RowUsd::Unpriced(error) => return Err(error.into()),
      }
    }
    Ok(week)
  }
}

/// The last calendar week and the week before it, priced.
pub(crate) struct UsdWeeks {
  pub last: WeekUsd,
  pub previous: WeekUsd,
}

impl UsdWeeks {
  /// The figures of the two weeks' merged rows. An error when a row's model has a price but no rate for a category the
  /// row uses; a model with no list price adds nothing and is listed under not-counted.
  pub fn of(last_rows: &[PageRow], previous_rows: &[PageRow]) -> anyhow::Result<UsdWeeks> {
    Ok(UsdWeeks { last: WeekUsd::of(last_rows)?, previous: WeekUsd::of(previous_rows)? })
  }

  /// The change from the week before in USD, or `None` when the week before has no priced total to measure against.
  /// A week whose calls are all listed under not-counted has tokens but no total.
  pub fn change(&self) -> Option<f64> {
    (self.previous.usd != 0.0).then_some(self.last.usd - self.previous.usd)
  }

  /// The change from the week before as a percent of it, or `None` when the week before has no priced total.
  pub fn change_percent(&self) -> Option<f64> {
    self.change().map(|change| change / self.previous.usd * 100.0)
  }
}

/// Why a row has no list-price equivalent, or the figure it has.
pub(crate) enum RowUsd {
  Priced(f64),
  Unpriced(PriceError),
  UnsplitInput,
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
      RowUsd::Unpriced(PriceError::NoRow { .. }) => Some("no_published_price"),
      RowUsd::Unpriced(PriceError::NoRate { .. }) => Some("unpriced_cache_write"),
      RowUsd::UnsplitInput => Some("unsplit_input"),
    }
  }
}

/// A row's list-price classification. A model with no row comes first, then an unsplit input, then a cache write the
/// row's rates cannot price.
pub(crate) fn price_row(row: &PageRow) -> RowUsd {
  match &row.usd {
    Err(error @ PriceError::NoRow { .. }) => RowUsd::Unpriced(error.clone()),
    _ if row.in_unsplit.as_f64() > 0.0 => RowUsd::UnsplitInput,
    Err(error) => RowUsd::Unpriced(error.clone()),
    Ok(usd) => RowUsd::Priced(*usd),
  }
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
