//! Fixtures for the taste-match tests: a temporary home with a manager session's pages, its chat events and the taste
//! rows. A page's open decisions come from a sidecar file beside the page, read by the page-forks reader that this
//! module registers.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use charliebot_core::config::sessions_dir_in;
use charliebot_core::event_types;
use charliebot_services::taste_hooks::{ApproverAnswer, PageForksReader};
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::layout;
use charliebot_tasks::{cold_read, page_read};
use serde_json::{Value, json};
use tempfile::TempDir;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::store::{self, Row, RowKind, Source, SourceRef};

/// The manager session that the tests' pages belong to.
pub const SESSION: &str = "s1";

/// A temporary profile home.
pub struct Home {
  dir: TempDir,
}

impl Home {
  pub fn new() -> Home {
    Home { dir: tempfile::tempdir().expect("a temporary home is available") }
  }

  pub fn path(&self) -> &Path {
    self.dir.path()
  }

  pub fn session_dir(&self, session: &str) -> PathBuf {
    sessions_dir_in(self.path()).join(session)
  }

  /// Writes an HTML page into `session` that one cold read has read and listed no code on, with the open decisions
  /// `open`, which the page-forks reader reports.
  pub fn page(&self, session: &str, name: &str, body: &str, open: &[&str]) -> PathBuf {
    let path = self.unread_page(session, name, body, open);
    self.read(session, &path);
    path
  }

  /// Writes the page of `page` with no cold read.
  pub fn unread_page(&self, session: &str, name: &str, body: &str, open: &[&str]) -> PathBuf {
    let dir = self.session_dir(session);
    fs::create_dir_all(&dir).expect("the session directory is created");
    let path = dir.join(name);
    fs::write(&path, format!("<!DOCTYPE html><html><body>{body}</body></html>"))
      .expect("the page writes");
    fs::write(path.with_extension("forks"), open.join("\n")).expect("the open decisions write");
    path
  }

  /// Writes the settled lines of the page at `page`, which the page-forks reader reports, one per line.
  pub fn settle(&self, page: &Path, lines: &[&str]) {
    fs::write(page.with_extension("settled"), lines.join("\n")).expect("the settled lines write");
  }

  /// Writes the metadata of `session`, whose task parent is `parent`. Its task names the parent node as approver
  /// when `parent_approved`; a session without a task is approved by the user.
  pub fn metadata(&self, session: &str, parent: Option<&str>, parent_approved: bool) {
    let task = if parent_approved { json!({ "approver": "parent" }) } else { Value::Null };
    let value = json!({
      "id": session,
      "name": session,
      "profile": "manager",
      "task_parent_id": parent,
      "task": task,
    });
    let dir = self.session_dir(session);
    fs::create_dir_all(&dir).expect("the session directory is created");
    fs::write(layout::metadata_path(&dir), value.to_string()).expect("the metadata writes");
  }

  /// Appends a cold read of `page` that lists no code to the chat events of `session`.
  pub fn read(&self, session: &str, page: &Path) {
    let mut events = self.stored_events(session);
    events.push(json!({
      "type": event_types::COLD_READ_CHECK,
      "name": cold_read::PAGE,
      (page_read::PAGE_FIELD): page,
      (page_read::READ_ID_FIELD): page,
      (page_read::FINDINGS_FIELD): [],
    }));
    self.write_events(session, &events);
  }

  /// Replaces the chat events of `session` with `events`; its cold reads stay.
  pub fn events(&self, session: &str, events: &[Value]) {
    let mut all = self.stored_events(session);
    all.retain(|event| event["type"] == event_types::COLD_READ_CHECK);
    all.extend_from_slice(events);
    self.write_events(session, &all);
  }

  fn stored_events(&self, session: &str) -> Vec<Value> {
    let path = layout::chat_events_path(&self.session_dir(session));
    fs::read_to_string(path)
      .unwrap_or_default()
      .lines()
      .map(|line| serde_json::from_str::<Value>(line).expect("an event line parses"))
      .collect()
  }

  fn write_events(&self, session: &str, events: &[Value]) {
    let path = layout::chat_events_path(&self.session_dir(session));
    fs::create_dir_all(path.parent().expect("the events file has a directory"))
      .expect("the data directory is created");
    let text: String = events.iter().map(|event| format!("{event}\n")).collect();
    fs::write(path, text).expect("the events write");
  }

  /// Replaces the taste rows with `rows`.
  pub fn rows(&self, rows: &[Row]) {
    let taste = store::taste_dir(self.path());
    fs::create_dir_all(&taste).expect("the taste directory is created");
    let text: String = rows.iter().map(|row| format!("{}\n", store::row_value(row))).collect();
    fs::write(taste.join(store::ROWS_FILENAME), text).expect("the rows write");
  }
}

/// An active choice precedent with the id `id`.
pub fn active_row(id: &str) -> Row {
  Row {
    id: id.to_owned(),
    decided_at: "2026-01-01T00:00:00Z".to_owned(),
    domain: "engineering/git-workflow".to_owned(),
    kind: RowKind::Choice,
    situation: "a situation".to_owned(),
    options: vec!["a".to_owned(), "b".to_owned()],
    recommended: None,
    chosen: "a".to_owned(),
    reason: "a reason".to_owned(),
    source: Source {
      session_id: "s".to_owned(),
      url: "u".to_owned(),
      reference: SourceRef::Event("e".to_owned()),
      comment_item: None,
    },
    supersedes: None,
  }
}

/// A `task_delegated` event of a verify child that checks `checked` on the page `source`, each open decision listed
/// under its fork tag as the spec renders it.
pub fn delegation(child: &str, source: &Path, checked: &[&str]) -> Value {
  let tagged: Vec<String> = checked
    .iter()
    .enumerate()
    .map(|(index, question)| format!("[F{}] {question}", index + 1))
    .collect();
  let lines: Vec<&str> = tagged.iter().map(String::as_str).collect();
  delegation_listing(child, source, &lines)
}

/// A `task_delegated` event of a verify child that checks the page `source`, with each of `lines` listed verbatim under
/// `### Items Checked`, as a hand-written spec lists them.
pub fn delegation_listing(child: &str, source: &Path, lines: &[&str]) -> Value {
  let forks: String = lines.iter().map(|line| format!("- {line}\n")).collect();
  let description = format!(
    "# Taste check\n\nJudge the open decisions. Scope: taste-match.\n\n## Source Files\n- {}\n\n## Required Behavior\n\
     None.\n\n### Items Checked\n{forks}\n## Expected Outputs\n- (none)\n",
    source.display()
  );
  json!({
    "type": event_types::TASK_DELEGATED,
    "description": description,
    "child_session_id": child,
    "thread_id": format!("run-{child}"),
    "delegate_invocation": { "task_type": "verify" },
  })
}

/// A `child_report` event of `child` with its `outcome` and `summary`, recorded now.
pub fn report(child: &str, outcome: &str, summary: &str) -> Value {
  report_at(child, outcome, summary, OffsetDateTime::now_utc())
}

/// A `child_report` event of `child` with its `outcome` and `summary`, recorded at `at`.
pub fn report_at(child: &str, outcome: &str, summary: &str, at: OffsetDateTime) -> Value {
  json!({
    "type": event_types::CHILD_REPORT,
    "child_session_id": child,
    "outcome": outcome,
    "summary": summary,
    "timestamp": at.format(&Rfc3339).expect("the timestamp formats as RFC 3339"),
  })
}

/// Reads each page's open decisions from the `.forks` sidecar beside it, its settled lines from the `.settled` sidecar
/// its answer marks from the `.answers` sidecar (`question<TAB>answer` lines) and its numbered forks from the `.numbered`
/// sidecar (`number<TAB>question` lines). A page with no sidecar of a
/// kind has none of that kind.
struct SidecarForks;

impl PageForksReader for SidecarForks {
  fn open_fork_questions(&self, page: &Path) -> anyhow::Result<Vec<String>> {
    let text = fs::read_to_string(page.with_extension("forks"))?;
    Ok(text.lines().filter(|line| !line.trim().is_empty()).map(str::to_owned).collect())
  }

  fn open_fork_numbers(&self, page: &Path) -> anyhow::Result<Vec<Option<String>>> {
    // The sidecar names questions, not fork numbers; no test page pick names one.
    let questions = self.open_fork_questions(page)?;
    Ok(questions.into_iter().map(|_| None).collect())
  }

  fn settled_lines(&self, page: &Path) -> anyhow::Result<Vec<String>> {
    let path = page.with_extension("settled");
    if !path.exists() {
      return Ok(Vec::new());
    }
    let text = fs::read_to_string(path)?;
    Ok(text.lines().filter(|line| !line.trim().is_empty()).map(str::to_owned).collect())
  }

  fn numbered_questions(&self, page: &Path) -> anyhow::Result<Vec<(String, String)>> {
    let path = page.with_extension("numbered");
    if !path.exists() {
      return Ok(Vec::new());
    }
    let text = fs::read_to_string(path)?;
    Ok(
      text
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(number, question)| (number.to_owned(), question.to_owned()))
        .collect(),
    )
  }

  fn approver_answers(&self, page: &Path) -> anyhow::Result<Vec<ApproverAnswer>> {
    let path = page.with_extension("answers");
    if !path.exists() {
      return Ok(Vec::new());
    }
    let text = fs::read_to_string(path)?;
    text
      .lines()
      .filter(|line| !line.trim().is_empty())
      .map(|line| -> anyhow::Result<ApproverAnswer> {
        let (question, answer) = line
          .split_once('\t')
          .ok_or_else(|| anyhow::anyhow!("an answer mark has no tab: {line}"))?;
        Ok(ApproverAnswer { question: question.to_owned(), answer: answer.to_owned() })
      })
      .collect()
  }
}

fn register_forks(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.register_page_forks(Arc::new(SidecarForks))
}

/// A registry that reads the open decisions of the test pages.
pub fn registry() -> RuntimeHooks {
  let mut registry = RuntimeHooks::new();
  registry
    .install_package("tests.page_forks", register_forks)
    .expect("the page forks reader registers");
  registry
}

/// Makes the running release start now: a fresh releases root whose `current` link is made now, named by
/// `CHARLIEBOT_RELEASES_DIR` for the rest of the test process. A page written after this call is judged by the page
/// cutover, and a page written before it passes. The guard keeps the root alive.
pub fn running_release_started_now() -> TempDir {
  let root = tempfile::tempdir().expect("the releases root is created");
  std::os::unix::fs::symlink("sha-running", root.path().join("current"))
    .expect("the current link is made");
  // SAFETY: `set_var` is unsafe because C code may read the environment on another thread. This binary's tests read the
  // releases root only through a page with a finding, and only the page test that calls this judges one.
  unsafe { std::env::set_var(charliebot_core::release_start::RELEASES_DIR_ENV, root.path()) };
  root
}
