//! The Feishu listener hook. It carries the place functions, the origin and watermark fields, and the wake records that the
//! one-time conversion and the thread listeners read. Feishu links do not attach yet: a Feishu place is read from its
//! link when W4 adds the link reader, so until then `resolve_link` claims no link.

use anyhow::Context;
use charliebot_chat_threads::thread_entry::follow_wake_label;
use charliebot_registry::FeatureContext;
use charliebot_registry::listener::{ListenerPlace, ListenerPlatform, ResolvedPlace};
use futures_util::future::BoxFuture;

use crate::config::FeishuConfig;
use crate::package::NAME;
use crate::thread_contract::FEISHU;

/// The Feishu listener hook, registered under `feishu`.
pub struct FeishuListenerPlatform;

impl ListenerPlatform for FeishuListenerPlatform {
  fn place(&self) -> &'static ListenerPlace {
    &FEISHU.listener
  }

  fn origin_field(&self) -> &'static str {
    FEISHU.origin_field
  }

  fn watermark_field(&self) -> &'static str {
    FEISHU.watermark_field
  }

  fn resolve_link<'a>(
    &'a self,
    _features: &'a FeatureContext,
    _link: &'a str,
  ) -> BoxFuture<'a, Option<anyhow::Result<ResolvedPlace>>> {
    Box::pin(async { None })
  }

  fn wake_prefix(&self) -> &'static str {
    FEISHU.follow_trigger_prefix
  }

  fn wake_label(&self, floor: &str) -> String {
    follow_wake_label(&FEISHU, floor)
  }

  fn is_operator(&self, features: &FeatureContext, sender: &str) -> anyhow::Result<bool> {
    let config = features.config.get().context("load config")?;
    Ok(config.section::<FeishuConfig>(NAME).allowed_users.contains_key(sender))
  }
}
