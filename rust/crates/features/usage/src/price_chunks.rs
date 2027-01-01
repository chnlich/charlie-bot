//! The counted rows as the list-price pass reads them, cached in the ledger in chunks of consecutive rowids. A usage
//! row is several times the fields the pass reads, so reading the chunks costs a small part of reading the table. The
//! ledger's triggers (`sql::price_chunk_trigger_sql`) drop a chunk when a writer changes one of its rows or what makes
//! one count. The capture stores the missing chunks; a read without a stored chunk takes its rows from the table.

use anyhow::Context;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::sql::{self, CHUNK_BITS};

/// The format of a stored chunk. A change to `CountedRow` or to what the chunk query selects takes a new one.
const FORMAT: u32 = 2;
const VERSION_KEY: &str = "price_chunk_version";

/// One counted row, as the figures read it. Of `record_id` only what the figures use is held: the id of a run row, the
/// bare prefix of a thread or master row, and nothing for another row (`sql::priced_rows_sql`).
#[derive(Deserialize)]
pub(crate) struct CountedRow {
  pub(crate) record_id: String,
  pub(crate) source: String,
  pub(crate) model: String,
  pub(crate) account: String,
  pub(crate) ts: String,
  pub(crate) in_fresh: i64,
  pub(crate) cache_write: i64,
  pub(crate) cache_write_1h: Option<i64>,
  pub(crate) cache_read: i64,
  pub(crate) in_unsplit: i64,
  pub(crate) output: i64,
  pub(crate) calls: Option<i64>,
}

impl CountedRow {
  /// The fields in their declared order, which is how a stored chunk holds a row.
  fn fields(&self) -> impl Serialize + '_ {
    (
      &self.record_id,
      &self.source,
      &self.model,
      &self.account,
      &self.ts,
      self.in_fresh,
      self.cache_write,
      self.cache_write_1h,
      self.cache_read,
      self.in_unsplit,
      self.output,
      self.calls,
    )
  }
}

/// The stored chunks are of this version. The schema cookie moves with a `VACUUM` or a table rebuild, which can give
/// rows other rowids without firing a trigger.
fn version(conn: &Connection) -> anyhow::Result<String> {
  let schema: i64 = conn.query_row("PRAGMA schema_version", [], |row| row.get(0))?;
  Ok(format!("{FORMAT}:{schema}"))
}

fn current(conn: &Connection, version: &str) -> anyhow::Result<bool> {
  let stored: Option<String> = conn
    .query_row("SELECT value FROM ledger_meta WHERE key = ?", [VERSION_KEY], |row| row.get(0))
    .optional()?;
  Ok(stored.as_deref() == Some(version))
}

/// The number of the last chunk, or `None` for a ledger with no rows.
fn last(conn: &Connection) -> anyhow::Result<Option<i64>> {
  let rowid: Option<i64> = conn.query_row("SELECT MAX(rowid) FROM usage", [], |row| row.get(0))?;
  Ok(rowid.map(|rowid| rowid >> CHUNK_BITS))
}

fn from_table(conn: &Connection, chunk: i64) -> anyhow::Result<Vec<CountedRow>> {
  let mut statement = conn.prepare_cached(&sql::priced_rows_sql())?;
  let range = params![chunk << CHUNK_BITS, (chunk + 1) << CHUNK_BITS];
  let rows = statement.query_map(range, |row| {
    Ok(CountedRow {
      record_id: row.get(0)?,
      source: row.get(1)?,
      model: row.get(2)?,
      account: row.get(3)?,
      ts: row.get(4)?,
      in_fresh: row.get(5)?,
      cache_write: row.get(6)?,
      cache_write_1h: row.get(7)?,
      cache_read: row.get(8)?,
      in_unsplit: row.get(9)?,
      output: row.get(10)?,
      calls: row.get(11)?,
    })
  })?;
  rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
}

/// Stores every chunk the ledger lacks. The caller holds the write transaction.
pub(crate) fn fill(conn: &Connection) -> anyhow::Result<()> {
  let version = version(conn)?;
  if !current(conn, &version)? {
    conn.execute("DELETE FROM price_chunk", [])?;
    conn.execute(sql::LEDGER_META_UPSERT_SQL, params![VERSION_KEY, version])?;
  }
  let Some(last) = last(conn)? else {
    return Ok(());
  };
  for chunk in 0..=last {
    let stored =
      conn.prepare_cached("SELECT 1 FROM price_chunk WHERE chunk = ?")?.exists([chunk])?;
    if !stored {
      let rows = from_table(conn, chunk)?;
      let text = serde_json::to_vec(&rows.iter().map(CountedRow::fields).collect::<Vec<_>>())?;
      conn
        .prepare_cached("INSERT INTO price_chunk (chunk, rows) VALUES (?, ?)")?
        .execute(params![chunk, zstd::encode_all(text.as_slice(), 1)?])?;
    }
  }
  Ok(())
}

/// Calls `visit` with every counted row, in rowid order.
pub(crate) fn for_each(
  conn: &Connection,
  mut visit: impl FnMut(&CountedRow),
) -> anyhow::Result<()> {
  let Some(last) = last(conn)? else {
    return Ok(());
  };
  let cached = current(conn, &version(conn)?)?;
  for chunk in 0..=last {
    let stored = if cached {
      conn
        .prepare_cached("SELECT rows FROM price_chunk WHERE chunk = ?")?
        .query_row([chunk], |row| row.get::<_, Vec<u8>>(0))
        .optional()?
    } else {
      None
    };
    let rows = match stored {
      Some(blob) => serde_json::from_slice(&zstd::decode_all(blob.as_slice())?)
        .with_context(|| format!("decoding price chunk {chunk}"))?,
      None => from_table(conn, chunk)?,
    };
    rows.iter().for_each(&mut visit);
  }
  Ok(())
}

#[cfg(test)]
#[path = "price_chunks_tests.rs"]
mod tests;
