//! A spawn that its caller drops after the process started, and before the caller took it, leaves no process.

use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::task::{Context, Wake, Waker};
use std::time::{Duration, Instant};

use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::identity;
use charliebot_agents::transport::kill::kill_process_group;
use charliebot_agents::transport::spawn::{SpawnSpec, spawn_one_shot};
use nix::sys::signal::Signal;
use tokio::runtime::Builder;

/// Wakes a test thread when the awaited spawn step has its outcome ready.
struct OutcomeReady(Sender<()>);

impl Wake for OutcomeReady {
  fn wake(self: Arc<Self>) {
    // The test may have stopped listening; there is nobody to tell then.
    let _ = self.0.send(());
  }
}

/// Starts a spawn, lets the process start and its outcome arrive, and drops the spawn before it reads that outcome.
/// Returns the pid of that process.
fn drop_a_spawn_after_its_process_started(pdeathsig: Option<Signal>) -> u32 {
  let root = tempfile::tempdir().unwrap();
  let script = "echo $$ >pid.tmp; /bin/mv pid.tmp pid; exec /bin/sleep 30";
  let command = SpawnSpec::new(
    "/bin/sh",
    vec!["-c".into(), script.into()],
    Some(root.path().to_path_buf()),
    HashMap::new(),
    None,
    SessionCgroupConfig::disabled(),
  );
  let runtime = Builder::new_current_thread().enable_all().max_blocking_threads(1).build().unwrap();
  runtime.block_on(async {
    // Holds the only blocking thread, so that a spawn on the blocking pool cannot finish within its first poll.
    let (release, held) = mpsc::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || held.recv());
    let (ready, outcome_ready) = mpsc::channel();
    let waker = Waker::from(Arc::new(OutcomeReady(ready)));
    let mut spawn = Box::pin(spawn_one_shot(&command, pdeathsig));
    assert!(spawn.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
    release.send(()).unwrap();
    holder.await.unwrap().unwrap();
    outcome_ready.recv_timeout(Duration::from_secs(30)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let pid = loop {
      if let Ok(text) = fs::read_to_string(root.path().join("pid")) {
        break text.trim().parse::<u32>().unwrap();
      }
      assert!(Instant::now() < deadline, "the process did not start");
      std::thread::sleep(Duration::from_millis(1));
    };
    drop(spawn);
    pid
  })
}

#[test]
#[ignore = "integration"]
fn a_dropped_spawn_leaves_no_process() {
  for pdeathsig in [None, Some(Signal::SIGKILL)] {
    let pid = drop_a_spawn_after_its_process_started(pdeathsig);
    // A process that ran on or was never reaped still has its stat file.
    let left = identity::read_pid_stat(pid).is_some();
    if left {
      kill_process_group(pid, Signal::SIGKILL);
    }
    assert!(!left, "{pdeathsig:?}: process {pid} is still there");
  }
}
