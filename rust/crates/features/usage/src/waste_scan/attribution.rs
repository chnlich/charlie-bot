//! Attributes each usage row to its run, session and role. The routes follow
//! `token_waste_research` 03_map.py: the row's own run id, then the transcript's native session id,
//! then the origin's run, then the origin's session. Under a native id or a session, the run is
//! chosen by time.

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

use charliebot_core::run_kind::RunKind;
use jiff::Timestamp;
use regex::Regex;

use super::types::{RunMeta, SessionMeta};
use crate::record_id::{CALL_PREFIX, RUN_PREFIX};

const UUID: &str = r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}";

/// The latest runs under one key that a call's time is checked against, newest first.
const CANDIDATES_CHECKED: usize = 4;

/// The run and session of one usage row, and the role of its run.
pub(crate) struct Attribution {
  pub run_id: Option<String>,
  pub session_id: Option<String>,
  pub role: String,
}

/// A run that can take a call, in whole seconds. An open run ends at the largest second.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Candidate {
  started: i64,
  ended: i64,
  run_id: String,
}

pub(crate) struct Attributor<'a> {
  runs: &'a BTreeMap<String, RunMeta>,
  sessions: &'a BTreeMap<String, SessionMeta>,
  by_native: HashMap<String, Vec<Candidate>>,
  by_session: HashMap<String, Vec<Candidate>>,
}

impl<'a> Attributor<'a> {
  /// Indexes every run, not only the runs in the window: a call can belong to a run that started
  /// before it.
  pub(crate) fn new(
    runs: &'a BTreeMap<String, RunMeta>,
    sessions: &'a BTreeMap<String, SessionMeta>,
  ) -> Self {
    let mut by_native = HashMap::<String, Vec<Candidate>>::new();
    let mut by_session = HashMap::<String, Vec<Candidate>>::new();
    for run in runs.values() {
      let Some(started) = run.started_at else { continue };
      let candidate = Candidate {
        started: started.as_second(),
        ended: run.ended_at.map_or(i64::MAX, |ended| ended.as_second()),
        run_id: run.id.clone(),
      };
      if let Some(native) = &run.native_session_id {
        by_native.entry(native.clone()).or_default().push(candidate.clone());
      }
      by_session.entry(run.session_id.clone()).or_default().push(candidate);
    }
    for candidates in by_native.values_mut().chain(by_session.values_mut()) {
      candidates.sort();
    }
    Self { runs, sessions, by_native, by_session }
  }

  /// Attributes one usage row recorded at `at` and captured from `origin`.
  pub(crate) fn attribute(&self, record_id: &str, origin: &str, at: Timestamp) -> Attribution {
    let origin = Origin::parse(origin);
    let run_id = self.run_for(record_id, &origin, at.as_second());
    let run = run_id.as_ref().and_then(|id| self.runs.get(id));
    let session_id = run.map(|run| run.session_id.clone()).or(origin.session);
    let role = match run {
      Some(run) => role_for_run(run, self.sessions),
      None => "unattributed".to_string(),
    };
    Attribution { run_id, session_id, role }
  }

  fn run_for(&self, record_id: &str, origin: &Origin, at: i64) -> Option<String> {
    if let Some(run) = record_run_id(record_id) {
      return Some(run.to_string()).filter(|id| self.runs.contains_key(id));
    }
    if let Some(candidates) = origin.native.as_ref().and_then(|native| self.by_native.get(native)) {
      return pick(candidates, at);
    }
    if let Some(run) = origin.run.as_ref().filter(|id| self.runs.contains_key(*id)) {
      return Some(run.clone());
    }
    let candidates = origin.session.as_ref().and_then(|session| self.by_session.get(session))?;
    pick(candidates, at)
  }
}

/// The message id of a usage row: the part after its kind prefix and its run. A run log records the
/// same id.
pub(crate) fn call_id_of(record_id: &str) -> Option<String> {
  record_id
    .split_once(':')
    .map(|(_, rest)| rest.rsplit_once('/').map_or(rest, |(_, id)| id).to_string())
}

/// The run a `call:` or `run:` row names by its id, which is the part before the message id.
fn record_run_id(record_id: &str) -> Option<&str> {
  record_id
    .strip_prefix(CALL_PREFIX)
    .or_else(|| record_id.strip_prefix(RUN_PREFIX))
    .map(|rest| rest.split_once('/').map_or(rest, |(run, _)| run))
}

/// The run for a call at `at`: the first of the latest candidates whose span covers it, else the
/// latest run that started before it. A call before every candidate has no run.
fn pick(candidates: &[Candidate], at: i64) -> Option<String> {
  let before = candidates.partition_point(|candidate| candidate.started <= at);
  let latest = before.checked_sub(1)?;
  let covering = candidates[latest.saturating_sub(CANDIDATES_CHECKED - 1)..=latest]
    .iter()
    .rev()
    .find(|candidate| candidate.ended >= at);
  Some(covering.unwrap_or(&candidates[latest]).run_id.clone())
}

/// The ids that a row's origin path or transcript name.
struct Origin {
  session: Option<String>,
  run: Option<String>,
  native: Option<String>,
}

impl Origin {
  fn parse(origin: &str) -> Self {
    let placed = session_origin().captures(origin);
    Self {
      session: placed.as_ref().and_then(|found| found.get(1)).map(|id| id.as_str().to_string()),
      run: placed.as_ref().and_then(|found| found.get(2)).map(|id| id.as_str().to_string()),
      native: native_session_of(origin),
    }
  }
}

fn session_origin() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(&format!(
      r"sessions[-/]({uuid})(?:[-/]data[-/]runs[-/]([0-9a-f]{{8}}-[0-9a-f-]{{27}}))?",
      uuid = UUID
    ))
    .expect("the session origin expression is valid")
  })
}

fn uuid_pattern() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| Regex::new(UUID).expect("the UUID expression is valid"))
}

/// The last UUID that names a transcript: one followed by a file name ending in `.jsonl`, or by a
/// `subagents` path.
fn native_session_of(origin: &str) -> Option<String> {
  uuid_pattern()
    .find_iter(origin)
    .filter(|found| {
      let rest = &origin[found.end()..];
      rest.starts_with("/subagents/") || (rest.ends_with(".jsonl") && !rest.contains('/'))
    })
    .last()
    .map(|found| found.as_str().to_string())
}

fn role_for_run(run: &RunMeta, sessions: &BTreeMap<String, SessionMeta>) -> String {
  let scheduled = std::iter::successors(sessions.get(&run.session_id), |session| {
    session.parent_id.as_deref().and_then(|parent| sessions.get(parent))
  })
  .any(|session| session.scheduled);
  if scheduled {
    return format!("scheduled:{}", run.kind.as_str());
  }
  match run.kind {
    RunKind::Work => sessions
      .get(&run.session_id)
      .and_then(|session| session.task_type.as_deref())
      .map_or_else(|| "work:untyped".to_string(), |task| format!("work:{task}")),
    RunKind::ManagerTurn
    | RunKind::Review
    | RunKind::Iteration
    | RunKind::ScheduledStep
    | RunKind::ConditionsCheck => run.kind.as_str().to_string(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn pick_takes_the_covering_run_then_the_latest_earlier_one() {
    let candidates = [
      Candidate { started: 10, ended: 20, run_id: "first".to_string() },
      Candidate { started: 30, ended: 40, run_id: "second".to_string() },
      Candidate { started: 50, ended: i64::MAX, run_id: "open".to_string() },
    ];
    assert_eq!(pick(&candidates, 35).as_deref(), Some("second"));
    assert_eq!(pick(&candidates, 45).as_deref(), Some("second"));
    assert_eq!(pick(&candidates, 60).as_deref(), Some("open"));
    assert_eq!(pick(&candidates, 5), None);
  }

  #[test]
  fn origins_yield_session_run_and_transcript_id() {
    let session = "a0000000-0000-4000-8000-000000000001";
    let run = "b0000000-0000-4000-8000-000000000001";
    let transcript = "c0000000-0000-4000-8000-000000000001";
    let managed =
      format!("/home/x/.claude/projects/-x-sessions-{session}-data-runs-{run}/{transcript}.jsonl");
    let parsed = Origin::parse(&managed);
    assert_eq!(parsed.session.as_deref(), Some(session));
    assert_eq!(parsed.run.as_deref(), Some(run));
    assert_eq!(parsed.native.as_deref(), Some(transcript));

    let worktree = format!("/home/x/.claude/projects/-home-x-worktrees-repo/{transcript}.jsonl");
    let parsed = Origin::parse(&worktree);
    assert_eq!(parsed.session, None);
    assert_eq!(parsed.native.as_deref(), Some(transcript));

    let codex =
      format!("/home/x/.codex/sessions/2026/12/10/rollout-2026-12-10T08-00-00-{transcript}.jsonl");
    assert_eq!(Origin::parse(&codex).native.as_deref(), Some(transcript));
  }

  #[test]
  fn record_ids_name_their_run_and_message() {
    assert_eq!(record_run_id("call:run-a/msg_1"), Some("run-a"));
    assert_eq!(call_id_of("call:run-a/msg_1").as_deref(), Some("msg_1"));
    assert_eq!(call_id_of("claude:msg_2").as_deref(), Some("msg_2"));
    assert_eq!(record_run_id("claude:msg_2"), None);
  }
}
