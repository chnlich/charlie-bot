//! What every request handler reads: the feature context, the build identity and the static mounts. The context
//! carries the profile's live config and credentials, the store, the registry and the startup state with the
//! template engine.

use std::path::Path;
use std::sync::Arc;

use charliebot_compat::mimetypes::MimeTypes;
use charliebot_compat::static_files::StaticDirectory;
use charliebot_core::config::{self, CharlieBotConfig, ConfigError};
use charliebot_core::credentials::{self, Credentials};
use charliebot_core::event_types::{CONFIG_RELOAD_FAILED_EVENT, CREDENTIALS_RELOAD_FAILED_EVENT};
use charliebot_core::hot_reload::HotReload;
use charliebot_services::pages::{
  package_static_directory, package_static_prefix, static_mount_prefix, web_static_directory,
};
use charliebot_services::{FeatureContext, Late, RuntimeHooks};
use charliebot_session_api::Handles;

use crate::buildinfo::BuildInfo;

/// One `app.mount(prefix, StaticFiles(directory=...))`.
pub struct StaticMount {
  /// The URL prefix without a trailing slash: `/static/features/voice` or `/static`.
  pub prefix: String,
  pub directory: StaticDirectory,
}

impl StaticMount {
  /// The `/static` mounts in route order: one per page package in registration order, then `web/static` of `web_root`
  /// when it exists at startup.
  pub fn app_mounts(web_root: &Path, packages: &[&str]) -> Vec<StaticMount> {
    let mut mounts: Vec<StaticMount> = packages
      .iter()
      .map(|package| StaticMount {
        prefix: package_static_prefix(package),
        directory: StaticDirectory::bundled(package_static_directory(web_root, package)),
      })
      .collect();
    let web_static = web_static_directory(web_root);
    if web_static.exists() {
      mounts.push(StaticMount {
        prefix: static_mount_prefix().to_string(),
        directory: StaticDirectory::bundled(web_static),
      });
    }
    mounts
  }

  /// The path below this mount when `path` falls under it, else `None`.
  pub fn route_path<'a>(&self, path: &'a str) -> Option<&'a str> {
    path.strip_prefix(&self.prefix).filter(|rest| rest.starts_with('/'))
  }
}

pub struct AppState {
  /// The handles the registered features share: the live config and credentials, the store, the registry.
  pub features: Arc<FeatureContext>,
  /// The session handles the wiring builds over the features; the chat page reads the session usage through them.
  pub handles: Late<Handles>,
  pub build_info: BuildInfo,
  /// The `/static` mounts in route order.
  pub static_mounts: Vec<StaticMount>,
  pub mime_types: MimeTypes,
  /// Whether the chat page loads highlight.js on its first code block, read once at startup from
  /// `USE_LAZY_HIGHLIGHT`.
  pub lazy_highlight: bool,
}

/// The hot-reloaded configuration file of `home`, loaded with the registry's config schema and checks. Each load installs
/// its `timezone:` as the instance zone that the calendar reads.
pub fn config_cache(home: &Path, registry: Arc<RuntimeHooks>) -> Arc<HotReload<CharlieBotConfig>> {
  let home = home.to_path_buf();
  Arc::new(HotReload::for_config(
    home.clone(),
    CONFIG_RELOAD_FAILED_EVENT,
    Box::new(move || {
      let cfg = registry.load_config(&home)?;
      charliebot_core::instance_zone::install(&cfg.timezone);
      Ok(cfg)
    }),
  ))
}

/// The hot-reloaded `credentials.yaml` of `home`.
pub fn credentials_cache(home: &Path) -> Arc<HotReload<Credentials>> {
  let home = home.to_path_buf();
  let served = home.clone();
  Arc::new(HotReload::with_version(
    home.join(config::CREDENTIALS_FILENAME),
    CREDENTIALS_RELOAD_FAILED_EVENT,
    // A fetch changes the values without a change to the file.
    Box::new(move || credentials::generation(&served)),
    Box::new(move || credentials::load_credentials(&home)),
  ))
}

impl AppState {
  /// The current config.
  pub fn config(&self) -> Result<Arc<CharlieBotConfig>, ConfigError> {
    self.features.config.get()
  }

  /// The configured access key, or `None` when access-key auth is off (`configured_access_key`). A key that cannot
  /// be read is an error, on which every gate refuses.
  pub fn access_key(&self) -> Result<Option<String>, ConfigError> {
    Ok(self.features.credentials.get()?.access_key()?)
  }
}
