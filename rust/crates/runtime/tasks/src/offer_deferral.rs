//! The live-input offer that a boot-walk node pass makes to a Run still running waits until the server is ready.
//!
//! An offer to a live Run builds the turn's on-demand block, and that build reads the session's whole chat history. The
//! boot walk reaches that offer for each session with a live Run, and its reads run before the listener binds. Inside
//! the walk, a dispatch that finds a live Run records its session here and leaves the pending inputs where they are: no
//! Run receives them yet, and the dispatch launches nothing. Once the server is ready, each recorded session gets one
//! dispatch, which makes the same offer. An input's offer is logged on the Run's input log and skipped on a repeat, so
//! each input is written once.

use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use charliebot_services::hooks::FeatureContext;

tokio::task_local! {
  static IN_BOOT_WALK_PASS: ();
}

/// Runs `future` as a node pass of the boot walk, so its live-input offers wait for readiness.
///
/// The future is boxed so that the walk's future holds a pointer rather than the pass's state. Inline, the extra wrapper
/// grows the walk's future enough to overflow the default 2 MB stack of a debug-build test thread.
pub(crate) fn in_boot_walk_pass<'a, T: Send + 'a>(
  future: impl Future<Output = T> + Send + 'a,
) -> Pin<Box<dyn Future<Output = T> + Send + 'a>> {
  Box::pin(IN_BOOT_WALK_PASS.scope((), future))
}

/// Whether the running task is a node pass of the boot walk.
fn in_boot_walk() -> bool {
  IN_BOOT_WALK_PASS.try_with(|()| ()).is_ok()
}

/// The sessions whose live-input offer waits for readiness, each listed once.
#[derive(Default)]
pub(crate) struct DeferredOffers {
  sessions: Mutex<Vec<String>>,
}

impl DeferredOffers {
  /// Records `session_id` and returns true when a boot-walk pass asks and the server is not ready. Returns false,
  /// recording nothing, outside the walk or once the server is ready. The readiness check runs under the list's lock, so
  /// a session is either recorded before the drain takes the list or sees readiness and offers now.
  pub(crate) fn defer_until_ready(&self, features: &FeatureContext, session_id: &str) -> bool {
    if !in_boot_walk() {
      return false;
    }
    let mut sessions = self.sessions.lock().expect("deferred offer list is not poisoned");
    if features.services.startup_stop.is_ready() {
      return false;
    }
    if !sessions.iter().any(|recorded| recorded == session_id) {
      sessions.push(session_id.to_string());
    }
    true
  }

  /// Takes the recorded sessions, emptying the list. The drain calls this once, after readiness.
  pub(crate) fn take(&self) -> Vec<String> {
    std::mem::take(&mut *self.sessions.lock().expect("deferred offer list is not poisoned"))
  }
}
