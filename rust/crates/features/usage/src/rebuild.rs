//! Rebuilds a host's run records from their raw logs under the current capture rules: native run rows get their token
//! counts rewritten, and Claude Code runs the ledger counts whole are split into per-call rows.

use std::path::PathBuf;

use anyhow::{Context, anyhow, bail};
use charliebot_core::config::CharlieBotConfig;
use charliebot_services::RuntimeHooks;
use charliebot_store::run_logs as run_log_files;

use crate::capture::{ConversationRuns, run_file_records};
use crate::ledger::{StoredRecord, UsageLedger};
use crate::run_fields::LiveSessions;
use crate::run_split::{self, SplitReport};

/// What a rebuild did: the native run rows it rewrote, and the Claude Code runs it split into per-call rows.
#[derive(Debug)]
pub struct RunRebuild {
  pub rewritten: usize,
  pub split: SplitReport,
}

/// Rebuilds this host's run records from their raw logs under the current capture rules: native run rows get their
/// token counts rewritten, and Claude Code runs the ledger counts whole are split into per-call rows. The `named` runs
/// stay whole. Every origin is read before any row is written, and both writes share one transaction, so a missing,
/// unreadable or non-adding run fails the rebuild and leaves the ledger as it was.
pub fn rebuild_run_records(
  ledger: &mut UsageLedger,
  host: &str,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
  named: &[String],
) -> anyhow::Result<RunRebuild> {
  ledger.connection().execute_batch("BEGIN IMMEDIATE")?;
  let rebuilt = (|| -> anyhow::Result<RunRebuild> {
    let rewritten = rewrite_native_runs(ledger, host, config, registry)?;
    let split = run_split::split_claude_runs(ledger, host, config, registry, named)?;
    Ok(RunRebuild { rewritten, split })
  })();
  match rebuilt {
    Ok(rebuild) => {
      ledger.connection().execute_batch("COMMIT")?;
      Ok(rebuild)
    }
    Err(error) => {
      ledger.connection().execute_batch("ROLLBACK")?;
      Err(error)
    }
  }
}

/// Recomputes the native run records from their raw logs and rewrites the token counts of each row. The row's identity
/// columns and its captured signature stay as they are. Returns the number of rows rewritten.
fn rewrite_native_runs(
  ledger: &mut UsageLedger,
  host: &str,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
) -> anyhow::Result<usize> {
  let origins = ledger.native_run_origins(host)?;
  let mut live = LiveSessions::default();
  let mut rebuilt = Vec::with_capacity(origins.len());
  let sessions_dir = config.sessions_dir();
  let mut conversations = ConversationRuns::new(&sessions_dir);
  for (record_id, origin) in origins {
    let path = PathBuf::from(&origin);
    run_log_files::stored_metadata(&path)
      .with_context(|| format!("statting origin {origin} of {record_id}"))?
      .ok_or_else(|| anyhow!("origin {origin} of {record_id} is missing"))?;
    let records = run_file_records(&path, config, registry, &mut live, &mut conversations, ledger)
      .with_context(|| format!("rebuilding {record_id} from {origin}"))?;
    let [record] = <[StoredRecord; 1]>::try_from(records).map_err(|records| {
      anyhow!("origin {origin} of {record_id} yields {} run records, not one", records.len())
    })?;
    if record.record_id != record_id {
      bail!("origin {origin} yields record {}, not {record_id}", record.record_id);
    }
    rebuilt.push(record);
  }
  ledger.batch(|ledger| {
    for record in &rebuilt {
      ledger.rewrite_split(record)?;
    }
    Ok(())
  })?;
  Ok(rebuilt.len())
}
