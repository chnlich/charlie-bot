//! The runtime-layer services that the server builds before its lifespan starts: the checkout, the
//! page templates, the agent environment and the stop request. Each field is a concrete type of
//! this crate's layer or below.

use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use charliebot_core::RepoRoot;
use tokio::sync::watch::{self, Sender};

use crate::child_env::AgentBaseEnvironment;
use crate::startup_deferral::StartupDeferral;
use crate::startup_stop::StartupStop;
use crate::templating::Templating;

/// The runtime-layer services that the server builds before its lifespan starts. Each field is a
/// concrete type of this crate's layer or below, so a feature reads it without naming a higher
/// layer.
pub struct RuntimeServices {
  /// The checkout the server runs from.
  pub repo_root: Arc<RepoRoot>,
  /// The page template engine over the checkout and the registered page packages.
  pub templating: Arc<Templating>,
  /// The stop request shared by startup steps.
  pub startup_stop: StartupStop,
  /// The environment every agent spawn starts from, built once from the server's process
  /// environment at boot.
  pub agent_base: Arc<AgentBaseEnvironment>,
  /// The instant the server became ready. It is set once, when the lifespan's ready phase
  /// completes.
  pub ready_at: OnceLock<Instant>,
  /// Turned on once the listener is bound. Work that may run after the port opens waits for it.
  port_open: Sender<bool>,
  deferral: StartupDeferral,
  /// Turned on once a full session list has been answered. Work that would slow that answer waits for it.
  session_list_answered: Sender<bool>,
}

impl RuntimeServices {
  /// The runtime services over the checkout, the page templates, the agent environment and the stop
  /// request the boot shares with its signal handler. The server is not ready yet.
  pub fn new(
    repo_root: Arc<RepoRoot>,
    templating: Arc<Templating>,
    agent_base: Arc<AgentBaseEnvironment>,
    startup_stop: StartupStop,
  ) -> Self {
    let port_open = watch::channel(false).0;
    let session_list_answered = watch::channel(false).0;
    Self {
      repo_root,
      templating,
      startup_stop,
      agent_base,
      ready_at: OnceLock::new(),
      port_open,
      deferral: StartupDeferral::new(),
      session_list_answered,
    }
  }

  /// Records that the server computed a full session list. The list route calls it on every such answer; only the
  /// first one wakes the waiters.
  pub fn note_session_list_answered(&self) {
    self.session_list_answered.send_if_modified(|answered| !std::mem::replace(answered, true));
  }

  /// The wait for the first full session list, which returns at once when the list was answered before the call.
  /// It returns false when the services are dropped first. The future does not borrow the services, and a stop
  /// request does not end it, so its owner drops it on stop.
  pub fn session_list_answered(&self) -> impl Future<Output = bool> + Send + 'static {
    let mut answered = self.session_list_answered.subscribe();
    async move { answered.wait_for(|answered| *answered).await.is_ok() }
  }

  /// Records that the listener is bound. The boot calls it once, right after the ready instant is
  /// set.
  pub fn open_port(&self) {
    self.deferral.port_opened();
    self.port_open.send_replace(true);
  }

  /// Whether the listener is bound.
  pub fn port_is_open(&self) -> bool {
    *self.port_open.borrow()
  }

  /// Waits until the listener is bound and returns true, or returns false when a stop request
  /// arrives first.
  pub async fn wait_port_open(&self) -> bool {
    let mut open = self.port_open.subscribe();
    tokio::select! {
      waited = open.wait_for(|open| *open) => waited.is_ok(),
      () = self.startup_stop.cancelled() => false,
    }
  }

  /// Records that a whole session list was served.
  pub fn list_served(&self) {
    self.deferral.list_served();
  }

  /// Waits until the first session list is served, or the bound of [`crate::startup_deferral`] passes. False when a
  /// stop request arrives first.
  pub async fn wait_first_list(&self) -> bool {
    if !self.wait_port_open().await {
      return false;
    }
    tokio::select! {
      () = self.deferral.first_list_or_bound() => true,
      () = self.startup_stop.cancelled() => false,
    }
  }

  /// Where a background disk read of a server start waits its turn ([`crate::startup_deferral`]). False when a stop
  /// request arrives first.
  pub async fn wait_deferred_reads(&self) -> bool {
    if StartupDeferral::holds_reads() {
      self.wait_first_list().await
    } else {
      self.wait_port_open().await
    }
  }
}
