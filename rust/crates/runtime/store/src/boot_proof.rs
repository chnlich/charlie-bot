//! The startup-only boot proof: the verdicts the last boot pass left, each beside the identities of the files it was
//! proven from.
//!
//! The file is a header line naming the format version, then one tab-separated row per verdict. A skip row has six
//! fields: it names a node the pass skipped, with the identities of its chat-event log and metadata and the newest run's
//! backend. A lifecycle row has three fields: it names a node's lifecycle verdict with the fingerprint of the history the
//! verdict was walked from, and [`crate::boot_lifecycle`] owns that fingerprint and the rule that serves it. A reader of
//! this version drops a row of any other field count, so a row of a shape it does not know never serves a node.
//!
//! A boot's skip check answers a skipped node from its skip row when both files still carry the recorded identities. A
//! steady-state boot's skip checks therefore cost one stat of each node's log and metadata plus one lookup, and only a
//! node whose files changed since the proof run its own check. A lifecycle row serves its verdict the same way: while the
//! history keeps its fingerprint, the boot reads no history for that verdict. A history whose live log only grew is read
//! from the bytes appended since the row was written; [`crate::boot_lifecycle`] owns that rule.
//!
//! Only skip verdicts are recorded as skip rows. A node the pass kept has no skip row, so the next boot runs its own
//! check, and a node whose files changed after its row was written fails the identity comparison and runs its own check
//! too.
//!
//! The file is startup-only and is never synced: a torn or stale copy names identities that no longer match, so every
//! node it serves was validated against its own files first, and the nodes it cannot serve read their files as before.
//! A marker whose `pass_started_at` is later than the proof's is not a case the proof has to reject: the row's
//! identities, not a timestamp, decide whether a node is served.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::io::ErrorKind;
use std::path::Path;

use charliebot_core::home::boot_skip_proof_path;
use charliebot_core::home::startup_rows;
use charliebot_core::logging::STORE_LOG_TARGET;

/// The format version of the proof file. A file of another version serves no node. Lifecycle rows joined this version
/// without a bump: a reader of the earlier form drops them, and a file the earlier form wrote still serves its skip
/// rows. The lifecycle fingerprint's text form changed the same way, so a row of the earlier digest form is dropped.
const SKIP_PROOF_VERSION: u64 = 1;

/// The identities of the two durable files a node's skip verdict was proven from: its chat-event log and its metadata.
///
/// Both are compared for exact equality, so a node whose log grew, whose metadata was rewritten, or whose file was
/// replaced runs its own check. [`SkipProofSource::read`] reads the pair from the node's session directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SkipProofSource {
  log_size: u64,
  log_mtime_ns: i128,
  meta_size: u64,
  meta_mtime_ns: i128,
}

impl SkipProofSource {
  /// The identity of `session_dir`'s metadata file, or `None` when it is absent or not a regular file. A directory with
  /// no metadata file is not a node, so this one stat answers the walk's existence test as well.
  ///
  /// Any stat error reads as absent, which is what the walk's own `Path::is_file` test answers; a directory entry that
  /// is not a directory fails here with `ENOTDIR`.
  pub fn metadata_file(session_dir: &Path) -> Option<FileStat> {
    file_stat(&crate::layout::metadata_path(session_dir)).ok().flatten().filter(|stat| stat.2)
  }

  /// The identities of `session_dir`'s log and metadata from a metadata identity the caller already read, or `None`
  /// when the log is absent. A node without a log cannot be skipped by the walk's own check either, so the proof writes
  /// no row for it.
  pub fn read(session_dir: &Path, meta: FileStat) -> io::Result<Option<Self>> {
    let Some(log) = file_stat(&crate::layout::chat_events_path(session_dir))? else {
      return Ok(None);
    };
    Ok(Some(Self {
      log_size: log.0,
      log_mtime_ns: log.1,
      meta_size: meta.0,
      meta_mtime_ns: meta.1,
    }))
  }

  /// Whether the log was modified at or after `threshold_ns`, the boot marker's time less the coarse-clock slack.
  pub fn log_changed_since(&self, threshold_ns: i128, slack_ns: i128) -> bool {
    self.log_mtime_ns >= threshold_ns - slack_ns
  }

  /// Whether the metadata file was modified at or after `threshold_ns`, the boot marker's time less the slack.
  pub fn meta_changed_since(&self, threshold_ns: i128, slack_ns: i128) -> bool {
    self.meta_mtime_ns >= threshold_ns - slack_ns
  }
}

/// One skipped node's verdict and the identities it was proven from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkipProofRow {
  pub session_id: String,
  pub source: SkipProofSource,
  /// The newest run's backend, which the skip serves to the display-backend map.
  pub newest_backend: Option<String>,
}

/// One node's lifecycle verdict and the fingerprint of the history it was walked from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LifecycleProofRow {
  pub session_id: String,
  pub fingerprint: String,
  pub state: String,
}

/// The verdicts of one boot pass: the rows the proof named, the sessions the pass looked up, and the rows this pass
/// served or walked with settled files.
///
/// [`crate::boot_lifecycle`] fills and reads it; it lives here so the store's own state names a leaf type, not that
/// module.
pub(crate) struct BootLifecyclePass {
  pub(crate) seeded: HashMap<String, LifecycleProofRow>,
  /// The sessions the pass looked up. A seeded row the pass did not look up is kept as the proof wrote it.
  pub(crate) looked_up: HashSet<String>,
  pub(crate) carried: BTreeMap<String, LifecycleProofRow>,
  pub(crate) counts: LifecycleCounts,
}

/// How a boot pass answered its lifecycle lookups, and the history bytes that its walks and appended scans examined.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct LifecycleCounts {
  /// Lookups answered by a matching proof row, which read no history.
  pub(crate) served: u64,
  /// Lookups that walked the whole history.
  pub(crate) walked: u64,
  /// Lookups that scanned only the bytes appended since the row was written.
  pub(crate) appended: u64,
  /// Bytes examined by the walks and the appended scans together.
  pub(crate) scanned_bytes: u64,
}

/// The rows a boot can serve, keyed by session id for the skip rows.
#[derive(Debug, Default)]
pub struct BootProof {
  skips: HashMap<String, SkipProofRow>,
  lifecycle: Vec<LifecycleProofRow>,
}

impl BootProof {
  /// The proof a home holds, or an empty proof when the file is absent or not a proof of this version. An unreadable
  /// file other than an absence is logged rather than failing the boot: the proof only saves work.
  pub fn read(home: &Path) -> Self {
    let path = boot_skip_proof_path(home);
    charliebot_core::read_tally::note(&path);
    let raw = match std::fs::read(&path) {
      Ok(raw) => raw,
      Err(error) if error.kind() == ErrorKind::NotFound => {
        tracing::info!(target: STORE_LOG_TARGET, path = %path.display(), "boot_proof_absent");
        return Self::default();
      }
      Err(error) => {
        tracing::warn!(target: STORE_LOG_TARGET, path = %path.display(), error = %error, "skip_proof_unreadable");
        return Self::default();
      }
    };
    let Some((proof, dropped)) = parse(&raw) else {
      tracing::warn!(target: STORE_LOG_TARGET, path = %path.display(), size = raw.len(), "skip_proof_malformed");
      return Self::default();
    };
    if dropped > 0 {
      tracing::warn!(target: STORE_LOG_TARGET, path = %path.display(), dropped, "boot_proof_rows_dropped");
    }
    proof
  }

  /// The newest run's backend for a node whose files still carry the identities its row was written with, or `None`
  /// when no row serves this node. The outer `Some` carries the possibly absent backend.
  pub fn served(&self, session_id: &str, source: &SkipProofSource) -> Option<Option<String>> {
    self
      .skips
      .get(session_id)
      .filter(|row| row.source == *source)
      .map(|row| row.newest_backend.clone())
  }

  /// The lifecycle rows the file holds, one per node its last pass served or walked.
  pub fn lifecycle_rows(&self) -> &[LifecycleProofRow] {
    &self.lifecycle
  }

  /// Write the proof a pass left: one skip row per skipped node, then one lifecycle row per node whose verdict the pass
  /// carries. The file is startup-only, so the write takes no sync. A write failure leaves the previous proof in place,
  /// whose rows the next boot validates by identity anyway.
  pub fn write(
    home: &Path,
    skips: &[SkipProofRow],
    lifecycle: &[LifecycleProofRow],
  ) -> io::Result<()> {
    let fields = skips
      .iter()
      .map(|row| {
        vec![
          row.session_id.clone(),
          row.source.log_size.to_string(),
          row.source.log_mtime_ns.to_string(),
          row.source.meta_size.to_string(),
          row.source.meta_mtime_ns.to_string(),
          row.newest_backend.clone().unwrap_or_default(),
        ]
      })
      .chain(
        lifecycle
          .iter()
          .map(|row| vec![row.session_id.clone(), row.fingerprint.clone(), row.state.clone()]),
      )
      .collect::<Vec<_>>();
    startup_rows::write(&boot_skip_proof_path(home), SKIP_PROOF_VERSION, &fields)
  }
}

/// The proof that a file's bytes hold, and the number of rows it dropped, or `None` when its header is not this
/// version. A row whose fields do not parse, or whose field count is no row shape of this version, is dropped: its node
/// then runs its own check instead of being served a verdict nobody recorded.
fn parse(raw: &[u8]) -> Option<(BootProof, usize)> {
  let rows = startup_rows::parse(raw, SKIP_PROOF_VERSION)?;
  let mut proof = BootProof::default();
  let mut dropped = 0;
  for fields in &rows {
    match fields.as_slice() {
      [_, _, _, _, _, _] => match parse_skip_row(fields) {
        Some(row) => {
          proof.skips.insert(row.session_id.clone(), row);
        }
        None => dropped += 1,
      },
      [session_id, fingerprint, state] => proof.lifecycle.push(LifecycleProofRow {
        session_id: session_id.clone(),
        fingerprint: fingerprint.clone(),
        state: state.clone(),
      }),
      _ => dropped += 1,
    }
  }
  Some((proof, dropped))
}

/// One skip row of the proof file, or `None` when a field does not parse.
fn parse_skip_row(fields: &[String]) -> Option<SkipProofRow> {
  let [session_id, log_size, log_mtime_ns, meta_size, meta_mtime_ns, backend] = fields else {
    return None;
  };
  let source = SkipProofSource {
    log_size: log_size.parse().ok()?,
    log_mtime_ns: log_mtime_ns.parse().ok()?,
    meta_size: meta_size.parse().ok()?,
    meta_mtime_ns: meta_mtime_ns.parse().ok()?,
  };
  let newest_backend = (!backend.is_empty()).then(|| backend.clone());
  Some(SkipProofRow { session_id: session_id.clone(), source, newest_backend })
}

/// A file's `(size, mtime_ns, is_file)`. The third field lets the one stat of the metadata file answer both the walk's
/// existence test and the proof's identity check.
pub type FileStat = (u64, i128, bool);

/// A file's [`FileStat`], or `None` when it is absent. Another read error is returned to the caller, which the skip
/// check turns into a failing node, as its own stat does.
fn file_stat(path: &Path) -> io::Result<Option<FileStat>> {
  use std::os::unix::fs::MetadataExt;
  match std::fs::metadata(path) {
    Ok(metadata) => Ok(Some((
      metadata.size(),
      charliebot_core::timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec()),
      metadata.is_file(),
    ))),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn row(session: &str, backend: Option<&str>) -> SkipProofRow {
    SkipProofRow {
      session_id: session.to_string(),
      source: SkipProofSource { log_size: 12, log_mtime_ns: 34, meta_size: 56, meta_mtime_ns: 78 },
      newest_backend: backend.map(str::to_string),
    }
  }

  fn lifecycle(session: &str, state: &str) -> LifecycleProofRow {
    LifecycleProofRow {
      session_id: session.to_string(),
      fingerprint: format!("fp-{session}"),
      state: state.to_string(),
    }
  }

  #[test]
  fn a_written_proof_serves_only_the_rows_whose_identities_still_hold() {
    let home = tempfile::tempdir().expect("temporary directory exists");
    BootProof::write(
      home.path(),
      &[row("open-none", None), row("open-backend", Some("claude:main"))],
      &[],
    )
    .expect("the proof writes");
    let proof = BootProof::read(home.path());
    let source = row("open-none", None).source;
    assert_eq!(proof.served("open-none", &source), Some(None));
    assert_eq!(proof.served("open-backend", &source), Some(Some("claude:main".to_string())));
    assert_eq!(proof.served("absent", &source), None, "a node with no row runs its own check");

    let changed = SkipProofSource { log_size: 13, ..source };
    assert_eq!(
      proof.served("open-none", &changed),
      None,
      "a changed log runs the node's own check"
    );
    let changed = SkipProofSource { meta_mtime_ns: 79, ..source };
    assert_eq!(
      proof.served("open-none", &changed),
      None,
      "a changed metadata file runs the node's own check"
    );
  }

  #[test]
  fn a_missing_torn_or_foreign_proof_serves_no_node() {
    let home = tempfile::tempdir().expect("temporary directory exists");
    let source = row("open-none", None).source;
    assert_eq!(
      BootProof::read(home.path()).served("open-none", &source),
      None,
      "an absent proof serves nothing"
    );

    let path = boot_skip_proof_path(home.path());
    std::fs::create_dir_all(path.parent().expect("the proof path has a parent"))
      .expect("the state directory exists");
    std::fs::write(
      &path,
      format!("{{\"version\": {SKIP_PROOF_VERSION}}}\nopen-none\t12\t34\t56\n"),
    )
    .expect("the torn proof writes");
    assert_eq!(
      BootProof::read(home.path()).served("open-none", &source),
      None,
      "a torn row serves nothing"
    );

    let foreign =
      format!("{{\"version\": {}}}\nopen-none\t12\t34\t56\t78\t\n", SKIP_PROOF_VERSION + 1);
    std::fs::write(&path, foreign).expect("the foreign proof writes");
    assert_eq!(
      BootProof::read(home.path()).served("open-none", &source),
      None,
      "a foreign version serves nothing"
    );
  }

  #[test]
  fn skip_and_lifecycle_rows_round_trip_under_one_header() {
    let home = tempfile::tempdir().expect("temporary directory exists");
    let rows = [lifecycle("node-a", "open"), lifecycle("node-b", "completed")];
    BootProof::write(home.path(), &[row("skipped", Some("claude:main"))], &rows)
      .expect("the proof writes");

    let proof = BootProof::read(home.path());
    let source = row("skipped", None).source;
    assert_eq!(proof.served("skipped", &source), Some(Some("claude:main".to_string())));
    assert_eq!(proof.lifecycle_rows(), rows.as_slice());
  }

  #[test]
  fn a_row_of_no_known_shape_is_dropped_and_the_others_still_serve() {
    let home = tempfile::tempdir().expect("temporary directory exists");
    let path = boot_skip_proof_path(home.path());
    std::fs::create_dir_all(path.parent().expect("the proof path has a parent"))
      .expect("the state directory exists");
    let text = format!(
      "{{\"version\": {SKIP_PROOF_VERSION}}}\nfour\tfields\tare\tnot\ta\tshape\tnor\tthis\nnode-a\tfp\topen\n"
    );
    std::fs::write(&path, text).expect("the proof writes");

    let proof = BootProof::read(home.path());
    let kept = LifecycleProofRow {
      session_id: "node-a".to_string(),
      fingerprint: "fp".to_string(),
      state: "open".to_string(),
    };
    assert_eq!(proof.lifecycle_rows(), [kept].as_slice());
  }
}
