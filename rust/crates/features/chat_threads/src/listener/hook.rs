//! The listener hook every chat platform registers with the registry: one `ListenerPlatform` over a driver. The
//! platform's descriptor supplies its place functions, its origin field and its wake label. The driver supplies the link
//! reader, the reopen catch-up and the operator's ids.

use std::marker::PhantomData;

use charliebot_services::Late;
use charliebot_services::listener::{ListenerPlace, ListenerPlatform, ResolvedPlace};
use charliebot_session_api::Handles;
use futures_util::future::BoxFuture;

use crate::driver::ChannelDriver;
use crate::thread_entry::follow_wake_label;

/// The listener hook of the chat platform `D`, registered under the platform's name. It holds the handles the driver's
/// reads need: the listener trait takes no feature context, and the handles exist only once the server's features are
/// built.
pub struct ChannelListenerHook<D: ChannelDriver> {
  handles: Late<Handles>,
  driver: PhantomData<fn() -> D>,
}

impl<D: ChannelDriver> ChannelListenerHook<D> {
  pub fn new(handles: Late<Handles>) -> Self {
    Self { handles, driver: PhantomData }
  }
}

impl<D: ChannelDriver> ListenerPlatform for ChannelListenerHook<D> {
  fn place(&self) -> &'static ListenerPlace {
    &D::platform().listener
  }

  fn origin_field(&self) -> &'static str {
    D::platform().origin_field
  }

  fn resolve_link<'a>(
    &'a self,
    link: &'a str,
  ) -> BoxFuture<'a, Option<anyhow::Result<ResolvedPlace>>> {
    let handles = self.handles.get();
    Box::pin(async move { D::resolve_link(&handles.features, link).await })
  }

  fn wake_prefix(&self) -> &'static str {
    D::platform().follow_trigger_prefix
  }

  fn wake_label(&self) -> String {
    follow_wake_label(D::platform())
  }

  fn session_reopened<'a>(
    &'a self,
    session_id: &'a str,
    request_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    D::session_reopened(self.handles.get(), session_id, request_id)
  }

  fn is_operator(&self, sender: &str) -> anyhow::Result<bool> {
    Ok(self.operator_ids()?.iter().any(|id| id == sender))
  }

  fn operator_ids(&self) -> anyhow::Result<Vec<String>> {
    D::operator_ids(&self.handles.get().features)
  }

  fn operator_dm_place(&self, key: &str) -> bool {
    D::operator_dm_key(key)
  }
}
