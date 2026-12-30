//! The antigravity backend factory, resolving the agy binary and the option's login from the package's host.

use anyhow::Context;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::backend::{AgentBackend, BackendFactory, LaunchArgs};

use super::antigravity_cli::AntigravityBackend;
use super::logins;
use super::options;
use crate::shared::cli_driver::{CliBackend, resolve_binary};
use charliebot_agents::cli_base::CliHost;

/// The factory that builds one antigravity backend per launch.
pub struct AntigravityFactory {
  host: CliHost,
}

impl AntigravityFactory {
  pub fn new(host: CliHost) -> Self {
    Self { host }
  }
}

impl BackendFactory for AntigravityFactory {
  fn build(
    &self,
    option: Option<&BackendOption>,
    cfg: &CharlieBotConfig,
    launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let option = option.context("the antigravity backend type needs its backends.options entry")?;
    let model = option.required_model("backend").map_err(anyhow::Error::msg)?;
    let fields = options::parse(&option.type_fields).map_err(anyhow::Error::msg)?;
    let gemini_dir = match &fields.account {
      Some(_) => {
        Some(logins::option_login(cfg, option, &logins::default_home(&self.host))?.gemini_dir)
      }
      None => None,
    };
    let agy_bin = resolve_binary(&self.host, "agy")?;
    let user_local_bin = self.host.user_local_bin().to_string_lossy().into_owned();
    let transport_dir = launch.log_dir.clone();
    let backend =
      AntigravityBackend::from_launch(agy_bin, user_local_bin, &model, gemini_dir, launch)?;
    Ok(Box::new(CliBackend::new(backend, transport_dir)))
  }
}
