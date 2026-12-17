//! The gemini backend factory, resolving the gemini binary from the package's host.

use anyhow::Context;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::backend::{AgentBackend, BackendFactory, LaunchArgs};

use super::gemini_cli::GeminiBackend;
use crate::shared::cli_driver::{CliBackend, resolve_binary};
use charliebot_agents::cli_base::CliHost;

/// The factory that builds one gemini backend per launch.
pub struct GeminiFactory {
  host: CliHost,
}

impl GeminiFactory {
  pub fn new(host: CliHost) -> Self {
    Self { host }
  }
}

impl BackendFactory for GeminiFactory {
  fn build(
    &self,
    option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let option = option.context("the gemini backend type needs its backends.options entry")?;
    let model = option.required_model("backend").map_err(anyhow::Error::msg)?;
    let gemini_bin = resolve_binary(&self.host, "gemini")?;
    let transport_dir = launch.log_dir.clone();
    Ok(Box::new(CliBackend::new(
      GeminiBackend::from_launch(gemini_bin, &model, launch),
      transport_dir,
    )))
  }
}
