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
use super::options;

pub struct ClaudeCodeFactory;

impl BackendFactory for ClaudeCodeFactory {
  fn one_shot_is_tool_less(&self) -> bool {
    true
  }

  fn has_lookup(&self) -> bool {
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
    let backend = match option {
      None => ClaudeCodeBackend::from_launch(None, None, false, None, launch, cgroup_config)?,
      Some(option) => {
        let model = option.required_model("backend").map_err(anyhow::Error::msg)?;
        let effort = options::optional_text(&option.type_fields, options::EFFORT_KEY)
          .map_err(anyhow::Error::msg)?;
        let fast_mode = options::fast_mode(&option.type_fields).map_err(anyhow::Error::msg)?;
        let context_window = options::context_window(&option.type_fields, backend_types::CC_CLAUDE)
          .map_err(anyhow::Error::msg)?;
        let config_dir = launch_config_dir(&launch)?;
        let mut backend = ClaudeCodeBackend::from_launch(
          Some(model),
          effort,
          fast_mode,
          config_dir,
          launch,
          cgroup_config,
        )?
        .with_context_window(context_window);
        backend.billing = option.billing;
        backend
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
  use crate::drivers::claude_code::claude_launch::{AUTO_COMPACT_WINDOW_ENV, PROMPT_CACHE_TTL_ENV};
  use crate::drivers::claude_code::one_shot_env_from;
  use crate::shared::test_support::backend_option;
  use charliebot_core::config::PoolBilling;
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

  /// The launch environment of the cc-claude option for a run of `run_kind`.
  fn launch_env(option: &BackendOption, run_kind: RunKind) -> Env {
    let home = tempfile::tempdir().unwrap();
    let cfg = RuntimeHooks::new().load_config(home.path()).unwrap();
    let launch = LaunchArgs {
      cgroup_session_id: Some("session".to_string()),
      backend_kwargs: json!({"run_id": "run", "run_kind": run_kind}).as_object().unwrap().clone(),
      ..Default::default()
    };
    let backend = ClaudeCodeFactory.build(Some(option), &cfg, launch).unwrap();
    backend.prepare_env(Env::new()).unwrap()
  }

  fn compact_window(type_fields: &str, run_kind: RunKind) -> String {
    launch_env(&option(type_fields), run_kind)[AUTO_COMPACT_WINDOW_ENV].clone()
  }

  #[test]
  fn only_opus_work_runs_and_conditions_checks_ask_for_the_five_minute_cache() {
    let ttl = |model: &str, run_kind| {
      let option = BackendOption { model: model.to_string(), ..option("effort: high\n") };
      launch_env(&option, run_kind).get(PROMPT_CACHE_TTL_ENV).cloned()
    };
    let five = Some("5m".to_string());
    assert_eq!(ttl("claude-opus-5-6", RunKind::Work), five);
    assert_eq!(ttl("claude-opus-5-6[1m]", RunKind::Work), five);
    assert_eq!(ttl("claude-sonnet-5-6", RunKind::ConditionsCheck), five);
    assert_eq!(ttl("claude-sonnet-5-6", RunKind::Work), None);
    for run_kind in
      [RunKind::ManagerTurn, RunKind::Review, RunKind::Iteration, RunKind::ScheduledStep]
    {
      assert_eq!(ttl("claude-opus-5-6", run_kind), None, "{run_kind:?}");
    }
    let check = RunKind::ConditionsCheck;
    let api = Env::from([("ANTHROPIC_API_KEY".to_string(), "synthetic".to_string())]);
    assert!(!super::super::claude_launch::use_short_cache(check, None, None, &Env::new()));
    assert!(!super::super::claude_launch::use_short_cache(check, Some("opus"), None, &api));
    let payg = BackendOption {
      model: "claude-opus-5-6".to_string(),
      billing: Some(PoolBilling::Payg),
      ..option("effort: high\n")
    };
    for kind in [RunKind::Work, RunKind::ConditionsCheck] {
      assert!(!launch_env(&payg, kind).contains_key(PROMPT_CACHE_TTL_ENV));
    }
    let one_shot = one_shot_env_from(None, &Env::new()).unwrap();
    assert!(!one_shot.contains_key(PROMPT_CACHE_TTL_ENV));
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
