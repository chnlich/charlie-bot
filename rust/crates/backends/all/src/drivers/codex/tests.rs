//! The codex package's registration and host-path tests.

use super::*;
use crate::drivers::codex::usage_quota;
use std::collections::BTreeMap;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::build_backend;
use charliebot_agents::cli_base::user_local_bin;
use charliebot_agents::gh_wrapper;
use charliebot_agents::quota_ledger::{CooldownReason, QuotaLedger};
use charliebot_agents::runner::{AgentRunner, RunRequest};
use charliebot_agents::slot_reservation::ReservationTable;
use charliebot_agents::slot_scoring;
use charliebot_agents::slot_selector::{RotationPositions, SelectionContext};
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::hot_reload::HotReload;
use charliebot_core::slot::Slot;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::backend::LaunchArgs;
use charliebot_services::backend::{
  BackendTraits, ResumeStyle, ReviewImageReads, UsageResolverHost,
};
use charliebot_services::child_env::AgentBaseEnvironment;
use charliebot_services::usage::UsageOps;
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::Store;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use serde_json::{Value, json};
use tempfile::TempDir;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

fn synthetic_home() -> &'static Path {
  static HOME: OnceLock<TempDir> = OnceLock::new();
  HOME.get_or_init(|| tempfile::tempdir().unwrap()).path()
}

#[test]
fn host_paths_follow_the_home_directory() {
  let host = CodexHost { path: "/bin".to_string(), home: PathBuf::from("/synthetic/home") };
  assert_eq!(user_local_bin(&host.home), PathBuf::from("/synthetic/home/.local/bin"));
  assert_eq!(codex_home(&host), PathBuf::from("/synthetic/home/.codex"));
}

fn register_synthetic_host(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  register_with_host(
    registry,
    &CodexHost { path: "/synthetic/bin".to_string(), home: synthetic_home().to_path_buf() },
  )
}

fn usage_resolver_host(registry: Arc<RuntimeHooks>, home: &Path) -> UsageResolverHost {
  let config_value = registry.load_config(home).unwrap();
  let config_file = config_value.config_file();
  let reload_value = config_value.clone();
  let config = Arc::new(HotReload::new(
    config_file,
    "codex_usage_resolver_test_config_reload_failed",
    Box::new(move || Ok(reload_value.clone())),
  ));
  let slots = registry.metadata_slots();
  let hooks = registry.store_hooks();
  let store = Store::new(config_value, slots, hooks).unwrap();
  UsageResolverHost { config, store: Arc::new(store) }
}

#[test]
fn registration_matches_the_backend_and_usage_source() {
  let mut registry = RuntimeHooks::new();
  registry.install_package("backends.codex", register_synthetic_host).unwrap();

  let backend = registry.backend_type_of("codex").unwrap();
  assert_eq!(
    backend.traits,
    BackendTraits {
      resume: ResumeStyle::NativeId,
      restart_reattach: true,
      preassigned_session_id: false,
      family_prefix: Some("codex"),
      manual_compact: false,
      compact_hint: Some("codex only compacts automatically — tune model_auto_compact_token_limit"),
      resume_reloads_instructions: true,
      worker_resume_reloads_instructions: false,
      review_image_reads: ReviewImageReads::ViewImage(super::REVIEW_VIEWS),
    }
  );
  let fields = serde_yaml::from_str("model_auto_compact_token_limit: 150000").unwrap();
  (backend.option_model)(&fields).unwrap();
  let unknown = serde_yaml::from_str("effort: high").unwrap();
  assert!((backend.option_model)(&unknown).is_err());

  assert!(registry.usage_resolver_for("codex").is_some());
  let source = registry.usage_source_for("codex").unwrap().unwrap();
  assert_eq!(source.name, USAGE_SOURCE);
  assert_eq!(source.id_prefixes, &["codex-"]);
  assert!(!source.run_logs_only);
  assert_eq!(
    source.implementation.as_ref().unwrap().ops(),
    UsageOps { logs: true, read: true, live_cli_sessions: true, quota_accounts: true }
  );
}

#[test]
fn registered_usage_resolver_reads_the_synthetic_host_codex_home() {
  let home = synthetic_home();
  let thread_id = Uuid::new_v4().to_string();
  let rollout = home
    .join(".codex/sessions/2026/10/18")
    .join(format!("rollout-2026-10-18T10-00-00-{thread_id}.jsonl"));
  std::fs::create_dir_all(rollout.parent().unwrap()).unwrap();
  let records = [
    json!({"type": "turn_context", "payload": {"model": "gpt-5.5"}}),
    json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
      "last_token_usage": {"input_tokens": 321}, "model_context_window": 12345
    }}}),
  ];
  let contents: String = records.iter().map(|record| format!("{record}\n")).collect();
  std::fs::write(rollout, contents).unwrap();

  let mut registry = RuntimeHooks::new();
  registry.install_package("backends.codex", register_synthetic_host).unwrap();
  let registry = Arc::new(registry);
  let host = usage_resolver_host(Arc::clone(&registry), home);
  let constructor = registry.usage_resolver_for("codex").unwrap();
  let resolver = constructor(&host);
  let mut meta = SessionMetadata::new("synthetic-session", "Synthetic", TaskProfile::Manager);
  meta.cc_session_id = Some(thread_id);

  let usage = resolver.resolve("synthetic-session", &meta, &[]).unwrap().unwrap();
  assert_eq!(usage["context_tokens"], json!(321));
  assert_eq!(usage["context_full"], json!(12345));
}

/// A synthetic host whose config lists one `accounts.codex` login, `second`, beside the default `~/.codex`.
struct TwoLogins {
  home: TempDir,
  registry: Arc<RuntimeHooks>,
  cfg: CharlieBotConfig,
}

impl TwoLogins {
  fn new() -> Self {
    let home = tempfile::tempdir().unwrap();
    let config = format!(
      concat!(
        "backends:\n",
        "  options:\n",
        "    - {{id: plain, label: Plain, type: codex, model: m, billing: subscription}}\n",
        "    - {{id: sub, label: Sub, type: codex, model: m, billing: subscription, account: second}}\n",
        "    - {{id: payg, label: Payg, type: codex, model: m, billing: payg}}\n",
        "  pools:\n",
        "    - {{id: pool, label: Pool, rule: priority, members: [sub, payg]}}\n",
        "accounts:\n",
        "  codex:\n",
        "    - {{label: second, config_dir: '{}'}}\n",
      ),
      home.path().join("second").display()
    );
    std::fs::write(home.path().join("config.yaml"), config).unwrap();
    let mut registry = RuntimeHooks::new();
    let host = CodexHost {
      path: home.path().join("bin").display().to_string(),
      home: home.path().to_path_buf(),
    };
    registry.install_package("backends.codex", |hooks| register_with_host(hooks, &host)).unwrap();
    let cfg = registry.load_config(home.path()).unwrap();
    Self { home, registry: Arc::new(registry), cfg }
  }

  fn default_home(&self) -> PathBuf {
    self.home.path().join(".codex")
  }

  fn second_home(&self) -> PathBuf {
    self.home.path().join("second")
  }

  fn option(&self, id: &str) -> &BackendOption {
    self.cfg.get_backend_option(id).unwrap()
  }
}

/// Write one rollout of a new thread under `home` whose `token_count` event carries `rate_limits`, and return the
/// thread id.
fn write_plan_rollout(home: &Path, rate_limits: Value) -> String {
  let thread_id = Uuid::new_v4().to_string();
  let now = UtcDateTime::now();
  let stamp = now.into_inner().format(&Rfc3339).unwrap();
  let directory = home.join("sessions/2026/10/18");
  std::fs::create_dir_all(&directory).unwrap();
  let usage = json!({"input_tokens": 1000, "cached_input_tokens": 0, "output_tokens": 100});
  let records = [
    json!({"timestamp": stamp, "type": "session_meta", "payload": {"id": thread_id, "session_id": thread_id}}),
    json!({"timestamp": stamp, "type": "turn_context", "payload": {"model": "gpt-5.5"}}),
    json!({"timestamp": stamp, "type": "event_msg", "payload": {"type": "token_count",
      "info": {"last_token_usage": usage, "total_token_usage": usage}, "rate_limits": rate_limits}}),
  ];
  let contents: String = records.iter().map(|record| format!("{record}\n")).collect();
  let name = format!("rollout-2026-10-18T10-00-00-{thread_id}.jsonl");
  std::fs::write(directory.join(name), contents).unwrap();
  thread_id
}

fn windows(weekly_used: f64) -> Value {
  let reset = UtcDateTime::now().into_inner().unix_timestamp() + 3600;
  json!({"limit_id": "codex",
    "primary": {"used_percent": 10.0, "window_minutes": 300, "resets_at": reset},
    "secondary": {"used_percent": weekly_used, "window_minutes": 10080, "resets_at": reset}})
}

#[tokio::test]
async fn each_login_reads_its_own_windows_credits_records_and_threads() {
  let host = TwoLogins::new();
  let plain_thread = write_plan_rollout(&host.default_home(), windows(52.0));
  let credits = json!({"limit_id": "codex", "primary": null, "secondary": null,
      "credits": {"has_credits": true, "unlimited": false, "balance": "42"}});
  let second_thread = write_plan_rollout(&host.second_home(), credits);

  let accounts = host.registry.quota_accounts(&host.cfg).unwrap();
  let mut panel = BTreeMap::new();
  for account in &accounts {
    let key = format!("{}:{}", account.provider(), account.label());
    let entry = account.fetch().await.unwrap();
    let entry = entry.unwrap_or_else(|| panic!("{key}: {}", account.last_error()));
    panel.insert(key, entry);
  }
  assert_eq!(panel.keys().collect::<Vec<_>>(), ["codex:main", "codex:second"]);
  assert_eq!(panel["codex:main"]["windows"].as_array().unwrap().len(), 2);
  assert_eq!(panel["codex:second"]["windows"], json!([]));
  assert!(json!(panel["codex:second"]).to_string().contains("42"), "{:?}", panel["codex:second"]);
  assert!(!json!(panel["codex:main"]).to_string().contains("\"42\""), "{:?}", panel["codex:main"]);
  for entry in panel.values() {
    assert!(entry["spend"]["last_24h_usd"].as_f64().unwrap() > 0.0, "{entry:?}");
  }

  let source = host.registry.usage_source_for("codex").unwrap().unwrap();
  let usage = source.implementation.as_ref().unwrap();
  let mut logs = usage.logs(&host.cfg).unwrap();
  logs.sort_by(|a, b| a.1.cmp(&b.1));
  assert_eq!(
    logs.iter().map(|(_, account)| account.as_str()).collect::<Vec<_>>(),
    ["second", "work (default)"]
  );
  for (path, account) in &logs {
    let (_, records) = usage.read(path, account, None).unwrap();
    assert_eq!(records.len(), 1, "{path:?}");
  }
  let live = usage.live_cli_sessions(&host.cfg).unwrap();
  assert!(live.contains(&plain_thread) && live.contains(&second_thread), "{live:?}");

  let lifecycle = host.registry.lifecycle_for("codex").unwrap();
  let holds = |option: &str, thread: &str| {
    lifecycle.holds_native_conversation(&host.cfg, host.option(option), thread).unwrap()
  };
  assert!(holds("plain", &plain_thread) && holds("sub", &second_thread));
  assert!(!holds("sub", &plain_thread) && !holds("plain", &second_thread));
}

#[test]
fn a_pool_takes_the_second_logins_subscription_while_it_has_allowance() {
  let host = TwoLogins::new();
  let pool_dir = tempfile::tempdir().unwrap();
  let pool = BackendPool::new(
    Arc::clone(&host.registry),
    Arc::new(QuotaLedger::open(pool_dir.path())),
    Arc::new(ReservationTable::new(true)),
    Arc::new(RotationPositions::default()),
  );
  let selector = pool.selector(&host.cfg);
  let picked = |id: &str| {
    let context = SelectionContext::new(UtcDateTime::now());
    selector.select(id, &context).unwrap().choice.map(|choice| choice.option.id)
  };

  // The login is absent.
  assert_eq!(picked("pool").as_deref(), Some("payg"));
  let auth = host.second_home().join("auth.json");
  std::fs::create_dir_all(host.second_home()).unwrap();
  std::fs::write(&auth, "{}").unwrap();
  // Signed in with no reading yet, then with allowance left.
  assert_eq!(picked("pool").as_deref(), Some("sub"));
  write_plan_rollout(&host.second_home(), windows(40.0));
  assert_eq!(picked("pool").as_deref(), Some("sub"));
  // A quota refusal cools down that login only.
  let slot = Slot { option_id: "sub".into(), account_label: Some("second".into()) };
  selector
    .record_failure(
      &slot,
      None,
      CooldownReason::QuotaError,
      "You hit your spend cap set by the owner of your workspace.",
      None,
      UtcDateTime::now(),
    )
    .unwrap();
  assert_eq!(picked("pool").as_deref(), Some("payg"));
  assert_eq!(picked("plain").as_deref(), Some("plain"));

  // A spent window, on a fresh ledger.
  let fresh_dir = tempfile::tempdir().unwrap();
  let fresh = BackendPool::new(
    Arc::clone(&host.registry),
    Arc::new(QuotaLedger::open(fresh_dir.path())),
    Arc::new(ReservationTable::new(true)),
    Arc::new(RotationPositions::default()),
  );
  std::fs::remove_dir_all(host.second_home().join("sessions")).unwrap();
  write_plan_rollout(&host.second_home(), windows(100.0));
  let context = SelectionContext::new(UtcDateTime::now());
  let choice = fresh.selector(&host.cfg).select("pool", &context).unwrap().choice.unwrap();
  assert_eq!(choice.option.id, "payg");
}

#[test]
fn an_account_that_accounts_codex_does_not_list_fails_the_load_by_option_id() {
  let host = TwoLogins::new();
  let config =
    "backends:\n  options:\n    - {id: ghosted, label: G, type: codex, model: m, account: ghost}\n";
  std::fs::write(host.home.path().join("config.yaml"), config).unwrap();
  let error = host.registry.load_config(host.home.path()).unwrap_err().0;
  assert!(error.contains("ghosted") && error.contains("ghost"), "{error}");
}

/// A run of each option through the factory and the runner, with a fake `codex` that records its `CODEX_HOME`.
#[tokio::test]
async fn a_run_starts_codex_under_the_home_of_its_options_login() {
  let host = TwoLogins::new();
  let bin = host.home.path().join("bin");
  std::fs::create_dir_all(&bin).unwrap();
  let seen = host.home.path().join("seen-home");
  let script = format!(
    "#!/bin/sh\ncat >/dev/null\nprintf '%s' \"${{CODEX_HOME-unset}}\" > '{}'\n",
    seen.display()
  );
  std::fs::write(bin.join("codex"), script).unwrap();
  std::fs::set_permissions(bin.join("codex"), Permissions::from_mode(0o755)).unwrap();

  for (option, expected) in
    [("sub", host.second_home().display().to_string()), ("plain", "unset".to_string())]
  {
    let run_dir = host.home.path().join(option);
    let launch = LaunchArgs { log_dir: Some(run_dir.clone()), ..LaunchArgs::default() };
    let built =
      build_backend(Arc::clone(&host.registry), host.option(option), &host.cfg, launch.clone())
        .unwrap();
    let runner = AgentRunner::new("codex", built.backend, launch);
    let request = RunRequest::new(
      "prompt".to_string(),
      host.home.path().to_path_buf(),
      AgentBaseEnvironment {
        values: gh_wrapper::stub_environment(host.home.path(), "/bin:/usr/bin"),
      },
      SessionCgroupConfig {
        base_dir: host.home.path().join("cgroups"),
        ..SessionCgroupConfig::disabled()
      },
      Arc::clone(&host.registry),
    );
    runner.run(request).await.unwrap();
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), expected, "{option}");
    std::fs::remove_file(&seen).unwrap();
  }
}

/// A weekly window alone is a measured subscription reading: the selector weighs the login by it, and the pool leaves
/// the login once it is spent.
#[test]
fn a_weekly_only_login_is_ranked_on_its_week_and_left_once_the_week_is_spent() {
  let host = TwoLogins::new();
  std::fs::create_dir_all(host.second_home()).unwrap();
  std::fs::write(host.second_home().join("auth.json"), "{}").unwrap();
  let mut limits = usage_quota::weekly_only_rate_limits();
  // The fixture's reset passes in real time; a passed window is dropped.
  limits["primary"]["resets_at"] = json!(UtcDateTime::now().into_inner().unix_timestamp() + 3600);
  limits["primary"]["used_percent"] = json!(25.0);
  write_plan_rollout(&host.second_home(), limits.clone());

  let provider = host.registry.account_provider_for("codex").unwrap();
  let reading =
    provider.read_usage(&host.cfg, host.option("sub"), "second", UtcDateTime::now()).unwrap();
  assert!(slot_scoring::measured(reading.as_ref()));
  assert!((slot_scoring::weekly_weight(reading.as_ref(), 1.0) - 0.75).abs() < 1e-12);

  let pool_dir = tempfile::tempdir().unwrap();
  let pool = BackendPool::new(
    Arc::clone(&host.registry),
    Arc::new(QuotaLedger::open(pool_dir.path())),
    Arc::new(ReservationTable::new(true)),
    Arc::new(RotationPositions::default()),
  );
  let picked = || {
    let context = SelectionContext::new(UtcDateTime::now());
    pool.selector(&host.cfg).select("pool", &context).unwrap().choice.unwrap().option.id
  };
  assert_eq!(picked(), "sub");

  std::fs::remove_dir_all(host.second_home().join("sessions")).unwrap();
  limits["primary"]["used_percent"] = json!(100.0);
  write_plan_rollout(&host.second_home(), limits);
  assert_eq!(picked(), "payg");
}
