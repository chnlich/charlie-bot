//! Reads a served session home back against its manifest.
//!
//! The task-tree route lists every session, roots and children alike, archived ones included. The listed sessions must
//! be the manifest's sessions (see `session_count_mismatches`). A search home also holds the archived match sets that
//! the manifest does not list; `search_match_set_ids` recognizes them, and they are counted apart from the manifest's
//! sessions. The manifest's event bytes must equal its session rows plus the archive files on disk (see `event_bytes`).
//! The newest chat message is read from the events route of the largest manager session and of two that the
//! manifest seed picks. Each scheduled task of the manifest must be listed by the task route, unbroken and bound to the
//! manifest's session.

use std::collections::HashSet;
use std::env::VarError;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use charliebot_cli_common::http::ensure_crypto_provider;
use charliebot_cli_common::route;
use charliebot_core::paging;
use charliebot_cron::TASKS_PATH;
use charliebot_session_api::api as session_routes;
use charliebot_store::layout;
use charliebot_store::metadata::read_metadata_value;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Response};
use serde_json::Value;
use tokio::runtime::Builder;

use crate::Shape;
use crate::declared_files;
use crate::event_bytes;
use crate::manifest::{MANIFEST_NAME, Manifest, ManifestSession};
use crate::rng::Rng;
use crate::task_tree::is_imported_chat;

/// The `before` cursor of the newest page. The server clamps it to the session's message count.
const NEWEST_PAGE_BEFORE: u64 = (1 << 31) - 1;
const HTTP_TIMEOUT: Duration = Duration::from_secs(120);
/// The variable that carries the access key as one `Name: value` header.
const AUTH_HEADER_VAR: &str = "CHARLIEBOT_SERVE_AUTH_HEADER";
/// The manager sessions that are read besides the largest one.
const PICKED_SESSIONS: usize = 2;
/// The largest page that the task-tree route serves.
const TREE_PAGE_LIMIT: u64 = 500;

/// Whether a served home matched its manifest.
pub enum CheckOutcome {
  /// Every check held.
  Matches,
  /// At least one check failed; each mismatch is already on stderr.
  Mismatches,
}

/// Checks the home at `base_url` against the manifest in `output`. Prints each mismatch to stderr and returns
/// `CheckOutcome::Mismatches`, or `CheckOutcome::Matches` when every check holds.
pub fn check(output: &Path, base_url: &str) -> Result<CheckOutcome> {
  let manifest = Manifest::read(output)?;
  let headers = auth_headers()?;
  let base = base_url.trim_end_matches('/');
  let checked = checked_sessions(&manifest);
  let match_sets = search_match_set_ids(output, &manifest)?;
  let runtime =
    Builder::new_current_thread().enable_all().build().context("cannot start the HTTP runtime")?;
  let session_dirs = session_dir_paths(output)?;
  let counted_dirs =
    session_dirs.len() - match_sets.len() - unlisted_default_manager_dirs(&manifest, &session_dirs);
  let mut failures = session_count_field_mismatches(&manifest, counted_dirs);
  failures.extend(declared_files::mismatches(output, &manifest));
  failures.extend(event_bytes::mismatches(&session_dirs, &manifest)?);
  failures.extend(runtime.block_on(read_back(&manifest, &checked, base, &headers, &match_sets))?);
  if !failures.is_empty() {
    for failure in &failures {
      eprintln!("MISMATCH {failure}");
    }
    return Ok(CheckOutcome::Mismatches);
  }
  println!(
    "check passed: {} sessions and {} archived match sets; newest messages of {} sessions match {MANIFEST_NAME}; \
     {} scheduled tasks are bound",
    manifest.sessions.len(),
    match_sets.len(),
    checked.len(),
    manifest.cron_tasks.len()
  );
  Ok(CheckOutcome::Matches)
}

/// The mismatches between a served session list and the manifest. The trial binds each default task to a session of the
/// home before its server starts, so the scheduler binds no task session; the trial server creates the deterministic
/// CharlieBot Manager session, which `read_back` filters out when the manifest does not list it. The list then holds
/// exactly the manifest's sessions. Each manifest session that the list lacks and each listed session that the manifest
/// lacks is named, and the count of the list must match the manifest's session list, which a version 18 home extends
/// past its planned count. `listed_ids` holds no archived match set: `read_back` takes those out first.
fn session_count_mismatches(manifest: &Manifest, listed_ids: &[String]) -> Vec<String> {
  let manifest_ids: HashSet<&str> =
    manifest.sessions.iter().map(|session| session.id.as_str()).collect();
  let listed: HashSet<&str> = listed_ids.iter().map(String::as_str).collect();
  let mut failures = Vec::new();
  for session in &manifest.sessions {
    if !listed.contains(session.id.as_str()) {
      failures.push(format!(
        "session {}: in the manifest, but the server lists no such session",
        session.id
      ));
    }
  }
  for id in listed_ids {
    if !manifest_ids.contains(id.as_str()) {
      failures.push(format!("session {id}: listed by the server, but not in the manifest"));
    }
  }
  if listed_ids.len() != manifest.sessions.len() {
    failures.push(format!(
      "session count: manifest {}, server {}",
      manifest.sessions.len(),
      listed_ids.len()
    ));
  }
  failures
}

/// The listed ids without the default CharlieBot Manager session, which the server creates at its start. The session is
/// taken out only when the manifest does not list it, so a manifest that names it still counts it.
fn without_unlisted_default_manager(manifest: &Manifest, listed_ids: Vec<String>) -> Vec<String> {
  let manager_id = charliebot_cron::default_manager_session_id();
  if manifest.sessions.iter().any(|session| session.id == manager_id) {
    return listed_ids;
  }
  listed_ids.into_iter().filter(|id| *id != manager_id).collect()
}

/// The number of session directories that are the default CharlieBot Manager's, when the manifest does not list it: the
/// server writes that directory at its start, so the home's count leaves it out as `read_back` leaves its id out.
fn unlisted_default_manager_dirs(manifest: &Manifest, session_dirs: &[PathBuf]) -> usize {
  let manager_id = charliebot_cron::default_manager_session_id();
  if manifest.sessions.iter().any(|session| session.id == manager_id) {
    return 0;
  }
  session_dirs
    .iter()
    .filter(|dir| dir.file_name().is_some_and(|name| name == manager_id.as_str()))
    .count()
}

/// Whether the manifest's `session_count` equals the session directories that remain once the search match sets are
/// taken out (see `search_match_set_ids`). `generate` includes the version 18 fixture and excludes the task-tree
/// imported chat from both counts.
fn session_count_field_mismatches(manifest: &Manifest, home_sessions: usize) -> Vec<String> {
  if manifest.session_count == home_sessions {
    return Vec::new();
  }
  vec![format!(
    "session count: manifest {}, home {home_sessions} session directories",
    manifest.session_count
  )]
}

/// The session directories of `home`, the search shape's match sets included. A session directory is one that holds a
/// session's `metadata.json`, except the imported chat of the task-tree shape, which `generate` writes beside the
/// manifest's sessions. The cron, worktree and request directories hold none.
pub(crate) fn session_dir_paths(home: &Path) -> Result<Vec<PathBuf>> {
  let entries = fs::read_dir(home).with_context(|| format!("cannot read {}", home.display()))?;
  let mut paths = Vec::new();
  for entry in entries {
    let path = entry.with_context(|| format!("cannot read an entry of {}", home.display()))?.path();
    if path.is_dir() && layout::metadata_path(&path).is_file() && !is_imported_chat(&path) {
      paths.push(path);
    }
  }
  Ok(paths)
}

/// The ids of the search shape's archived match sets in `home`. Only a search home's manifest names the shape, so the
/// other shapes hold none. In a search home, an unlisted session directory is a match set when its metadata is archived
/// and its name is `<query> match <index>`. Any other unlisted directory stays in the session count.
fn search_match_set_ids(home: &Path, manifest: &Manifest) -> Result<HashSet<String>> {
  let mut ids = HashSet::new();
  if manifest.shape != Shape::Search {
    return Ok(ids);
  }
  let listed: HashSet<&str> = manifest.sessions.iter().map(|session| session.id.as_str()).collect();
  for path in session_dir_paths(home)? {
    let id =
      path.file_name().expect("a session directory has a name").to_string_lossy().into_owned();
    if listed.contains(id.as_str()) {
      continue;
    }
    let metadata_path = layout::metadata_path(&path);
    let metadata = read_metadata_value(&metadata_path)
      .with_context(|| format!("cannot read {}", metadata_path.display()))?;
    if metadata["status"] == "archived" && metadata["name"].as_str().is_some_and(is_match_set_name)
    {
      ids.insert(id);
    }
  }
  Ok(ids)
}

/// Whether `name` is a search match set's session name as `generate` writes it: a query word, `match`, and a
/// three-digit index, as in `sidebar match 000`.
fn is_match_set_name(name: &str) -> bool {
  match name.split(' ').collect::<Vec<_>>()[..] {
    [query, "match", index] => {
      !query.is_empty() && index.len() == 3 && index.bytes().all(|byte| byte.is_ascii_digit())
    }
    _ => false,
  }
}

/// The largest session with a newest message, then `PICKED_SESSIONS` of the others, which the manifest seed picks.
fn checked_sessions(manifest: &Manifest) -> Vec<&ManifestSession> {
  let mut readable: Vec<&ManifestSession> =
    manifest.sessions.iter().filter(|session| session.last_message.is_some()).collect();
  let largest = readable
    .iter()
    .copied()
    .max_by_key(|session| session.event_log_bytes)
    .expect("the manifest lists a session with a newest message");
  readable.retain(|session| session.id != largest.id);
  readable.sort_by(|left, right| left.id.cmp(&right.id));
  Rng::new(manifest.seed).shuffle(&mut readable);
  let mut checked = vec![largest];
  checked.extend(readable.into_iter().take(PICKED_SESSIONS));
  checked
}

/// The content of the newest user or assistant message in a served page. Control events, such as a closed task's close
/// event, and separators come after such a message or between them, and are skipped.
fn newest_chat_message(messages: &Value) -> Option<&str> {
  let chat = messages
    .as_array()?
    .iter()
    .rev()
    .find(|message| matches!(message["role"].as_str(), Some("user" | "assistant")))?;
  chat["content"].as_str()
}

/// The ids of every session the server lists, read through the task-tree route: the root sessions, then each parent's
/// children. The sidebar list shows only some roots, so it cannot count a task-tree home.
async fn listed_session_ids(
  client: &Client,
  base: &str,
  headers: &HeaderMap,
) -> Result<Vec<String>> {
  let mut ids = Vec::new();
  let mut parents: Vec<Option<String>> = vec![None];
  while let Some(parent) = parents.pop() {
    let mut cursor: Option<String> = None;
    loop {
      // Session ids and page cursors are URL-safe, so they go into the query without escaping.
      let mut url = format!(
        "{base}{}?{}=true&limit={TREE_PAGE_LIMIT}",
        session_routes::SESSION_TREE_PATH,
        session_routes::SESSION_TREE_INCLUDE_ARCHIVED_QUERY
      );
      if let Some(parent) = &parent {
        url.push_str(&format!("&{}={parent}", session_routes::SESSION_TREE_PARENT_ID_QUERY));
      }
      if let Some(cursor) = &cursor {
        url.push_str(&format!("&{}={cursor}", session_routes::SESSION_TREE_CURSOR_QUERY));
      }
      let page = get_json(client, &url, headers).await?;
      for row in page["items"].as_array().context("the task-tree page holds no item list")? {
        let id = row["id"].as_str().context("a session row names no id")?;
        if row["child_count"].as_u64().is_some_and(|count| count > 0) {
          parents.push(Some(id.to_string()));
        }
        ids.push(id.to_string());
      }
      match page[paging::NEXT_CURSOR].as_str() {
        Some(next) => cursor = Some(next.to_string()),
        None => break,
      }
    }
  }
  Ok(ids)
}

/// The mismatch between the archived match sets that the home holds and the ones the server lists. The server lists
/// them with its other archived sessions, so each one must be listed.
fn match_set_count_mismatches(home_match_sets: usize, listed_match_sets: usize) -> Vec<String> {
  if home_match_sets == listed_match_sets {
    return Vec::new();
  }
  vec![format!("archived match sets: home {home_match_sets}, server lists {listed_match_sets}")]
}

/// Compares the served session count and each checked session's newest message. Returns one line per mismatch.
async fn read_back(
  manifest: &Manifest,
  checked: &[&ManifestSession],
  base: &str,
  headers: &HeaderMap,
  match_sets: &HashSet<String>,
) -> Result<Vec<String>> {
  ensure_crypto_provider();
  // A client per call: the check reads a handful of routes, so no connection pool is worth keeping.
  let client = Client::builder()
    .no_proxy()
    .timeout(HTTP_TIMEOUT)
    .build()
    .context("cannot build the HTTP client")?;
  let mut failures = Vec::new();

  let (listed_match_sets, listed_ids): (Vec<String>, Vec<String>) =
    listed_session_ids(&client, base, headers)
      .await?
      .into_iter()
      .partition(|id| match_sets.contains(id));
  let listed_ids = without_unlisted_default_manager(manifest, listed_ids);
  let tasks = get_json(&client, &format!("{base}{TASKS_PATH}"), headers).await?;
  let listed_tasks = tasks.as_array().context("the scheduled task list is not a JSON array")?;
  failures.extend(session_count_mismatches(manifest, &listed_ids));
  failures.extend(match_set_count_mismatches(match_sets.len(), listed_match_sets.len()));

  for session in checked {
    let expected =
      session.last_message.as_deref().expect("a checked session holds its newest message");
    let events_path = route::fill(session_routes::SESSION_EVENTS_PATH, &[session.id.as_str()]);
    let url = format!("{base}{events_path}?before={NEWEST_PAGE_BEFORE}");
    let page = match get_json(&client, &url, headers).await {
      Ok(page) => page,
      Err(error) => {
        failures.push(format!("session {}: {error:#}", session.id));
        continue;
      }
    };
    let served = newest_chat_message(&page["messages"]);
    if served != Some(expected) {
      failures.push(format!(
        "session {}: manifest newest message {expected:?}, server newest message {served:?}",
        session.id
      ));
    }
  }

  for task in &manifest.cron_tasks {
    let row = listed_tasks.iter().find(|row| row["name"].as_str() == Some(task.name.as_str()));
    match row {
      None => failures.push(format!("scheduled task {}: the server lists no such task", task.name)),
      Some(row) if row["broken"] == true => {
        failures.push(format!(
          "scheduled task {}: the server reads it as broken: {}",
          task.name, row["error"]
        ));
      }
      Some(row) if row["session_id"].as_str() != Some(task.session_id.as_str()) => {
        failures.push(format!(
          "scheduled task {}: manifest session {}, server session {}",
          task.name, task.session_id, row["session_id"]
        ))
      }
      Some(_) => {}
    }
  }
  Ok(failures)
}

async fn get_json(client: &Client, url: &str, headers: &HeaderMap) -> Result<Value> {
  let response = client
    .get(url)
    .headers(headers.clone())
    .send()
    .await
    .and_then(Response::error_for_status)
    .with_context(|| format!("GET {url} failed"))?;
  let body = response.bytes().await.with_context(|| format!("GET {url} failed"))?;
  serde_json::from_slice(&body).with_context(|| format!("GET {url} did not return JSON"))
}

/// The access-key header from `CHARLIEBOT_SERVE_AUTH_HEADER`. An unset or empty variable sends no header.
fn auth_headers() -> Result<HeaderMap> {
  let mut headers = HeaderMap::new();
  let value = match std::env::var(AUTH_HEADER_VAR) {
    Ok(value) => value,
    Err(VarError::NotPresent) => return Ok(headers),
    Err(error) => return Err(error).with_context(|| format!("{AUTH_HEADER_VAR} is not text")),
  };
  if value.is_empty() {
    return Ok(headers);
  }
  let Some((name, token)) = value.split_once(':') else {
    bail!("{AUTH_HEADER_VAR} must read `Name: value`");
  };
  headers
    .insert(HeaderName::from_bytes(name.trim().as_bytes())?, HeaderValue::from_str(token.trim())?);
  Ok(headers)
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;
  use std::sync::Arc;

  use axum::http::{StatusCode, Uri};
  use axum::{Json, Router};
  use serde_json::json;

  use super::*;
  use crate::manifest::ManifestCronTask;
  use crate::task_tree;
  use crate::{DATA_VERSION, DataVersion, Language, Shape};

  #[test]
  fn the_default_manager_is_filtered_only_when_the_manifest_does_not_list_it() {
    let manager = charliebot_cron::default_manager_session_id();
    let listed = vec!["a".to_string(), manager.clone()];
    assert_eq!(
      without_unlisted_default_manager(&manifest(), listed.clone()),
      vec!["a".to_string()]
    );

    let mut listing_manifest = manifest();
    listing_manifest.sessions.push(ManifestSession {
      id: manager,
      event_log_bytes: 1,
      last_message: None,
    });
    assert_eq!(without_unlisted_default_manager(&listing_manifest, listed.clone()), listed);
  }

  #[test]
  fn the_default_manager_directory_is_counted_only_when_the_manifest_does_not_list_it() {
    let manager = charliebot_cron::default_manager_session_id();
    let dirs = vec![PathBuf::from("/home/a"), PathBuf::from(format!("/home/{manager}"))];
    assert_eq!(unlisted_default_manager_dirs(&manifest(), &dirs), 1);

    let mut listing_manifest = manifest();
    listing_manifest.sessions.push(ManifestSession {
      id: manager,
      event_log_bytes: 1,
      last_message: None,
    });
    assert_eq!(unlisted_default_manager_dirs(&listing_manifest, &dirs), 0);
  }

  /// A manifest of two sessions, `a` and `b`, that binds the fixture task `fixture` to `a`.
  fn manifest() -> Manifest {
    let session =
      |id: &str| ManifestSession { id: id.to_string(), event_log_bytes: 1, last_message: None };
    Manifest {
      data_version: None,
      seed: 1,
      session_count: 2,
      event_log_bytes: 2,
      sessions: vec![session("a"), session("b")],
      shape: Default::default(),
      language: Default::default(),
      cron_tasks: vec![ManifestCronTask {
        name: "fixture".to_string(),
        session_id: "a".to_string(),
      }],
      declared_files: Vec::new(),
      total_bytes: None,
    }
  }

  fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
  }

  #[test]
  fn a_listing_of_the_manifest_sessions_matches() {
    assert!(session_count_mismatches(&manifest(), &ids(&["a", "b"])).is_empty());
  }

  #[test]
  fn an_extra_session_is_named_and_counted() {
    let failures = session_count_mismatches(&manifest(), &ids(&["a", "b", "x"]));
    assert_eq!(failures.len(), 2, "{failures:?}");
    assert!(failures[0].contains("session x"), "{failures:?}");
    assert!(failures[1].contains("session count: manifest 2, server 3"), "{failures:?}");
  }

  #[test]
  fn a_manifest_session_the_server_does_not_list_is_named() {
    let failures = session_count_mismatches(&manifest(), &ids(&["a"]));
    assert_eq!(failures.len(), 2, "{failures:?}");
    assert!(failures[0].contains("session b"), "{failures:?}");
  }

  #[test]
  fn an_extra_session_and_a_missing_session_are_both_named() {
    let failures = session_count_mismatches(&manifest(), &ids(&["a", "x"]));
    assert!(failures.iter().any(|failure| failure.contains("session b")), "{failures:?}");
    assert!(failures.iter().any(|failure| failure.contains("session x")), "{failures:?}");
  }

  #[test]
  #[ignore = "integration"]
  fn the_generated_home_lists_exactly_its_manifest_sessions() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let home = dir.path().join("home");
    crate::generate::generate(&home, 1, 1, Shape::Default, Language::Mixed, crate::DATA_VERSION)
      .expect("the default home");
    let manifest = Manifest::read(&home).expect("the manifest");
    let listed: Vec<String> = manifest.sessions.iter().map(|session| session.id.clone()).collect();
    assert!(session_count_mismatches(&manifest, &listed).is_empty());
  }

  #[test]
  fn the_newest_chat_message_skips_the_control_events_after_it() {
    // A closed task's close event is the page's last message, and the checkpoint is the newest chat message.
    let messages = json!([
      {"role": "user", "content": "checkpoint"},
      {"role": "separator"},
      {"role": "system", "content": "Task archived: done"}
    ]);
    assert_eq!(newest_chat_message(&messages), Some("checkpoint"));
  }

  #[test]
  fn a_page_with_no_chat_message_has_no_newest_message() {
    assert_eq!(
      newest_chat_message(&json!([{"role": "system", "content": "Task archived: done"}])),
      None
    );
    assert_eq!(newest_chat_message(&json!([])), None);
  }

  #[test]
  fn the_checked_sessions_leave_out_a_session_whose_newest_message_is_not_read() {
    let session = |id: &str, bytes: u64, message: Option<&str>| ManifestSession {
      id: id.to_string(),
      event_log_bytes: bytes,
      last_message: message.map(str::to_string),
    };
    let manifest = Manifest {
      sessions: vec![
        session("worker", 900, None),
        session("a", 10, Some("x")),
        session("b", 5, Some("y")),
      ],
      ..manifest()
    };
    let checked: Vec<&str> =
      checked_sessions(&manifest).iter().map(|session| session.id.as_str()).collect();
    assert_eq!(checked[0], "a", "{checked:?}");
    assert!(!checked.contains(&"worker"), "{checked:?}");
  }

  #[test]
  fn a_session_count_equal_to_the_home_passes() {
    assert!(session_count_field_mismatches(&manifest(), 2).is_empty());
  }

  #[test]
  fn a_session_count_below_the_home_names_both_counts() {
    let failures = session_count_field_mismatches(&manifest(), 3);
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].contains("manifest 2, home 3"), "{failures:?}");
  }

  #[test]
  #[ignore = "integration"]
  fn the_home_count_reads_only_directories_that_hold_metadata() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let home = dir.path();
    for session in ["s1", "s2"] {
      fs::create_dir_all(home.join(session)).expect("a session directory");
      fs::write(home.join(session).join("metadata.json"), "{}").expect("a metadata file");
    }
    fs::create_dir_all(home.join(".cron.d")).expect("a cron directory");
    fs::write(home.join("manifest.json"), "{}").expect("a manifest file");
    assert_eq!(session_dir_paths(home).expect("the home count").len(), 2);
  }

  #[test]
  #[ignore = "integration"]
  fn a_task_tree_home_with_its_imported_chat_passes_the_session_count() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let home = dir.path().join("home");
    fs::create_dir(&home).expect("the home directory");
    // The 12-session minimum plans one 144 MB log. At 1/1000 its largest log is 144 KB; the shape and the imported
    // chat are the same.
    task_tree::write_home(
      &home,
      &home,
      &home,
      12,
      1,
      Language::Mixed,
      Shape::TaskTree,
      crate::DATA_VERSION,
      1.0 / 1000.0,
    )
    .expect("the task-tree home");
    let manifest = Manifest::read(&home).expect("the manifest");
    let unlisted = fs::read_dir(&home)
      .expect("the home")
      .map(|entry| entry.expect("an entry").path())
      .filter(|path| path.is_dir() && layout::metadata_path(path).is_file())
      .filter(|path| !manifest.sessions.iter().any(|session| path.ends_with(&session.id)))
      .count();
    assert_eq!(
      unlisted, 1,
      "the imported chat is the one session directory that the manifest does not list"
    );
    let failures = session_count_field_mismatches(
      &manifest,
      session_dir_paths(&home).expect("the home count").len(),
    );
    assert!(failures.is_empty(), "{failures:?}");
  }

  #[test]
  #[ignore = "integration"]
  fn a_task_tree_home_with_archive_files_passes_the_byte_check() {
    // The 2000-session plan writes archive files, which the home's total must count; the 12-session home writes none.
    // The 1/1000 scale keeps the write to a few seconds.
    let dir = tempfile::tempdir().expect("a temporary directory");
    let home = dir.path().join("home");
    fs::create_dir(&home).expect("the home directory");
    task_tree::write_home(
      &home,
      &home,
      &home,
      2000,
      1,
      Language::Mixed,
      Shape::TaskTree,
      crate::DATA_VERSION,
      1.0 / 1000.0,
    )
    .expect("the task-tree home");
    let manifest = Manifest::read(&home).expect("the manifest");
    let session_dirs = session_dir_paths(&home).expect("the home count");
    let archived = session_dirs.iter().filter(|dir| layout::archives_dir(dir).is_dir()).count();
    assert!(archived > 0, "the plan takes an archive, so the byte check reads one");
    let failures = event_bytes::mismatches(&session_dirs, &manifest).expect("the byte check");
    assert!(failures.is_empty(), "{failures:?}");
  }

  /// What the stand-in serves for one home: the task-tree listing and each manifest session's newest message.
  struct Routes {
    /// The task-tree page, which names every session directory as the server does with `include_archived=true`.
    tree: Value,
    /// Each manifest session's newest message, by session id.
    messages: HashMap<String, String>,
  }

  impl Routes {
    fn of(home: &Path, manifest: &Manifest) -> Self {
      let mut items = Vec::new();
      for entry in fs::read_dir(home).expect("the home") {
        let path = entry.expect("an entry of the home").path();
        if layout::metadata_path(&path).is_file() {
          let id = path.file_name().expect("a directory name").to_string_lossy().into_owned();
          items.push(json!({"id": id, "child_count": 0}));
        }
      }
      let messages = manifest
        .sessions
        .iter()
        .filter_map(|session| Some((session.id.clone(), session.last_message.clone()?)))
        .collect();
      Routes { tree: json!({"items": items, "next_cursor": null}), messages }
    }
  }

  /// The body that the route at `path` answers with, or 404 for a route the check does not read.
  fn answer(routes: &Routes, path: &str) -> Result<Json<Value>, StatusCode> {
    if path == session_routes::SESSION_TREE_PATH {
      return Ok(Json(routes.tree.clone()));
    }
    if path == TASKS_PATH {
      return Ok(Json(json!([])));
    }
    let message = path
      .strip_prefix("/api/sessions/")
      .and_then(|rest| rest.strip_suffix("/events"))
      .and_then(|id| routes.messages.get(id))
      .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(json!({"messages": [{"role": "assistant", "content": message}]})))
  }

  /// A stand-in for the server's read routes. `check` runs its own runtime, so the stand-in answers on a thread of its
  /// own, and the server stops when the value drops.
  struct FakeServer {
    url: String,
    _stop: tokio::sync::oneshot::Sender<()>,
  }

  impl FakeServer {
    fn start(routes: Routes) -> Self {
      let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a local port");
      listener.set_nonblocking(true).expect("a non-blocking listener");
      let url = format!("http://{}", listener.local_addr().expect("the local address"));
      let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
      let routes = Arc::new(routes);
      std::thread::spawn(move || {
        let runtime =
          tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
        runtime.block_on(async move {
          let listener = tokio::net::TcpListener::from_std(listener).expect("a tokio listener");
          let app = Router::new().fallback(move |uri: Uri| {
            let routes = Arc::clone(&routes);
            async move { answer(&routes, uri.path()) }
          });
          // The sender's drop is the stop signal, so the receiver's error is the expected end.
          let stopping = async move {
            let _ = stopped.await;
          };
          axum::serve(listener, app)
            .with_graceful_shutdown(stopping)
            .await
            .expect("the fake server");
        });
      });
      FakeServer { url, _stop: stop }
    }
  }

  /// The archived match sets that the search shape writes: 200, 200, 200 and 2 for its four queries.
  const SEARCH_MATCH_SETS: usize = 602;

  /// Writes one session directory whose metadata holds `metadata`. The check reads a directory's metadata and nothing
  /// else of a session.
  fn write_metadata(session_dir: &Path, metadata: &Value) {
    fs::create_dir(session_dir).expect("a session directory");
    fs::write(layout::metadata_path(session_dir), metadata.to_string()).expect("a metadata file");
  }

  /// Writes the files that `check` reads for a home of `shape`: a manifest of `listed` sessions, each session's
  /// directory and metadata, and `match_sets` archived match sets in a search home. The check reads no event log, and
  /// the manifest carries each session's newest message, so the home writes no log.
  fn write_check_home(
    home: &Path,
    shape: Shape,
    data_version: DataVersion,
    listed: usize,
    match_sets: usize,
  ) -> Manifest {
    fs::create_dir(home).expect("the home directory");
    let sessions: Vec<ManifestSession> = (0..listed)
      .map(|index| ManifestSession {
        id: format!("s{index:03}"),
        event_log_bytes: 1,
        last_message: Some(format!("newest message {index}")),
      })
      .collect();
    let manifest = Manifest {
      data_version: Some(data_version.as_str().to_string()),
      seed: 1,
      session_count: listed,
      event_log_bytes: listed as u64,
      sessions,
      shape,
      language: Language::Mixed,
      cron_tasks: Vec::new(),
      declared_files: Vec::new(),
      total_bytes: None,
    };
    for session in &manifest.sessions {
      write_metadata(&home.join(&session.id), &json!({"name": session.id, "status": "active"}));
    }
    for index in 0..match_sets {
      let metadata = json!({"name": format!("sidebar match {index:03}"), "status": "archived"});
      write_metadata(&home.join(format!("set{index:03}")), &metadata);
    }
    let bytes = serde_json::to_vec(&manifest).expect("the manifest serializes");
    fs::write(home.join(MANIFEST_NAME), bytes).expect("the manifest file");
    manifest
  }

  /// Writes a home of `shape` as `write_check_home` describes it, adds a session directory that the manifest does not
  /// list when `unlisted`, and returns what `check` finds on it.
  fn check_home(
    shape: Shape,
    data_version: DataVersion,
    listed: usize,
    match_sets: usize,
    unlisted: bool,
  ) -> CheckOutcome {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let home = dir.path().join("home");
    let manifest = write_check_home(&home, shape, data_version, listed, match_sets);
    if unlisted {
      write_metadata(
        &home.join("unlisted-session"),
        &json!({"name": "unlisted", "status": "active"}),
      );
    }
    let server = FakeServer::start(Routes::of(&home, &manifest));
    check(&home, &server.url).expect("the check runs")
  }

  #[test]
  #[ignore = "integration"]
  fn a_search_home_of_30_sessions_passes_the_check() {
    // The search shape adds 602 archived match sets to the 30 listed sessions: 632 session directories in all.
    // The check reads each one from disk, so the test is an integration test.
    let outcome = check_home(Shape::Search, DATA_VERSION, 30, SEARCH_MATCH_SETS, false);
    assert!(matches!(outcome, CheckOutcome::Matches));
  }

  #[test]
  #[ignore = "integration"]
  fn a_search_home_of_110_sessions_at_version_14_passes_the_check() {
    // The generator writes versions 14 to 18, so the oldest of them stands for the home. The check reads no version:
    // 110 listed sessions and 2 archived match sets, 112 session directories in all. Two match sets still exercise
    // the match-set path; the search shape's 602 would take most of this test's time against the
    // 0.15 s gate.
    let outcome = check_home(Shape::Search, DataVersion::V14, 110, 2, false);
    assert!(matches!(outcome, CheckOutcome::Matches));
  }

  #[test]
  #[ignore = "integration"]
  fn a_default_home_with_an_unlisted_session_directory_fails_the_check() {
    let outcome = check_home(Shape::Default, DATA_VERSION, 30, 0, true);
    assert!(matches!(outcome, CheckOutcome::Mismatches));
  }

  /// The generator's own 30-session search home, read back by `check`: the layout that `write_check_home` copies. Its
  /// event logs take seconds to write, over the unit-test gate, so the test is ignored and runs with
  /// `--run-ignored only`.
  #[test]
  #[ignore = "integration"]
  fn the_generated_search_home_of_30_sessions_passes_the_check() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let home = dir.path().join("home");
    crate::generate::generate(&home, 30, 1, Shape::Search, Language::Mixed, DATA_VERSION)
      .expect("the search home");
    let manifest = Manifest::read(&home).expect("the manifest");
    let server = FakeServer::start(Routes::of(&home, &manifest));
    assert!(matches!(check(&home, &server.url).expect("the check runs"), CheckOutcome::Matches));
  }
}
