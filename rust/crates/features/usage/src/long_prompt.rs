//! The usage page's per-call pricing of one window. A model whose list price depends on the call (a long-prompt tier,
//! or a 1-hour cache-write rate) is priced from its counted rows in buckets: each per-call row lands in the bucket of
//! the tier its own prompt selects, and its 1-hour part is priced at the 1-hour rate. A per-call row whose 1-hour split
//! is unknown is listed apart from the total, at the 5-minute rate. A whole run row of an OpenAI tiered model is listed
//! apart as well; a whole run row of a Claude model is priced at the base rate, unless `--keep-whole` marks it, which
//! lists it.
//!
//! The buckets come from one scan of each group's rows in the window, and the USD of a bucket is the list price's
//! linear rate over its summed tokens.

use std::collections::BTreeMap;

use anyhow::Context;
use charliebot_core::list_price::{self, CallTokens, ListPrice};
use rusqlite::{Connection, params};

use crate::page_rows::{canonical_model, model_leaf};
use crate::sql::COUNTED_ROW;

/// The priced models of one window, keyed by canonical model name.
pub(crate) type UsdWindow = BTreeMap<String, ModelUsd>;

/// A model's window figures. `usd` sums the priced rows. `unpriced` is set when a bucket holds a category the price
/// publishes no rate for, so the model's figure is not a total. The three lists hold the rows kept out of the total.
#[derive(Clone, Debug, Default)]
pub(crate) struct ModelUsd {
  pub usd: f64,
  pub unpriced: bool,
  pub unknown_split: Listed,
  pub tiered_whole: Listed,
  pub kept_whole: Listed,
}

/// Rows kept out of the total: their count and their USD at the rate that prices them.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Listed {
  pub rows: i64,
  pub usd: f64,
}

impl Listed {
  pub(crate) fn add(&mut self, rows: i64, usd: f64) {
    self.rows += rows;
    self.usd += usd;
  }

  pub(crate) fn absorb(&mut self, other: Listed) {
    self.add(other.rows, other.usd);
  }
}

/// The category a counted row falls into, by what it pays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Category {
  Short,
  Long,
  UnknownShort,
  UnknownLong,
  Whole,
  Kept,
}

impl Category {
  fn of(label: &str) -> anyhow::Result<Category> {
    Ok(match label {
      "short" => Category::Short,
      "long" => Category::Long,
      "unknown_short" => Category::UnknownShort,
      "unknown_long" => Category::UnknownLong,
      "whole" => Category::Whole,
      "kept" => Category::Kept,
      other => anyhow::bail!("unknown price category {other:?}"),
    })
  }
}

/// The summed tokens and the row count of one bucket.
struct Bucket {
  rows: i64,
  tokens: CallTokens,
}

/// One group's identity in the ledger: its kind, source, model and account.
struct Group {
  kind: String,
  source: String,
  model: String,
  account: String,
}

/// The priced models of the window `[lo, hi)`, from the counted rows. Only a model whose list price depends on the call
/// is priced here; every other model keeps its row-level figure.
pub(crate) fn window_usd(conn: &Connection, lo: &str, hi: &str) -> anyhow::Result<UsdWindow> {
  let mut window = UsdWindow::new();
  for group in groups(conn)? {
    let Some(price) = list_price::lookup(model_leaf(&group.model)) else {
      continue;
    };
    if !per_call_priced(price) {
      continue;
    }
    let buckets = buckets(conn, &group, price, lo, hi)?;
    let entry = window.entry(canonical_model(&group.model)).or_default();
    add_buckets(entry, price, &buckets)?;
  }
  Ok(window)
}

/// Whether a price depends on the call: a long-prompt tier or a 1-hour cache-write rate.
pub(crate) fn per_call_priced(price: &ListPrice) -> bool {
  price.long_prompt.is_some() || price.cache_write_1h.is_some()
}

/// Every group the ledger's aggregate holds, so a group with no row in the window reads as no bucket.
fn groups(conn: &Connection) -> anyhow::Result<Vec<Group>> {
  let mut statement =
    conn.prepare("SELECT DISTINCT kind, source, model, account FROM usage_agg ORDER BY 1, 2, 3, 4")?;
  let rows = statement.query_map([], |row| {
    Ok(Group { kind: row.get(0)?, source: row.get(1)?, model: row.get(2)?, account: row.get(3)? })
  })?;
  rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
}

/// The group's rows in the window, summed per category. The category of a row is decided in the query, so each group
/// is one scan of its range.
fn buckets(
  conn: &Connection,
  group: &Group,
  price: &ListPrice,
  lo: &str,
  hi: &str,
) -> anyhow::Result<Vec<(Category, Bucket)>> {
  let claude = price.cache_write_1h.is_some();
  let threshold = price.long_prompt.as_ref().map_or(f64::MAX, |tier| tier.above);
  let sql = format!(
    "SELECT CASE
       WHEN u.record_id LIKE 'run:%' OR u.record_id LIKE 'thread:%' THEN
         CASE WHEN u.record_id IN (SELECT 'run:' || SUBSTR(key, 12) FROM ledger_meta WHERE key LIKE 'keep_whole:%')
           THEN 'kept' ELSE 'whole' END
       WHEN ?4 = 1 AND u.cache_write > 0 AND u.cache_write_1h IS NULL THEN
         CASE WHEN u.in_fresh + u.cache_write + u.cache_read > ?5 THEN 'unknown_long' ELSE 'unknown_short' END
       WHEN u.in_fresh + u.cache_write + u.cache_read > ?5 THEN 'long'
       ELSE 'short'
     END AS category,
     COUNT(*), COALESCE(SUM(u.in_fresh), 0), COALESCE(SUM(u.cache_write), 0),
     COALESCE(SUM(u.cache_write_1h), 0), COALESCE(SUM(u.cache_read), 0), COALESCE(SUM(u.output), 0)
     FROM usage u
     WHERE u.kind = ?1 AND u.source = ?2 AND u.model = ?3 AND u.account = ?6
       AND u.ts >= ?7 AND u.ts < ?8 AND {COUNTED_ROW}
     GROUP BY category"
  );
  let mut statement = conn.prepare(&sql)?;
  let rows = statement.query_map(
    params![group.kind, group.source, group.model, i64::from(claude), threshold, group.account, lo, hi],
    |row| {
      let label: String = row.get(0)?;
      let rows: i64 = row.get(1)?;
      let tokens = CallTokens {
        input: row.get::<_, i64>(2)? as f64,
        cache_write: row.get::<_, i64>(3)? as f64,
        cache_write_1h: row.get::<_, i64>(4)? as f64,
        cache_read: row.get::<_, i64>(5)? as f64,
        output: row.get::<_, i64>(6)? as f64,
      };
      Ok((label, Bucket { rows, tokens }))
    },
  )?;
  rows
    .map(|row| {
      let (label, bucket) = row?;
      Ok((Category::of(&label)?, bucket))
    })
    .collect::<anyhow::Result<Vec<_>>>()
    .with_context(|| format!("pricing the rows of {} {}", group.model, group.account))
}

/// Adds one group's buckets to its model's figures.
fn add_buckets(entry: &mut ModelUsd, price: &ListPrice, buckets: &[(Category, Bucket)]) -> anyhow::Result<()> {
  let claude = price.cache_write_1h.is_some();
  for (category, bucket) in buckets {
    let tokens = &bucket.tokens;
    match category {
      Category::Short | Category::Long => {
        add_priced(entry, price.usd_at(*category == Category::Long, tokens));
      }
      Category::UnknownShort | Category::UnknownLong => {
        let long = *category == Category::UnknownLong;
        let five_minute = CallTokens { cache_write_1h: 0.0, ..*tokens };
        let usd = price.usd_at(long, &five_minute);
        mark_unpriced_if_none(entry, usd);
        entry.unknown_split.add(bucket.rows, usd.unwrap_or(0.0));
      }
      Category::Whole if claude => add_priced(entry, price.usd_at(false, tokens)),
      Category::Whole => {
        let usd = price.usd_at(false, tokens);
        mark_unpriced_if_none(entry, usd);
        entry.tiered_whole.add(bucket.rows, usd.unwrap_or(0.0));
      }
      Category::Kept => {
        let usd = price.usd_at(false, tokens);
        mark_unpriced_if_none(entry, usd);
        entry.kept_whole.add(bucket.rows, usd.unwrap_or(0.0));
      }
    }
  }
  Ok(())
}

fn add_priced(entry: &mut ModelUsd, usd: Option<f64>) {
  mark_unpriced_if_none(entry, usd);
  entry.usd += usd.unwrap_or(0.0);
}

fn mark_unpriced_if_none(entry: &mut ModelUsd, usd: Option<f64>) {
  if usd.is_none() {
    entry.unpriced = true;
  }
}

#[cfg(test)]
#[path = "long_prompt_tests.rs"]
mod tests;
