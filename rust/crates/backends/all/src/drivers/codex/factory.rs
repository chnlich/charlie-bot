//! The codex backend factory and the codex binary lookup: the command from PATH, then the user's local bin directory.

use anyhow::Context;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::backend::{AgentBackend, BackendFactory, LaunchArgs};

use charliebot_agents::cli_base::{resolve_binary, user_local_bin};
use charliebot_agents::transport::cgroup::SessionCgroupConfig;

use super::backend::CodexBackend;
use super::host::{CodexHost, codex_home};
use super::logins;
use super::options;
use crate::shared::cli_driver::CliBackend;

/// The factory of one codex backend per launch, with the codex binary resolved from the package's host.
pub struct CodexFactory {
  host: CodexHost,
}

impl CodexFactory {
  pub fn new(host: CodexHost) -> Self {
    Self { host }
  }
}

impl CodexFactory {
  /// The backend of one launch, unboxed for a caller that needs what only codex has.
  pub(super) fn driver(
    &self,
    option: Option<&BackendOption>,
    cfg: &CharlieBotConfig,
    launch: LaunchArgs,
  ) -> anyhow::Result<CodexBackend> {
    let option = option.context("the codex backend type needs its backends.options entry")?;
    let model = option.required_model("backend").map_err(anyhow::Error::msg)?;
    let fields = options::parse(&option.type_fields).map_err(anyhow::Error::msg)?;
    let login_home = match &fields.account {
      Some(_) => Some(logins::option_login(cfg, option, &codex_home(&self.host))?.home),
      None => None,
    };
    let local_bin = user_local_bin(&self.host.home);
    let codex_bin = resolve_binary("codex", &self.host.path, &local_bin)?;
    let backend = CodexBackend::from_launch(
      codex_bin,
      &local_bin,
      &model,
      &fields,
      login_home,
      launch,
      SessionCgroupConfig::from_config(cfg),
    )?;
    Ok(backend.into_driver())
  }
}

impl BackendFactory for CodexFactory {
  fn build(
    &self,
    option: Option<&BackendOption>,
    cfg: &CharlieBotConfig,
    launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let transport_dir = launch.log_dir.clone();
    Ok(Box::new(CliBackend::new(self.driver(option, cfg, launch)?, transport_dir)))
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::os::unix::fs::symlink;

  use super::*;

  #[test]
  fn binary_resolves_from_path_then_the_fallback_dir() {
    let root = tempfile::tempdir().unwrap();
    let on_path = root.path().join("path-bin");
    let fallback = root.path().join("local-bin");
    fs::create_dir_all(&on_path).unwrap();
    fs::create_dir_all(&fallback).unwrap();
    fs::write(fallback.join("codex"), "").unwrap();
    assert_eq!(
      resolve_binary("codex", &on_path.to_string_lossy(), &fallback).unwrap(),
      fallback.join("codex")
    );
    // resolve_binary checks only that the entry is an executable file, and nothing runs this link.
    symlink("/bin/sh", on_path.join("codex")).unwrap();
    assert_eq!(
      resolve_binary("codex", &on_path.to_string_lossy(), &fallback).unwrap(),
      on_path.join("codex")
    );
    assert!(resolve_binary("codex", "", &root.path().join("missing")).is_err());
  }
}
