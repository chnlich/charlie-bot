//! The `remote_run:` section of `config.yaml`: the build hosts that `dev/remote-run` sends runs to, their free-space
//! floor, and the state directory on each build host.
//!
//! A top-level section, not `server:` keys, because a live release refuses unknown `server:` keys: a host sets this
//! section while the previous release still runs. The runner and the local work guard's refusal read these keys on each
//! run, so an edit reaches the next run without a server restart.

use serde::{Deserialize, Serialize};

/// The `config.yaml` key of the `remote_run:` section.
pub const REMOTE_RUN_KEY: &str = "remote_run";

/// `remote_run:` section: the build hosts that `dev/remote-run` sends runs to, in the order a run tries them, the least
/// free space a build host must keep, and the state directory it uses there.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteRunConfig {
  /// The ssh aliases of the build hosts, as `~/.ssh/config` names them. It has no default: until the host lists one,
  /// the runner stops with exit 2 and names this key. A run uses the host that already holds its tree, else the first
  /// host that answers its check and has the free space.
  #[serde(default)]
  pub hosts: Vec<String>,
  /// The least free GiB that a build host's remote base filesystem must have before a run starts a new tree there.
  /// 0 turns that check off.
  #[serde(default = "default_min_free_gib")]
  pub min_free_gib: u64,
  /// The runner's state directory on each build host, relative to its home.
  #[serde(default = "default_remote_base")]
  pub remote_base: String,
}

impl Default for RemoteRunConfig {
  fn default() -> Self {
    Self {
      hosts: Vec::new(),
      min_free_gib: default_min_free_gib(),
      remote_base: default_remote_base(),
    }
  }
}

fn default_min_free_gib() -> u64 {
  100
}

fn default_remote_base() -> String {
  "scripts/remote-run".to_string()
}

#[cfg(test)]
mod tests {
  use crate::config::{CONFIG_FILENAME, CharlieBotConfig, ConfigSchema, load_config};

  fn load(yaml: &str) -> Result<CharlieBotConfig, String> {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join(CONFIG_FILENAME), yaml).unwrap();
    let schema =
      ConfigSchema { sections: Vec::new(), legacy_keys: Vec::new(), backend_types: Vec::new() };
    load_config(home.path(), &schema).map_err(|error| error.to_string())
  }

  #[test]
  fn the_runner_free_floor_defaults_to_100_gib_and_takes_zero() {
    let cfg = load("remote_run:\n  hosts: [build-a]\n").unwrap();
    assert_eq!(cfg.remote_run.min_free_gib, 100);
    let cfg = load("remote_run:\n  hosts: [build-a, build-b]\n  min_free_gib: 0\n").unwrap();
    assert_eq!(cfg.remote_run.min_free_gib, 0);
  }

  #[test]
  fn an_unknown_remote_run_key_names_the_section() {
    let error = load("remote_run:\n  base: scripts/remote-run\n").unwrap_err();
    assert!(error.contains("remote_run") && error.contains("unknown field"), "{error}");
  }
}
