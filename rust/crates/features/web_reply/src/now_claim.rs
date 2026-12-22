//! The report-source check of `status set`: a changed Now that the cold read quotes as a claim that a child session
//! will report needs a source for that report under this session.
//!
//! A source is an open, unarchived worker child of this session with at least one started run, in any run state, or a
//! Pending trigger of this session. A claim that names a child session, by its session id or by the child's name,
//! needs that child itself: an open, unarchived child row with a started run. A claim that names a child by both
//! means the same row, so an id that resolves to another child fails it. The check reads the session tree, the run
//! records and the Pending triggers through the session routes and keeps no state. A read that fails stops the
//! command with an error.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::LazyLock;

use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::fields::LIMIT;
use charliebot_cli_common::{json_out, route};
use charliebot_core::paging;
use charliebot_session_api::api as session_routes;
use charliebot_store::metadata::TaskProfile;
use charliebot_store::run_records::STARTED_AT_FIELD;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

/// The task state of a child whose task is still open.
const OPEN: &str = "open";
/// The page size of each tree read: the server's default page.
const TREE_PAGE_LIMIT: &str = "100";
/// The page size of each runs read: the server's largest page.
const RUNS_PAGE_LIMIT: &str = "500";

/// A session id as a claim can quote it: the canonical dashed form.
static SESSION_UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
    .expect("valid pattern")
});
/// A session reference without dashes: the short id or the whole id's hex digits. Each match is kept only when hex
/// and dash characters do not touch it, so a piece of a dashed id never reads as a reference of its own.
static SESSION_HEX_RE: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"[0-9a-fA-F]{8,32}").expect("valid pattern"));

/// The fields of a tree row that the source test reads.
#[derive(Deserialize)]
struct TreeRow {
  id: String,
  name: Option<String>,
  task_state: String,
  archived: bool,
  profile: String,
}

/// One child row of this session, reduced to what the source checks read.
struct ChildRow {
  /// The session id the tree row carries.
  id: String,
  /// The session name the tree row carries; empty when the session has none.
  name: Option<String>,
  task_state: String,
  archived: bool,
  profile: String,
}

impl ChildRow {
  /// Open task state and not archived: the row can still report.
  fn open_unarchived(&self) -> bool {
    self.task_state == OPEN && !self.archived
  }

  /// A worker profile: the generic report source's profile.
  fn worker(&self) -> bool {
    self.profile == TaskProfile::Worker.as_str()
  }

  /// An open, unarchived worker: the row predicate of the generic report source.
  fn source_candidate(&self) -> bool {
    self.open_unarchived() && self.worker()
  }

  /// Whether `reference` names this row's session: a dashed reference matches the id as written, a hex reference
  /// matches the id's hex digits as a prefix, which covers the short id.
  fn matches(&self, reference: &str) -> bool {
    if reference.contains('-') {
      self.id.eq_ignore_ascii_case(reference)
    } else {
      let id_hex: String = self.id.chars().filter(|c| c.is_ascii_hexdigit()).collect();
      id_hex.starts_with(&reference.to_lowercase())
    }
  }
}

/// One page of the session tree and the cursor of the page after it.
#[derive(Deserialize)]
struct TreePage {
  items: Vec<Value>,
  next_cursor: Option<String>,
}

/// One page of a session's run records and the cursor of the page after it.
#[derive(Deserialize)]
struct RunsPage {
  items: Vec<Value>,
  next_cursor: Option<String>,
}

/// Checks the report claims of a changed Now. Returns true when the Now quotes no claim or every claim has its
/// source. Otherwise it prints one FAIL line per claim and the session tree with archived rows included, and
/// returns false.
pub fn check_claims(session_id: &str, claims: &[String]) -> Result<bool, CliExit> {
  if claims.is_empty() {
    return Ok(true);
  }
  let rows = child_rows(session_id)?;
  let flattened: Vec<String> =
    claims.iter().map(|claim| claim.lines().collect::<Vec<_>>().join(" ")).collect();
  let references: Vec<Vec<String>> =
    flattened.iter().map(|claim| session_refs(claim, &rows)).collect();
  let named: Vec<Vec<&ChildRow>> = flattened.iter().map(|claim| named_rows(claim, &rows)).collect();
  // Fetch the started-run answer of every open child a claim names, or of every open worker for an unnamed claim.
  let mut needed: Vec<String> = Vec::new();
  for (claim_references, claim_named) in references.iter().zip(&named) {
    if is_generic(claim_references, claim_named) {
      needed.extend(rows.iter().filter(|row| row.source_candidate()).map(|row| row.id.clone()));
    } else {
      needed.extend(
        rows
          .iter()
          .filter(|row| row.open_unarchived() && names_row(row, claim_references, claim_named))
          .map(|row| row.id.clone()),
      );
    }
  }
  needed.sort();
  needed.dedup();
  let mut started = HashMap::new();
  for id in &needed {
    started.insert(id.clone(), has_started_run(id)?);
  }
  let mut pending_triggers = None;
  let mut failed = false;
  for ((flat, claim_references), claim_named) in flattened.iter().zip(&references).zip(&named) {
    // The pending-trigger count is read only when an unnamed claim has no started worker to answer it.
    let generic = is_generic(claim_references, claim_named);
    let worker_started =
      generic && rows.iter().any(|row| row.source_candidate() && started_answer(&started, &row.id));
    let pending = if generic && !worker_started {
      match pending_triggers {
        Some(count) => count,
        None => {
          let count = pending_trigger_count(session_id)?;
          pending_triggers = Some(count);
          count
        }
      }
    } else {
      0
    };
    if !claim_holds(claim_references, claim_named, &rows, &started, pending) {
      failed = true;
      let reason = if generic {
        "this session has no open, unarchived worker with a started run and no pending trigger"
      } else {
        "the child session the claim names is not an open, unarchived child of this session with a started run, \
         or the name and the session id name different children"
      };
      println!(
        "FAIL Now: {flat} — fails the test \"says a child session of this session is in progress and will report\"; \
         {reason}."
      );
    }
  }
  if failed {
    println!("Session tree (archived rows included):");
    print!("{}", json_out::render(&session_tree(session_id)?, None));
    return Ok(false);
  }
  Ok(true)
}

/// The session references a claim names: each full session id and each bounded hex run that can be a short id. A UUID
/// or hex run inside the span of a child name the claim quotes is part of that name, not a reference.
fn session_refs(claim: &str, rows: &[ChildRow]) -> Vec<String> {
  let name_spans = named_spans(claim, rows);
  let mut refs: Vec<String> = SESSION_UUID_RE
    .find_iter(claim)
    .filter(|found| {
      !name_spans.iter().any(|&(start, end, _)| start <= found.start() && found.end() <= end)
    })
    .map(|found| found.as_str().to_string())
    .collect();
  for found in SESSION_HEX_RE.find_iter(claim) {
    if name_spans.iter().any(|&(start, end, _)| start <= found.start() && found.end() <= end) {
      continue;
    }
    let bounded_before =
      claim[..found.start()].chars().next_back().is_none_or(|c| !c.is_ascii_hexdigit() && c != '-');
    let bounded_after =
      claim[found.end()..].chars().next().is_none_or(|c| !c.is_ascii_hexdigit() && c != '-');
    if bounded_before && bounded_after {
      refs.push(found.as_str().to_string());
    }
  }
  refs.sort();
  refs.dedup();
  refs
}

/// The byte spans of the child-name matches a claim quotes, with the row each names. Names compare case-insensitively.
/// Where quoted names overlap, the longer name keeps its span and a shorter name inside that span names no row; rows
/// that share one name all match.
fn named_spans<'a>(claim: &str, rows: &'a [ChildRow]) -> Vec<(usize, usize, &'a ChildRow)> {
  let quoted = claim.to_ascii_lowercase();
  let mut spans: Vec<(usize, usize, &'a ChildRow)> = Vec::new();
  for row in rows {
    let Some(name) = row.name.as_deref().filter(|name| !name.is_empty()) else {
      continue;
    };
    let needle = name.to_ascii_lowercase();
    for (start, found) in quoted.match_indices(&needle) {
      spans.push((start, start + found.len(), row));
    }
  }
  spans.sort_by_key(|&(start, end, _)| Reverse(end - start));
  let mut taken: Vec<(usize, usize)> = Vec::new();
  let mut kept: Vec<(usize, usize, &'a ChildRow)> = Vec::new();
  for (start, end, row) in spans {
    let free = taken.iter().all(|&(s, e)| (s == start && e == end) || end <= s || start >= e);
    if free {
      taken.push((start, end));
      kept.push((start, end, row));
    }
  }
  kept
}

/// The child rows whose name the claim quotes, in the order of `named_spans`, each row once.
fn named_rows<'a>(claim: &str, rows: &'a [ChildRow]) -> Vec<&'a ChildRow> {
  let mut named: Vec<&'a ChildRow> = Vec::new();
  for (_, _, row) in named_spans(claim, rows) {
    if !named.iter().any(|known| known.id == row.id) {
      named.push(row);
    }
  }
  named
}

/// Whether a claim names neither a session id nor a child's name: only such a claim may pass as a generic worker claim.
fn is_generic(references: &[String], named: &[&ChildRow]) -> bool {
  references.is_empty() && named.is_empty()
}

/// Whether `row` is one the claim names, by a session reference or by a quoted child name.
fn names_row(row: &ChildRow, references: &[String], named: &[&ChildRow]) -> bool {
  references.iter().any(|reference| row.matches(reference))
    || named.iter().any(|known| known.id == row.id)
}

/// Whether one claim has its report source. A claim that names a child by name needs that child row to be open,
/// unarchived and started; a claim that names a child by session id needs exactly one row to match the id, open,
/// unarchived and started, and when the claim also quotes a child name that row must be the named child. A claim
/// that names neither needs an open, unarchived worker with a started run, or `pending_triggers` Pending triggers.
fn claim_holds(
  references: &[String],
  named: &[&ChildRow],
  rows: &[ChildRow],
  started: &HashMap<String, bool>,
  pending_triggers: usize,
) -> bool {
  if is_generic(references, named) {
    return rows.iter().any(|row| row.source_candidate() && started_answer(started, &row.id))
      || pending_triggers > 0;
  }
  let answered = |row: &ChildRow| row.open_unarchived() && started_answer(started, &row.id);
  let names_hold = named.iter().all(|row| answered(row));
  let references_hold = references.iter().all(|reference| {
    let matched: Vec<&ChildRow> = rows.iter().filter(|row| row.matches(reference)).collect();
    match matched.as_slice() {
      [row] => answered(row) && (named.is_empty() || named.iter().any(|known| known.id == row.id)),
      _ => false,
    }
  });
  names_hold && references_hold
}

/// The started-run answer `started` holds for `session_id`; a session whose answer was never fetched is not started.
fn started_answer(started: &HashMap<String, bool>, session_id: &str) -> bool {
  started.get(session_id).is_some_and(|answer| *answer)
}

/// Whether `session_id` has at least one started run: a run record whose `started_at` is set.
fn has_started_run(session_id: &str) -> Result<bool, CliExit> {
  let mut cursor = None;
  loop {
    let page = runs_page(session_id, cursor.as_deref())?;
    if page.items.iter().any(|run| run.get(STARTED_AT_FIELD).is_some_and(Value::is_string)) {
      return Ok(true);
    }
    match page.next_cursor {
      Some(next) => cursor = Some(next),
      None => return Ok(false),
    }
  }
}

/// Every child row of this session, archived rows included, all pages: a claim may name an archived child.
fn child_rows(session_id: &str) -> Result<Vec<ChildRow>, CliExit> {
  let mut rows = Vec::new();
  let mut cursor = None;
  loop {
    let page = tree_page(session_id, true, cursor.as_deref())?;
    for item in page.items {
      let row = TreeRow::deserialize(&item).map_err(|error| {
        CliExit::error(format!("a session tree row does not carry the source fields: {error}"))
      })?;
      rows.push(ChildRow {
        id: row.id,
        name: row.name,
        task_state: row.task_state,
        archived: row.archived,
        profile: row.profile,
      });
    }
    match page.next_cursor {
      Some(next) => cursor = Some(next),
      None => return Ok(rows),
    }
  }
}

/// Every page of this session's child rows, archived rows included, in one tree value.
fn session_tree(session_id: &str) -> Result<Value, CliExit> {
  let mut items = Vec::new();
  let mut cursor = None;
  loop {
    let page = tree_page(session_id, true, cursor.as_deref())?;
    items.extend(page.items);
    match page.next_cursor {
      Some(next) => cursor = Some(next),
      None => return Ok(json!({"items": items, (paging::NEXT_CURSOR): null})),
    }
  }
}

/// One page of this session's child rows from `GET /api/sessions/tree`.
fn tree_page(
  session_id: &str,
  include_archived: bool,
  cursor: Option<&str>,
) -> Result<TreePage, CliExit> {
  let mut params = vec![
    (session_routes::SESSION_TREE_PARENT_ID_QUERY.to_string(), session_id.to_string()),
    (LIMIT.to_string(), TREE_PAGE_LIMIT.to_string()),
  ];
  if include_archived {
    params
      .push((session_routes::SESSION_TREE_INCLUDE_ARCHIVED_QUERY.to_string(), "true".to_string()));
  }
  if let Some(cursor) = cursor {
    params.push((session_routes::SESSION_TREE_CURSOR_QUERY.to_string(), cursor.to_string()));
  }
  let result = client::get(session_routes::SESSION_TREE_PATH, Some(params))?;
  serde_json::from_value(result)
    .map_err(|error| CliExit::error(format!("the session tree is not a page: {error}")))
}

/// One page of `session_id`'s run records from `GET /api/sessions/{id}/runs`.
fn runs_page(session_id: &str, cursor: Option<&str>) -> Result<RunsPage, CliExit> {
  let mut params = vec![(LIMIT.to_string(), RUNS_PAGE_LIMIT.to_string())];
  if let Some(cursor) = cursor {
    params.push(("cursor".to_string(), cursor.to_string()));
  }
  let path = route::fill(session_routes::SESSION_RUNS_PATH, &[session_id]);
  let result = client::get(&path, Some(params))?;
  serde_json::from_value(result)
    .map_err(|error| CliExit::error(format!("the session runs are not a page: {error}")))
}

/// The number of this session's Pending triggers from `GET /api/sessions/{id}/pending-triggers`.
fn pending_trigger_count(session_id: &str) -> Result<usize, CliExit> {
  let path = route::fill(session_routes::SESSION_PENDING_TRIGGERS_PATH, &[session_id]);
  let result = client::get(&path, None)?;
  let triggers =
    result.as_array().ok_or_else(|| CliExit::error("the pending triggers are not a list"))?;
  Ok(triggers.len())
}

#[cfg(test)]
mod tests {
  use std::fs;

  use axum::body::Body;
  use charliebot_core::event_types::TASK_CLOSED;
  use charliebot_store::metadata::UtcDateTime;
  use charliebot_store::trigger_files::{PendingTrigger, TriggerStatus, WatchTarget};
  use http::{Request, StatusCode};
  use serde_json::json;
  use tower::ServiceExt;

  use super::*;
  use crate::test_support::Home;

  /// Closes the task of `session_id` through the event the close route writes.
  async fn close_task(home: &Home, session_id: &str) {
    home.append(session_id, json!({"type": TASK_CLOSED, "outcome": "completed"})).await;
  }

  /// Records a run of `session_id` whose process is this test's own, so the run reads as running.
  fn running_run(home: &Home, session_id: &str) {
    let process = charliebot_core::proc_identity::read_pid_stat(std::process::id())
      .expect("the test process exists");
    let run_path = home.features.store.run_metadata_path(session_id, "run-live");
    fs::create_dir_all(run_path.parent().expect("the run directory")).expect("the run directory");
    let run = json!({
      "id": "run-live",
      "session_id": session_id,
      "kind": "work",
      "input_event_ids": [],
      "started_at": UtcDateTime::now().to_str(),
      "pid": std::process::id(),
      "pid_start": process.pid_start,
    });
    fs::write(run_path, run.to_string()).expect("the run record");
  }

  /// Writes one Pending trigger for `session_id`, as the trigger tool writes it.
  fn add_pending_trigger(
    home: &Home,
    session_id: &str,
    trigger_id: &str,
    watch_targets: Vec<WatchTarget>,
  ) {
    let directory = home.features.store.session_dir(session_id).join("triggers");
    fs::create_dir_all(&directory).expect("the triggers directory");
    let record = PendingTrigger {
      id: trigger_id.to_string(),
      session_id: session_id.to_string(),
      fire_at: UtcDateTime::now(),
      message: "wake".to_string(),
      created_at: UtcDateTime::now(),
      status: TriggerStatus::Pending,
      fired_at: None,
      watch_targets,
      fire_reason: None,
      renewed_at: Vec::new(),
    };
    fs::write(
      directory.join(format!("{trigger_id}.json")),
      serde_json::to_string(&record).expect("the trigger serializes"),
    )
    .expect("the trigger record");
  }

  /// The body of one GET of the session routes, which `Home::send` does not serve.
  async fn session_api_get(home: &Home, uri: &str) -> Value {
    let request = Request::builder().uri(uri).body(Body::empty()).expect("the request builds");
    let response = charliebot_session_api::routes(&home.handles)
      .oneshot(request)
      .await
      .expect("the router is infallible");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes =
      axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
    serde_json::from_slice(&bytes).expect("the body is JSON")
  }

  /// The rows of one tree page of `parent`, as the session routes answer them.
  async fn tree_rows(home: &Home, parent: &str, include_archived: bool) -> Vec<Value> {
    let uri = format!(
      "/api/sessions/tree?parent_id={parent}&limit=100&include_archived={include_archived}"
    );
    session_api_get(home, &uri).await["items"].as_array().expect("the page lists items").clone()
  }

  /// The Pending triggers of `session_id`, as the session routes answer them.
  async fn pending_triggers(home: &Home, session_id: &str) -> Vec<Value> {
    session_api_get(home, &format!("/api/sessions/{session_id}/pending-triggers"))
      .await
      .as_array()
      .expect("the pending triggers are a list")
      .clone()
  }

  /// The run records of `session_id`, as the session routes answer them.
  async fn run_records(home: &Home, session_id: &str) -> Vec<Value> {
    session_api_get(home, &format!("/api/sessions/{session_id}/runs?limit=500")).await["items"]
      .as_array()
      .expect("the runs page lists items")
      .clone()
  }

  /// The child row one tree row value reduces to, as `child_rows` builds it.
  fn child_row(row: &Value) -> ChildRow {
    let row = TreeRow::deserialize(row).expect("the row carries the source fields");
    ChildRow {
      id: row.id,
      name: row.name,
      task_state: row.task_state,
      archived: row.archived,
      profile: row.profile,
    }
  }

  /// Whether each tree row of `rows` is a source candidate, by the check's own row predicate.
  fn candidates(rows: &[Value]) -> Vec<bool> {
    rows.iter().map(|row| child_row(row).source_candidate()).collect()
  }

  /// A child row for the claim checks, with the fields a test sets directly and no session name.
  fn row(id: &str, task_state: &str, archived: bool, profile: &str) -> ChildRow {
    ChildRow {
      id: id.to_string(),
      name: None,
      task_state: task_state.to_string(),
      archived,
      profile: profile.to_string(),
    }
  }

  /// A child row with a session name, for the claims that quote one.
  fn named_row(id: &str, name: &str, task_state: &str, archived: bool, profile: &str) -> ChildRow {
    ChildRow {
      id: id.to_string(),
      name: Some(name.to_string()),
      task_state: task_state.to_string(),
      archived,
      profile: profile.to_string(),
    }
  }

  /// The started-run answers a claim check reads, keyed by session id.
  fn started(entries: &[(&str, bool)]) -> HashMap<String, bool> {
    entries.iter().map(|(id, answer)| (id.to_string(), *answer)).collect()
  }

  #[tokio::test]
  async fn closed_workers_are_archived_and_no_source_even_when_all_completed() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    for name in ["first", "second", "third"] {
      let worker = home.worker(&root, name).await;
      close_task(&home, &worker).await;
    }

    assert!(
      tree_rows(&home, &root, false).await.is_empty(),
      "the default read hides archived rows"
    );
    let archived = tree_rows(&home, &root, true).await;
    assert_eq!(archived.len(), 3, "the printed tree keeps every archived worker");
    assert_eq!(candidates(&archived), [false, false, false]);
    assert!(pending_triggers(&home, &root).await.is_empty());
  }

  #[tokio::test]
  async fn an_open_worker_is_a_source_only_once_a_run_has_started() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let worker = home.worker(&root, "idle").await;
    let rows: Vec<ChildRow> = tree_rows(&home, &root, false).await.iter().map(child_row).collect();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].source_candidate(), "the row predicate still holds for an idle worker");

    // No run record yet: the claim has no source until a pending trigger or a started run appears.
    assert!(run_records(&home, &worker).await.is_empty(), "an unstarted worker has no run records");
    assert!(
      !claim_holds(&[], &[], &rows, &started(&[]), 0),
      "an unstarted worker is no report source"
    );
    assert!(
      claim_holds(&[], &[], &rows, &started(&[]), 1),
      "a pending trigger still answers an unnamed claim"
    );

    running_run(&home, &worker);
    let runs = run_records(&home, &worker).await;
    assert!(
      runs.iter().any(|run| run["started_at"].is_string()),
      "the started run carries started_at"
    );
    assert!(
      claim_holds(&[], &[], &rows, &started(&[(worker.as_str(), true)]), 0),
      "a started worker is a source"
    );
  }

  #[tokio::test]
  async fn a_claim_that_names_a_child_session_needs_that_session_started() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let worker = home.worker(&root, "named").await;
    let rows: Vec<ChildRow> = tree_rows(&home, &root, false).await.iter().map(child_row).collect();
    let short = worker[..8].to_string();
    let named = vec![worker.clone()];

    // The named session resolves only while it is an open, unarchived child with a started run.
    assert!(
      !claim_holds(&named, &[], &rows, &started(&[]), 0),
      "a named but unstarted child fails"
    );
    assert!(
      claim_holds(&named, &[], &rows, &started(&[(worker.as_str(), true)]), 0),
      "a started child passes"
    );
    let by_short = vec![short];
    assert!(
      claim_holds(&by_short, &[], &rows, &started(&[(worker.as_str(), true)]), 0),
      "the short id names the same child"
    );
    let fabricated = vec!["ffffffff-ffff-ffff-ffff-ffffffffffff".to_string()];
    assert!(
      !claim_holds(
        &fabricated,
        &[],
        &rows,
        &started(&[("ffffffff-ffff-ffff-ffff-ffffffffffff", true)]),
        0
      ),
      "a fabricated id matches no child row"
    );
    let foreign = vec![root.clone()];
    assert!(
      !claim_holds(&foreign, &[], &rows, &started(&[(root.as_str(), true)]), 0),
      "the parent's own id is no child"
    );
  }

  #[tokio::test]
  async fn a_named_child_that_closed_or_was_archived_fails_even_with_a_started_run() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let worker = home.worker(&root, "done").await;
    running_run(&home, &worker);
    close_task(&home, &worker).await;
    let rows: Vec<ChildRow> = tree_rows(&home, &root, true).await.iter().map(child_row).collect();
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].open_unarchived(), "a closed worker reads archived");

    let named = vec![worker.clone()];
    assert!(
      !claim_holds(&named, &[], &rows, &started(&[(worker.as_str(), true)]), 0),
      "a closed child cannot report"
    );
  }

  #[test]
  fn session_refs_read_full_ids_and_bounded_hex_runs_only() {
    let uuid = "2655d432-0764-560f-9744-bf490d55997b";
    assert_eq!(session_refs(&format!("worker {uuid} reports"), &[]), vec![uuid.to_string()]);
    assert_eq!(session_refs("child d7645e8f will report", &[]), vec!["d7645e8f".to_string()]);
    assert_eq!(
      session_refs("child 2655d4320764560f9744bf490d55997b reports", &[]),
      vec!["2655d4320764560f9744bf490d55997b".to_string()],
      "the dashless id is one hex reference"
    );
    assert!(session_refs("no session named", &[]).is_empty());
    assert!(
      session_refs("a short abc1234 stays out", &[]).is_empty(),
      "under eight hex digits is no reference"
    );
  }

  #[test]
  fn a_hex_reference_inside_a_dashed_id_is_no_reference_of_its_own() {
    // The dashed id yields exactly one reference: its pieces touch dashes and never read as short ids.
    assert_eq!(
      session_refs("see 2655d432-0764-560f-9744-bf490d55997b.", &[]),
      vec!["2655d432-0764-560f-9744-bf490d55997b"]
    );
  }

  #[test]
  fn a_named_claim_needs_every_reference_verified() {
    let rows = vec![
      row("2655d432-0764-560f-9744-bf490d55997b", "open", false, "worker"),
      row("11111111-2222-3333-4444-555555555555", "open", false, "worker"),
    ];
    let answers = started(&[
      ("2655d432-0764-560f-9744-bf490d55997b", true),
      ("11111111-2222-3333-4444-555555555555", false),
    ]);
    let both = vec![
      "2655d432-0764-560f-9744-bf490d55997b".to_string(),
      "11111111-2222-3333-4444-555555555555".to_string(),
    ];

    assert!(
      !claim_holds(&both, &[], &rows, &answers, 0),
      "one unstarted named child fails the claim"
    );
    let only_started = vec!["2655d432-0764-560f-9744-bf490d55997b".to_string()];
    assert!(claim_holds(&only_started, &[], &rows, &answers, 0));
  }

  #[test]
  fn an_unnamed_claim_needs_a_started_worker_or_a_pending_trigger() {
    let idle = row("aaaaaaaa-0000-0000-0000-000000000000", "open", false, "worker");
    let rows = vec![idle];
    assert!(!claim_holds(&[], &[], &rows, &started(&[]), 0));
    assert!(claim_holds(&[], &[], &rows, &started(&[]), 1), "a pending trigger answers it");
    let manager = row("bbbbbbbb-0000-0000-0000-000000000000", "open", false, "manager");
    assert!(manager.open_unarchived());
    assert!(
      !claim_holds(
        &[],
        &[],
        &[manager],
        &started(&[("bbbbbbbb-0000-0000-0000-000000000000", true)]),
        0
      ),
      "a started manager child is no generic worker source"
    );
  }

  #[tokio::test]
  async fn a_running_worker_under_a_closed_parent_is_archived_and_no_source() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let child = home.child(&root, "child").await;
    let worker = home.worker(&child, "worker").await;
    running_run(&home, &worker);
    close_task(&home, &root).await;

    let running_archived = tree_rows(&home, &child, false).await;
    assert_eq!(running_archived.len(), 1, "the default read keeps a running archived worker");
    assert_eq!(running_archived[0]["archived"], json!(true));
    assert_eq!(
      candidates(&running_archived),
      [false],
      "an archived open worker is no source, though it runs"
    );
  }

  #[tokio::test]
  async fn a_running_manager_child_is_no_source() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let child = home.child(&root, "child").await;
    running_run(&home, &child);

    assert_eq!(
      candidates(&tree_rows(&home, &root, false).await),
      [false],
      "only a worker is a source"
    );
  }

  #[tokio::test]
  async fn a_pending_delayed_trigger_of_the_session_is_a_source() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    assert!(pending_triggers(&home, &root).await.is_empty());

    add_pending_trigger(&home, &root, "trigger-one", Vec::new());
    let triggers = pending_triggers(&home, &root).await;
    assert_eq!(triggers.len(), 1, "the route lists the Pending delayed trigger");
    assert!(triggers[0]["watch_targets"].as_array().expect("watch targets are a list").is_empty());
  }

  #[tokio::test]
  async fn a_pending_watch_trigger_of_the_session_is_a_source() {
    let home = Home::new();
    let root = home.manager("root", None).await;
    let target = WatchTarget::LocalPid { pid: 1, exit_file: None, log: None, pid_start: None };

    add_pending_trigger(&home, &root, "trigger-watch", vec![target]);
    let triggers = pending_triggers(&home, &root).await;

    assert_eq!(triggers.len(), 1, "the route lists the Pending watch trigger");
    assert_eq!(triggers[0]["watch_targets"][0]["kind"], json!("local_pid"));
  }

  const ID_ALPHA: &str = "aaaaaaaa-1111-2222-3333-444444444444";
  const ID_BETA: &str = "bbbbbbbb-1111-2222-3333-444444444444";

  #[test]
  fn a_claim_naming_an_unstarted_child_by_name_is_refused_even_with_other_work() {
    let rows = vec![
      named_row(ID_ALPHA, "alpha", "open", false, "worker"),
      named_row(ID_BETA, "beta", "open", false, "worker"),
    ];
    let claim = "alpha will report the fix";
    let refs = session_refs(claim, &rows);
    let named = named_rows(claim, &rows);
    assert_eq!(named.len(), 1);
    // Beta is a started worker and a trigger is pending, yet alpha is named and unstarted: no fallback.
    let answers = started(&[(ID_BETA, true)]);
    assert!(!claim_holds(&refs, &named, &rows, &answers, 1), "an unstarted named child is refused");
  }

  #[test]
  fn a_claim_naming_an_archived_child_by_name_is_refused_even_with_other_work() {
    let rows = vec![
      named_row(ID_ALPHA, "alpha", "closed", true, "worker"),
      named_row(ID_BETA, "beta", "open", false, "worker"),
    ];
    let claim = "alpha will report the fix";
    let named = named_rows(claim, &rows);
    let answers = started(&[(ID_ALPHA, true), (ID_BETA, true)]);
    assert!(
      !claim_holds(&session_refs(claim, &rows), &named, &rows, &answers, 1),
      "an archived named child is refused"
    );
  }

  #[test]
  fn a_claim_with_one_childs_name_and_another_childs_id_is_refused() {
    let rows = vec![
      named_row(ID_ALPHA, "alpha", "open", false, "worker"),
      named_row(ID_BETA, "beta", "open", false, "worker"),
    ];
    let claim = format!("alpha ({ID_BETA}) will report");
    let named = named_rows(&claim, &rows);
    assert_eq!(named.len(), 1, "the name picks alpha");
    let answers = started(&[(ID_ALPHA, true), (ID_BETA, true)]);
    assert!(
      !claim_holds(&session_refs(&claim, &rows), &named, &rows, &answers, 0),
      "name and id disagree"
    );
  }

  #[test]
  fn a_claim_with_a_childs_name_and_id_passes_only_when_that_child_is_open_and_started() {
    let rows = vec![named_row(ID_ALPHA, "alpha", "open", false, "worker")];
    let claim = format!("alpha ({ID_ALPHA}) will report");
    let named = named_rows(&claim, &rows);
    let refs = session_refs(&claim, &rows);
    assert!(
      claim_holds(&refs, &named, &rows, &started(&[(ID_ALPHA, true)]), 0),
      "open, started, matching child"
    );
    assert!(!claim_holds(&refs, &named, &rows, &started(&[]), 0), "unstarted child fails");

    let closed = vec![named_row(ID_ALPHA, "alpha", "closed", true, "worker")];
    let named = named_rows(&claim, &closed);
    assert!(
      !claim_holds(&refs, &named, &closed, &started(&[(ID_ALPHA, true)]), 0),
      "archived child fails"
    );
  }

  #[test]
  fn a_generic_claim_passes_with_a_started_worker_or_a_pending_trigger() {
    let rows = vec![named_row(ID_ALPHA, "alpha", "open", false, "worker")];
    let claim = "a worker will report the fix";
    let refs = session_refs(claim, &rows);
    let named = named_rows(claim, &rows);
    assert!(named.is_empty(), "no child name is quoted");
    assert!(
      claim_holds(&refs, &named, &rows, &started(&[(ID_ALPHA, true)]), 0),
      "a started worker answers it"
    );
    assert!(claim_holds(&refs, &named, &rows, &started(&[]), 1), "a pending trigger answers it");
    assert!(!claim_holds(&refs, &named, &rows, &started(&[]), 0), "neither source fails it");
  }

  #[test]
  fn the_longer_of_two_overlapping_child_names_names_the_child() {
    let rows = vec![
      named_row(ID_ALPHA, "code", "open", false, "worker"),
      named_row(ID_BETA, "code reviewer", "open", false, "worker"),
    ];
    let named = named_rows("code reviewer will report", &rows);
    assert_eq!(named.len(), 1);
    assert_eq!(named[0].id, ID_BETA);
  }

  #[test]
  fn a_child_named_with_hex_digits_is_named_and_its_name_is_no_session_id() {
    // The child's id does not start with its name, so only the name can match the claim's hex run.
    let rows = vec![named_row(ID_ALPHA, "deadbeef", "open", false, "worker")];
    let claim = "deadbeef will report";
    assert!(
      session_refs(claim, &rows).is_empty(),
      "the name's hex run is the child, not a session id"
    );
    let named = named_rows(claim, &rows);
    assert_eq!(named.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), vec![ID_ALPHA]);
    assert!(claim_holds(
      &session_refs(claim, &rows),
      &named,
      &rows,
      &started(&[(ID_ALPHA, true)]),
      0
    ));
  }

  #[test]
  fn a_child_named_with_hex_digits_still_refuses_another_childs_short_id() {
    let other = "11111111-5555-6666-7777-888888888888";
    let rows = vec![
      named_row(ID_ALPHA, "deadbeef", "open", false, "worker"),
      row(other, "open", false, "worker"),
    ];
    let claim = "deadbeef (11111111) will report";
    let refs = session_refs(claim, &rows);
    assert_eq!(
      refs,
      vec!["11111111".to_string()],
      "the hex run outside the name span is still a reference"
    );
    let named = named_rows(claim, &rows);
    let answers = started(&[(ID_ALPHA, true), (other, true)]);
    assert!(!claim_holds(&refs, &named, &rows, &answers, 0), "name and id name different children");
  }

  #[test]
  fn an_unnamed_hex_run_that_matches_no_child_is_still_refused() {
    let rows = vec![named_row(ID_ALPHA, "alpha", "open", false, "worker")];
    let claim = "deadbeef will report";
    let refs = session_refs(claim, &rows);
    assert_eq!(
      refs,
      vec!["deadbeef".to_string()],
      "no child is named deadbeef, so the run is a session id"
    );
    let named = named_rows(claim, &rows);
    assert!(!claim_holds(&refs, &named, &rows, &started(&[(ID_ALPHA, true)]), 0));
  }

  #[test]
  fn a_child_named_with_a_dashed_uuid_is_not_double_counted_as_a_session_id() {
    let name = "11111111-1111-1111-1111-111111111111";
    let child_id = "22222222-2222-2222-2222-222222222222";
    let other_id = "33333333-3333-3333-3333-333333333333";
    let rows = vec![
      named_row(child_id, name, "open", false, "worker"),
      named_row(other_id, "other", "open", false, "worker"),
    ];
    let claim = format!("{name} will report");
    let refs = session_refs(&claim, &rows);
    let named = named_rows(&claim, &rows);

    assert!(refs.is_empty(), "the UUID within the child name span is not a session id reference");
    assert_eq!(named.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), vec![child_id]);
    assert!(
      claim_holds(&refs, &named, &rows, &started(&[(child_id, true)]), 0),
      "the started named child answers"
    );

    let claim_with_mismatch = format!("{name} ({other_id}) will report");
    let refs = session_refs(&claim_with_mismatch, &rows);
    let named = named_rows(&claim_with_mismatch, &rows);
    assert_eq!(
      refs,
      vec![other_id.to_string()],
      "a UUID outside the name span remains a reference"
    );
    assert!(
      !claim_holds(&refs, &named, &rows, &started(&[(child_id, true), (other_id, true)]), 0),
      "the name and id disagree"
    );

    let rows_without_name = vec![
      named_row(child_id, "other", "open", false, "worker"),
      named_row(other_id, "second", "open", false, "worker"),
    ];
    let refs = session_refs(&claim, &rows_without_name);
    let named = named_rows(&claim, &rows_without_name);
    assert_eq!(
      refs,
      vec![name.to_string()],
      "without a matching name, the UUID remains a reference"
    );
    assert!(!claim_holds(
      &refs,
      &named,
      &rows_without_name,
      &started(&[(child_id, true), (other_id, true)]),
      0
    ));
  }
}
