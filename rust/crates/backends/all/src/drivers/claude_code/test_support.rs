//! Test support for this backend and the Anthropic-compatible entry: a synthetic host, a config loaded through the
//! registry, and the fake `claude` that records its argv and environment.
//!
//! The module is under the `test-support` feature, which the dev-dependencies turn on, so a production build compiles
//! none of it.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use charliebot_agents::backend_pool::{BackendPool, build_pool};
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_compat::http_client::{self, Settings};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::home::CLAUDE_CONFIG_DIR_NAME;
use charliebot_core::paths::{HOME_ENV, PROBE_FILE_NAME};
use charliebot_services::backend::{Env, LaunchArgs};
use charliebot_services::{HookError, RuntimeHooks};

use crate::drivers::claude_code::ClaudeCodeBackend;
use crate::drivers::claude_code::claude_accounts::ClaudeAccountState;
use crate::drivers::claude_code::claude_lifecycle::ClaudeCodeLifecycle;
use crate::drivers::claude_code::entry::register_with_state;
use crate::drivers::claude_code::token_renewal::CliRenewal;
use crate::drivers::claude_code::usage_quota::QuotaHttp;
use crate::drivers::claude_code::{ClaudeHost, PACKAGE, register_with_host, usage_quota};

pub fn synthetic_host() -> ClaudeHost {
  let home = PathBuf::from("/synthetic/home");
  ClaudeHost { claude_config_dir: home.join(CLAUDE_CONFIG_DIR_NAME), home }
}

/// The claude backend of `launch` with no model or effort, the default flags and no session cgroup.
pub fn default_backend(launch: LaunchArgs) -> ClaudeCodeBackend {
  ClaudeCodeBackend::from_launch(
    None,
    None,
    false,
    false,
    None,
    launch,
    SessionCgroupConfig::disabled(),
  )
  .unwrap()
}

/// A cached HTTP client for quota tests that do not send requests through its production endpoints.
pub fn quota_http() -> QuotaHttp {
  static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
  let client = CLIENT
    .get_or_init(|| http_client::client(&Settings::default()).expect("the test HTTP client builds"))
    .clone();
  QuotaHttp::new(client, usage_quota::USAGE_URL, CliRenewal::default())
}

/// The owners of one Claude test home: the config it loads, the hooks with the Claude backend type over `state`, the
/// lifecycle that package registers (bound to the pool), and the pool built over the hooks.
pub struct PoolFixture {
  pub cfg: Arc<CharlieBotConfig>,
  pub registry: Arc<RuntimeHooks>,
  pub state: Arc<ClaudeAccountState>,
  pub lifecycle: Arc<ClaudeCodeLifecycle>,
  pub pool: Arc<BackendPool>,
}

/// Writes `config_yaml` as the home's config and builds the owners the startup step builds over it.
pub fn pool_fixture(home: &Path, config_yaml: &str) -> anyhow::Result<PoolFixture> {
  fs::create_dir_all(home)?;
  fs::write(home.join(charliebot_core::config::CONFIG_FILENAME), config_yaml)?;
  let state = Arc::new(ClaudeAccountState::new());
  let mut registry = RuntimeHooks::new();
  let mut lifecycle = None;
  registry.install_package(PACKAGE, |registry| {
    lifecycle =
      Some(register_with_state(registry, synthetic_host(), quota_http(), Arc::clone(&state))?);
    Ok(())
  })?;
  let cfg = Arc::new(registry.load_config(home)?);
  let registry = Arc::new(registry);
  let pool = build_pool(home, Arc::clone(&registry), true);
  let lifecycle = lifecycle.expect("the Claude package registers its lifecycle");
  lifecycle.bind_pool(Arc::clone(&pool))?;
  Ok(PoolFixture { cfg, registry, state, lifecycle, pool })
}

/// The `accounts` section of a Claude home that lists `accounts` as `accounts.claude`.
pub fn accounts_yaml(accounts: &[(&str, &Path)]) -> String {
  let mut rows = String::new();
  for (label, dir) in accounts {
    rows.push_str(&format!("    - label: {label}\n      config_dir: '{}'\n", dir.display()));
  }
  format!("accounts:\n  claude:\n{rows}")
}

/// The `config.yaml` of a Claude home with the one `fable` option and `accounts` as `accounts.claude`. The option names
/// the first login, which is the only login it can run on.
pub fn claude_config(accounts: &[(&str, &Path)]) -> String {
  let account =
    accounts.first().map(|(label, _)| format!("\n      account: {label}")).unwrap_or_default();
  format!(
    "backends:\n  options:\n    - id: fable\n      label: Fable\n      type: cc-claude\n      model: synthetic-claude{account}\n{}",
    accounts_yaml(accounts)
  )
}

pub fn register_synthetic(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  register_with_host(registry, synthetic_host(), quota_http()).map(|_| ())
}

/// Loads `home/config.yaml` through the registry, with the `accounts.claude` pool and the worktree directory.
pub fn load_config(
  home: &Path,
  accounts: &[(&str, &Path)],
  worktree_dir: &Path,
) -> CharlieBotConfig {
  let rows = if accounts.is_empty() {
    "  claude: []\n".to_string()
  } else {
    let mut rows = String::from("  claude:\n");
    for (label, dir) in accounts {
      rows.push_str(&format!("    - label: {label}\n      config_dir: '{}'\n", dir.display()));
    }
    rows
  };
  let text = format!("paths:\n  worktree_dir: '{}'\naccounts:\n{rows}", worktree_dir.display());
  fs::create_dir_all(home).expect("the synthetic home exists");
  fs::write(home.join(charliebot_core::config::CONFIG_FILENAME), text)
    .expect("the synthetic config is written");
  let mut registry = RuntimeHooks::new();
  registry.install_package(PACKAGE, register_synthetic).expect("the Claude package registers");
  registry.load_config(home).expect("the synthetic config loads")
}

/// The fake-program helper that cargo builds beside the test binary. `CARGO_BIN_EXE_*` names only the test package's
/// own binaries, and the helper belongs to `charliebot-agents`.
pub fn fake_program_bin() -> PathBuf {
  let exe = std::env::current_exe().expect("the test binary path");
  exe
    .ancestors()
    .skip(1)
    .map(|directory| directory.join("fake_program"))
    .find(|candidate| candidate.is_file())
    .expect(
      "cargo builds the fake-program helper into the target directory that holds the test binary",
    )
}

/// The inherited process environment a one-shot receives: the fake `claude` directory on `PATH`.
pub fn inherited_env(bin: &Path) -> Env {
  Env::from([
    ("PATH".to_string(), format!("{}:/usr/bin:/bin", bin.display())),
    (HOME_ENV.to_string(), bin.parent().unwrap().display().to_string()),
  ])
}

/// Stages a fake `claude` that records its argv and environment, reads stdin, prints `ok`, and exits 0. Returns the
/// bin directory and the recorded argv and environment files.
pub fn stage_fake_claude(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
  let bin = root.join("bin");
  fs::create_dir_all(&bin).unwrap();
  std::os::unix::fs::symlink(fake_program_bin(), bin.join("claude")).unwrap();
  let argv = root.join("argv.txt");
  let env_file = root.join("env.txt");
  let stdin = root.join("stdin.txt");
  fs::write(
    bin.join(PROBE_FILE_NAME),
    serde_json::json!({"claude": [
      {"record_argv": argv},
      {"record_env": env_file},
      {"record_stdin": stdin},
      {"stdout": "ok"},
      {"exit": 0},
    ]})
    .to_string(),
  )
  .unwrap();
  (bin, argv, env_file)
}

pub fn recorded_lines(path: &Path) -> Vec<String> {
  fs::read_to_string(path).unwrap().lines().map(str::to_string).collect()
}

pub fn recorded_env(path: &Path) -> HashMap<String, String> {
  recorded_lines(path)
    .into_iter()
    .filter_map(|line| {
      line.split_once('=').map(|(name, value)| (name.to_string(), value.to_string()))
    })
    .collect()
}
