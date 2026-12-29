//! The `cache_write_1h` column of the usage table: the part of a row's cache writes that were written with a one-hour
//! duration. A row whose split is unknown stores NULL, so the column must accept NULL. A ledger made before the column
//! lacks it and gets it added. Main's migration added it as `NOT NULL DEFAULT 0`, and a ledger that ran that migration
//! gets its table rebuilt with the column nullable. The table's aggregate triggers go with the table, and the ledger
//! refreshes them after this module runs.

use anyhow::Context;
use rusqlite::{Connection, OptionalExtension};

use crate::sql;

/// The usage table's columns, in the order the rebuild copies them.
const USAGE_COLUMNS: &str = "record_id, kind, source, model, account, host, ts, in_fresh, cache_write, cache_write_1h, \
                             cache_read, in_unsplit, output, origin, captured_at";

/// Whether the usage table's `cache_write_1h` column is NOT NULL, or `None` when the table lacks the column.
fn not_null(conn: &Connection) -> anyhow::Result<Option<bool>> {
  let flag = conn
    .query_row(
      "SELECT \"notnull\" FROM pragma_table_info('usage') WHERE name = 'cache_write_1h'",
      [],
      |row| row.get::<_, i64>(0),
    )
    .optional()?;
  Ok(flag.map(|flag| flag != 0))
}

/// Makes the usage table carry a nullable `cache_write_1h` column: adds the column when the table lacks it, and
/// rebuilds the table when the column is NOT NULL. A ledger whose column is already nullable is left as it is, and the
/// check takes no write lock.
pub(crate) fn ensure_nullable(conn: &Connection) -> anyhow::Result<()> {
  match not_null(conn)? {
    None => conn.execute_batch("ALTER TABLE usage ADD COLUMN cache_write_1h INTEGER")?,
    Some(false) => {}
    Some(true) => rebuild_nullable(conn)?,
  }
  Ok(())
}

/// Rebuilds the table under the write lock. Another connection may have rebuilt it while this one waited for the lock,
/// so the flag is read again before the copy.
fn rebuild_nullable(conn: &Connection) -> anyhow::Result<()> {
  conn.execute_batch("BEGIN IMMEDIATE")?;
  let copied = match not_null(conn)? {
    Some(true) => copy_into_nullable_table(conn),
    _ => Ok(()),
  };
  match copied {
    Ok(()) => conn.execute_batch("COMMIT")?,
    Err(error) => {
      conn.execute_batch("ROLLBACK")?;
      return Err(error);
    }
  }
  Ok(())
}

/// Renames the NOT NULL table aside, creates the table from the current schema, and copies every row across. The
/// indexes' names are freed first, so the schema's `CREATE INDEX` builds them on the new table.
fn copy_into_nullable_table(conn: &Connection) -> anyhow::Result<()> {
  conn
    .execute_batch(&format!(
      "DROP INDEX IF EXISTS usage_group_cover;
       DROP INDEX IF EXISTS usage_captured;
       ALTER TABLE usage RENAME TO usage_not_null;
       {schema}
       INSERT INTO usage ({columns}) SELECT {columns} FROM usage_not_null;
       DROP TABLE usage_not_null;",
      schema = sql::SCHEMA,
      columns = USAGE_COLUMNS,
    ))
    .context("rebuilding the usage table with a nullable cache_write_1h column")
}
