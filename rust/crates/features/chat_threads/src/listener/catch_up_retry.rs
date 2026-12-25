//! The connect-time walk over a platform's listened places, and the retries of the places whose catch-up failed. Every
//! platform's walk runs here: one failing place never ends it, the retries run beside the live socket, and only a
//! place's last failed try is logged as an error.
//! A failed place is held (`catch_up_hold`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use charliebot_services::FeatureContext;
use charliebot_store::listener_files::{self, ListenerFile};
use futures_util::future::BoxFuture;
use tokio::sync::oneshot::{self, error::TryRecvError};
use tokio::task::JoinHandle;

use crate::listener::arrival;
use crate::listener::catch_up_hold::{self, held};
use crate::thread_base::{ThreadPlatform, ThreadReplyError};

/// The wait before each retry of the failed places. Their count bounds the retries.
const RETRY_WAITS: [Duration; 3] =
  [Duration::from_secs(2), Duration::from_secs(10), Duration::from_secs(30)];

type CatchUp =
  Box<dyn Fn() -> BoxFuture<'static, Result<usize, ThreadReplyError>> + Send + Sync + 'static>;

/// One listened place of a walk: its listener file's key, its session, and the catch-up that returns the count of
/// messages landed. Each try calls `catch_up` anew.
pub struct Place {
  key: String,
  session_id: String,
  catch_up: CatchUp,
}

impl Place {
  pub fn new(
    key: String,
    session_id: String,
    catch_up: impl Fn() -> BoxFuture<'static, Result<usize, ThreadReplyError>> + Send + Sync + 'static,
  ) -> Self {
    Self { key, session_id, catch_up: Box::new(catch_up) }
  }
}

/// The channel listeners' places: each try reads the listener file again, and a listener that is gone takes nothing.
pub fn channel_places(
  features: &Arc<FeatureContext>,
  platform: &'static ThreadPlatform,
  listeners: Vec<(String, ListenerFile)>,
  catch_up: impl Fn(String, ListenerFile) -> BoxFuture<'static, Result<usize, ThreadReplyError>>
  + Clone
  + Send
  + Sync
  + 'static,
) -> Result<Vec<Place>, ThreadReplyError> {
  let home = arrival::home_of(features)?;
  Ok(
    listeners
      .into_iter()
      .map(|(key, file)| {
        let (home, name, catch_up) = (home.clone(), key.clone(), catch_up.clone());
        Place::new(key, file.session_id, move || {
          match listener_files::read_listener(&home, platform.name, &name) {
            Ok(Some(file)) => catch_up(name.clone(), file),
            Ok(None) => Box::pin(async { Ok(0) }),
            Err(error) => Box::pin(async move { Err(ThreadReplyError::from(error)) }),
          }
        })
      })
      .collect(),
  )
}

/// The retries of one listener's latest walk. The listener loop owns it across connections: a new walk first stops the
/// one before, and dropping it stops the retries at their next wait or place.
pub struct CatchUpRetry {
  waits: [Duration; 3],
  running: Option<(oneshot::Sender<()>, JoinHandle<()>)>,
}

impl Default for CatchUpRetry {
  fn default() -> Self {
    Self { waits: RETRY_WAITS, running: None }
  }
}

impl CatchUpRetry {
  #[cfg(test)]
  pub(crate) fn with_waits(waits: [Duration; 3]) -> Self {
    Self { waits, running: None }
  }

  /// Catch every place up once, then retry the failed ones on a task of their own. Returns the count of places that
  /// landed messages on the first pass.
  pub async fn walk(
    &mut self,
    features: &Arc<FeatureContext>,
    platform: &'static ThreadPlatform,
    places: Vec<Place>,
  ) -> Result<usize, ThreadReplyError> {
    self.stop().await;
    let home = arrival::home_of(features)?;
    let walk = Walk { home, platform };
    // A place that is no longer listened to is held no more.
    held().retain(|(home, name, key)| {
      *home != walk.home || *name != platform.name || places.iter().any(|place| place.key == *key)
    });
    let mut landed = 0;
    let mut failed = Vec::new();
    for place in places {
      match walk.try_place(&place).await {
        Ok(count) => landed += usize::from(count > 0),
        Err(cause) => {
          walk.log_retried(&place, &cause);
          failed.push(place);
        }
      }
    }
    if !failed.is_empty() {
      let (stop, stopped) = oneshot::channel();
      self.running = Some((stop, tokio::spawn(walk.retry(failed, self.waits, stopped))));
    }
    Ok(landed)
  }

  /// Stop the retries and wait for the try in progress, so a try is never cut between landing and arming the wake.
  async fn stop(&mut self) {
    if let Some((stop, task)) = self.running.take() {
      drop(stop);
      if let Err(error) = task.await {
        tracing::error!(error = %error, "chat_catch_up_retry_failed");
      }
    }
  }

  /// Waits until the retries end.
  #[cfg(test)]
  pub(crate) async fn finished(&mut self) {
    if let Some((_stop, task)) = self.running.take() {
      task.await.expect("the retry task does not panic");
    }
  }
}

struct Walk {
  home: PathBuf,
  platform: &'static ThreadPlatform,
}

impl Walk {
  /// One try of one place, which holds the place when it fails and frees it when it succeeds.
  async fn try_place(&self, place: &Place) -> Result<usize, String> {
    let result = catch_up_hold::run_try((place.catch_up)()).await;
    let id = (self.home.clone(), self.platform.name, place.key.clone());
    match result {
      Ok(_) => held().remove(&id),
      Err(_) => held().insert(id),
    };
    result
  }

  async fn retry(
    self,
    mut failed: Vec<Place>,
    waits: [Duration; 3],
    mut stopped: oneshot::Receiver<()>,
  ) {
    for (attempt, wait) in waits.iter().enumerate() {
      tokio::select! {
        () = tokio::time::sleep(*wait) => {}
        _ = &mut stopped => return,
      }
      let last = attempt + 1 == waits.len();
      for place in std::mem::take(&mut failed) {
        if !matches!(stopped.try_recv(), Err(TryRecvError::Empty)) {
          return;
        }
        let Err(cause) = self.try_place(&place).await else {
          continue;
        };
        if last {
          let event = format!("{}_follow_backfill_place_failed", self.platform.name);
          tracing::error!(
            %event,
            platform = self.platform.name,
            session = %place.session_id,
            place = %place.key,
            error = %cause,
          );
        } else {
          self.log_retried(&place, &cause);
          failed.push(place);
        }
      }
      if failed.is_empty() {
        return;
      }
    }
  }

  fn log_retried(&self, place: &Place, cause: &str) {
    let event = format!("{}_follow_backfill_place_retried", self.platform.name);
    tracing::warn!(%event, session = %place.session_id, place = %place.key, error = %cause);
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};

  use charliebot_core::test_support::LogCapture;

  use super::*;
  use crate::platforms::slack::test_support::Home;
  use crate::platforms::slack::thread_contract::SLACK;

  #[tokio::test(start_paused = true)]
  async fn a_channel_file_read_failure_keeps_its_cause_until_the_last_try() {
    let home = Home::new();
    let file = ListenerFile {
      session_id: "s-synthetic".into(),
      label: "test".into(),
      read_points: Default::default(),
    };
    let places = channel_places(&home.features, &SLACK, vec![("bad/key".into(), file)], |_, _| {
      panic!("an unreadable listener cannot fetch history")
    })
    .unwrap();
    let log = LogCapture::default();
    let _capture = log.install();
    let mut retry = CatchUpRetry::default();
    retry.walk(&home.features, &SLACK, places).await.unwrap();
    retry.finished().await;
    let log = log.text();
    let errors: Vec<_> = log.lines().filter(|line| line.contains("ERROR")).collect();
    assert_eq!(errors.len(), 1, "{log}");
    assert!(errors[0].contains("not a plain file name"), "{log}");
  }

  #[tokio::test(start_paused = true)]
  async fn a_place_that_always_fails_stops_at_the_bound_with_one_error_line() {
    let home = Home::new();
    let tries = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&tries);
    let place = Place::new("synthetic-place".to_string(), "s-synthetic".to_string(), move || {
      counted.fetch_add(1, Ordering::SeqCst);
      Box::pin(async {
        let cause = anyhow::anyhow!("dns lookup failed").context("error sending request");
        Err(ThreadReplyError::from(cause))
      })
    });
    let log = LogCapture::default();
    let _capture = log.install();
    let mut retry = CatchUpRetry::default();

    retry.walk(&home.features, &SLACK, vec![place]).await.unwrap();
    retry.finished().await;

    assert_eq!(tries.load(Ordering::SeqCst), 1 + RETRY_WAITS.len());
    let log = log.text();
    let errors: Vec<&str> = log.lines().filter(|line| line.contains("ERROR")).collect();
    assert_eq!(errors.len(), 1, "{log}");
    for expected in
      ["slack", "s-synthetic", "synthetic-place", "error sending request: dns lookup failed"]
    {
      assert!(errors[0].contains(expected), "{}", errors[0]);
    }
  }
}
