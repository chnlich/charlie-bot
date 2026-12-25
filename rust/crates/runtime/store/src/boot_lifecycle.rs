//! The boot pass's lifecycle verdicts, carried across boots in the startup-only boot proof.
//!
//! A node's lifecycle verdict is the newest lifecycle fact of its history, and a walk for it reads
//! the history back to that fact: the live log from its end, then every archive. A node with no
//! lifecycle fact is open, and its walk reads the whole history.
//!
//! A proof row records the history's fingerprint: the live log's size and mtime, and a digest of
//! the archive set (each archive's name, size and mtime). A boot pass serves the verdict while the
//! history keeps that fingerprint. When the live log has only grown and the archive set is
//! unchanged, the bytes from the recorded size to the end are the only bytes that can hold a new
//! fact. The pass scans those bytes, and keeps the recorded verdict when they hold no lifecycle
//! fact. The server rewrites a live log only when it moves lines into an archive, which changes the
//! archive digest; its other writes append. Any other change walks the history in full.
//!
//! A walk's verdict is recorded only when every file in its fingerprint was last modified at least
//! [`RACY_MTIME_SLACK_NS`] before the walk. A change in the same coarse clock tick as the recorded
//! mtime would otherwise keep the recorded size and mtime, so such a history walks again until its
//! files settle.
//!
//! The verdicts apply only inside a pass, between [`Store::begin_boot_lifecycle_pass`] and
//! [`Store::end_boot_lifecycle_pass`]. Outside a pass a lookup walks the history as it always has
//! and records nothing. A pass keeps each row it did not look up while the row's session still has
//! a metadata file.

use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::ops::Range;
use std::time::{SystemTime, UNIX_EPOCH};

use charliebot_core::logging::STORE_LOG_TARGET;
use charliebot_core::text_repr::sha256_hex;
use charliebot_core::timefmt;

use crate::boot_proof::{BootLifecyclePass, LifecycleCounts, LifecycleProofRow};
use crate::event_types::FileIdentity;
use crate::events::visit_file_facts_between;
use crate::layout;
use crate::lifecycle_replay::LIFECYCLE_STATE_TYPES;
use crate::lock::lock;
use crate::read_memos::ends_with_newline;
use crate::request_probe;
use crate::task_tree::lifecycle_state_of;
use crate::task_tree_state::TaskState;
use crate::{Store, StoreResult};

/// A history file modified this recently before a walk is not recorded (2 s, past the coarse
/// clock's tick).
const RACY_MTIME_SLACK_NS: i128 = 2_000_000_000;

/// A history's fingerprint now, and whether each of its files is settled enough to record.
struct LifecycleKey {
  print: HistoryPrint,
  settled: bool,
}

/// A history's fingerprint as a proof row holds it: the live log's size and mtime, or its absence,
/// and the archive digest.
///
/// The row's fingerprint text is `live <size> <mtime_ns> <archives>` or `absent <archives>`. The
/// live size is in the text, so a boot reads the size that a row saved without a field of its own.
/// A row written before this form holds a bare digest, which [`Self::parse`] rejects.
#[derive(Debug, PartialEq, Eq)]
struct HistoryPrint {
  live: Option<LivePrint>,
  /// A digest of the archive set: each archive's name, size and mtime, in archive order.
  archives: String,
}

/// The size and mtime of a live log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LivePrint {
  size: u64,
  mtime_ns: i128,
}

impl HistoryPrint {
  /// The row's fingerprint text.
  fn encode(&self) -> String {
    match self.live {
      Some(live) => format!("live {} {} {}", live.size, live.mtime_ns, self.archives),
      None => format!("absent {}", self.archives),
    }
  }

  /// The fingerprint that a row's text holds, or `None` for text of no shape that [`Self::encode`]
  /// writes.
  fn parse(text: &str) -> Option<Self> {
    let fields = text.split(' ').collect::<Vec<_>>();
    match fields.as_slice() {
      ["live", size, mtime_ns, archives] => Some(Self {
        live: Some(LivePrint { size: size.parse().ok()?, mtime_ns: mtime_ns.parse().ok()? }),
        archives: archives.to_string(),
      }),
      ["absent", archives] => Some(Self { live: None, archives: archives.to_string() }),
      _ => None,
    }
  }
}

/// The bytes of the live log that `now` adds to `saved`, when `now` is `saved` with its live log
/// grown and its archive digest unchanged. Any other change returns `None`, and the history walks
/// in full.
fn appended_range(saved: &HistoryPrint, now: &HistoryPrint) -> Option<Range<u64>> {
  let (Some(old), Some(new)) = (saved.live, now.live) else { return None };
  (old.size < new.size && saved.archives == now.archives).then_some(old.size..new.size)
}

impl Store {
  /// Open a boot pass seeded with the proof's lifecycle rows.
  pub fn begin_boot_lifecycle_pass(&self, seeded: &[LifecycleProofRow]) {
    let seeded = seeded.iter().map(|row| (row.session_id.clone(), row.clone())).collect();
    *lock(&self.boot_lifecycle, "boot lifecycle pass mutex") = Some(BootLifecyclePass {
      seeded,
      looked_up: HashSet::new(),
      carried: BTreeMap::new(),
      counts: LifecycleCounts::default(),
    });
  }

  /// Whether a boot pass is open: begun and not yet ended.
  pub fn boot_lifecycle_pass_open(&self) -> bool {
    lock(&self.boot_lifecycle, "boot lifecycle pass mutex").is_some()
  }

  /// Close the boot pass and return the rows it keeps: one per node it served or walked with
  /// settled files, and each seeded row of a node it did not look up while that node still has a
  /// metadata file and the row holds this form's fingerprint. A row of an earlier form is dropped,
  /// and its node walks again when a pass looks it up. A metadata read that fails for a reason
  /// other than absence fails the close, so no proof is written from it.
  pub fn end_boot_lifecycle_pass(&self) -> StoreResult<Vec<LifecycleProofRow>> {
    let pass = lock(&self.boot_lifecycle, "boot lifecycle pass mutex").take();
    let pass = pass.expect("a boot lifecycle pass is begun before it ends");
    let BootLifecyclePass { seeded, looked_up, carried, counts } = pass;
    let carried_rows = carried.len();
    let mut kept = carried;
    let mut dropped_unvisited = 0;
    for (session_id, row) in seeded {
      if looked_up.contains(&session_id) {
        continue;
      }
      if self.node_has_metadata(&session_id)? && HistoryPrint::parse(&row.fingerprint).is_some() {
        kept.insert(session_id, row);
      } else {
        dropped_unvisited += 1;
      }
    }
    tracing::info!(
      target: STORE_LOG_TARGET,
      served = counts.served,
      walked = counts.walked,
      appended = counts.appended,
      scanned_bytes = counts.scanned_bytes,
      carried = carried_rows,
      kept_unvisited = kept.len() - carried_rows,
      dropped_unvisited,
      "boot_lifecycle_pass_done"
    );
    Ok(kept.into_values().collect())
  }

  /// The seeded row's state and archive digest, when the row recorded no archive and the live log still has the row's
  /// size and mtime. It reads nothing from disk: a rotation replaces the live log, so an archive cannot appear while
  /// the live log keeps both. The tree index's inputs rest on the same rule. Without this answer every node of a boot
  /// costs a lookup of an archive directory that almost none has, and that lookup reads the node's `data` directory.
  pub(crate) fn unarchived_boot_verdict(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
  ) -> Option<(TaskState, String)> {
    let live = identity?;
    let mut guard = lock(&self.boot_lifecycle, "boot lifecycle pass mutex");
    let pass = guard.as_mut()?;
    let row = pass.seeded.get(session_id)?;
    let print = HistoryPrint::parse(&row.fingerprint)?;
    if print.live != Some(LivePrint { size: live.size, mtime_ns: live.mtime_ns })
      || print.archives != sha256_hex("")
    {
      return None;
    }
    let row = row.clone();
    let state = row.state.clone();
    pass.looked_up.insert(session_id.to_string());
    pass.carried.insert(session_id.to_string(), row);
    pass.counts.served += 1;
    Some((state, print.archives))
  }

  /// The lifecycle state of the history at `identity`. Inside a pass, the seeded row answers when
  /// its fingerprint still matches; a row whose live log only grew is answered from the appended
  /// bytes; any other case walks the history. Outside a pass this is the walk.
  pub(crate) fn lifecycle_state_for_boot(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
  ) -> StoreResult<TaskState> {
    if lock(&self.boot_lifecycle, "boot lifecycle pass mutex").is_none() {
      return Ok(self.lifecycle_state_at(session_id, identity)?.0);
    }
    let key = self.lifecycle_key(session_id, identity)?;
    let seeded = self.seeded_row(session_id);
    let saved = seeded.as_ref().and_then(|row| HistoryPrint::parse(&row.fingerprint));
    if let (Some(row), Some(print)) = (&seeded, &saved)
      && *print == key.print
    {
      self.count_lookup(|counts| counts.served += 1);
      self.carry_boot_lifecycle(row.clone());
      return Ok(row.state.clone());
    }
    let appended = match saved.as_ref().and_then(|print| appended_range(print, &key.print)) {
      Some(range) => {
        ends_with_newline(&self.chat_events_path(session_id), range.start)?.then_some(range)
      }
      None => None,
    };
    let state = match (&seeded, appended) {
      (Some(row), Some(range)) => {
        let (appended_state, examined) = self.lifecycle_state_appended(session_id, &range)?;
        tracing::info!(
          target: STORE_LOG_TARGET,
          session_id,
          bytes = examined,
          found = appended_state.is_some(),
          "boot_lifecycle_append_scan"
        );
        self.count_lookup(|counts| {
          counts.appended += 1;
          counts.scanned_bytes += examined;
        });
        appended_state.unwrap_or_else(|| row.state.clone())
      }
      _ => {
        let reason = if !key.settled {
          "racy"
        } else if seeded.is_some() {
          "changed"
        } else {
          "missing"
        };
        tracing::info!(target: STORE_LOG_TARGET, session_id, reason, "boot_lifecycle_walk");
        let (state, examined) = self.lifecycle_state_at(session_id, identity)?;
        self.count_lookup(|counts| {
          counts.walked += 1;
          counts.scanned_bytes += examined;
        });
        state
      }
    };
    // A state with a separator cannot be a proof row, so such a verdict walks again at each boot.
    if key.settled && !state.contains(['\t', '\n']) {
      self.carry_boot_lifecycle(LifecycleProofRow {
        session_id: session_id.to_string(),
        fingerprint: key.print.encode(),
        state: state.clone(),
      });
    }
    Ok(state)
  }

  /// The newest lifecycle fact in the live log's bytes `range`, and the bytes the scan examined.
  /// The range starts on a line boundary, so every line it holds is whole.
  pub(crate) fn lifecycle_state_appended(
    &self,
    session_id: &str,
    range: &Range<u64>,
  ) -> StoreResult<(Option<TaskState>, u64)> {
    visit_file_facts_between(
      &self.chat_events_path(session_id),
      range.start,
      range.end,
      LIFECYCLE_STATE_TYPES,
      &mut |event| lifecycle_state_of(&event),
    )
  }

  /// The seeded row for `session_id`. The lookup also marks the session as looked up, so the pass's
  /// end keeps no seeded row for it that the pass did not answer.
  fn seeded_row(&self, session_id: &str) -> Option<LifecycleProofRow> {
    let mut guard = lock(&self.boot_lifecycle, "boot lifecycle pass mutex");
    let pass = guard.as_mut()?;
    pass.looked_up.insert(session_id.to_string());
    pass.seeded.get(session_id).cloned()
  }

  /// Keep a verdict for the pass's end. A pass that ended meanwhile keeps nothing, as no boot will
  /// read it.
  fn carry_boot_lifecycle(&self, row: LifecycleProofRow) {
    if let Some(pass) = lock(&self.boot_lifecycle, "boot lifecycle pass mutex").as_mut() {
      pass.carried.insert(row.session_id.clone(), row);
    }
  }

  /// Apply `update` to the open pass's counts. Outside a pass nothing is counted.
  fn count_lookup(&self, update: impl FnOnce(&mut LifecycleCounts)) {
    if let Some(pass) = lock(&self.boot_lifecycle, "boot lifecycle pass mutex").as_mut() {
      update(&mut pass.counts);
    }
  }

  /// Whether `session_id` still names a node, by its metadata file. Only absence answers no; any
  /// other read error is returned to the caller.
  fn node_has_metadata(&self, session_id: &str) -> StoreResult<bool> {
    let path = layout::metadata_path(&self.session_dir(session_id));
    match std::fs::metadata(&path) {
      Ok(metadata) => Ok(metadata.is_file()),
      Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
      Err(error) => Err(crate::path_error(&path, error)),
    }
  }

  /// The archive set's text, one line per archive in archive order, and the newest archive mtime.
  fn archive_print(&self, session_id: &str) -> StoreResult<(String, Option<i128>)> {
    let mut archives = String::new();
    let mut newest = None;
    for archive in self.archive_paths(session_id)?.iter() {
      // An archive that vanished since the listing holds no fact the walk can read.
      let Some(file) = request_probe::history_stat(|| FileIdentity::read(archive))? else {
        continue;
      };
      let name =
        archive.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
      archives.push_str(&format!("archive {name} {} {}\n", file.size, file.mtime_ns));
      newest = newest.max(Some(file.mtime_ns));
    }
    Ok((archives, newest))
  }

  /// The digest of a session's archive set: each archive's name, size and mtime. A rotation changes
  /// it, and the runtime tail scan reads it to tell a rotated history from an appended one.
  pub(crate) fn archive_digest(&self, session_id: &str) -> StoreResult<String> {
    Ok(sha256_hex(&self.archive_print(session_id)?.0))
  }

  /// The fingerprint of a history: the live log's identity, then a digest of each archive's name
  /// and identity in archive order.
  fn lifecycle_key(
    &self,
    session_id: &str,
    identity: Option<FileIdentity>,
  ) -> StoreResult<LifecycleKey> {
    let (archives, archive_newest) = self.archive_print(session_id)?;
    let newest = identity.map(|live| live.mtime_ns).max(archive_newest);
    let live = identity.map(|live| LivePrint { size: live.size, mtime_ns: live.mtime_ns });
    let settled = newest.is_none_or(|mtime| mtime < now_ns() - RACY_MTIME_SLACK_NS);
    Ok(LifecycleKey { print: HistoryPrint { live, archives: sha256_hex(&archives) }, settled })
  }

  /// The counts of the open pass, for the tests. Outside a pass, none.
  #[cfg(test)]
  pub(crate) fn boot_lifecycle_counts(&self) -> LifecycleCounts {
    lock(&self.boot_lifecycle, "boot lifecycle pass mutex")
      .as_ref()
      .map_or_else(LifecycleCounts::default, |pass| pass.counts)
  }
}

/// The current time in the file-time nanoseconds that the identities carry.
fn now_ns() -> i128 {
  let since_epoch =
    SystemTime::now().duration_since(UNIX_EPOCH).expect("the system clock is after the Unix epoch");
  timefmt::file_time_ns(since_epoch.as_secs() as i64, i64::from(since_epoch.subsec_nanos()))
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::io::Write;
  use std::path::Path;
  use std::time::Duration;

  use charliebot_core::home::boot_skip_proof_path;

  use super::*;
  use crate::boot_proof;
  use crate::layout;
  use crate::task_tree::tests::make_store;

  const OPEN_TASK: &str = "{\"id\": \"e1\", \"type\": \"task_created\"}\n";
  const CLOSE_FACT: &str =
    "{\"id\": \"e2\", \"type\": \"task_closed\", \"outcome\": \"completed\"}\n";
  const ABANDON_FACT: &str =
    "{\"id\": \"e2\", \"type\": \"task_closed\", \"outcome\": \"abandoned\"}\n";
  const REOPEN_FACT: &str = "{\"id\": \"e3\", \"type\": \"task_reopened\"}\n";
  const PLAIN_EVENT: &str = "{\"id\": \"e4\", \"type\": \"assistant\", \"content\": \"x\"}\n";

  /// Set a file's mtime to `seconds_ago` before now, so a later boot sees it settled and of its own
  /// identity.
  fn settle(path: &Path, seconds_ago: u64) {
    let when = SystemTime::now() - Duration::from_secs(seconds_ago);
    fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(when).unwrap();
  }

  /// Write one session's live history, with an hour-old mtime so its verdict is recorded.
  fn write_history(home: &Path, session_id: &str, lines: &str) -> std::path::PathBuf {
    let events = make_store(home).chat_events_path(session_id);
    fs::create_dir_all(events.parent().unwrap()).unwrap();
    fs::write(&events, lines).unwrap();
    settle(&events, 3600);
    events
  }

  /// One boot over the home: the store begins a pass seeded by the proof file, reads the node's
  /// verdict, and writes the proof the pass carries. Returns the verdict and what the pass's
  /// lookups did.
  fn boot_read(home: &Path, session_id: &str) -> (TaskState, LifecycleCounts) {
    let store = make_store(home);
    let proof = boot_proof::BootProof::read(home);
    store.begin_boot_lifecycle_pass(proof.lifecycle_rows());
    let state = store.task_state_fast(session_id).unwrap();
    let counts = store.boot_lifecycle_counts();
    boot_proof::BootProof::write(home, &[], &store.end_boot_lifecycle_pass().unwrap()).unwrap();
    (state, counts)
  }

  fn append(path: &Path, line: &str) {
    fs::OpenOptions::new().append(true).open(path).unwrap().write_all(line.as_bytes()).unwrap();
  }

  #[test]
  fn an_unchanged_history_is_served_from_the_proof_without_a_walk() {
    let home = tempfile::tempdir().unwrap();
    let events = write_history(home.path(), "closed", &format!("{OPEN_TASK}{CLOSE_FACT}"));
    assert_eq!(fs::metadata(&events).unwrap().len(), (OPEN_TASK.len() + CLOSE_FACT.len()) as u64);

    // The walk reads back from the end to the newline before the closing fact, one byte past the
    // fact's own line.
    let walked = LifecycleCounts {
      walked: 1,
      scanned_bytes: CLOSE_FACT.len() as u64 + 1,
      ..Default::default()
    };
    assert_eq!(
      boot_read(home.path(), "closed"),
      ("completed".to_string(), walked),
      "the first boot walks the history"
    );
    let served = LifecycleCounts { served: 1, ..Default::default() };
    assert_eq!(
      boot_read(home.path(), "closed"),
      ("completed".to_string(), served),
      "the next boot reads no history"
    );
    assert_eq!(
      boot_read(home.path(), "closed"),
      ("completed".to_string(), served),
      "a served verdict carries forward"
    );
  }

  #[test]
  fn an_appended_history_without_a_lifecycle_fact_keeps_its_verdict_and_scans_only_the_appended_bytes()
   {
    let home = tempfile::tempdir().unwrap();
    let events = write_history(home.path(), "grown", &format!("{OPEN_TASK}{CLOSE_FACT}"));
    assert_eq!(boot_read(home.path(), "grown").0, "completed");

    append(&events, PLAIN_EVENT);
    settle(&events, 1800);
    let (state, counts) = boot_read(home.path(), "grown");

    assert_eq!(state, "completed", "the saved verdict stands");
    let appended = LifecycleCounts {
      appended: 1,
      scanned_bytes: PLAIN_EVENT.len() as u64,
      ..Default::default()
    };
    assert_eq!(counts, appended, "only the appended bytes are read");
    assert_eq!(
      state,
      make_store(home.path()).task_state_fast("grown").unwrap(),
      "the full read gives the same verdict"
    );

    // The row now carries the grown fingerprint, so the next boot serves it without a scan.
    let served = LifecycleCounts { served: 1, ..Default::default() };
    assert_eq!(
      boot_read(home.path(), "grown").1,
      served,
      "the grown history is recorded at its new size"
    );
  }

  #[test]
  fn an_appended_task_closed_gives_the_new_verdict_from_the_appended_bytes() {
    let home = tempfile::tempdir().unwrap();
    let events = write_history(home.path(), "closing", OPEN_TASK);
    assert_eq!(boot_read(home.path(), "closing").0, "open");

    append(&events, CLOSE_FACT);
    settle(&events, 1800);
    let (state, counts) = boot_read(home.path(), "closing");

    assert_eq!(state, "completed", "the appended close is the newest fact");
    assert_eq!(counts.appended, 1, "the appended bytes are scanned");
    assert_eq!(
      counts.scanned_bytes,
      CLOSE_FACT.len() as u64,
      "the scan stops at the appended fact"
    );
    assert_eq!(
      state,
      make_store(home.path()).task_state_fast("closing").unwrap(),
      "the full read gives the same verdict"
    );
  }

  #[test]
  fn an_appended_task_reopened_gives_the_new_verdict_from_the_appended_bytes() {
    let home = tempfile::tempdir().unwrap();
    let events = write_history(home.path(), "reopening", &format!("{OPEN_TASK}{CLOSE_FACT}"));
    assert_eq!(boot_read(home.path(), "reopening").0, "completed");

    append(&events, REOPEN_FACT);
    settle(&events, 1800);
    let (state, counts) = boot_read(home.path(), "reopening");

    assert_eq!(state, "open", "the appended reopen is the newest fact");
    assert_eq!(counts.appended, 1, "the appended bytes are scanned");
    assert_eq!(
      counts.scanned_bytes,
      REOPEN_FACT.len() as u64,
      "the scan stops at the appended fact"
    );
    assert_eq!(
      state,
      make_store(home.path()).task_state_fast("reopening").unwrap(),
      "the full read gives the same verdict"
    );
  }

  #[test]
  fn a_rewritten_history_is_walked_again_and_gives_the_new_verdict() {
    let home = tempfile::tempdir().unwrap();
    let events = write_history(home.path(), "rewritten", &format!("{OPEN_TASK}{CLOSE_FACT}"));
    assert_eq!(boot_read(home.path(), "rewritten").0, "completed");

    // Same length as the recorded fact, published by a rename as the store publishes a rewrite.
    let staged = events.with_extension("staged");
    fs::write(&staged, format!("{OPEN_TASK}{ABANDON_FACT}")).unwrap();
    settle(&staged, 7200);
    fs::rename(&staged, &events).unwrap();

    let (state, counts) = boot_read(home.path(), "rewritten");
    assert_eq!(state, "abandoned", "a rewrite is detected");
    assert_eq!(counts.walked, 1, "a rewrite walks in full");
  }

  #[test]
  fn a_truncated_history_is_walked_again_and_gives_the_new_verdict() {
    let home = tempfile::tempdir().unwrap();
    let events = write_history(home.path(), "truncated", &format!("{OPEN_TASK}{CLOSE_FACT}"));
    assert_eq!(boot_read(home.path(), "truncated").0, "completed");

    fs::write(&events, OPEN_TASK).unwrap();
    settle(&events, 7200);

    let (state, counts) = boot_read(home.path(), "truncated");
    assert_eq!(state, "open", "a truncation is detected");
    assert_eq!(counts.walked, 1, "a shrunk history walks in full");
  }

  #[test]
  fn a_rotated_history_walks_in_full_though_its_live_log_grew() {
    let home = tempfile::tempdir().unwrap();
    let events = write_history(home.path(), "rotated", &format!("{OPEN_TASK}{CLOSE_FACT}"));
    assert_eq!(boot_read(home.path(), "rotated").0, "completed");

    // Rotation moves the old lines into a new archive, and the live log is rewritten in place with
    // later events. The live log is longer than the recorded size, so only the new archive keeps
    // this history from an appended scan.
    let archive_dir = layout::archives_dir(&make_store(home.path()).session_dir("rotated"));
    fs::create_dir_all(&archive_dir).unwrap();
    let archive = archive_dir.join("chat_events.2026-W48.jsonl");
    fs::write(&archive, format!("{OPEN_TASK}{CLOSE_FACT}")).unwrap();
    settle(&archive, 3600);
    fs::write(&events, format!("{PLAIN_EVENT}{PLAIN_EVENT}{PLAIN_EVENT}")).unwrap();
    settle(&events, 7200);

    let (state, counts) = boot_read(home.path(), "rotated");
    assert_eq!(state, "completed", "the archived fact is found by the full walk");
    assert_eq!(counts.walked, 1, "a rotated history walks in full");
    assert_eq!(counts.appended, 0, "a rotated history is not scanned as an append");
  }

  #[test]
  fn an_archive_change_is_walked_again_while_the_live_log_keeps_its_identity() {
    let home = tempfile::tempdir().unwrap();
    write_history(home.path(), "archived", OPEN_TASK);
    let archive_dir = layout::archives_dir(&make_store(home.path()).session_dir("archived"));
    fs::create_dir_all(&archive_dir).unwrap();
    let archive = archive_dir.join("chat_events.2026-W48.jsonl");
    fs::write(&archive, OPEN_TASK).unwrap();
    settle(&archive, 3600);
    assert_eq!(boot_read(home.path(), "archived").0, "open");

    // The live log keeps its size and mtime: the walk of the archive is the only thing that
    // changed.
    append(&archive, CLOSE_FACT);
    settle(&archive, 1800);

    let (state, counts) = boot_read(home.path(), "archived");
    assert_eq!(state, "completed", "an archive append is detected");
    assert_eq!(counts.walked, 1, "an archive append walks in full");
  }

  #[test]
  fn a_history_changed_within_the_racy_slack_is_walked_at_each_boot() {
    let home = tempfile::tempdir().unwrap();
    let events = make_store(home.path()).chat_events_path("fresh");
    fs::create_dir_all(events.parent().unwrap()).unwrap();
    fs::write(&events, format!("{OPEN_TASK}{CLOSE_FACT}")).unwrap();

    assert_eq!(boot_read(home.path(), "fresh").0, "completed");
    let (state, counts) = boot_read(home.path(), "fresh");
    assert_eq!(state, "completed");
    assert_eq!(counts.walked, 1, "an unsettled verdict is not carried");
  }

  #[test]
  fn a_pass_keeps_the_rows_it_did_not_look_up() {
    let home = tempfile::tempdir().unwrap();
    write_history(home.path(), "visited", &format!("{OPEN_TASK}{CLOSE_FACT}"));
    let node = make_store(home.path()).session_dir("unvisited");
    fs::create_dir_all(&node).unwrap();
    fs::write(layout::metadata_path(&node), "{}").unwrap();
    let rows = [
      LifecycleProofRow {
        session_id: "visited".to_string(),
        fingerprint: "stale".to_string(),
        state: "open".to_string(),
      },
      LifecycleProofRow {
        session_id: "unvisited".to_string(),
        fingerprint: "live 12 34 unvisited-archives".to_string(),
        state: "completed".to_string(),
      },
    ];
    boot_proof::BootProof::write(home.path(), &[], &rows).unwrap();

    let store = make_store(home.path());
    store.begin_boot_lifecycle_pass(boot_proof::BootProof::read(home.path()).lifecycle_rows());
    assert_eq!(
      store.task_state_fast("visited").unwrap(),
      "completed",
      "the stale row is not served"
    );
    let kept = store.end_boot_lifecycle_pass().unwrap();

    let unvisited = LifecycleProofRow {
      session_id: "unvisited".to_string(),
      fingerprint: "live 12 34 unvisited-archives".to_string(),
      state: "completed".to_string(),
    };
    assert!(
      kept.contains(&unvisited),
      "a row the pass did not look up survives as the proof wrote it"
    );
    let visited: Vec<&LifecycleProofRow> =
      kept.iter().filter(|row| row.session_id == "visited").collect();
    assert_eq!(visited.len(), 1, "the looked-up row is carried once, with its new fingerprint");
    assert_ne!(
      visited[0].fingerprint, "stale",
      "the looked-up row takes the history's current fingerprint"
    );
  }

  #[test]
  fn a_pass_drops_an_unvisited_row_of_the_earlier_digest_form() {
    let home = tempfile::tempdir().unwrap();
    let node = make_store(home.path()).session_dir("earlier");
    fs::create_dir_all(&node).unwrap();
    fs::write(layout::metadata_path(&node), "{}").unwrap();
    let rows = [LifecycleProofRow {
      session_id: "earlier".to_string(),
      fingerprint: sha256_hex("live 12 34 archives"),
      state: "completed".to_string(),
    }];
    boot_proof::BootProof::write(home.path(), &[], &rows).unwrap();

    let store = make_store(home.path());
    store.begin_boot_lifecycle_pass(boot_proof::BootProof::read(home.path()).lifecycle_rows());
    let kept = store.end_boot_lifecycle_pass().unwrap();
    assert!(kept.is_empty(), "a row of the earlier digest form keeps no place in the proof");
  }

  #[test]
  fn a_pass_drops_the_row_of_a_deleted_session() {
    let home = tempfile::tempdir().unwrap();
    let rows = [LifecycleProofRow {
      session_id: "deleted".to_string(),
      fingerprint: "fp-deleted".to_string(),
      state: "open".to_string(),
    }];
    boot_proof::BootProof::write(home.path(), &[], &rows).unwrap();

    let store = make_store(home.path());
    store.begin_boot_lifecycle_pass(boot_proof::BootProof::read(home.path()).lifecycle_rows());
    let kept = store.end_boot_lifecycle_pass().unwrap();
    assert!(kept.is_empty(), "a session without a metadata file keeps no row");
  }

  #[test]
  fn a_corrupt_proof_falls_back_to_the_full_read() {
    let home = tempfile::tempdir().unwrap();
    write_history(home.path(), "corrupt", &format!("{OPEN_TASK}{CLOSE_FACT}"));
    assert_eq!(boot_read(home.path(), "corrupt").0, "completed");

    fs::write(boot_skip_proof_path(home.path()), b"not a proof header\ncorrupt\tfp\tcompleted\n")
      .unwrap();

    let (state, counts) = boot_read(home.path(), "corrupt");
    assert_eq!(state, "completed", "a corrupt proof serves nothing");
    assert_eq!(counts.walked, 1, "a corrupt proof walks the history");
  }

  /// A live close that lands after the port, while the pass is open, is the newest fact of the
  /// lookup that follows it, and the lookup answers what a walk of the history answers.
  #[test]
  fn a_lookup_after_the_port_during_the_pass_gives_the_walks_answer() {
    let home = tempfile::tempdir().unwrap();
    let events = write_history(home.path(), "closed-after-port", OPEN_TASK);
    assert_eq!(boot_read(home.path(), "closed-after-port").0, "open");

    let store = make_store(home.path());
    store.begin_boot_lifecycle_pass(boot_proof::BootProof::read(home.path()).lifecycle_rows());
    assert_eq!(
      store.task_state_fast("closed-after-port").unwrap(),
      "open",
      "the walk-phase lookup is served"
    );

    append(&events, CLOSE_FACT);
    settle(&events, 1800);
    let lookup = store.task_state_fast("closed-after-port").unwrap();
    assert!(store.boot_lifecycle_pass_open(), "the pass stays open while the launches run");
    assert_eq!(lookup, "completed", "the lookup after the port reads the appended close");
    assert_eq!(
      lookup,
      store.task_state("closed-after-port").unwrap(),
      "the full fold gives the same verdict"
    );
    assert_eq!(
      lookup,
      make_store(home.path()).task_state_fast("closed-after-port").unwrap(),
      "a walk outside the pass gives the same verdict"
    );
    store.end_boot_lifecycle_pass().unwrap();
  }
}
