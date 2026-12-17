use tokio::sync::watch::{self, Receiver, Sender};

/// A process-local startup stop request shared by startup steps.
#[derive(Clone)]
pub struct StartupStop {
  sender: Sender<StartupPhase>,
  receiver: Receiver<StartupPhase>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StartupPhase {
  Starting,
  Stopped,
  Ready,
}

impl Default for StartupStop {
  fn default() -> Self {
    let (sender, receiver) = watch::channel(StartupPhase::Starting);
    Self { sender, receiver }
  }
}

impl StartupStop {
  /// The stop mark, in either phase. It wakes a startup step waiting for the request, and it closes the gate that
  /// refuses each new run, delivery and trigger wake from here on, during startup and after it.
  pub fn cancel(&self) {
    self.sender.send_if_modified(|phase| {
      let changed = *phase != StartupPhase::Stopped;
      *phase = StartupPhase::Stopped;
      changed
    });
  }

  /// Whether startup has received a stop request.
  pub fn is_cancelled(&self) -> bool {
    *self.receiver.borrow() == StartupPhase::Stopped
  }

  /// Whether startup was marked ready, so the listener is bound or about to be.
  pub fn is_ready(&self) -> bool {
    *self.receiver.borrow() == StartupPhase::Ready
  }

  /// Whether startup was marked ready, false when a stop request arrived first.
  pub fn mark_ready(&self) -> bool {
    let mut ready = false;
    self.sender.send_if_modified(|phase| match phase {
      StartupPhase::Starting => {
        *phase = StartupPhase::Ready;
        ready = true;
        true
      }
      StartupPhase::Ready => {
        ready = true;
        false
      }
      StartupPhase::Stopped => false,
    });
    ready
  }

  /// The wait for startup to become ready, which returns false when a stop request arrived first.
  pub async fn ready(&self) -> bool {
    let mut receiver = self.receiver.clone();
    loop {
      match *receiver.borrow() {
        StartupPhase::Ready => return true,
        StartupPhase::Stopped => return false,
        StartupPhase::Starting => {}
      }
      if receiver.changed().await.is_err() {
        return false;
      }
    }
  }

  /// The wait until startup receives a stop request.
  pub async fn cancelled(&self) {
    let mut receiver = self.receiver.clone();
    while *receiver.borrow() != StartupPhase::Stopped {
      receiver.changed().await.expect("the startup stop sender stays alive with its receiver");
    }
  }
}

#[cfg(test)]
mod tests {
  use super::StartupStop;

  #[test]
  fn a_stop_after_ready_closes_the_gate() {
    let stop = StartupStop::default();
    assert!(stop.mark_ready());

    stop.cancel();

    assert!(stop.is_cancelled());
    assert!(!stop.is_ready());
    assert!(!stop.mark_ready(), "a ready mark after the stop is refused");
  }
}
