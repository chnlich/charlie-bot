//! Typed configuration for the Claude Code backend's own switches. The `accounts:` section, the Claude logins and their
//! compaction thresholds, is owned by `charliebot_core::accounts`.

use charliebot_core::config::{CharlieBotConfig, SectionValue};
use serde::{Deserialize, Serialize};
use serde_yaml::Value;
use std::sync::Arc;

/// The `claude_code:` config section: the switch that gives manager turns, work runs and improve iterations Claude
/// Code's own subagents (the `Agent` tool).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeCodeConfig {
  /// The subagent switch: `true` removes `Agent` from the disallowed tools of manager turns, work runs and improve
  /// iterations. `false` keeps `Agent` disallowed on every run kind.
  #[serde(default)]
  pub enable_subagents: bool,
}

pub fn parse_claude_code(value: &Value) -> Result<SectionValue, String> {
  let parsed: ClaudeCodeConfig =
    serde_yaml::from_value(value.clone()).map_err(|error| error.to_string())?;
  Ok(Arc::new(parsed))
}

/// Render the section as its model dumps it (`charliebot config get claude_code`).
pub fn dump_claude_code(value: &SectionValue) -> Result<serde_json::Value, String> {
  let settings = value
    .downcast_ref::<ClaudeCodeConfig>()
    .ok_or("the claude_code section holds an unexpected value")?;
  serde_json::to_value(settings).map_err(|error| error.to_string())
}

/// Whether the configured run kinds receive Claude Code's `Agent` tool.
///
/// A config built directly rather than loaded through the registry, as the golden tests' configs are, carries no
/// package sections. The settings there are the section's defaults. A loaded config always holds the section,
/// because the loader parses it from an empty mapping when `config.yaml` omits the key.
pub fn enable_subagents(cfg: &CharlieBotConfig) -> bool {
  match cfg.section_value("claude_code") {
    Some(value) => {
      value
        .downcast_ref::<ClaudeCodeConfig>()
        .expect("the claude_code section holds the Claude Code settings")
        .enable_subagents
    }
    None => ClaudeCodeConfig::default().enable_subagents,
  }
}

#[cfg(test)]
mod tests {
  use charliebot_services::RuntimeHooks;

  use super::*;

  #[test]
  fn the_subagent_switch_defaults_to_off_and_refuses_a_value_that_is_not_a_bool() {
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("backends.claude_code", |hooks| {
        crate::drivers::claude_code::register(hooks).map(|_| ())
      })
      .unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), "server:\n  port: 18499\n").unwrap();
    assert!(
      !enable_subagents(&registry.load_config(home.path()).unwrap()),
      "an omitted section is off"
    );

    std::fs::write(home.path().join("config.yaml"), "claude_code:\n  enable_subagents: true\n")
      .unwrap();
    assert!(enable_subagents(&registry.load_config(home.path()).unwrap()));

    std::fs::write(
      home.path().join("config.yaml"),
      "claude_code:\n  enable_subagents: sometimes\n",
    )
    .unwrap();
    let error = registry.load_config(home.path()).unwrap_err().to_string();
    assert!(error.contains("invalid config key claude_code"), "{error}");
  }
}
