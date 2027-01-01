//! Model calls in the ledger: the `usage.calls` column of whole-run rows, and the page figures that read it.

use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::ledger::{LedgerRow, UsageLedger};
use crate::list_usd::UsdMap;

impl UsageLedger {
  /// Adds `usage.calls` to a ledger that lacks it. The second look, under the write lock, serves two openers at once.
  pub(crate) fn add_calls_column(&mut self) -> anyhow::Result<()> {
    let has_calls = |conn: &Connection| {
      conn.prepare("SELECT 1 FROM pragma_table_info('usage') WHERE name='calls'")?.exists([])
    };
    if !has_calls(self.connection())? {
      let tx = Transaction::new_unchecked(self.connection(), TransactionBehavior::Immediate)?;
      if !has_calls(&tx)? {
        tx.execute_batch("ALTER TABLE usage ADD COLUMN calls INTEGER")?;
      }
      tx.commit()?;
    }
    Ok(())
  }
}

impl UsdMap {
  /// Turns the row counts of `rows` into model calls, by the adjustments of this window.
  pub(crate) fn apply_calls(&mut self, mut rows: Vec<LedgerRow>) -> Vec<LedgerRow> {
    for row in &mut rows {
      for account in &mut row.accounts {
        if let Some((extra, unknown)) =
          self.take_call_adjustment(&row.source, &row.model, &account.name)
        {
          row.calls += extra;
          account.calls += extra;
          account.unknown_runs = unknown;
        }
      }
    }
    rows
  }
}
