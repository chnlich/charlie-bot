//! Which sessions qualify for the move and which of their files may leave.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_core::config::{CREDENTIALS_DIR_NAME, CREDENTIALS_FILENAME};
use charliebot_core::deadline::Deadline;
use charliebot_core::home::CLAUDE_CONFIG_DIR_NAME;
use charliebot_store::is_staging_name;
use charliebot_store::layout;
use charliebot_store::metadata::{STATUS_FIELD, SessionStatus, read_metadata_value};
use charliebot_store::run_records::{ENDED_AT_FIELD, read_run_metadata};
use charliebot_store::session_lifecycle::{
  last_event_timestamp, latest_closed_at, latest_closed_at_fast,
};
use serde_json::Value;

/// Why a file of a qualifying session stays local.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeptReason {
  /// The server or the CLI reads or writes it.
  Product,
  /// It holds secrets.
  Secret,
  /// A symbolic link, socket or pipe.
  NotRegular,
  /// An open session names it or a folder above it.
  NamedByOpenSession,
  /// A page links it or a folder above it.
  LinkedByPage,
}

impl KeptReason {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Product => "product",
      Self::Secret => "secret",
      Self::NotRegular => "not-a-regular-file",
      Self::NamedByOpenSession => "named-by-open-session",
      Self::LinkedByPage => "linked-by-page",
    }
  }
}

/// A file that may move, with the state it had when it was listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Movable {
  /// The path relative to the session directory.
  pub rel: PathBuf,
  pub size: u64,
  pub mtime_ns: i128,
  pub inode: u64,
}

/// A file that stays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
  pub rel: PathBuf,
  pub size: u64,
  pub reason: KeptReason,
}

/// One qualifying session.
#[derive(Debug, Clone)]
pub struct PlannedSession {
  pub id: String,
  pub dir: PathBuf,
  pub files: Vec<Movable>,
  pub kept: Vec<Kept>,
}

/// What one run would move, and the sessions it could not read.
#[derive(Debug, Default)]
pub struct Plan {
  pub sessions: Vec<PlannedSession>,
  pub unread: Vec<(String, String)>,
}

/// The directories of the sessions under `sessions`, with their ids, sorted.
pub(super) fn session_dirs(sessions: &Path) -> Result<Vec<(String, PathBuf)>> {
  let listing = || format!("reading sessions directory {}", sessions.display());
  let mut found = Vec::new();
  for entry in fs::read_dir(sessions).with_context(listing)? {
    let entry = entry.with_context(listing)?;
    let name = entry.file_name();
    let Some(name) = name.to_str() else { continue };
    if entry.file_type().with_context(listing)?.is_dir() && !is_staging_name(name) {
      found.push((name.to_string(), entry.path()));
    }
  }
  found.sort();
  Ok(found)
}

/// Whether the session is open: neither closed by its task nor archived. A session whose state cannot be read counts
/// as open, so its references keep files.
pub(super) fn is_open(session: &Path) -> bool {
  let status = read_metadata_value(&layout::metadata_path(session))
    .ok()
    .and_then(|value| value.get(STATUS_FIELD).and_then(Value::as_str).map(str::to_string));
  if status.as_deref() == Some(SessionStatus::Archived.as_str()) {
    return false;
  }
  !matches!(latest_closed_at_fast(session), Ok(Some(_)))
}

/// Whether the session qualifies: its latest lifecycle event is a close, that close and its last chat line are both at
/// or before `cutoff` (Unix seconds), and no run of it is live. `full_read` reads the whole chat log.
pub(super) fn qualifies(session: &Path, cutoff: i64, full_read: bool) -> Result<bool> {
  let Some(last) = last_event_timestamp(session)? else { return Ok(false) };
  if last.into_inner().unix_timestamp() > cutoff {
    return Ok(false);
  }
  let closed = if full_read { latest_closed_at(session)? } else { latest_closed_at_fast(session)? };
  match closed {
    Some(closed) if closed.into_inner().unix_timestamp() <= cutoff => Ok(!has_live_run(session)?),
    _ => Ok(false),
  }
}

/// Whether any run record of the session has no end time.
fn has_live_run(session: &Path) -> Result<bool> {
  let runs = layout::runs_dir(session);
  let entries = match fs::read_dir(&runs) {
    Ok(entries) => entries,
    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
    Err(error) => return Err(error).with_context(|| format!("reading {}", runs.display())),
  };
  for entry in entries {
    let path = layout::run_metadata_path(
      &entry.with_context(|| format!("reading {}", runs.display()))?.path(),
    );
    let record = match read_run_metadata(&path) {
      Ok(record) => record,
      Err(error)
        if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) =>
      {
        continue;
      }
      Err(error) => bail!("reading {}: {error:?}", path.display()),
    };
    if record.get(ENDED_AT_FIELD).and_then(Value::as_str).is_none_or(str::is_empty) {
      return Ok(true);
    }
  }
  Ok(false)
}

/// The files of one session, split into those that may move and those the product, a secret rule or their kind keeps.
pub(super) fn walk(session: &Path) -> Result<(Vec<Movable>, Vec<Kept>)> {
  let mut files = Vec::new();
  let mut kept = Vec::new();
  let mut pending = vec![PathBuf::new()];
  while let Some(rel_dir) = pending.pop() {
    let dir = session.join(&rel_dir);
    let listing = || format!("reading {}", dir.display());
    for entry in fs::read_dir(&dir).with_context(listing)? {
      let entry = entry.with_context(listing)?;
      let rel = rel_dir.join(entry.file_name());
      let metadata = entry.metadata().with_context(listing)?;
      if metadata.is_dir() {
        pending.push(rel);
        continue;
      }
      let size = metadata.len();
      let parts: Vec<&OsStr> = rel.iter().collect();
      let reason = if !metadata.is_file() {
        Some(KeptReason::NotRegular)
      } else if holds_secrets(&parts) {
        Some(KeptReason::Secret)
      } else if layout::is_product_file(&parts) {
        Some(KeptReason::Product)
      } else {
        None
      };
      match reason {
        Some(reason) => kept.push(Kept { rel, size, reason }),
        None => {
          files.push(Movable { rel, size, mtime_ns: mtime_ns(&metadata), inode: metadata.ino() })
        }
      }
    }
  }
  files.sort_by(|left, right| left.rel.cmp(&right.rel));
  kept.sort_by(|left, right| left.rel.cmp(&right.rel));
  Ok((files, kept))
}

pub(super) fn mtime_ns(metadata: &fs::Metadata) -> i128 {
  i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec())
}

/// The names the backup's exclusions give as secrets: the secrets file and its copies, `credentials/` and `.claude`.
fn holds_secrets(parts: &[&OsStr]) -> bool {
  let copies = format!("{CREDENTIALS_FILENAME}.");
  parts.iter().any(|part| {
    *part == OsStr::new(CREDENTIALS_FILENAME)
      || *part == OsStr::new(CREDENTIALS_DIR_NAME)
      || *part == OsStr::new(CLAUDE_CONFIG_DIR_NAME)
      || part.as_encoded_bytes().starts_with(copies.as_bytes())
  })
}

/// Every qualifying session with files to move, before the reference search. A session that cannot be read is listed in
/// `unread` and stays whole.
pub(super) fn candidates(
  sessions: &[(String, PathBuf)],
  cutoff: i64,
  deadline: &Deadline,
) -> Result<Plan> {
  let mut plan = Plan::default();
  for (id, dir) in sessions {
    if deadline.expired() {
      anyhow::bail!("session selection incomplete: {}", deadline.stop_reason());
    }
    let read = qualifies(dir, cutoff, false)
      .and_then(|yes| if yes { walk(dir).map(Some) } else { Ok(None) });
    match read {
      Ok(Some((files, kept))) if !files.is_empty() => {
        plan.sessions.push(PlannedSession { id: id.clone(), dir: dir.clone(), files, kept });
      }
      Ok(_) => {}
      Err(error) => plan.unread.push((id.clone(), format!("{error:#}"))),
    }
  }
  Ok(plan)
}
