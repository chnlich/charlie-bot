//! The registered cc-claude backend factory.

use anyhow::{Context, bail};
use charliebot_core::accounts::CONFIG_DIR_FIELD;
use charliebot_core::backend_types;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::backend::{
  AgentBackend, BackendFactory, CLAUDE_ACCOUNT_KWARG, CLAUDE_CONFIG_DIR_FIELD,
  EXTRA_FLAGS_BACKEND_KWARG, LaunchArgs,
};
use serde_json::Value;

use charliebot_agents::transport::cgroup::SessionCgroupConfig;

use super::ClaudeCodeBackend;
use super::{claude_config, options};

pub struct ClaudeCodeFactory;

impl BackendFactory for ClaudeCodeFactory {
  fn one_shot_is_tool_less(&self) -> bool {
    true
  }

  fn build(
    &self,
    option: Option<&BackendOption>,
    cfg: &CharlieBotConfig,
    launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let launch = launch_with_kwargs(launch)?;
    let cgroup_config = SessionCgroupConfig::from_config(cfg);
    let enable_subagents = claude_config::enable_subagents(cfg);
    let backend = match option {
      None => ClaudeCodeBackend::from_launch(
        None,
        None,
        false,
        enable_subagents,
        None,
        launch,
        cgroup_config,
      )?,
      Some(option) => {
        let model = option.required_model("backend").map_err(anyhow::Error::msg)?;
        let effort = options::optional_text(&option.type_fields, options::EFFORT_KEY)
          .map_err(anyhow::Error::msg)?;
        let fast_mode = options::fast_mode(&option.type_fields).map_err(anyhow::Error::msg)?;
        let context_window = options::context_window(&option.type_fields, backend_types::CC_CLAUDE)
          .map_err(anyhow::Error::msg)?;
        let config_dir = launch_config_dir(&launch)?;
        ClaudeCodeBackend::from_launch(
          Some(model),
          effort,
          fast_mode,
          enable_subagents,
          config_dir,
          launch,
          cgroup_config,
        )?
        .with_context_window(context_window)
      }
    };
    Ok(Box::new(backend))
  }
}

/// The launch's `extra_flags` kwarg, taken into the launch's flags when the launch carries none of its own.
pub fn launch_with_kwargs(launch: LaunchArgs) -> anyhow::Result<LaunchArgs> {
  let mut launch = launch;
  if launch.extra_flags.is_empty()
    && let Some(value) =
      launch.backend_kwargs.get(EXTRA_FLAGS_BACKEND_KWARG).filter(|value| !value.is_null())
  {
    launch.extra_flags = value
      .as_array()
      .context("backend_kwargs.extra_flags must be an array")?
      .iter()
      .map(|value| value.as_str().context("backend_kwargs.extra_flags entries must be strings"))
      .collect::<anyhow::Result<Vec<_>>>()?
      .into_iter()
      .map(str::to_string)
      .collect();
  }
  Ok(launch)
}

/// The account directory the launch names: `claude_config_dir`, else the `claude_account`'s `config_dir`.
pub fn launch_config_dir(launch: &LaunchArgs) -> anyhow::Result<Option<String>> {
  let value = launch.backend_kwargs.get(CLAUDE_CONFIG_DIR_FIELD).or_else(|| {
    launch
      .backend_kwargs
      .get(CLAUDE_ACCOUNT_KWARG)
      .and_then(|account| account.get(CONFIG_DIR_FIELD))
  });
  match value {
    None | Some(Value::Null) => Ok(None),
    Some(Value::String(value)) => Ok(Some(value.clone())),
    Some(_) => bail!("{CLAUDE_CONFIG_DIR_FIELD} must be a string"),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::drivers::claude_code::claude_launch::AUTO_COMPACT_WINDOW_ENV;
  use crate::shared::test_support::backend_option;
  use charliebot_services::RuntimeHooks;
  use charliebot_services::backend::Env;
  use charliebot_store::run_records::RunKind;
  use serde_json::json;

  #[test]
  fn factory_declares_its_native_one_shot_tool_less() {
    assert!(ClaudeCodeFactory.one_shot_is_tool_less());
  }

  fn option(type_fields: &str) -> BackendOption {
    BackendOption {
      label: "Claude".to_string(),
      type_fields: serde_yaml::from_str(type_fields).unwrap(),
      ..backend_option("synthetic-claude", backend_types::CC_CLAUDE, "synthetic-model", None)
    }
  }

  /// The launch environment's compact window of a cc-claude option with these type fields, for a run of `run_kind`.
  fn compact_window(type_fields: &str, run_kind: RunKind) -> String {
    let home = tempfile::tempdir().unwrap();
    let cfg = RuntimeHooks::new().load_config(home.path()).unwrap();
    let launch = LaunchArgs {
      cgroup_session_id: Some("session".to_string()),
      backend_kwargs: json!({"run_id": "run", "run_kind": run_kind}).as_object().unwrap().clone(),
      ..Default::default()
    };
    let backend = ClaudeCodeFactory.build(Some(&option(type_fields)), &cfg, launch).unwrap();
    backend.prepare_env(Env::new()).unwrap()[AUTO_COMPACT_WINDOW_ENV].clone()
  }

  /// An option that sets `context_window` launches every run kind at that window, and an option that omits it keeps
  /// the declared window of each run kind.
  #[test]
  fn the_option_window_is_the_launch_window_of_every_run_kind() {
    for run_kind in [
      RunKind::ManagerTurn,
      RunKind::Work,
      RunKind::Review,
      RunKind::Iteration,
      RunKind::ScheduledStep,
    ] {
      assert_eq!(compact_window("context_window: 128000\n", run_kind), "128000", "{run_kind:?}");
      assert_eq!(compact_window("effort: high\n", run_kind), "433000", "{run_kind:?}");
    }
  }
}
