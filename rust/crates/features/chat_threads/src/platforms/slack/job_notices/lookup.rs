//! Finds the sessions that submitted jobs, from the submit command's output in their run logs. The search is bounded by
//! time: only sessions whose chat log, and run logs that, were written at or after `since` are read.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use anyhow::{Context, Result};
use charliebot_store::layout;
use charliebot_store::run_logs::{self, COMPRESSED_SUFFIX, RAW_LOG_NAME};
use regex::bytes::Regex;

use super::post::Job;

const READERS: usize = 8;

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
