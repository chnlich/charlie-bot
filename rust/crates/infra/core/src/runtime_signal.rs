//! The SIGTERMs that CharlieBot sends to process groups. A worker run's process that ends by
//! SIGTERM with no such record was stopped from outside CharlieBot. The record is in memory: a
//! stop that CharlieBot asks for also writes a durable fact before its signal, so a restart does
//! not lose that stop.
//!
//! A record leaves the sent set when its process is reaped and moves to the reaped set, which the
//! run's end reads once: the end runs after the reap, so the record must outlive it. A new process
//! with the same pid clears both sets, so a reused pid never reads as a runtime stop.

use std::collections::BTreeSet;
use std::sync::Mutex;

/// The pids that CharlieBot sent SIGTERM to whose processes are not reaped yet.
static SENT: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());
/// The pids that CharlieBot sent SIGTERM to whose processes are reaped, until a run's end reads
/// them.
static REAPED: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

/// Record that CharlieBot is about to send SIGTERM to the process group led by `pid`. The record
/// is written before the signal, so it exists when the process end is read.
pub fn record_sigterm(pid: u32) {
  SENT.lock().expect("runtime signal record mutex is not poisoned").insert(pid);
}

/// Move the record of `pid` to the reaped set when its process is reaped. It is called before the
/// reap's status is published, so a run's end that reads the status also finds the record.
pub fn note_reaped(pid: u32) {
  if SENT.lock().expect("runtime signal record mutex is not poisoned").remove(&pid) {
    REAPED.lock().expect("runtime signal record mutex is not poisoned").insert(pid);
  }
}

/// Remove and return whether CharlieBot sent SIGTERM to the process group led by `pid`.
pub fn take_sigterm(pid: u32) -> bool {
  let sent = SENT.lock().expect("runtime signal record mutex is not poisoned").remove(&pid);
  let reaped = REAPED.lock().expect("runtime signal record mutex is not poisoned").remove(&pid);
  sent || reaped
}

/// Clear the records of `pid` when a new process takes it, so that no record of an earlier process
/// with the same pid reads as this process's.
pub fn forget_pid(pid: u32) {
  SENT.lock().expect("runtime signal record mutex is not poisoned").remove(&pid);
  REAPED.lock().expect("runtime signal record mutex is not poisoned").remove(&pid);
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_recorded_sigterm_is_taken_once() {
    record_sigterm(3_999_991);
    assert!(take_sigterm(3_999_991));
    assert!(!take_sigterm(3_999_991));
    assert!(!take_sigterm(3_999_992));
  }

  #[test]
  fn a_reaped_sigterm_is_still_taken_by_the_run_end_once() {
    record_sigterm(3_999_993);
    note_reaped(3_999_993);
    assert!(take_sigterm(3_999_993));
    assert!(!take_sigterm(3_999_993));
  }

  #[test]
  fn a_new_process_with_a_reused_pid_reads_no_earlier_record() {
    record_sigterm(3_999_994);
    note_reaped(3_999_994);
    forget_pid(3_999_994);
    assert!(!take_sigterm(3_999_994));
    record_sigterm(3_999_995);
    forget_pid(3_999_995);
    assert!(!take_sigterm(3_999_995));
  }
}
