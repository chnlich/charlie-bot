//! Restart points of the controller, for tests. A test arms one point: the controller that reaches it parks there for
//! good, so aborting its task is a server stop at exactly that point. Without the `test-hooks` feature a point does
//! nothing.

#[cfg(feature = "test-hooks")]
mod armed {
  use std::sync::Mutex;

  use tokio::sync::oneshot::{self, Receiver, Sender};

  static ARMED: Mutex<Option<(&'static str, i64, Sender<()>)>> = Mutex::new(None);

  /// Arms `point` of `iteration`. The receiver resolves when a controller parks there.
  pub fn arm(point: &'static str, iteration: i64) -> Receiver<()> {
    let (sender, receiver) = oneshot::channel();
    *ARMED.lock().expect("crash point is not poisoned") = Some((point, iteration, sender));
    receiver
  }

  pub(crate) async fn reach(point: &str, iteration: i64) {
    let hit = ARMED
      .lock()
      .expect("crash point is not poisoned")
      .take_if(|(armed, at, _)| *armed == point && *at == iteration);
    if let Some((_, _, sender)) = hit {
      // The test holds the receiver until the point is reached.
      let _ = sender.send(());
      std::future::pending::<()>().await;
    }
  }
}

#[cfg(feature = "test-hooks")]
pub use armed::arm;
#[cfg(feature = "test-hooks")]
pub(crate) use armed::reach;

#[cfg(not(feature = "test-hooks"))]
pub(crate) async fn reach(_point: &str, _iteration: i64) {}
