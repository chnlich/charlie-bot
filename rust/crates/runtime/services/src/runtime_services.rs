//! The runtime-layer services that the server builds before its lifespan starts: the checkout, the page templates, the
//! agent environment and the stop request. Each field is a concrete type of this crate's layer or below.

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use charliebot_core::RepoRoot;

use crate::child_env::AgentBaseEnvironment;
use crate::startup_stop::StartupStop;
use crate::templating::Templating;

/// The runtime-layer services that the server builds before its lifespan starts. Each field is a concrete type of this
/// crate's layer or below, so a feature reads it without naming a higher layer.
pub struct RuntimeServices {
  /// The checkout the server runs from.
  pub repo_root: Arc<RepoRoot>,
  /// The page template engine over the checkout and the registered page packages.
  pub templating: Arc<Templating>,
  /// The stop request shared by startup steps.
  pub startup_stop: StartupStop,
  /// The environment every agent spawn starts from, built once from the server's process environment at boot.
  pub agent_base: Arc<AgentBaseEnvironment>,
  /// The instant the server became ready. It is set once, when the lifespan's ready phase completes.
  pub ready_at: OnceLock<Instant>,
}

impl RuntimeServices {
  /// The runtime services over the checkout, the page templates, the agent environment and the stop request the boot
  /// shares with its signal handler. The server is not ready yet.
  pub fn new(
    repo_root: Arc<RepoRoot>,
    templating: Arc<Templating>,
    agent_base: Arc<AgentBaseEnvironment>,
    startup_stop: StartupStop,
  ) -> Self {
    Self { repo_root, templating, startup_stop, agent_base, ready_at: OnceLock::new() }
  }
}
