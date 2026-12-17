//! The feature context over a synthetic home, for the tests and fixtures that open one. The config and credentials
//! reload from the home's files, the store opens over the hooks, and the runtime services read the page templates of
//! the hooks' page packages from the checkout, which is the home unless the caller names another.

use std::path::Path;
use std::sync::Arc;

use charliebot_core::RepoRoot;
use charliebot_core::config::{
  CONFIG_FILENAME, CREDENTIALS_FILENAME, CharlieBotConfig, ConfigError,
};
use charliebot_core::credentials::load_credentials;
use charliebot_core::event_types::{CONFIG_RELOAD_FAILED_EVENT, CREDENTIALS_RELOAD_FAILED_EVENT};
use charliebot_core::hot_reload::HotReload;
use charliebot_store::Store;

use crate::child_env::{AgentBaseEnvironment, Env};
use crate::hooks::FeatureContext;
use crate::hooks::RuntimeHooks;
use crate::runtime_services::RuntimeServices;
use crate::startup_stop::StartupStop;
use crate::templating::Templating;

/// The text of a synthetic home's config.yaml: `body`, then `paths.workspace_dirs` naming `home/workspace`. That
/// directory is created empty, so a scan of the workspace reads no repository of the host. Without the entry the config
/// takes the default `~/workspace`, which the test process would read from whichever host runs it.
pub fn config_with_workspace(home: &Path, body: &str) -> String {
  let workspace = home.join("workspace");
  std::fs::create_dir_all(&workspace).expect("the synthetic workspace directory is created");
  format!("{body}\npaths:\n  workspace_dirs:\n  - '{}'\n", workspace.display())
}

/// The feature context over `home`, whose repo root is the home itself. The config is loaded now, so an invalid home
/// panics here.
pub fn features_over(home: &Path, hooks: Arc<RuntimeHooks>) -> Arc<FeatureContext> {
  features_at(home, home, Env::new(), hooks)
}

/// The feature context over `home`, with the checkout at `repo_root` and the agent base environment `agent_env`. The
/// config reloads from the home's config file.
pub fn features_at(
  home: &Path,
  repo_root: &Path,
  agent_env: Env,
  hooks: Arc<RuntimeHooks>,
) -> Arc<FeatureContext> {
  let cfg = hooks.load_config(home).expect("the synthetic config loads");
  let reload_hooks = Arc::clone(&hooks);
  let reload_home = home.to_path_buf();
  let reload: ConfigLoader = Box::new(move || reload_hooks.load_config(&reload_home));
  assemble(home, repo_root, agent_env, hooks, cfg, reload)
}

/// The feature context over `home`, with the checkout at `repo_root`, the agent base environment `agent_env`, and the
/// config `cfg` that the caller built. The reload serves `cfg` unchanged.
pub fn features_with_config(
  home: &Path,
  repo_root: &Path,
  agent_env: Env,
  cfg: CharlieBotConfig,
  hooks: Arc<RuntimeHooks>,
) -> Arc<FeatureContext> {
  let served = cfg.clone();
  let reload: ConfigLoader = Box::new(move || Ok(served.clone()));
  features_with_config_reload(home, repo_root, agent_env, cfg, hooks, reload)
}

/// The feature context of [`features_with_config`] whose config reloads through `reload`. A test that changes a value
/// the served config reads at each reload builds its context with this.
pub fn features_with_config_reload(
  home: &Path,
  repo_root: &Path,
  agent_env: Env,
  cfg: CharlieBotConfig,
  hooks: Arc<RuntimeHooks>,
  reload: ConfigLoader,
) -> Arc<FeatureContext> {
  assemble(home, repo_root, agent_env, hooks, cfg, reload)
}

/// The loader a test home's config reloads through.
pub type ConfigLoader = Box<dyn Fn() -> Result<CharlieBotConfig, ConfigError> + Send + Sync>;

/// The feature context over `home` whose config reloads through `reload`, and whose store opens over `cfg`. A test home
/// that adds a fixture to every reload builds its context with this.
pub fn features_with_reload(
  home: &Path,
  cfg: CharlieBotConfig,
  hooks: Arc<RuntimeHooks>,
  reload: ConfigLoader,
) -> Arc<FeatureContext> {
  assemble(home, home, Env::new(), hooks, cfg, reload)
}

/// The feature context over `store`, which the caller opened over `home`. The config reloads the config the store holds.
pub fn features_over_store(
  home: &Path,
  store: Arc<Store>,
  hooks: Arc<RuntimeHooks>,
) -> Arc<FeatureContext> {
  let served = store.config().clone();
  let reload: ConfigLoader = Box::new(move || Ok(served.clone()));
  assemble_over_store(home, home, Env::new(), hooks, store, reload)
}

fn assemble(
  home: &Path,
  repo_root: &Path,
  agent_env: Env,
  hooks: Arc<RuntimeHooks>,
  cfg: CharlieBotConfig,
  reload: ConfigLoader,
) -> Arc<FeatureContext> {
  let store = Store::new(cfg, hooks.metadata_slots(), hooks.store_hooks())
    .expect("the synthetic store opens");
  assemble_over_store(home, repo_root, agent_env, hooks, Arc::new(store), reload)
}

fn assemble_over_store(
  home: &Path,
  repo_root: &Path,
  agent_env: Env,
  hooks: Arc<RuntimeHooks>,
  store: Arc<Store>,
  reload: ConfigLoader,
) -> Arc<FeatureContext> {
  let config =
    Arc::new(HotReload::new(home.join(CONFIG_FILENAME), CONFIG_RELOAD_FAILED_EVENT, reload));
  let credentials_home = home.to_path_buf();
  let credentials = Arc::new(HotReload::new(
    home.join(CREDENTIALS_FILENAME),
    CREDENTIALS_RELOAD_FAILED_EVENT,
    Box::new(move || load_credentials(&credentials_home)),
  ));
  let repo = RepoRoot::new(Some(repo_root.as_os_str().to_owned()))
    .expect("the synthetic checkout is a path");
  let templating = Arc::new(Templating::new(repo_root, repo_root, hooks.page_packages(), None));
  let agent_base = Arc::new(AgentBaseEnvironment { values: agent_env });
  let services =
    RuntimeServices::new(Arc::new(repo), templating, agent_base, StartupStop::default());
  Arc::new(FeatureContext::new(config, credentials, store, hooks, services))
}
