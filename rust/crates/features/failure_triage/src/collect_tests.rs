use std::fs;

use crate::{ScanOptions, collect};

/// A failed cron handler fire is one signature per task: its run id, which differs between fires, is normalized away,
/// and the whole cause after its context stays in the signature.
#[test]
fn two_failed_fires_of_one_cron_handler_with_different_runs_are_one_signature() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let log_dir = root.path().join("logs");
  fs::create_dir_all(&log_dir).unwrap();
  fs::write(
    log_dir.join("server_20261025_120000.log"),
    concat!(
      "2026-10-25 19:00:00.000Z [error    ] cron/scheduler.rs:571          handler_task_error             ",
      "task=usage-ledger error='capturing run 35f85aba-5ddb-5fde-a290-b7ba5c2ff001: the run record is unreadable'\n",
      "2026-10-25 20:00:00.000Z [error    ] cron/scheduler.rs:571          handler_task_error             ",
      "task=usage-ledger error='capturing run 8442375d-6a3a-5ef4-9660-a27dd08fe0c6: the run record is unreadable'\n",
    ),
  )
  .unwrap();
  let options = ScanOptions::new(
    home,
    log_dir,
    Some("2026-10-18T00:00:00-07:00"),
    Some("2026-11-02T00:00:00-08:00"),
  )
  .expect("the test window is valid");
  let collected = collect(&options).unwrap();
  assert_eq!(collected.len(), 1, "{collected:?}");
  assert_eq!(collected[0].count, 2, "{collected:?}");
  assert_eq!(
    collected[0].signature,
    "log:handler_task_error:task=usage-ledger error=capturing run <uuid>: the run record is unreadable"
  );
}
