//! The test-only interleaving seam of the archive race tests.
//!
//! A test holds one named point of one session with one action. The next call that reaches that point runs the action
//! once, then the archive or input path continues. The module exists only under `cfg(test)` or the `test-interleave`
//! feature, so release builds carry neither it nor the action slots.

use std::sync::Mutex;

use charliebot_store::ControlGuard;
use futures_util::future::BoxFuture;

type OutsideAction = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;
type LockedAction = Box<dyn for<'g> FnOnce(&'g ControlGuard) -> BoxFuture<'g, ()> + Send>;

enum Action {
  /// Runs at a point the path reaches without the control lock held.
  Outside(OutsideAction),
  /// Runs at a point the path reaches inside the control lock, with that lock's guard.
  Locked(LockedAction),
}

static HELD: Mutex<Vec<(&'static str, String, Action)>> = Mutex::new(Vec::new());

fn push(point: &'static str, session_id: &str, action: Action) {
  HELD.lock().expect("the interleave slots are never poisoned").push((
    point,
    session_id.to_string(),
    action,
  ));
}

fn take(point: &'static str, session_id: &str) -> Option<Action> {
  let mut held = HELD.lock().expect("the interleave slots are never poisoned");
  let index = held
    .iter()
    .position(|(held_point, held_session, _)| *held_point == point && held_session == session_id)?;
  Some(held.remove(index).2)
}

/// Hold `point` of `session_id` for one action that runs without the control lock.
pub fn hold(
  point: &'static str,
  session_id: &str,
  action: impl FnOnce() -> BoxFuture<'static, ()> + Send + 'static,
) {
  push(point, session_id, Action::Outside(Box::new(action)));
}

/// Hold `point` of `session_id` for one action that runs inside the control lock, with its guard.
pub fn hold_locked(
  point: &'static str,
  session_id: &str,
  action: impl for<'g> FnOnce(&'g ControlGuard) -> BoxFuture<'g, ()> + Send + 'static,
) {
  push(point, session_id, Action::Locked(Box::new(action)));
}

/// Run the outside-lock action held at `point`, if one is held. A locked action at this point is a test error.
pub async fn run(point: &'static str, session_id: &str) {
  match take(point, session_id) {
    None => {}
    Some(Action::Outside(action)) => action().await,
    Some(Action::Locked(_)) => panic!("{point} for {session_id} is held inside the control lock"),
  }
}

/// Run the locked action held at `point`, if one is held. An outside-lock action at this point is a test error.
pub async fn run_locked(point: &'static str, session_id: &str, guard: &ControlGuard) {
  match take(point, session_id) {
    None => {}
    Some(Action::Locked(action)) => action(guard).await,
    Some(Action::Outside(_)) => panic!("{point} for {session_id} is held outside the control lock"),
  }
}
