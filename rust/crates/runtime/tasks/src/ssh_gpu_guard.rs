//! The `ssh_gpu_guard:` config section: the GPU pool hosts that the scan-guard refuses to launch GPU work on over ssh,
//! the launchers that always run GPU work, and the refusal text that points the caller at the queue. The host names are
//! host-local config; the repository holds only this mechanism.

use charliebot_core::config::{ConfigSection, SectionModel};
use serde::{Deserialize, Serialize};

/// The registered config section holding the ssh GPU guard settings.
pub const CONFIG_SECTION: &str = "ssh_gpu_guard";

/// The `ssh_gpu_guard:` config section. An omitted section, or an empty `hosts` list, leaves the guard off.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(try_from = "RawSshGpuGuardConfig")]
pub struct SshGpuGuardConfig {
  /// The pool host names an ssh command must not launch GPU work on directly.
  pub hosts: Vec<String>,
  /// Command or module names that always launch GPU work on the pool hosts.
  pub launchers: Vec<String>,
  /// The text the refusal carries, which points the caller at the queue. Required when `hosts` is non-empty.
  pub refusal: Option<String>,
}

/// The fields as written in the config file. [`SshGpuGuardConfig`] checks them together.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSshGpuGuardConfig {
  #[serde(default)]
  hosts: Vec<String>,
  #[serde(default)]
  launchers: Vec<String>,
  #[serde(default)]
  refusal: Option<String>,
}

impl TryFrom<RawSshGpuGuardConfig> for SshGpuGuardConfig {
  type Error = String;

  fn try_from(raw: RawSshGpuGuardConfig) -> Result<Self, Self::Error> {
    let hosts = non_blank_entries("hosts", raw.hosts)?;
    let launchers = non_blank_entries("launchers", raw.launchers)?;
    if let Some(refusal) = &raw.refusal
      && refusal.trim().is_empty()
    {
      return Err(format!("{CONFIG_SECTION}.refusal must be a non-empty string when it is set"));
    }
    if !hosts.is_empty() && raw.refusal.is_none() {
      return Err(format!(
        "{CONFIG_SECTION}.refusal is required when {CONFIG_SECTION}.hosts is set; it is the text the refusal shows"
      ));
    }
    Ok(SshGpuGuardConfig { hosts, launchers, refusal: raw.refusal })
  }
}

/// The entries with surrounding whitespace removed. An entry that is empty or only whitespace is refused.
fn non_blank_entries(field: &str, entries: Vec<String>) -> Result<Vec<String>, String> {
  entries
    .into_iter()
    .map(|entry| {
      let trimmed = entry.trim();
      if trimmed.is_empty() {
        return Err(format!("{CONFIG_SECTION}.{field} entries must be non-empty strings"));
      }
      Ok(trimmed.to_string())
    })
    .collect()
}

impl SectionModel for SshGpuGuardConfig {
  const KEY: &'static str = CONFIG_SECTION;
}

/// The registered `ssh_gpu_guard:` config section.
pub fn section() -> ConfigSection {
  ConfigSection::of::<SshGpuGuardConfig>(&[])
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_core::config::{CONFIG_FILENAME, ConfigSchema, load_config};

  fn load_guard(yaml: &str) -> Result<SshGpuGuardConfig, String> {
    let home = tempfile::tempdir().expect("temporary home");
    std::fs::write(home.path().join(CONFIG_FILENAME), yaml).expect("write the config");
    let schema = ConfigSchema { sections: vec![section()], ..ConfigSchema::default() };
    let cfg = load_config(home.path(), &schema).map_err(|error| error.to_string())?;
    Ok(cfg.section::<SshGpuGuardConfig>(CONFIG_SECTION).clone())
  }

  #[test]
  fn an_omitted_section_loads_empty_and_the_guard_stays_off() {
    let guard = load_guard("").expect("an omitted section loads");
    assert_eq!(guard, SshGpuGuardConfig::default());
    assert!(guard.hosts.is_empty() && guard.launchers.is_empty() && guard.refusal.is_none());
  }

  #[test]
  fn a_complete_section_loads_its_three_fields() {
    let guard = load_guard(
      "ssh_gpu_guard:\n  hosts: [gpu-node-01]\n  launchers: [train.entry]\n  refusal: Submit GPU jobs through the cluster queue.\n",
    )
    .expect("a valid section loads");
    assert_eq!(guard.hosts, ["gpu-node-01"]);
    assert_eq!(guard.launchers, ["train.entry"]);
    assert_eq!(guard.refusal.as_deref(), Some("Submit GPU jobs through the cluster queue."));
  }

  #[test]
  fn an_invalid_section_is_refused_with_its_reason() {
    for (yaml, needle) in [
      ("ssh_gpu_guard:\n  hosts: [gpu-node-01]\n", "refusal is required"),
      ("ssh_gpu_guard:\n  hosts: [gpu-node-01]\n  refusal: '   '\n", "non-empty string"),
      ("ssh_gpu_guard:\n  refusal: ''\n", "non-empty string"),
      ("ssh_gpu_guard:\n  hosts: ['']\n  refusal: queue\n", "hosts entries must be non-empty"),
      ("ssh_gpu_guard:\n  launchers: [' ']\n", "launchers entries must be non-empty"),
      ("ssh_gpu_guard:\n  hosts: []\n  unknown: true\n", "unknown field"),
    ] {
      let error = load_guard(yaml).expect_err("an invalid section is refused");
      assert!(error.contains(CONFIG_SECTION) && error.contains(needle), "{error}");
    }
  }
}
