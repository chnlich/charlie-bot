//! The session-file guard: a scratch entry that the memo or a script of an open, recently used session names is kept.
//! For each session whose chat log changed in the last `USED_WITHIN_DAYS` days and that is not archived, the load reads
//! `memo.md` and the script files directly in the session directory, `scripts/` and `keep/`, and walks no other
//! directory. A path matches in the forms `references::path_forms` gives, and `$HOME/` names the user's home.
//!
//! This guard only adds keeps, so what it cannot read never stops the run: the report names the session, and the other
//! guards judge its entries. Whether a session closed its task takes a read of its whole chat log, so it is asked only
//! of a session whose file names a candidate.

use std::collections::BTreeMap;
use std::fs;
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use charliebot_store::is_staging_name;
use charliebot_store::layout;
use charliebot_store::metadata::{STATUS_FIELD, SessionStatus};
use chrono::{DateTime, Utc};
use serde_json::Value;

use super::closed::ClosedSessions;
use super::references::expand_home_refs;
use super::resume_guard::session_object;
use super::types::Candidate;
use crate::mention_index::MentionIndex;
use charliebot_core::deadline::Deadline;

const USED_WITHIN_DAYS: u64 = 14;
/// The largest file the guard reads. A larger one is reported and not read.
pub(super) const FILE_BYTE_LIMIT: u64 = 1 << 20;
/// The most bytes one load reads. Sessions are read most recently used first, so the bound drops the oldest.
const TOTAL_BYTE_LIMIT: u64 = 256 << 20;
/// The directories under a session directory whose script files the guard reads, beside the session directory itself.
const SCRIPT_DIRS: [&str; 2] = ["scripts", "keep"];
/// The extensions of shell, Python and Node scripts.
const SCRIPT_EXTENSIONS: [&str; 9] = ["sh", "bash", "zsh", "py", "js", "mjs", "cjs", "ts", "mts"];

/// What the guard read and kept, for the run's report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionFilesReport {
  pub kept: usize,
  pub kept_bytes: u64,
  pub sessions_read: usize,
  pub read_bytes: u64,
  pub load_millis: u128,
  /// Each session with a file the guard could not read, with the first reason.
  pub unread: BTreeMap<PathBuf, String>,
}

impl SessionFilesReport {
  /// The `session-files` line, then one `session-unread` line per session that could not be read.
  pub(crate) fn lines(&self) -> Vec<String> {
    let mut lines = vec![format!(
      "session-files\tkept={}\tbytes={}\tsessions_read={}\tread_bytes={}\tload_ms={}",
      self.kept, self.kept_bytes, self.sessions_read, self.read_bytes, self.load_millis
    )];
    lines.extend(self.unread.iter().map(|(session, reason)| {
      let reason = reason.replace(['\t', '\r', '\n'], " ");
      format!("session-unread\t{}\t{reason}", charliebot_core::paths::display(session))
    }));
    lines
  }

  fn unreadable(&mut self, session: &Path, reason: String) {
    self.unread.entry(session.to_path_buf()).or_insert(reason);
  }
}

/// The files read, indexed for lookup by path.
pub(super) struct SessionFiles {
  /// Each file read, with its session directory, in the order of the index's records.
  files: Vec<(PathBuf, PathBuf)>,
  mentions: MentionIndex,
  closed: ClosedSessions,
  report: SessionFilesReport,
}

impl SessionFiles {
  /// Reads the files of the recently used sessions under `sessions`. Only a sessions directory that cannot be listed
  /// is an error. A passed deadline stops the read; the run then removes nothing.
  pub(super) fn load(
    sessions: &Path,
    user_home: &Path,
    now: DateTime<Utc>,
    deadline: &Deadline,
  ) -> Result<Self> {
    let started = Instant::now();
    let home = charliebot_core::paths::display(user_home);
    let mut report = SessionFilesReport::default();
    let mut files = Vec::new();
    let mut texts = Vec::new();
    for session in recently_used(sessions, now, &mut report)? {
      if deadline.expired() {
        break;
      }
      match session_object(&layout::metadata_path(&session)) {
        Ok(Some(metadata))
          if metadata.get(STATUS_FIELD).and_then(Value::as_str)
            == Some(SessionStatus::Archived.as_str()) =>
        {
          continue;
        }
        Ok(_) => {}
        Err(error) => {
          report.unreadable(&session, format!("{error:#}"));
          continue;
        }
      }
      report.sessions_read += 1;
      for file in named_files(&session, &mut report) {
        match read_bounded(&file, TOTAL_BYTE_LIMIT - report.read_bytes) {
          Ok(bytes) => {
            report.read_bytes += bytes.len() as u64;
            let text = expand_home_refs(&String::from_utf8_lossy(&bytes), &home);
            texts.push(Value::String(text));
            files.push((file, session.clone()));
          }
          Err(error) => report.unreadable(&session, format!("{}: {error}", file.display())),
        }
      }
    }
    let mentions = MentionIndex::new(texts);
    report.load_millis = started.elapsed().as_millis();
    Ok(Self { files, mentions, closed: ClosedSessions::default(), report })
  }

  /// The first file of an open session that names `candidate`, counting the keep, or `None` when no such file does.
  pub(super) fn keeping(&mut self, candidate: &Candidate) -> Option<PathBuf> {
    let forms = crate::references::path_forms(&candidate.path);
    for record in self.mentions.naming(&forms) {
      let (file, session) = &self.files[record];
      match self.closed.is_closed(session) {
        Ok(true) => continue,
        Ok(false) => {}
        // A file of this session names the entry, so an unknown close state keeps it.
        Err(error) => self.report.unreadable(session, format!("{error:#}")),
      }
      self.report.kept += 1;
      self.report.kept_bytes += candidate.bytes;
      return Some(file.clone());
    }
    None
  }

  pub(super) fn into_report(self) -> SessionFilesReport {
    self.report
  }
}

/// The session directories used in the last `USED_WITHIN_DAYS` days, most recently used first. A session is used when
/// its live chat log changes; one with no log yet is judged by its metadata file.
fn recently_used(
  sessions: &Path,
  now: DateTime<Utc>,
  report: &mut SessionFilesReport,
) -> Result<Vec<PathBuf>> {
  let listing = || format!("reading sessions directory {}", sessions.display());
  let cutoff = SystemTime::from(now) - Duration::from_secs(USED_WITHIN_DAYS * 86_400);
  let mut recent = Vec::new();
  for entry in fs::read_dir(sessions).with_context(listing)? {
    let entry = entry.with_context(listing)?;
    let session = entry.path();
    if !entry.file_type().with_context(listing)?.is_dir()
      || is_staging_name(&entry.file_name().to_string_lossy())
    {
      continue;
    }
    let used = match modified(&layout::chat_events_path(&session)) {
      Ok(None) => modified(&layout::metadata_path(&session)),
      found => found,
    };
    match used {
      Ok(Some(used)) if used >= cutoff => recent.push((used, session)),
      Ok(_) => {}
      Err(error) => report.unreadable(&session, error.to_string()),
    }
  }
  recent.sort_by(|left, right| right.cmp(left));
  Ok(recent.into_iter().map(|(_, session)| session).collect())
}

fn modified(path: &Path) -> io::Result<Option<SystemTime>> {
  match fs::metadata(path) {
    Ok(metadata) => metadata.modified().map(Some),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error),
  }
}

/// The memo and the script files of one session, sorted. A directory that cannot be listed is reported.
fn named_files(session: &Path, report: &mut SessionFilesReport) -> Vec<PathBuf> {
  let memo = layout::memo_path(session);
  let dirs =
    [session.to_path_buf()].into_iter().chain(SCRIPT_DIRS.iter().map(|name| session.join(name)));
  let mut files = Vec::new();
  for dir in dirs {
    let listed = fs::read_dir(&dir).and_then(|entries| {
      for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let wanted = path == memo
          || path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| SCRIPT_EXTENSIONS.contains(&extension));
        // The entry's own type: a symbolic link is not followed out of the session directory.
        if wanted && entry.file_type()?.is_file() {
          files.push(path);
        }
      }
      Ok(())
    });
    match listed {
      Err(error) if error.kind() != ErrorKind::NotFound => {
        report.unreadable(session, format!("{}: {error}", dir.display()));
      }
      _ => {}
    }
  }
  files.sort();
  files
}

/// The bytes of `path`, when they fit both the file bound and what `remaining` leaves of the total.
fn read_bounded(path: &Path, remaining: u64) -> io::Result<Vec<u8>> {
  let limit = FILE_BYTE_LIMIT.min(remaining);
  let mut bytes = Vec::new();
  File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
  if bytes.len() as u64 > limit {
    let bound = if limit == FILE_BYTE_LIMIT { "file" } else { "total" };
    return Err(io::Error::other(format!("over the {bound} byte bound")));
  }
  Ok(bytes)
}
