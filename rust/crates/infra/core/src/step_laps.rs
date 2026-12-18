//! The step times of one future, for a log line that names which step was slow.
//!
//! [`time_steps`] runs a future, and code anywhere in that future ends a step with [`lap`]. A lap's time is the time
//! since the previous lap. The laps belong to the future's own task: a task it spawns records none, and a lap outside
//! [`time_steps`] records nothing, so a shared function can mark its steps for the callers that time it.

use std::cell::RefCell;
use std::fmt::{self, Display, Formatter};
use std::future::Future;
use std::time::{Duration, Instant};

tokio::task_local! {
  static LAPS: RefCell<Recorder>;
}

struct Recorder {
  last: Instant,
  laps: StepLaps,
}

struct Lap {
  step: &'static str,
  elapsed: Duration,
  detail: Option<String>,
}

/// The laps of one timed future, in order. It displays as `lock=12[routes.rs:1572] replay=0`, in whole milliseconds.
#[derive(Default)]
pub struct StepLaps(Vec<Lap>);

impl StepLaps {
  /// The names of the recorded steps, in order.
  pub fn steps(&self) -> impl Iterator<Item = &'static str> {
    self.0.iter().map(|lap| lap.step)
  }
}

impl Display for StepLaps {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    for (index, Lap { step, elapsed, detail }) in self.0.iter().enumerate() {
      let separator = if index == 0 { "" } else { " " };
      write!(formatter, "{separator}{step}={}", elapsed.as_millis())?;
      if let Some(detail) = detail {
        write!(formatter, "[{detail}]")?;
      }
    }
    Ok(())
  }
}

/// Run `future` and return its output with the laps that it recorded.
pub async fn time_steps<F: Future>(future: F) -> (F::Output, StepLaps) {
  let recorder = Recorder { last: Instant::now(), laps: StepLaps::default() };
  LAPS
    .scope(RefCell::new(recorder), async {
      let output = future.await;
      let laps = LAPS.with(|recorder| std::mem::take(&mut recorder.borrow_mut().laps));
      (output, laps)
    })
    .await
}

/// End the step `step`, which ran since the previous lap.
pub fn lap(step: &'static str) {
  lap_with(step, None);
}

/// End the step `step` with a detail that names what it waited on.
pub fn lap_with(step: &'static str, detail: Option<String>) {
  // Outside `time_steps` no recorder exists, and the step is not timed.
  let _ = LAPS.try_with(|recorder| {
    let mut recorder = recorder.borrow_mut();
    let now = Instant::now();
    let elapsed = now.duration_since(recorder.last);
    recorder.laps.0.push(Lap { step, elapsed, detail });
    recorder.last = now;
  });
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn laps_record_in_order_and_only_in_the_timed_task() {
    lap("before");
    let ((), laps) = time_steps(async {
      lap_with("lock", Some("holder.rs:7".to_string()));
      tokio::spawn(async { lap("spawned") }).await.unwrap();
      lap("append");
    })
    .await;
    assert_eq!(laps.steps().collect::<Vec<_>>(), ["lock", "append"]);
    let text = laps.to_string();
    assert!(text.starts_with("lock=") && text.contains("[holder.rs:7] append="), "{text}");
  }
}
