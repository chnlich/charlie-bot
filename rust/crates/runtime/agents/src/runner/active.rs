//! The process of a runner's live turn, shared by the runner and its watchdog.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use charliebot_services::backend::ServeTransport;
use tokio::sync::watch::Receiver;

use crate::transport::identity::ProcessIdentity;

/// The child a runner is following, with its exit status and whether a turn detached from it.
pub(super) struct ActiveProcess {
  pub(super) pid: u32,
  pub(super) identity: ProcessIdentity,
  pub(super) exit: Receiver<Option<Result<i32, String>>>,
  pub(super) detached: AtomicBool,
  /// The serve transport of a serve run, which finishes the turn on terminate. `None` for the other transports.
  pub(super) serve: Option<Arc<dyn ServeTransport>>,
}
