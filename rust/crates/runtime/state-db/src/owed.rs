//! The owed text of a message row: the chat lines with that id which the log can still lose. A row whose line is no
//! message exists for its text alone, under [`crate::OWED_ONLY_KIND`], and no message query returns it. The writer of the
//! lines owns the text's format; this module adds, lists and replaces it.

use rusqlite::params;

use crate::error::{Error, Result};
use crate::schema::OWED_ONLY_KIND;
use crate::writer::Tx;

/// One row with an owed text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OwedRow {
  pub id: String,
  pub kind: String,
  pub text: String,
}

impl Tx<'_> {
  /// Add `entry` to the owed text of message `id`, on a line of its own after an earlier entry. A missing row is
  /// made as an owed-only one.
  pub fn add_owed_line(&self, session_id: &str, id: &str, entry: &str) -> Result<()> {
    self
      .conn
      .prepare_cached(
        "INSERT INTO message (session_id, id, seq, kind, state, text, digest, data) \
         VALUES (?1, ?2, 0, ?3, '', ?4, '', '') \
         ON CONFLICT(session_id, id) DO UPDATE SET \
           text = CASE WHEN text = '' THEN excluded.text ELSE text || char(10) || excluded.text END",
      )?
      .execute(params![session_id, id, OWED_ONLY_KIND, entry])?;
    Ok(())
  }

  /// The rows of session `session_id` with an owed text, served by the `message_owed` partial index.
  pub fn owed_rows(&self, session_id: &str) -> Result<Vec<OwedRow>> {
    let mut statement = self.conn.prepare_cached(
      "SELECT id, kind, text FROM message INDEXED BY message_owed WHERE session_id = ? AND text <> ''",
    )?;
    let rows = statement.query_map([session_id], |row| {
      Ok(OwedRow { id: row.get(0)?, kind: row.get(1)?, text: row.get(2)? })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Error::from)
  }

  /// Replace the owed text of message `id`.
  pub fn set_owed_text(&self, session_id: &str, id: &str, text: &str) -> Result<()> {
    self
      .conn
      .prepare_cached("UPDATE message SET text = ?3 WHERE session_id = ?1 AND id = ?2")?
      .execute(params![session_id, id, text])?;
    Ok(())
  }
}
