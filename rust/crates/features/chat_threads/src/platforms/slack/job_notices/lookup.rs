//! Finds the sessions that submitted jobs, from the submit command's output in their run logs and from the
//! sessions' launch and trigger records. Both searches are bounded by time: only sessions whose chat log, run
//! logs, or record directories were written at or after `since` are read.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use anyhow::{Context, Result};
use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_store::layout;
use charliebot_store::run_logs::{self, COMPRESSED_SUFFIX, RAW_LOG_NAME};
use charliebot_store::trigger_files;
use chrono::{DateTime, Utc};
use regex::bytes::Regex;

use super::post::Job;

const READERS: usize = 8;
/// The most launch and trigger record files one [`record_hits`] call reads. Past it the call returns no hits:
/// a partial scan could name one session while another session's unread record names the job too, and a wrong
/// session is worse than the fallback.
const MAX_RECORD_READS: usize = 50_000;

/// The sessions whose run logs print a submit of each of `jobs`, keyed by `<cluster>-<id>`. A job no log names has no
/// entry.
pub(super) fn submitters(
  sessions_dir: &Path,
  jobs: &[Job],
  since: SystemTime,
) -> Result<HashMap<String, BTreeSet<String>>> {
  if jobs.is_empty() {
    return Ok(HashMap::new());
  }
  let names: BTreeSet<String> = jobs.iter().map(key).map(|name| regex::escape(&name)).collect();
  let names = names.into_iter().collect::<Vec<_>>().join("|");
  // A job id is a whole word: `…-12` must not match the submit of job 123.
  let pattern =
    Regex::new(&format!(r"Run ID: ({names})(?:[^0-9A-Za-z_]|$)|run ({names}) is in your queue"))?;
  let logs = recent_logs(sessions_dir, since)?;
  let found: Mutex<HashMap<String, BTreeSet<String>>> = Mutex::default();
  let next = AtomicUsize::new(0);
  std::thread::scope(|scope| {
    for _ in 0..READERS {
      scope.spawn(|| {
        while let Some((session, log)) = logs.get(next.fetch_add(1, Ordering::Relaxed)) {
          match names_in(log, &pattern) {
            Ok(names) => {
              let mut found = found.lock().expect("the result map is not poisoned");
              for name in names {
                found.entry(name).or_default().insert(session.clone());
              }
            }
            // One damaged log must not stop every alert. The job it names finds no session and reaches a person.
            Err(error) => tracing::warn!(log = %log.display(), %error, "job_notice_log_unreadable"),
          }
        }
      });
    }
  });
  Ok(found.into_inner().expect("the result map is not poisoned"))
}

/// The key of `job` in the result of [`submitters`].
pub(super) fn key(job: &Job) -> String {
  format!("{}-{}", job.cluster, job.id)
}

/// `(session id, plain log path)` of every raw run log written at or after `since`.
fn recent_logs(sessions_dir: &Path, since: SystemTime) -> Result<Vec<(String, PathBuf)>> {
  let recent =
    |path: &Path| fs::metadata(path).and_then(|meta| meta.modified()).is_ok_and(|at| at >= since);
  let mut logs = Vec::new();
  for session in
    fs::read_dir(sessions_dir).with_context(|| format!("read {}", sessions_dir.display()))?
  {
    let dir = session?.path();
    if !recent(&layout::chat_events_path(&dir)) {
      continue;
    }
    let Some(id) = dir.file_name().and_then(|name| name.to_str()) else { continue };
    let Ok(runs) = fs::read_dir(layout::runs_dir(&dir)) else { continue };
    for run in runs {
      let Ok(files) = fs::read_dir(run?.path()) else { continue };
      for file in files {
        let path = file?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else { continue };
        if name.starts_with(RAW_LOG_NAME) && run_logs::is_run_log_name(name) && recent(&path) {
          let plain = name.strip_suffix(COMPRESSED_SUFFIX).unwrap_or(name);
          logs.push((id.to_string(), path.with_file_name(plain)));
        }
      }
    }
  }
  Ok(logs)
}

/// The job keys that the log at `plain` prints a submit of.
fn names_in(plain: &Path, pattern: &Regex) -> std::io::Result<BTreeSet<String>> {
  let mut names = BTreeSet::new();
  let Some(log) = run_logs::open(plain)? else { return Ok(names) };
  let mut reader = BufReader::with_capacity(1 << 18, log);
  let mut line = Vec::new();
  while reader.read_until(b'\n', &mut line)? > 0 {
    for found in pattern.captures_iter(&line) {
      if let Some(name) = found.get(1).or_else(|| found.get(2)) {
        names.insert(String::from_utf8_lossy(name.as_bytes()).into_owned());
      }
    }
    line.clear();
  }
  Ok(names)
}

/// One record that names a job: when it was written, and whether by the run id or only by the job file's name.
#[derive(Clone, Copy)]
pub(super) struct RecordHit {
  at: SystemTime,
  by_id: bool,
}

/// Keyed by `<cluster>-<id>`, then by session id.
pub(super) type RecordHits = HashMap<String, BTreeMap<String, Vec<RecordHit>>>;

/// The records written in `[since, until]` that name any of `jobs`. A launch record names a job through its
/// `cmd`; a trigger record through its `message`.
pub(super) fn record_hits(
  sessions_dir: &Path,
  jobs: &[Job],
  since: SystemTime,
  until: SystemTime,
) -> Result<RecordHits> {
  let mut scan = RecordScan::new(jobs, since, until);
  for session in
    fs::read_dir(sessions_dir).with_context(|| format!("read {}", sessions_dir.display()))?
  {
    let dir = session?.path();
    if !record_dirs_recent(&dir, since) {
      continue;
    }
    let Some(id) = dir.file_name().and_then(|name| name.to_str()) else { continue };
    scan.session(&dir, id);
    if scan.over {
      break;
    }
  }
  Ok(scan.hits)
}

/// The sessions `hits` names for each of `keys` by a record written in `[since, until]`, keyed by
/// `<cluster>-<id>` like [`submitters`]. Records that carry the run id decide; the job name counts only for a
/// job whose run id no record in the window carries.
pub(super) fn recorded(
  hits: &RecordHits,
  keys: &BTreeSet<String>,
  since: SystemTime,
  until: SystemTime,
) -> HashMap<String, BTreeSet<String>> {
  let mut found = HashMap::new();
  for key in keys {
    let Some(by_session) = hits.get(key) else { continue };
    let named = |by_id: bool| -> BTreeSet<String> {
      by_session
        .iter()
        .filter(|(_, records)| {
          records.iter().any(|hit| hit.by_id == by_id && hit.at >= since && hit.at <= until)
        })
        .map(|(session, _)| session.clone())
        .collect()
    };
    let mut sessions = named(true);
    if sessions.is_empty() {
      sessions = named(false);
    }
    if !sessions.is_empty() {
      found.insert(key.clone(), sessions);
    }
  }
  found
}

/// Which record field names a job and which timestamp bounds it.
#[derive(Clone, Copy)]
enum RecordField {
  /// A launch's `metadata.json`: `cmd` names the job, `started_at` bounds the record.
  Launch,
  /// A trigger's `*.json`: `message` names the job, `created_at` bounds the record.
  Trigger,
}

/// The record-file half of [`record_hits`]: the patterns, the window, the budget, and the hits.
struct RecordScan {
  /// Matches any job key or name in a record's raw bytes: the cheap gate before the JSON parse.
  any: Option<Regex>,
  /// The `<cluster>-<id>` run ids, matched as whole words.
  key_pattern: Option<Regex>,
  /// The job file names, matched as whole words.
  name_pattern: Option<Regex>,
  /// Job file name to the job keys it names: one name can serve several runs of one job file.
  name_keys: HashMap<String, BTreeSet<String>>,
  since: DateTime<Utc>,
  until: DateTime<Utc>,
  hits: RecordHits,
  reads: usize,
  /// The scan read more files than its budget: `hits` stays empty so every open job reaches the fallback.
  over: bool,
}

impl RecordScan {
  fn new(jobs: &[Job], since: SystemTime, until: SystemTime) -> Self {
    // A record names a job by its run id, the `Run ID:` form `<cluster>-<id>`, or by the job file's name.
    let mut keys = BTreeSet::new();
    let mut name_keys: HashMap<String, BTreeSet<String>> = HashMap::new();
    for job in jobs {
      let job_key = key(job);
      keys.insert(job_key.clone());
      if let Some(name) = &job.name {
        name_keys.entry(name.clone()).or_default().insert(job_key);
      }
    }
    let literals: BTreeSet<String> =
      keys.iter().cloned().chain(name_keys.keys().cloned()).collect();
    Self {
      any: alternation(&literals),
      key_pattern: alternation(&keys),
      name_pattern: alternation(&name_keys.keys().cloned().collect::<BTreeSet<_>>()),
      name_keys,
      since: DateTime::<Utc>::from(since),
      until: DateTime::<Utc>::from(until),
      hits: HashMap::new(),
      reads: 0,
      over: false,
    }
  }

  /// Read the launch and trigger records of one session.
  fn session(&mut self, session_dir: &Path, session: &str) {
    let since = SystemTime::from(self.since);
    let mut files: Vec<(PathBuf, RecordField)> = launch_records(session_dir, since)
      .into_iter()
      .map(|path| (path, RecordField::Launch))
      .collect();
    let triggers = layout::triggers_dir(session_dir);
    if let Ok(records) = trigger_files::iter_trigger_record_stats(&triggers) {
      files.extend(records.into_iter().filter_map(|(path, meta)| {
        meta.modified().ok().filter(|at| *at >= since).map(|_| (path, RecordField::Trigger))
      }));
    }
    for (path, field) in files {
      self.reads += 1;
      if self.reads > MAX_RECORD_READS {
        tracing::warn!(reads = self.reads, "job_notice_record_scan_over_budget");
        self.over = true;
        self.hits.clear();
        return;
      }
      self.file(&path, field, session);
    }
  }

  /// Read one record file and, when its naming field holds a job key or name written in the window, add the
  /// session to `hits`.
  fn file(&mut self, path: &Path, field: RecordField, session: &str) {
    let (Some(any), Some(key_pattern)) = (&self.any, &self.key_pattern) else { return };
    let Ok(bytes) = fs::read(path) else { return };
    if !any.is_match(&bytes) {
      return;
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
      tracing::warn!(record = %path.display(), "job_notice_record_unreadable");
      return;
    };
    let (text, stamp) = match field {
      RecordField::Launch => (
        value.get("cmd").and_then(|v| v.as_str()),
        value.get("started_at").and_then(|v| v.as_str()),
      ),
      RecordField::Trigger => (
        value.get("message").and_then(|v| v.as_str()),
        value.get("created_at").and_then(|v| v.as_str()),
      ),
    };
    let (Some(text), Some(stamp)) = (text, stamp) else { return };
    // Job key to whether the record carries its run id.
    let mut named: BTreeMap<String, bool> =
      word_matches(key_pattern, text.as_bytes()).into_iter().map(|key| (key, true)).collect();
    if let Some(name_pattern) = &self.name_pattern {
      for name in word_matches(name_pattern, text.as_bytes()) {
        for key in self.name_keys.get(&name).into_iter().flatten() {
          named.entry(key.clone()).or_insert(false);
        }
      }
    }
    if named.is_empty() {
      return;
    }
    let Ok(at) = DateTime::parse_from_rfc3339(stamp) else {
      tracing::warn!(record = %path.display(), "job_notice_record_bad_time");
      return;
    };
    let at = at.with_timezone(&Utc);
    if at < self.since || at > self.until {
      return;
    }
    let at = SystemTime::from(at);
    for (key, by_id) in named {
      let sessions = self.hits.entry(key).or_default();
      sessions.entry(session.to_string()).or_default().push(RecordHit { at, by_id });
    }
  }
}

/// The paths of a session's launch records whose file was written at or after `since`: a record's own
/// timestamp is what bounds it, and the write time only skips records that cannot be in the window.
fn launch_records(session_dir: &Path, since: SystemTime) -> Vec<PathBuf> {
  let mut records = Vec::new();
  let Ok(launches) = fs::read_dir(layout::launches_dir(session_dir)) else { return records };
  for launch in launches.flatten() {
    let path = launch.path().join(METADATA_FILE_NAME);
    if fs::metadata(&path).and_then(|meta| meta.modified()).is_ok_and(|at| at >= since) {
      records.push(path);
    }
  }
  records
}

/// Whether the session's launch or trigger directory changed at or after `since`: the gate before reading the
/// records inside. A record written in the window always added or moved a file in one of them.
fn record_dirs_recent(session_dir: &Path, since: SystemTime) -> bool {
  let recent =
    |dir: PathBuf| fs::metadata(dir).and_then(|meta| meta.modified()).is_ok_and(|at| at >= since);
  recent(layout::launches_dir(session_dir)) || recent(layout::triggers_dir(session_dir))
}

/// A regex that matches any of `literals`, longest first so a literal that prefixes a longer one never shadows
/// it. Callers check the bytes beside each match themselves, which keeps two matches separated by a single
/// byte both visible.
fn alternation(literals: &BTreeSet<String>) -> Option<Regex> {
  if literals.is_empty() {
    return None;
  }
  let mut sorted: Vec<&String> = literals.iter().collect();
  sorted.sort_by_key(|literal| std::cmp::Reverse(literal.len()));
  let pattern = sorted.iter().map(|literal| regex::escape(literal)).collect::<Vec<_>>().join("|");
  Regex::new(&format!("({pattern})")).ok()
}

/// The literals `pattern` matches in `haystack` that stand alone: no `[0-9A-Za-z_-]` byte beside the match.
fn word_matches(pattern: &Regex, haystack: &[u8]) -> Vec<String> {
  let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-';
  pattern
    .captures_iter(haystack)
    .filter_map(|found| {
      let found = found.get(1)?;
      let bounded = (found.start() == 0 || !word(haystack[found.start() - 1]))
        && (found.end() == haystack.len() || !word(haystack[found.end()]));
      bounded.then(|| String::from_utf8_lossy(found.as_bytes()).into_owned())
    })
    .collect()
}
