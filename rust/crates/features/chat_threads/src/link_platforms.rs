//! The chat platforms that the listener dialog's link field names: each platform whose driver this instance configured,
//! in the order Slack, Discord, Feishu. The field is hidden when no platform is configured.

use charliebot_services::FeatureContext;
use charliebot_services::templating::TemplateValue;

use crate::driver::ChannelDriver;
use crate::platforms::discord::driver::DiscordDriver;
use crate::platforms::feishu::driver::FeishuDriver;
use crate::platforms::slack::driver::SlackDriver;

/// The display names of the configured platforms, in the link field's order.
pub fn configured_platform_names(features: &FeatureContext) -> anyhow::Result<Vec<&'static str>> {
  let mut names = Vec::new();
  if SlackDriver::configured(features)? {
    names.push(SlackDriver::platform().display_name);
  }
  if DiscordDriver::configured(features)? {
    names.push(DiscordDriver::platform().display_name);
  }
  if FeishuDriver::configured(features)? {
    names.push(FeishuDriver::platform().display_name);
  }
  Ok(names)
}

/// The template global `chat_link_platforms`: the configured names joined as "Slack, Discord or Feishu", or the empty
/// text when none is configured.
pub fn chat_link_platforms(features: &FeatureContext) -> Result<TemplateValue, String> {
  let names = configured_platform_names(features).map_err(|error| format!("{error:#}"))?;
  Ok(TemplateValue::from(join_names(&names)))
}

fn join_names(names: &[&str]) -> String {
  match names {
    [] => String::new(),
    [only] => (*only).to_string(),
    [leading @ .., last] => format!("{} or {last}", leading.join(", ")),
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_services::RuntimeHooks;
  use charliebot_services::test_home::features_over;
  use tempfile::TempDir;

  use super::*;

  #[test]
  fn the_names_join_as_a_list_ending_in_or() {
    assert_eq!(join_names(&[]), "");
    assert_eq!(join_names(&["Slack"]), "Slack");
    assert_eq!(join_names(&["Slack", "Feishu"]), "Slack or Feishu");
    assert_eq!(join_names(&["Slack", "Discord", "Feishu"]), "Slack, Discord or Feishu");
  }

  /// The feature context over a synthetic home with `config` and `credentials`. The three platform config sections
  /// are registered, as each driver reads its own.
  fn home_with(config: &str, credentials: &str) -> (TempDir, Arc<FeatureContext>) {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), config).unwrap();
    std::fs::write(home.path().join("credentials.yaml"), credentials).unwrap();
    let mut hooks = RuntimeHooks::new();
    hooks
      .install_package("features.chat_threads.platforms", |registry| {
        registry.config_section(crate::platforms::slack::config::section())?;
        registry.config_section(crate::platforms::discord::config::section())?;
        registry.config_section(crate::platforms::feishu::config::section())
      })
      .unwrap();
    let features = features_over(home.path(), Arc::new(hooks));
    (home, features)
  }

  #[test]
  fn an_instance_with_no_platform_configured_names_none() {
    let (_home, features) = home_with("", "");
    assert!(configured_platform_names(&features).unwrap().is_empty());
  }

  #[test]
  fn an_instance_with_feishu_configured_names_feishu_only() {
    let (_home, features) = home_with(
      "feishu:\n  allowed_users:\n    ou_0000000000000000000000000000000000000001: tester\n",
      "feishu:\n  app_id: cli_synthetic\n  app_secret: synthetic-secret\n",
    );
    assert_eq!(configured_platform_names(&features).unwrap(), ["Feishu"]);
  }
}
