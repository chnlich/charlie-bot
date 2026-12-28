//! Fixtures for the web reply tests: store-backed feature contexts over temporary homes with registrations for each
//! route the tests exercise.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use charliebot_agents::backend_pool::build_pool;
use charliebot_compat::file_urls;
use charliebot_core::RepoRoot;
use charliebot_core::config::{
  BackendOption, CREDENTIALS_FILENAME, CallClass, CallTarget, CharlieBotConfig, PoolConfig,
  PoolMember, PoolRule,
};
use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
use charliebot_services::held_run_hooks::{HeldRunReason, HeldRunsReader};
use charliebot_services::hooks::ColleagueGate;
use charliebot_services::hooks::OpenWaitingRow;
use charliebot_services::hooks::PlanAnswer;
use charliebot_services::hooks::{HostRowReaders, SudoRequestReaders};
use charliebot_services::host_row::{Finding, HostLoginRow, RowState};
use charliebot_services::listener::{ListenerPlace, ListenerPlatform, ResolvedPlace};
use charliebot_services::memory_hooks::{MemoryEntriesReader, MemoryEntryView};
use charliebot_services::taste_hooks::{PageForksSource, TasteHooks};
use charliebot_services::{FeatureContext, HookError, Late, RuntimeHooks, test_home};
use charliebot_session_api::{Handles, build_handles};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, TaskSpec, UtcDateTime};
use charliebot_store::{ChatEvent, Store};
use charliebot_store::{CreateTask, Subscription, TaskCaller, session_channel};
use charliebot_tasks::reader_vocabulary;
use futures_util::future::BoxFuture;
use http::{Method, Request, StatusCode};
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

/// The text marker that the harness's taste gate refuses. The real gate is tested in `features/taste`; these tests reach
/// only the refusal path the web reply call site takes.
pub const TASTE_REFUSAL: &str = "TASTE-REFUSAL-MARKER";

/// The taste hooks of this harness: a page gate that refuses a text carrying `TASTE_REFUSAL`, and passes every page.
struct StubTasteHooks;

impl TasteHooks for StubTasteHooks {
  fn check_citations(&self, _html: &str, _home: &Path) -> anyhow::Result<(bool, String)> {
    Ok((true, "no citations".to_owned()))
  }

  fn precedent_ids_in(&self, _text: &str) -> BTreeSet<String> {
    unreachable!("the web reply test stub judges no artifact page's precedent ids")
  }

  fn check_shorthand_texts(&self, _texts: &[&str], _home: &Path) -> anyhow::Result<Vec<String>> {
    Ok(Vec::new())
  }

  fn check_shorthand_page(&self, _page: &Path, _home: &Path) -> anyhow::Result<Option<String>> {
    Ok(None)
  }

  fn library_ids_in(&self, _texts: &[&str], _home: &Path) -> anyhow::Result<BTreeSet<String>> {
    Ok(BTreeSet::new())
  }

  fn spawn_taste_check(
    &self,
    _source: &dyn PageForksSource,
    _repo_root: &RepoRoot,
    _home: &Path,
    _session_id: &str,
    _page: &Path,
  ) -> anyhow::Result<String> {
    anyhow::bail!("the web reply harness starts no taste check")
  }

  fn check_delivery_page(
    &self,
    _source: &dyn PageForksSource,
    _store: Option<&Store>,
    _home: &Path,
    _session_id: &str,
    _page: &Path,
  ) -> anyhow::Result<Option<String>> {
    Ok(None)
  }

  fn check_unread_page(
    &self,
    _store: Option<&Store>,
    _home: &Path,
    _session_id: Option<&str>,
    _page: &Path,
  ) -> anyhow::Result<Option<String>> {
    unreachable!("this stub serves no thread reply")
  }

  fn check_delivery_text(
    &self,
    _source: &dyn PageForksSource,
    _store: Option<&Store>,
    _home: &Path,
    _session_id: &str,
    text: &str,
  ) -> anyhow::Result<Option<String>> {
    Ok(text.contains(TASTE_REFUSAL).then(|| "the text carries the taste refusal marker".to_owned()))
  }
}

/// The repo this crate builds from: the checkout whose vocabulary the test homes copy.
fn repo_root() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR"))
    .ancestors()
    .nth(4)
    .expect("the web reply crate sits four levels under the repo")
    .to_path_buf()
}

fn register_taste_hooks(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.register_taste_hooks(Arc::new(StubTasteHooks))
}

/// The memory-entry reader that the on-demand context reads on every turn. These tests hold no memory entries.
struct NoMemoryEntries;

impl MemoryEntriesReader for NoMemoryEntries {
  fn list_entries(&self, _cfg: &CharlieBotConfig) -> anyhow::Result<Vec<MemoryEntryView>> {
    Ok(Vec::new())
  }
}

fn register_memory_entries(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.register_memory_entries(Arc::new(NoMemoryEntries))
}

/// The held-run reader of this harness: it holds no run, so no tree page shows a held reason.
struct NoHeldRuns;

impl HeldRunsReader for NoHeldRuns {
  fn held_run_reasons(&self) -> anyhow::Result<Vec<HeldRunReason>> {
    Ok(Vec::new())
  }
}

fn register_held_runs(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.register_held_runs(Arc::new(NoHeldRuns))
}

/// The page of each home that its waiting items link: a waiting page in the artifacts directory.
const DECISION_PAGE: &str = "artifacts/waiting_decision.html";

/// The page-genre reader the server's artifacts package registers; these tests judge a file name the same way.
pub(crate) fn read_page_genre_fixture(page: &Path) -> Option<&'static str> {
  let name = page.file_name()?.to_str()?;
  ["waiting", "plan", "understanding", "debug", "sitrep", "explain"]
    .into_iter()
    .find(|genre| name.starts_with(&format!("{genre}_")))
}

fn register_page_genre(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.page_genre(read_page_genre_fixture)
}

/// The plan-registry reader the server's artifacts package registers; these tests read the same file the same way.
pub fn read_plans_fixture(session_dir: &Path) -> anyhow::Result<Option<Vec<Value>>> {
  let path = session_dir.join("plans.json");
  let text = match fs::read_to_string(&path) {
    Ok(text) => text,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(anyhow::anyhow!("{} is unreadable: {error}", path.display())),
  };
  let data: Value = serde_json::from_str(&text).map_err(|error| {
    anyhow::anyhow!("{} holds an unreadable plan registry: {error}", path.display())
  })?;
  let plans =
    data.get("plans").ok_or_else(|| anyhow::anyhow!("{} has no plans key", path.display()))?;
  let plans = plans
    .as_array()
    .cloned()
    .ok_or_else(|| anyhow::anyhow!("{} holds plans that are not a list", path.display()))?;
  Ok(Some(plans))
}

fn register_plans(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.plan_registry(read_plans_fixture)?;
  registry.plan_answer(PlanAnswer { read: read_plan_answer_fixture, files: &["plans.json"] })
}

/// The `/plans` answer the bootstrap carries, read as the fixture's plan file holds it: the empty
/// answer without one.
fn read_plan_answer_fixture(session_dir: &Path, _session_id: &str) -> anyhow::Result<Value> {
  match fs::read_to_string(session_dir.join("plans.json")) {
    Ok(text) => Ok(serde_json::from_str(&text)?),
    Err(error) if error.kind() == ErrorKind::NotFound => {
      Ok(serde_json::json!({"plans": [], "errors": []}))
    }
    Err(error) => Err(error.into()),
  }
}

/// The reader key of the stub reader that `set_derived_waiting` fills.
const DERIVED_READER: &str = "web_reply_test";

/// The reader key of a second stub reader, registered after the first, that `set_derived_waiting_from` fills.
pub const OTHER_DERIVED_READER: &str = "web_reply_test_other";

/// The derived Waiting on you rows the stub readers serve, each with its reader key and the profile home it belongs to.
static DERIVED_ROWS: Mutex<Vec<(&'static str, PathBuf, OpenWaitingRow)>> = Mutex::new(Vec::new());

/// Set the derived rows that the default stub reader serves for the profile home `home`, replacing the earlier ones.
pub fn set_derived_waiting(home: &Path, rows: Vec<OpenWaitingRow>) {
  set_derived_waiting_from(DERIVED_READER, home, rows);
}

/// Set the derived rows that the stub reader `key` serves for the profile home `home`, replacing the earlier ones.
pub fn set_derived_waiting_from(key: &'static str, home: &Path, rows: Vec<OpenWaitingRow>) {
  let mut stored = DERIVED_ROWS.lock().expect("the derived rows are not poisoned");
  stored.retain(|(owner_key, owner, _)| !(*owner_key == key && owner == home));
  stored.extend(rows.into_iter().map(|row| (key, home.to_path_buf(), row)));
}

/// The reader key of a stub reader that fails for a profile home that `set_derived_failure` names.
pub const FAILING_DERIVED_READER: &str = "web_reply_test_failing";

/// The errors the failing stub reader gives, each for the profile home it belongs to.
static DERIVED_FAILURES: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());

/// Make the failing stub reader fail with `message` for the profile home `home`, replacing the earlier failure.
pub fn set_derived_failure(home: &Path, message: &str) {
  let mut failures = DERIVED_FAILURES.lock().expect("the derived failures are not poisoned");
  failures.retain(|(owner, _)| owner != home);
  failures.push((home.to_path_buf(), message.to_string()));
}

fn read_failing_derived_waiting(
  features: &FeatureContext,
) -> BoxFuture<'_, anyhow::Result<Vec<OpenWaitingRow>>> {
  Box::pin(async move {
    let home = features.config.get()?.charliebot_home.clone();
    let failures = DERIVED_FAILURES.lock().expect("the derived failures are not poisoned");
    match failures.iter().find(|(owner, _)| *owner == home) {
      Some((_, message)) => Err(anyhow::anyhow!(message.clone())),
      None => Ok(Vec::new()),
    }
  })
}

fn register_derived_waiting(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.derived_waiting_items(DERIVED_READER, read_derived_waiting)?;
  registry.derived_waiting_items(OTHER_DERIVED_READER, read_other_derived_waiting)?;
  registry.derived_waiting_items(FAILING_DERIVED_READER, read_failing_derived_waiting)
}

/// The login rows that the stub catalog serves, each with the profile home it belongs to.
static LOGIN_ROWS: Mutex<Vec<(PathBuf, HostLoginRow)>> = Mutex::new(Vec::new());

/// Set the login rows that the stub catalog serves for the profile home `home`, replacing the earlier ones.
pub fn set_login_rows(home: &Path, rows: Vec<HostLoginRow>) {
  let mut stored = LOGIN_ROWS.lock().expect("the login rows are not poisoned");
  stored.retain(|(owner, _)| owner != home);
  stored.extend(rows.into_iter().map(|row| (home.to_path_buf(), row)));
}

fn register_host_rows(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.host_rows(HostRowReaders {
    attention: |_| Ok(Vec::new()),
    rows: read_login_rows,
    check: check_login_stub,
    watch_check: check_login_stub,
  })?;
  registry.sudo_requests(SudoRequestReaders { is_pending: no_sudo_request_waits })
}

/// The stub sudo reader: no request is pending. The web reply tests raise no sudo item.
fn no_sudo_request_waits(_id: &str) -> anyhow::Result<bool> {
  Ok(false)
}

fn read_login_rows(features: &FeatureContext) -> anyhow::Result<Vec<HostLoginRow>> {
  let home = features.config.get()?.charliebot_home.clone();
  let stored = LOGIN_ROWS.lock().expect("the login rows are not poisoned");
  Ok(stored.iter().filter(|(owner, _)| *owner == home).map(|(_, row)| row.clone()).collect())
}

/// The stub row check: no web reply test runs a row check, so a call fails loudly.
fn check_login_stub<'a>(
  _features: &'a FeatureContext,
  id: &'a str,
) -> BoxFuture<'a, anyhow::Result<Option<(RowState, Finding)>>> {
  Box::pin(async move { Err(anyhow::anyhow!("no row check serves {id:?} in a web reply test")) })
}

/// The scheduled session ids of this home. The wiring tests cover the real cron reader.
fn bound_next_fire(
  features: &Arc<FeatureContext>,
  _now: UtcDateTime,
) -> anyhow::Result<HashSet<String>> {
  match fs::read_to_string(features.store.config().charliebot_home.join("next-fire")) {
    Ok(ids) => Ok(ids.lines().map(str::to_owned).collect()),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(HashSet::new()),
    Err(error) => Err(error.into()),
  }
}

fn register_bound_next_fire(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.bound_next_fire(bound_next_fire)
}

fn read_derived_waiting(
  features: &FeatureContext,
) -> BoxFuture<'_, anyhow::Result<Vec<OpenWaitingRow>>> {
  read_derived_rows(DERIVED_READER, features)
}

fn read_other_derived_waiting(
  features: &FeatureContext,
) -> BoxFuture<'_, anyhow::Result<Vec<OpenWaitingRow>>> {
  read_derived_rows(OTHER_DERIVED_READER, features)
}

fn read_derived_rows<'a>(
  key: &'static str,
  features: &'a FeatureContext,
) -> BoxFuture<'a, anyhow::Result<Vec<OpenWaitingRow>>> {
  Box::pin(async move {
    let home = features.config.get()?.charliebot_home.clone();
    let stored = DERIVED_ROWS.lock().expect("the derived rows are not poisoned");
    Ok(
      stored
        .iter()
        .filter(|(reader, owner, _)| *reader == key && *owner == home)
        .map(|(_, _, row)| row.clone())
        .collect(),
    )
  })
}

/// The origin slots a thread session carries; the web test only reads them, so each is a null field.
fn register_origins(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.metadata_slot(MetadataSlot {
    owner: "slack",
    on: MetadataFile::Session,
    after: None,
    fields: vec![SlotField { name: "slack_origin", default: Value::Null }],
  })?;
  registry.thread_origin_field("slack", "slack_origin")?;
  registry.metadata_slot(MetadataSlot {
    owner: "discord",
    on: MetadataFile::Session,
    after: None,
    fields: vec![SlotField { name: "discord_origin", default: Value::Null }],
  })?;
  registry.thread_origin_field("discord", "discord_origin")
}

fn no_place_key(_: &Value) -> Option<String> {
  None
}

fn no_place_origin(_: &str) -> Option<Value> {
  None
}

fn no_thread_origin(_: &str, _: &str) -> Option<Value> {
  None
}

/// The place functions of the stub listener hook: the pending-wake check reads only `operator_dm_place` of it.
static STUB_PLACE: ListenerPlace = ListenerPlace {
  key_of: no_place_key,
  channel_key_of: no_place_key,
  thread_of: no_place_key,
  origin_of_key: no_place_origin,
  thread_origin_in_channel: no_thread_origin,
};

/// A listener hook under the "slack" name whose operator-DM answer reads the stored key the way the Slack driver's
/// does: a three-part key whose channel part starts with `D` names the operator's direct-message place.
struct SlackListenerStub;

impl ListenerPlatform for SlackListenerStub {
  fn place(&self) -> &'static ListenerPlace {
    &STUB_PLACE
  }

  fn origin_field(&self) -> &'static str {
    "slack_origin"
  }

  fn resolve_link<'a>(
    &'a self,
    _link: &'a str,
  ) -> BoxFuture<'a, Option<anyhow::Result<ResolvedPlace>>> {
    Box::pin(async { None })
  }

  fn wake_prefix(&self) -> &'static str {
    "slack"
  }

  fn wake_label(&self) -> String {
    "slack listener".to_string()
  }

  fn session_reopened<'a>(
    &'a self,
    _session_id: &'a str,
    _request_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn is_operator(&self, _sender: &str) -> anyhow::Result<bool> {
    Ok(false)
  }

  fn operator_dm_place(&self, key: &str) -> bool {
    let parts: Vec<&str> = key.splitn(3, '-').collect();
    parts.len() == 3 && parts.iter().all(|part| !part.is_empty()) && parts[1].starts_with('D')
  }
}

fn register_listener_platforms(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.listener_platform("slack", Arc::new(SlackListenerStub))
}

/// A store over a temporary home. Each constructor registers the packages and startup services its test path needs.
pub struct Home {
  _dir: TempDir,
  pub features: Arc<FeatureContext>,
  pub handles: Arc<Handles>,
}

#[derive(Clone, Copy)]
enum PackageSet {
  Full,
  StatusOnly,
  ReplyOnly,
}

impl Home {
  pub fn new() -> Self {
    Self::build("", PackageSet::Full)
  }

  /// A full home whose colleague gate is `gate`, installed before the hooks freeze.
  pub fn with_colleague_gate(gate: Arc<dyn ColleagueGate>) -> Self {
    Self::build_pooled("", PackageSet::Full, None, Some(gate))
  }

  /// A home whose backend config lists one pool over one member, for the Status rows' pool label.
  pub fn with_pool(pool: &str, pool_label: &str, member: &str, member_label: &str) -> Self {
    Self::build_pooled("", PackageSet::Full, Some((pool, pool_label, member, member_label)), None)
  }

  pub fn with_config(config_yaml: &str) -> Self {
    Self::build(config_yaml, PackageSet::Full)
  }

  pub fn status_only() -> Self {
    Self::build("", PackageSet::StatusOnly)
  }

  /// The web reply route and its user-text checks, with the running input ids set by `set_running`.
  pub fn reply_only() -> Self {
    Self::build("", PackageSet::ReplyOnly)
  }

  fn build(config_yaml: &str, packages: PackageSet) -> Self {
    Self::build_pooled(config_yaml, packages, None, None)
  }

  fn build_pooled(
    config_yaml: &str,
    packages: PackageSet,
    pool: Option<(&str, &str, &str, &str)>,
    gate: Option<Arc<dyn ColleagueGate>>,
  ) -> Self {
    let dir = tempfile::tempdir().expect("temporary directory exists");
    fs::write(
      dir.path().join("config.yaml"),
      test_home::config_with_workspace(dir.path(), config_yaml),
    )
    .expect("the synthetic config writes");
    // The reply's reader vocabulary reads the Vocabulary section of this repo guide, so the home holds the real one.
    let guide = dir.path().join("skills/writing-style/genres/explaining.md");
    fs::create_dir_all(guide.parent().expect("the guide has a directory"))
      .expect("the genres directory exists");
    fs::write(guide, include_str!("../../../../../skills/writing-style/genres/explaining.md"))
      .expect("the synthetic repo guide writes");
    if matches!(packages, PackageSet::Full) {
      fs::write(
        dir.path().join(CREDENTIALS_FILENAME),
        "charliebot:\n  access_key: synthetic-access-key\n",
      )
      .expect("the synthetic access key writes");
    }
    // The server's checks read the reader's known terms from the repo's vocabulary, so the home carries the real one.
    let vocabulary = dir.path().join(reader_vocabulary::VOCABULARY_FILE);
    fs::create_dir_all(vocabulary.parent().expect("the vocabulary file has a directory"))
      .expect("the vocabulary directory exists");
    fs::copy(repo_root().join(reader_vocabulary::VOCABULARY_FILE), &vocabulary)
      .expect("the vocabulary copies");
    let mut registry = RuntimeHooks::new();
    if matches!(packages, PackageSet::Full | PackageSet::ReplyOnly) {
      registry
        .install_package("features.user_text_checks", charliebot_user_text_checks::register)
        .expect("the user text checks package registers");
    }
    registry
      .install_package("features.web_reply", crate::register)
      .expect("the web reply package registers");
    registry
      .install_package("tests.taste", register_taste_hooks)
      .expect("the taste hooks register");
    registry
      .install_package("tests.memory_entries", register_memory_entries)
      .expect("the memory entries reader registers");
    registry
      .install_package("tests.held_runs", register_held_runs)
      .expect("the held run reader registers");
    registry
      .install_package("tests.page_genre", register_page_genre)
      .expect("the page genre reader registers");
    if matches!(packages, PackageSet::Full) {
      registry
        .install_package("tests.origins", register_origins)
        .expect("the origin slots register");
      registry
        .install_package("tests.listener_platforms", register_listener_platforms)
        .expect("the listener platform hook registers");
      registry
        .install_package("tests.plans", register_plans)
        .expect("the plan registry reader registers");
      registry
        .install_package("tests.bound_next_fire", register_bound_next_fire)
        .expect("the bound next fire reader registers");
    }
    if matches!(packages, PackageSet::Full | PackageSet::StatusOnly) {
      registry
        .install_package("tests.derived_waiting", register_derived_waiting)
        .expect("the derived Waiting on you reader registers");
      registry
        .install_package("tests.host_rows", register_host_rows)
        .expect("the host row readers register");
    }
    if let Some(gate) = gate {
      registry.set_colleague_gate(gate).expect("the colleague gate installs once");
    }
    let triggers = Late::default();
    registry
      .install_package("runtime.triggers", |hooks| charliebot_triggers::register(hooks, &triggers))
      .unwrap();
    let registry = Arc::new(registry);
    let mut loaded =
      registry.load_config(dir.path()).expect("an empty home loads with the defaults");
    // Task creation takes the `backends.calls.new_session` target when a create names none.
    loaded.backends.options.push(BackendOption {
      id: "synthetic-web".to_string(),
      label: "Synthetic web".to_string(),
      model: "synthetic-model".to_string(),
      prompt_overlay: None,
      billing: None,
      backend_type: "synthetic".to_string(),
      type_fields: Default::default(),
      visible: true,
    });
    if let Some((pool_id, pool_label, member_id, member_label)) = pool {
      loaded.backends.options.push(BackendOption {
        id: member_id.to_string(),
        label: member_label.to_string(),
        model: "synthetic-member-model".to_string(),
        prompt_overlay: None,
        billing: None,
        backend_type: "synthetic".to_string(),
        type_fields: Default::default(),
        visible: true,
      });
      loaded.backends.pools.push(PoolConfig {
        fallback: Vec::new(),
        id: pool_id.to_string(),
        label: pool_label.to_string(),
        rule: PoolRule::Rotate,
        members: vec![PoolMember { backend: member_id.to_string() }],
        visible: true,
      });
    }
    loaded.backends.calls =
      [(CallClass::NewSession, CallTarget::Backend("synthetic-web".to_string()))]
        .into_iter()
        .collect();
    let reload_config = loaded.clone();
    let features = test_home::features_with_reload(
      dir.path(),
      loaded,
      Arc::clone(&registry),
      Box::new(move || Ok(reload_config.clone())),
    );
    let handles =
      build_handles(Arc::clone(&features), build_pool(dir.path(), Arc::clone(&registry), false));
    triggers.set(handles.triggers.clone());
    let decision = dir.path().join(DECISION_PAGE);
    fs::create_dir_all(decision.parent().expect("the decision page has a directory"))
      .expect("the artifacts directory");
    fs::write(&decision, "<html></html>").expect("the synthetic decision page writes");
    Self { _dir: dir, features, handles }
  }

  /// The link of this home's decision page, which the tests' waiting items name: a waiting page that exists.
  pub fn decision_link(&self) -> String {
    format!(
      "https://synthetic.invalid{}{}",
      file_urls::FILE_SERVER_MOUNT,
      self.root().join(DECISION_PAGE).display()
    )
  }

  /// The temporary home the store writes under: the CharlieBot home, which the config names.
  pub fn root(&self) -> PathBuf {
    self._dir.path().to_path_buf()
  }

  /// Writes the manager run record that the order rule reads as the session's running turn: it received
  /// `input_event_ids` at `started_at` and has not ended.
  pub fn launch_run(
    &self,
    session_id: &str,
    run_id: &str,
    input_event_ids: &[&str],
    started_at: &str,
  ) {
    let run_path = self.features.store.run_metadata_path(session_id, run_id);
    std::fs::create_dir_all(run_path.parent().expect("run directory")).expect("run directory");
    let run = json!({
      "id": run_id,
      "session_id": session_id,
      "kind": "manager_turn",
      "input_event_ids": input_event_ids,
      "started_at": started_at,
    });
    std::fs::write(&run_path, run.to_string()).expect("run record");
  }

  /// Records the end of the manager run `run_id`, so the order rule reads no running turn.
  pub fn end_run(&self, session_id: &str, run_id: &str, ended_at: &str) {
    let run_path = self.features.store.run_metadata_path(session_id, run_id);
    let mut run: Value =
      serde_json::from_str(&std::fs::read_to_string(&run_path).expect("the run record reads"))
        .expect("the run record is JSON");
    run["ended_at"] = json!(ended_at);
    std::fs::write(&run_path, run.to_string()).expect("run record");
  }

  /// A root manager session named `name`, created as the operator creates one.
  pub async fn manager(&self, name: &str, origin: Option<(&str, Value)>) -> String {
    let mut slots = Map::new();
    if let Some((owner_field, value)) = origin {
      slots.insert(owner_field.to_string(), value);
    }
    let request = CreateTask {
      request_id: format!("root-{name}"),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: None,
      name: Some(name.to_string()),
      backend: None,
      group: None,
      session_id: None,
    };
    self.create(request, slots).await
  }

  /// A worker node under `parent`.
  pub async fn worker(&self, parent: &str, name: &str) -> String {
    let request = CreateTask {
      request_id: format!("worker-{name}"),
      task_parent_id: Some(parent.to_string()),
      profile: TaskProfile::Worker,
      task: Some(TaskSpec { goal: name.to_string(), ..TaskSpec::default() }),
      name: Some(name.to_string()),
      backend: None,
      group: None,
      session_id: None,
    };
    self.create(request, Map::new()).await
  }

  /// A manager node under `parent`.
  pub async fn child(&self, parent: &str, name: &str) -> String {
    let request = CreateTask {
      request_id: format!("child-{name}"),
      task_parent_id: Some(parent.to_string()),
      profile: TaskProfile::Manager,
      task: None,
      name: Some(name.to_string()),
      backend: None,
      group: None,
      session_id: None,
    };
    self.create(request, Map::new()).await
  }

  /// Seeds one manager row for tests whose behavior depends on a stored parent chain.
  pub fn seed_manager(&self, id: &str, parent: Option<&str>) {
    self.seed(id, parent, TaskProfile::Manager);
  }

  /// Seeds one worker row for tests whose behavior depends on a stored parent chain.
  pub fn seed_worker(&self, id: &str, parent: Option<&str>) {
    self.seed(id, parent, TaskProfile::Worker);
  }

  fn seed(&self, id: &str, parent: Option<&str>, profile: TaskProfile) {
    let mut metadata = SessionMetadata::new(id, id, profile);
    metadata.backend = "synthetic-web".to_string();
    metadata.task_parent_id = parent.map(str::to_string);
    let path = self.features.store.metadata_path(id);
    fs::create_dir_all(path.parent().expect("metadata path has a session directory"))
      .expect("session directory");
    fs::write(path, metadata.to_json_string(&self.features.hooks.metadata_slots(), true))
      .expect("session metadata writes");
  }

  async fn create(&self, request: CreateTask, slots: Map<String, Value>) -> String {
    let meta: SessionMetadata = self
      .features
      .store
      .create_task(request, TaskCaller::Operator, slots)
      .await
      .expect("the task is created");
    meta.id
  }

  /// The session's chat events in log order.
  pub fn events(&self, session_id: &str) -> Vec<Value> {
    self
      .features
      .store
      .load_chat_events_sync(session_id)
      .expect("the chat log reads")
      .iter()
      .map(ChatEvent::to_value)
      .collect()
  }

  /// Appends one chat event and returns it with its stamped id.
  pub async fn append(&self, session_id: &str, event: Value) -> Value {
    self
      .features
      .store
      .append_chat_event(session_id, event)
      .await
      .expect("the chat event appends")
      .to_value()
  }

  /// The session's metadata as the store reads it.
  pub async fn meta(&self, session_id: &str) -> SessionMetadata {
    self
      .features
      .store
      .get_session(session_id)
      .await
      .expect("the metadata reads")
      .expect("the session exists")
  }

  /// A subscription to the session's channel, for the broadcast frames.
  pub fn subscribe(&self, session_id: &str) -> Subscription {
    self.features.store.subscribe(&session_channel(session_id))
  }

  /// The routes answering one request, as the server mounts them.
  pub async fn send(&self, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let router: Router = crate::entry::routes(&self.features);
    let request = Request::builder()
      .method(method)
      .uri(uri)
      .header(http::header::CONTENT_TYPE, "application/json")
      .body(match body {
        Some(body) => Body::from(body.to_string()),
        None => Body::empty(),
      })
      .expect("the request builds");
    let response = router.oneshot(request).await.expect("the router is infallible");
    let status = response.status();
    let bytes =
      axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
  }
}

/// A `user` chat event with `content`.
pub fn user_event(content: &str) -> Value {
  json!({"type": "user", "content": content, "message": {"role": "user", "content": [{"type": "text", "text": content}]}})
}

/// A `user` chat event with `content` and the id `id`, so that a test names the event's tag.
pub fn user_event_with_id(id: &str, content: &str) -> Value {
  let mut event = user_event(content);
  event["id"] = json!(id);
  event
}

/// The id the store stamped on an appended event.
pub fn id_of(event: &Value) -> &str {
  event["id"].as_str().expect("an appended event carries its id")
}
