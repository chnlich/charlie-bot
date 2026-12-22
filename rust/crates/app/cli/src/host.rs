//! The composed host of the CLI processes that run a backend (`charliebot_agents::cli_host`): the packages the server
//! registers. The config loads with every section a real `config.yaml` carries, and every backend type exists.
//!
//! The lists come from `charliebot_wiring`, the composition root the server binary shares, so the two binaries
//! cannot drift.

use std::path::Path;
use std::sync::Arc;

use charliebot_agents::agent_environment;
use charliebot_agents::backend_pool::build_pool;
use charliebot_agents::cli_host::CliHost;
use charliebot_agents::gh_wrapper;
use charliebot_agents::slot_reservation::herd_reservation_enabled;
use charliebot_agents::ssh_guard;
use charliebot_core::home;
use charliebot_core::repo_root::{REPO_ROOT_ENV, RepoRoot};
use charliebot_services::StartupStop;

/// The `CliHostFactory` of this binary: every package registered in server order, the config loaded against that
/// registry, and the agent environment the server's own builders produce. An agent spawned from an operator shell
/// resolves `gh` to the wrapper.
pub fn compose() -> anyhow::Result<CliHost> {
  let repo_root = RepoRoot::new(std::env::var_os(REPO_ROOT_ENV))?;
  let executable = std::env::current_exe()?;
  let server_bin_dir = executable.parent().ok_or_else(|| {
    anyhow::anyhow!("the charliebot executable path {} names no directory", executable.display())
  })?;
  compose_with(&home::charliebot_home_dir()?, &repo_root, server_bin_dir)
}

/// Compose the host from explicit paths. The agent base environment comes from [`agent_environment`], the same
/// builder the server uses, and the token command from the loaded config, the same source the server reads.
fn compose_with(
  home: &Path,
  repo_root: &RepoRoot,
  server_bin_dir: &Path,
) -> anyhow::Result<CliHost> {
  let hooks = charliebot_wiring::hooks()?;
  let cfg = hooks.load_config(home)?;
  charliebot_core::instance_zone::install(&cfg.timezone);
  let mut base_env = agent_environment::agent_base_environment(
    server_bin_dir,
    &gh_wrapper::dir_under(repo_root.path()),
    &ssh_guard::dir_under(repo_root.path()),
  )?;
  gh_wrapper::apply_token_command(&mut base_env.values, cfg.github.app_token_command.as_deref());
  // The pool is the one the server builds over the same hooks and reservation switch.
  let pool = build_pool(home, Arc::clone(&hooks), herd_reservation_enabled()?);
  Ok(CliHost {
    cfg,
    registry: hooks,
    repo_root: repo_root.clone(),
    base_env,
    pool,
    startup_stop: StartupStop::default(),
  })
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::PathBuf;

  use super::*;

  fn write_executable(path: &Path, body: &str) {
    charliebot_shell_harness::write_executable(path, body);
  }

  /// An agent spawned from the CLI resolves `gh` to the wrapper, and the config's token command reaches the
  /// wrapper. Removing the environment builder from `compose_with` fails this test.
  #[test]
  fn the_cli_agent_environment_carries_the_gh_wrapper_and_token_command() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir(&home).unwrap();
    fs::write(
      home.join("config.yaml"),
      "github:\n  app_token_command: ~/synthetic/app-token-command\n",
    )
    .unwrap();
    let repo_root = root.path().join("checkout");
    let wrapper_dir = gh_wrapper::dir_under(&repo_root);
    fs::create_dir_all(&wrapper_dir).unwrap();
    write_executable(&wrapper_dir.join("gh"), "#!/bin/sh\n");
    let ssh_guard_dir = ssh_guard::dir_under(&repo_root);
    fs::create_dir_all(&ssh_guard_dir).unwrap();
    write_executable(&ssh_guard_dir.join("ssh"), "#!/bin/sh\n");
    let server_bin_dir = root.path().join("release");
    fs::create_dir(&server_bin_dir).unwrap();
    write_executable(&server_bin_dir.join("charliebot"), "test fixture; this file is not run\n");

    let host = compose_with(
      &home,
      &RepoRoot::new(Some(repo_root.as_os_str().to_owned())).unwrap(),
      &server_bin_dir,
    )
    .unwrap();

    assert_eq!(
      host.base_env.values[gh_wrapper::WRAPPER_PATH_VAR],
      wrapper_dir.join("gh").display().to_string()
    );
    let entries: Vec<PathBuf> = std::env::split_paths(&host.base_env.values["PATH"]).collect();
    assert_eq!(entries[0], wrapper_dir);
    assert_eq!(entries[1], ssh_guard_dir);
    assert_eq!(entries[2], server_bin_dir);
    assert_eq!(
      host.base_env.values[gh_wrapper::TOKEN_COMMAND_VAR],
      charliebot_core::paths::expanduser("~/synthetic/app-token-command")
    );
  }
}
