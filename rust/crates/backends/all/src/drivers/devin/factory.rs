//! The devin backend factory, resolving the devin binary from the package's host.

use anyhow::Context;
use charliebot_agents::cli_base::CliHost;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::backend::{AgentBackend, BackendFactory, LaunchArgs};

use super::devin_cli::DevinBackend;
use super::options;
use crate::shared::cli_driver::{CliBackend, resolve_binary};

/// The factory that builds one devin backend per launch.
pub struct DevinFactory {
  host: CliHost,
}

impl DevinFactory {
  pub fn new(host: CliHost) -> Self {
    Self { host }
  }
}

impl BackendFactory for DevinFactory {
  fn build(
    &self,
    option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let option = option.context("the devin backend type needs its backends.options entry")?;
    let model = option.required_model("backend").map_err(anyhow::Error::msg)?;
    let data_home = options::data_home(option)?;
    let devin_bin = resolve_binary(&self.host, "devin")?;
    let transport_dir = launch.log_dir.clone();
    Ok(Box::new(CliBackend::new(
      DevinBackend::from_launch(devin_bin, &model, data_home, launch)?,
      transport_dir,
    )))
  }
}
