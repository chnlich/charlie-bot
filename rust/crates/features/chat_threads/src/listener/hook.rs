//! The listener hook every chat platform registers with the registry: one `ListenerPlatform` over a driver. The
//! platform's descriptor supplies its place functions, its origin and watermark fields and its wake label. The driver
//! supplies the link reader, the reopen catch-up and the operator check.

use std::marker::PhantomData;
use std::sync::Arc;

use charliebot_registry::FeatureContext;
use charliebot_registry::listener::{ListenerPlace, ListenerPlatform, ResolvedPlace};
use futures_util::future::BoxFuture;

use crate::driver::ChannelDriver;
use crate::thread_entry::follow_wake_label;

/// The listener hook of the chat platform `D`, registered under the platform's name.
pub struct ChannelListenerHook<D: ChannelDriver>(PhantomData<fn() -> D>);

impl<D: ChannelDriver> Default for ChannelListenerHook<D> {
  fn default() -> Self {
    Self(PhantomData)
  }
}

impl<D: ChannelDriver> ListenerPlatform for ChannelListenerHook<D> {
  fn place(&self) -> &'static ListenerPlace {
    &D::platform().listener
  }

  fn origin_field(&self) -> &'static str {
    D::platform().origin_field
  }

  fn watermark_field(&self) -> &'static str {
    D::platform().watermark_field
  }

  fn resolve_link<'a>(
    &'a self,
    features: &'a FeatureContext,
    link: &'a str,
  ) -> BoxFuture<'a, Option<anyhow::Result<ResolvedPlace>>> {
    D::resolve_link(features, link)
  }

  fn wake_prefix(&self) -> &'static str {
    D::platform().follow_trigger_prefix
  }

  fn wake_label(&self) -> String {
    follow_wake_label(D::platform())
  }

  fn session_reopened<'a>(
    &'a self,
    features: &'a Arc<FeatureContext>,
    session_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    D::session_reopened(features, session_id)
  }

  fn is_operator(&self, features: &FeatureContext, sender: &str) -> anyhow::Result<bool> {
    D::is_operator(features, sender)
  }
}
