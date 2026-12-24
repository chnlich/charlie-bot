//! Restart points of the controller, for tests. A test arms one point: the controller that reaches it parks there for
//! good, so aborting its task is a server stop at exactly that point. A held point pauses the controller instead, so a
//! test can act while it waits inside the step. Without the `test-hooks` feature a point does nothing.

#[cfg(feature = "test-hooks")]
mod armed {
  use std::sync::Mutex;

  use tokio::sync::oneshot::{self, Receiver, Sender};

  static ARMED: Mutex<Option<(&'static str, i64, Sender<()>)>> = Mutex::new(None);
  /// A held point: the point and iteration it matches, the reached sender and the release receiver. The controller
  /// that reaches it reports on the sender and waits on the receiver, so a test can act while the controller is
  /// inside the step and then let it go on.
  type Held = (&'static str, i64, Sender<()>, Receiver<()>);
  static HELD: Mutex<Option<Held>> = Mutex::new(None);

  /// Arms `point` of `iteration`. The receiver resolves when a controller parks there.
  pub fn arm(point: &'static str, iteration: i64) -> Receiver<()> {
    let (sender, receiver) = oneshot::channel();
    *ARMED.lock().expect("crash point is not poisoned") = Some((point, iteration, sender));
    receiver
  }

  /// Arms `point` of `iteration` to pause. `reached` resolves when a controller gets there, and the returned sender
  /// releases it.
  pub fn hold(point: &'static str, iteration: i64) -> (Receiver<()>, Sender<()>) {
    let (reached, reached_receiver) = oneshot::channel();
    let (release, release_receiver) = oneshot::channel();
    *HELD.lock().expect("crash point is not poisoned") =
      Some((point, iteration, reached, release_receiver));
    (reached_receiver, release)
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

  pub(crate) async fn pause(point: &str, iteration: i64) {
    let held = HELD
      .lock()
      .expect("crash point is not poisoned")
      .take_if(|(armed, at, _, _)| *armed == point && *at == iteration);
    if let Some((_, _, reached, release)) = held {
      let _ = reached.send(());
      // A dropped release lets the controller go on: the test failed before it could act.
      let _ = release.await;
    }
  }
}

#[cfg(feature = "test-hooks")]
pub use armed::{arm, hold};
#[cfg(feature = "test-hooks")]
pub(crate) use armed::{pause, reach};

#[cfg(not(feature = "test-hooks"))]
pub(crate) async fn reach(_point: &str, _iteration: i64) {}
#[cfg(not(feature = "test-hooks"))]
pub(crate) async fn pause(_point: &str, _iteration: i64) {}
