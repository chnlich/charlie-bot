//! The server's stop after a stop signal, bounded by one deadline.
//!
//! The signal monitor takes the deadline when the signal arrives. Each part of the stop takes only the time left to
//! that deadline: the WebSocket close, the HTTP drain and each service stop. So a stop ends within [`STOP_BUDGET`] of the
//! signal even when a part never ends, and no part starts a bound that runs past the deadline. Let-go steps are not
//! bounded by it.

use std::future::Future;
use std::io;
use std::process::ExitCode;
use std::time::Duration;

use charliebot_core::event_types::STOP_STEP_SLOW_EVENT;
use charliebot_core::fsutil::stop_background_syncs;
use charliebot_services::lifespan::{SLOW_STOP_STEP, STOP_BUDGET, bounded_by};
use nix::sys::signal::Signal;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};

/// Runs the server to its exit status and leaves the runtime running for the process exit to end. A drop would shut the
/// blocking pool down under a run follow that a worker thread still polls, and the follow would take the failed file
/// read for its run's failure and end the live agent.
pub fn block_on_to_exit(runtime: Runtime, server: impl Future<Output = ExitCode>) -> ExitCode {
  let status = runtime.block_on(server);
  std::mem::forget(runtime);
  status
}

/// How long in-flight HTTP requests get, once the listener has drained, before the server task is aborted.
pub const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// A stop signal with the deadline its stop must meet, taken when the signal arrived.
#[derive(Clone, Copy, Debug)]
pub struct StopRequest {
  pub signal: Signal,
  pub deadline: Instant,
}

impl StopRequest {
  /// The request for a signal that arrived now: its deadline is the stop budget from this instant.
  pub fn arrived(signal: Signal) -> Self {
    tracing::info!(signal = %signal, "server_stop_started");
    stop_background_syncs();
    Self { signal, deadline: Instant::now() + STOP_BUDGET }
  }
}

/// Waits for `listener_drained`, then drains the HTTP server for at most [`GRACEFUL_SHUTDOWN_TIMEOUT`], and never
/// past `deadline`. A drain still running then aborts the server task: dropping its handle would leave a waiting request
/// running.
pub async fn drain_http(
  server: &mut JoinHandle<io::Result<()>>,
  listener_drained: impl Future,
  deadline: Instant,
) {
  let drain_started = Instant::now();
  // An abort during the listener's drain would reset the requests it still reads.
  let _ = timeout_at(deadline, listener_drained).await;
  let drained = timeout_at(bounded_by(deadline, GRACEFUL_SHUTDOWN_TIMEOUT), &mut *server).await;
  match drained {
    Ok(Ok(Ok(()))) => {}
    Ok(Ok(Err(error))) => tracing::error!(error = %error, "server_failed"),
    Ok(Err(join_error)) => tracing::error!(error = %join_error, "server_failed"),
    Err(_elapsed) => {
      server.abort();
      tracing::warn!(
        timeout_s = GRACEFUL_SHUTDOWN_TIMEOUT.as_secs(),
        "graceful_shutdown_timeout_exceeded"
      );
    }
  }
  let drain = drain_started.elapsed();
  if drain > SLOW_STOP_STEP {
    tracing::warn!(step = "http_drain", elapsed_ms = drain.as_millis(), "{}", STOP_STEP_SLOW_EVENT);
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_services::hooks::{Phase, Service, ServiceContext};
  use charliebot_services::lifespan::{Lifespan, StartupOutcome};
  use charliebot_services::startup_timing::StartupClock;
  use charliebot_services::test_home::features_over;
  use charliebot_services::{HookError, RuntimeHooks};
  use futures_util::future::BoxFuture;
  use tokio::runtime::Builder;

  use super::*;

  /// A request that never finishes stands in for a waiting request. With paused time the drain ends exactly at the
  /// deadline, well before the graceful timeout, and aborts the server task so the request does not run on.
  #[tokio::test(start_paused = true)]
  async fn a_drain_stops_at_the_deadline_and_aborts_a_waiting_request() {
    let mut server = tokio::spawn(std::future::pending::<io::Result<()>>());
    let deadline = Instant::now() + Duration::from_millis(20);
    drain_http(&mut server, std::future::ready(()), deadline).await;
    assert_eq!(
      Instant::now(),
      deadline,
      "the drain ends at its deadline, not at the graceful timeout"
    );
    assert!(server.await.expect_err("the server task was aborted").is_cancelled());
  }

  /// A service whose stop never returns, so each stop of it takes its whole bound.
  struct StuckStop(&'static str);

  impl Service for StuckStop {
    fn name(&self) -> &'static str {
      self.0
    }

    fn phase(&self) -> Phase {
      Phase::Early
    }

    fn start<'a>(&'a self, _ctx: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
      Box::pin(async { Ok(()) })
    }

    fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
      Box::pin(std::future::pending::<anyhow::Result<()>>())
    }
  }

  fn stuck_package(registry: &mut RuntimeHooks) -> Result<(), HookError> {
    registry.service(Arc::new(StuckStop("stuck_one")))?;
    registry.service(Arc::new(StuckStop("stuck_two")))?;
    registry.service(Arc::new(StuckStop("stuck_three")))
  }

  /// The stop `run` takes on a signal, on paused time: a silent WebSocket holds the socket close to its bound, a request
  /// still waiting holds the HTTP drain to its bound, and three services each use their full stop bound. The parts
  /// share the one deadline taken at the signal, so the whole stop ends at that deadline.
  #[tokio::test(start_paused = true)]
  async fn a_silent_socket_a_waiting_request_and_stuck_services_end_within_one_stop_budget() {
    let home = tempfile::tempdir().expect("the synthetic home is created");
    let mut registry = RuntimeHooks::new();
    registry.install_package("features.stuck", stuck_package).expect("the test services register");
    let features = features_over(home.path(), Arc::new(registry));
    // A socket that never answers its close request holds the socket step until its bound.
    let _silent = features.store.register_socket();
    let clock = &mut StartupClock::new(std::time::Instant::now());
    let mut lifespan = match Lifespan::start(features, clock).await.expect("the lifespan starts") {
      StartupOutcome::Ready(lifespan) => lifespan,
      StartupOutcome::Stopped(_) => panic!("startup stopped without a stop signal"),
    };
    // A request that never finishes holds the server task that the drain waits on.
    let mut server = tokio::spawn(std::future::pending::<io::Result<()>>());

    let request = StopRequest::arrived(Signal::SIGTERM);
    lifespan.close_sockets(request.deadline).await;
    drain_http(&mut server, std::future::ready(()), request.deadline).await;
    let shutdown = lifespan.shutdown(request.deadline).await;

    assert_eq!(
      Instant::now(),
      request.deadline,
      "the socket, the drain and the services share one deadline"
    );
    assert!(shutdown.error.is_some(), "the stuck services are an error");
  }

  /// The server's exit leaves a task that a worker is still polling its blocking pool, which file reads run on.
  #[test]
  fn the_server_exit_keeps_the_blocking_pool_for_a_task_still_being_polled() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("raw.ndjson");
    std::fs::write(&file, "").unwrap();
    let runtime = Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let (entered, at_hold) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (report, read) = std::sync::mpsc::channel();
    runtime.spawn(async move {
      entered.send(()).unwrap();
      held.recv().unwrap();
      report.send(tokio::fs::read(file).await.map_err(|error| error.to_string())).unwrap();
    });
    at_hold.recv().unwrap();
    // A runtime drop would wait for the held poll, so the release comes from another thread.
    let releaser = std::thread::spawn(move || {
      std::thread::sleep(Duration::from_millis(20));
      release.send(()).unwrap();
    });
    block_on_to_exit(runtime, async { ExitCode::SUCCESS });
    releaser.join().unwrap();
    assert_eq!(read.recv_timeout(Duration::from_secs(30)).unwrap(), Ok(Vec::new()));
  }
}
