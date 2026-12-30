//! The running server's hold on `config.star`, over a synthetic home with the real package registry.

use std::fs::{self, File};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use charliebot_core::config::{CREDENTIALS_FILENAME, gate};
use charliebot_core::event_types;
use charliebot_core::home::cron_handlers_seen_path;
use charliebot_core::paths;
use charliebot_core::repo_root::REPO_ROOT_ENV;
use charliebot_cron::default_manager_session_id;
use charliebot_services::FeatureContext;
use charliebot_store::metadata::TaskProfile;
use charliebot_store::{CreateTask, TaskCaller};
use futures_util::future::BoxFuture;
use serde_json::Map;
use tempfile::TempDir;
use tokio::sync::RwLockReadGuard;

use super::*;
use crate::composition::PAGE_STATE;
use crate::startup_listener_tests::{CONFIG, features_over, start_ready, wired_over};

/// The DMs of every test, each with the home that sent it.
static DMS: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());

fn record_dm<'a>(
  features: &'a FeatureContext,
  text: &'a str,
) -> BoxFuture<'a, anyhow::Result<String>> {
  Box::pin(async move {
    let home = features.config.get()?.charliebot_home.clone();
    DMS.lock().unwrap().push((home, text.to_string()));
    Ok("1.0".to_string())
  })
}

/// A config that passes the startup check, with `option` added to its one backend option and `extra` beside it.
fn star(option: &str, extra: &str) -> String {
  format!(
    r#"{{
  "server": {{"session_memory_max_mb": 0, "session_tasks_max": 0, "min_free_disk_gib": 0, "enable_local_work_guard": False}},
  "backends": {{
    "options": [{{"id": "claude-synthetic", "label": "Synthetic", "type": "cc-claude", "model": "claude-fable-5-1"{option}}}],
    "calls": {{"new_session": "claude-synthetic"}},
  }},
  {extra}
}}
"#
  )
}

/// Passed as `star`'s `option`: a second option whose type takes a `credential`.
const WITH_CREDENTIAL: &str = r#"}, {"id": "claude-upstream", "label": "Upstream", "type": "cc-anthropic-compatible",
  "model": "synthetic-model", "api_base": "http://localhost:1/api", "context_window": 100000, "credential": "upstream""#;

struct Home {
  dir: TempDir,
  features: Arc<FeatureContext>,
  watcher: Watcher,
  outbox: Outbox,
  start: Instant,
  at_start: Vec<Notice>,
  /// The home's session moves the sidebar generation that the page tests of this process read.
  _page_state: RwLockReadGuard<'static, ()>,
}

impl Home {
  /// A home that starts on the `config.star` `text`, as `run_server` starts it.
  async fn start(text: &str) -> Home {
    let page_state = PAGE_STATE.read().await;
    charliebot_core::config::source::set_config_star_evaluator(charliebot_config_star::evaluate);
    // The cron startup check reads the variable; every test sets the same value.
    // SAFETY: no test of this crate removes or changes it.
    unsafe { std::env::set_var(REPO_ROOT_ENV, crate::startup_listener_tests::checkout_root()) };
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("config.star"), text).unwrap();
    fs::write(dir.path().join(CREDENTIALS_FILENAME), "").unwrap();
    let taken = hold_at_start(dir.path()).unwrap();
    let (features, wired) = wired_over(dir.path());
    let request = CreateTask {
      request_id: "default-manager:charliebot".to_string(),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: None,
      name: Some("CharlieBot Manager".to_string()),
      backend: None,
      group: None,
      session_id: None,
    };
    let manager =
      features.store.create_task(request, TaskCaller::System, Map::new()).await.unwrap();
    assert_eq!(manager.id, default_manager_session_id());
    let start = Instant::now();
    let (watcher, at_start) = Watcher::new(
      dir.path().to_path_buf(),
      crate::startup_listener_tests::checkout_root(),
      Some(dir.path().join("tools").into_os_string()),
      Arc::clone(&wired.hooks),
      Arc::clone(&features.config),
      taken,
      start,
    );
    let outbox = Outbox::new(
      Arc::clone(&features),
      Arc::clone(&wired.late.handles.get().tasks),
      Ok(record_dm),
    );
    Home { dir, features, watcher, outbox, start, at_start, _page_state: page_state }
  }

  fn write(&self, text: &str) {
    fs::write(self.dir.path().join("config.star"), text).unwrap();
  }

  /// A look `seconds` after the start, with the file system's clock as far ahead.
  fn look(&mut self, seconds: u64) -> Vec<Notice> {
    let ahead = Duration::from_secs(seconds);
    self.watcher.look(self.start + ahead, SystemTime::now() + ahead)
  }

  fn model(&self) -> String {
    self.features.config.get().unwrap().backends.options[0].model.clone()
  }

  fn dms(&self) -> Vec<String> {
    DMS
      .lock()
      .unwrap()
      .iter()
      .filter(|(home, _)| home == self.dir.path())
      .map(|(_, text)| text.clone())
      .collect()
  }

  fn posted(&self) -> Vec<String> {
    let facts = self.features.store.load_all_facts(&default_manager_session_id()).unwrap();
    facts
      .into_iter()
      .filter(|event| {
        event.get("type").and_then(|kind| kind.as_str()) == Some(event_types::ASSISTANT_ERROR)
      })
      .map(|event| {
        event.get("content").and_then(|content| content.as_str()).unwrap_or_default().to_string()
      })
      .collect()
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_value_is_told_once_after_the_file_is_still_and_the_repair_takes_effect() {
  let mut home = Home::start(&star("", "")).await;
  assert_eq!(home.at_start, []);
  home.write(&star(r#", "effort": "lwo""#, ""));

  // Younger than 10 seconds: refused, and not told.
  assert_eq!(home.watcher.look(home.start, SystemTime::now()), []);
  assert!(
    home.features.hooks.load_config(home.dir.path()).unwrap().backends.options[0]
      .type_fields
      .is_empty()
  );

  let notices = home.look(11);
  assert_eq!(notices.len(), 1);
  assert!(notices[0].0.contains("backends.options[0].effort: \"lwo\""), "{}", notices[0].0);
  home.outbox.deliver(notices.clone()).await;
  let again = home.look(80);
  assert_eq!(again, []);
  assert_eq!(home.dms(), [notices[0].0.clone()]);
  assert_eq!(home.posted(), [notices[0].0.clone()]);

  home.write(&star(r#", "effort": "low""#, ""));
  assert_eq!(home.look(100), []);
  let config = home.features.config.get().unwrap();
  assert_eq!(
    config.backends.options[0].type_fields.get("effort").and_then(|v| v.as_str()),
    Some("low")
  );

  // The same error after a taken version is told again.
  home.write(&star(r#", "effort": "lwo""#, ""));
  assert_eq!(home.look(200).len() + home.look(211).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_version_that_fails_a_startup_check_leaves_every_reader_and_the_time_zone_alone() {
  let mut home = Home::start(&star("", r#""timezone": "Asia/Tokyo","#)).await;
  home.features.config.get().unwrap();
  // It loads, and the startup check refuses it: no new-session target.
  home.write(
    &star("", r#""timezone": "Europe/Paris","#)
      .replace("\"new_session\": \"claude-synthetic\"", ""),
  );

  let notices = home.look(11);

  // The whole refusal names the file once, in the notice and in the check of a start and of `--check-config`.
  let refusal = format!(
    "{}: backends.calls.new_session is unset; name a backends.options id there for new sessions",
    paths::display(&star_path(home.dir.path()))
  );
  assert_eq!(
    notices[0].0,
    format!(
      "config.star is not in effect: the server keeps the previous configuration.\n{refusal}"
    )
  );
  let mut cfg = (*home.features.config.get().unwrap()).clone();
  cfg.backends.calls = Default::default();
  let checkout = crate::startup_listener_tests::checkout_root();
  assert_eq!(checks_at_start(&home.features.hooks, &checkout, &cfg), Err(refusal));
  assert_eq!(home.features.config.get().unwrap().timezone, "Asia/Tokyo");
  assert_eq!(home.features.hooks.load_config(home.dir.path()).unwrap().timezone, "Asia/Tokyo");
  // The zone is process-wide and other tests install theirs, so only the refused zone is told apart.
  assert_ne!(charliebot_core::instance_zone::current(), "Europe/Paris");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_version_is_taken_at_the_next_check_once_its_credential_and_program_exist() {
  let mut home = Home::start(&star("", "")).await;
  // The voice entry's key stays unset: it is not the default backend, so it holds no version back.
  let changed = star(
    WITH_CREDENTIAL,
    r#""publish": {"command": ["publish-page"]},
  "voice": {"backends": {"muse": {"label": "Muse", "model": "synthetic-muse",
    "endpoint": "wss://synthetic.invalid/muse", "credential": "meta.model_api_key"}}},"#,
  );
  home.write(&changed);
  let notices = home.look(11);
  assert!(
    notices[0].0.contains("backends.options[1].credential: credentials.upstream"),
    "{}",
    notices[0].0
  );
  assert!(
    notices[0].0.contains("publish.command[0]: program \"publish-page\""),
    "{}",
    notices[0].0
  );

  fs::write(home.dir.path().join(CREDENTIALS_FILENAME), "upstream:\n  api_key: synthetic-value\n")
    .unwrap();
  let notices = home.look(72);
  assert!(!notices[0].0.contains("credential"), "{}", notices[0].0);
  assert_eq!(home.features.config.get().unwrap().backends.options.len(), 1);

  let tools = home.dir.path().join("tools");
  fs::create_dir(&tools).unwrap();
  charliebot_shell_harness::write_executable(&tools.join("publish-page"), "#!/bin/sh\n");
  assert_eq!(home.look(133), []);
  assert_eq!(home.features.config.get().unwrap().backends.options.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_tells_a_missing_credential_and_an_unused_yaml() {
  let home = Home::start(&star(WITH_CREDENTIAL, "")).await;
  assert_eq!(home.model(), "claude-fable-5-1");
  assert_eq!(home.at_start.len(), 1);
  assert!(home.at_start[0].0.starts_with("config.star is in use"), "{}", home.at_start[0].0);

  let dir = tempfile::tempdir().unwrap();
  fs::write(dir.path().join("config.star"), star("", "")).unwrap();
  fs::write(dir.path().join("config.yaml"), "").unwrap();
  let taken = hold_at_start(dir.path()).unwrap();
  let (mut watcher, notices) = Watcher::new(
    dir.path().to_path_buf(),
    crate::startup_listener_tests::checkout_root(),
    None,
    Arc::clone(&home.features.hooks),
    Arc::clone(&home.features.config),
    taken,
    home.start,
  );
  assert_eq!(notices.len(), 1);
  assert!(notices[0].0.contains("config.yaml is unused"), "{}", notices[0].0);
  assert_eq!(watcher.look(home.start + Duration::from_secs(2), SystemTime::now()), []);
}

#[test]
fn a_start_on_a_syntax_error_fails_and_a_yaml_home_keeps_an_unchecked_config_star_out() {
  charliebot_core::config::source::set_config_star_evaluator(charliebot_config_star::evaluate);
  let dir = tempfile::tempdir().unwrap();
  fs::write(dir.path().join("config.star"), "{\n").unwrap();
  let error = hold_at_start(dir.path()).unwrap_err();
  assert!(error.contains("config.star"), "{error}");

  let dir = tempfile::tempdir().unwrap();
  fs::write(dir.path().join("config.yaml"), "server:\n  port: 1001\n").unwrap();
  assert_eq!(hold_at_start(dir.path()).unwrap(), None);
  fs::write(dir.path().join("config.star"), "{\"server\": {\"port\": 1002}}\n").unwrap();
  let port = |home: &Path| charliebot_cli_common::base_url::server_port(home).ok();
  assert_eq!(port(dir.path()), Some(1001));
  gate::release(dir.path());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_minute_check_reads_an_edit_that_preserved_the_stamp() {
  let mut home = Home::start(&star("", "")).await;
  let path = home.dir.path().join("config.star");
  let modified = fs::metadata(&path).unwrap().modified().unwrap();
  assert!(home.look(0).is_empty());
  home.write(&star("", "").replace("Synthetic", "Corrected"));
  File::open(&path).unwrap().set_modified(modified).unwrap();
  assert_eq!(stamp(&path).unwrap().0, home.watcher.seen.0.unwrap());
  assert!(home.look(60).is_empty());
  assert!(home.watcher.taken.as_ref().unwrap().contains("Corrected"));
}

/// Leave the home as a lost task file does: an earlier start recorded `run_log_compaction`, and no cron file names it.
/// The one cron task is bound to the Manager session, which is where the start posts its report.
fn lose_the_must_scheduled_task(home: &Path) {
  let record = cron_handlers_seen_path(home);
  fs::create_dir_all(record.parent().unwrap()).unwrap();
  fs::write(record, r#"["run_log_compaction"]"#).unwrap();
  let prompt = home.join("yearly-prompt.md");
  fs::write(&prompt, "Synthetic prompt\n").unwrap();
  let cron = home.join("config.d/cron.d");
  fs::create_dir_all(&cron).unwrap();
  let task = format!(
    "cron: 0 0 1 1 *\nprompt_file: {}\nsession_id: {}\n",
    prompt.display(),
    default_manager_session_id()
  );
  fs::write(cron.join("yearly.yaml"), task).unwrap();
}

/// Run the checks of a start over `features`, start its lifespan, and wait for the report of the lost task.
async fn start_and_await_the_report(features: &Arc<FeatureContext>) {
  let cfg = features.config.get().unwrap();
  let checkout = crate::startup_listener_tests::checkout_root();
  checks_at_start(&features.hooks, &checkout, &cfg).unwrap();
  let mut lifespan = start_ready(Arc::clone(features)).await;
  let reported = || {
    let facts = features.store.load_all_facts(&default_manager_session_id()).unwrap_or_default();
    facts.iter().any(|event| {
      let content = event.get("content").and_then(|content| content.as_str()).unwrap_or_default();
      content.contains("`run_log_compaction`")
    })
  };
  tokio::time::timeout(Duration::from_secs(30), async {
    while !reported() {
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
  })
  .await
  .expect("the start posts the report");
  let budget = charliebot_services::lifespan::STOP_BUDGET;
  assert!(lifespan.shutdown(tokio::time::Instant::now() + budget).await.error.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_cron_task_file_is_reported_and_stops_neither_a_start_nor_an_edit() {
  let mut home = Home::start(&star("", "")).await;
  lose_the_must_scheduled_task(home.dir.path());
  start_and_await_the_report(&home.features).await;
  home.write(&star("", "").replace("claude-fable-5-1", "claude-edited"));
  assert_eq!(home.look(11), []);
  assert_eq!(home.model(), "claude-edited");

  let yaml = tempfile::tempdir().unwrap();
  fs::write(yaml.path().join("config.yaml"), CONFIG).unwrap();
  fs::write(yaml.path().join(CREDENTIALS_FILENAME), "").unwrap();
  lose_the_must_scheduled_task(yaml.path());
  start_and_await_the_report(&features_over(yaml.path())).await;
}
