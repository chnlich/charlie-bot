//! The cc-openai-compatible factory: it builds a Claude Code backend pointed at the server's proxy, with the
//! credential's access key and the option's model.

use anyhow::bail;
use charliebot_core::cgroup::SessionCgroupConfig;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::credentials;
use charliebot_services::backend::{AgentBackend, BackendFactory, LaunchArgs};

use super::openai_compatible_claude;
use super::options::CcOpenAiOption;
use crate::drivers::claude_code::factory::{launch_config_dir, launch_with_kwargs};

pub struct OpenAiCompatibleFactory;

impl BackendFactory for OpenAiCompatibleFactory {
  fn build(
    &self,
    option: Option<&BackendOption>,
    cfg: &CharlieBotConfig,
    launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let Some(option) = option else {
      bail!(
        "cc-openai-compatible has no translate fallback: it builds only from its backend option"
      );
    };
    let proxy_base_url = format!(
      "http://localhost:{}/api/anthropic-proxy/openai-compatible/{}",
      cfg.server.port, option.id
    );
    let auth_token = credentials::load_credentials(&cfg.charliebot_home)?.require_access_key()?;
    let model = option.required_model("backend").map_err(anyhow::Error::msg)?;
    let fields = CcOpenAiOption::from_fields(&option.type_fields).map_err(anyhow::Error::msg)?;
    let launch = launch_with_kwargs(launch)?;
    let config_dir = launch_config_dir(&launch)?;
    let backend = openai_compatible_claude::backend(
      &proxy_base_url,
      &auth_token,
      &model,
      crate::drivers::claude_code::claude_config::enable_subagents(cfg),
      config_dir,
      cfg.server.port,
      launch,
      SessionCgroupConfig::from_config(cfg),
    )?
    .with_enable_review_image_reads(fields.enable_review_image_reads);
    Ok(Box::new(backend))
  }
}
