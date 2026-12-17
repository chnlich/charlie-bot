//! The types of the manager-run adapter: its state, the run continuation, the failover record, and the launch key.

use super::launch_types::LaunchSettlement;

use crate::dispatch::Dispatcher;
use crate::master_queue::MasterQueue;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::sequence::QuotaFailure;
use charliebot_store::run_records::RunRecord;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::fmt::{Display, Formatter};
#[cfg(feature = "test-hooks")]
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::completion::TaskCompletion;
use charliebot_agents::backend_pool::BackendPool;
use tokio::sync::watch::Sender;
use tokio::task::JoinHandle;

#[derive(Debug)]
pub(super) struct SequenceRunWithoutControllerError {
  pub(super) message: String,
}

impl Display for SequenceRunWithoutControllerError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(&self.message)
  }
}

impl Error for SequenceRunWithoutControllerError {}

pub(super) type LaunchKey = (String, String);

#[derive(Default)]
pub(crate) struct LaunchState {
  pub(super) inflight: HashSet<LaunchKey>,
  pub(super) settlements: HashMap<LaunchKey, Sender<Option<LaunchSettlement>>>,
  /// The task of each scheduled launch until it ends; the let-go step cancels the ones left.
  pub(super) tasks: HashMap<LaunchKey, JoinHandle<()>>,
  /// Whether each launch has recorded its spawned process, or ended before starting.
  pub(super) launch_starts: HashMap<LaunchKey, Sender<Option<bool>>>,
  /// Set when the let-go step begins: a launch scheduled after it starts no task.
  pub(super) let_go: bool,
  /// The queued runs the low-disk check held. The held-run pass revisits them; a restart empties the set, and the boot
  /// dispatch holds again the runs that still wait.
  pub(super) held: HashSet<LaunchKey>,
}

/// The end-landing retry's cadence: the first round runs at once and later rounds every interval, with no round limit.
pub const RUN_END_LANDING_RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// A recovered review run whose replay waits for readiness before its landing read.
pub(crate) struct DeferredLanding {
  pub(crate) session_id: String,
  pub(crate) run: RunRecord,
}

/// The process-local state of the recovery: the resume follows this process drives, the nodes that run an end-landing
/// retry, the nodes whose recorded failure is an upstream refusal, and the recovered review runs whose landing read
/// waits for readiness. The refused set is the boot marker's `refused_sessions`; every change writes it through to the
/// marker (`recovery.rs`).
#[derive(Default)]
pub(crate) struct RecoveryState {
  pub(crate) resume_follows: Mutex<HashSet<(String, String)>>,
  pub(crate) landing_retries: Mutex<HashSet<String>>,
  pub(crate) refused_nodes: Mutex<BTreeSet<String>>,
  pub(crate) deferred_landings: Mutex<Vec<DeferredLanding>>,
  #[cfg(feature = "test-hooks")]
  pub(crate) reconcile_node_calls: AtomicUsize,
  #[cfg(feature = "test-hooks")]
  pub(crate) landing_retry_interval: Mutex<Option<Duration>>,
  #[cfg(feature = "test-hooks")]
  pub(crate) injected_failures: Mutex<InjectedFailures>,
}

/// Test hook: the error text that a session's node pass and resume call fail with, and how many calls each session's
/// injected failure answered.
#[cfg(feature = "test-hooks")]
#[derive(Default)]
pub(crate) struct InjectedFailures {
  pub(crate) errors: HashMap<String, String>,
  pub(crate) hits: HashMap<String, usize>,
}

impl RecoveryState {
  /// The end-landing retry's interval: the production constant unless a test hook replaced it.
  pub(crate) fn landing_retry_interval(&self) -> Duration {
    #[cfg(feature = "test-hooks")]
    {
      let replaced = *self.landing_retry_interval.lock().expect("landing retry interval is not poisoned");
      if let Some(interval) = replaced {
        return interval;
      }
    }
    RUN_END_LANDING_RETRY_INTERVAL
  }
}

/// The stop-request id settling a never-launched run on a closed node. The launch path and the startup pass derive the
/// same id, so a run both settle carries one `run_stop_requested` fact.
pub fn closed_task_stop_request_id(run_id: &str) -> String {
  format!("closed-task:{run_id}")
}

/// The manager execution adapter for durable task runs.
#[derive(Clone)]
pub struct TaskExecutionAdapter {
  pub(crate) features: Arc<FeatureContext>,
  /// The process-wide backend pool that picks each unpinned run's member.
  pub(crate) pool: Arc<BackendPool>,
  /// The completion owner that closes, cancels and reopens the tasks the adapter runs.
  pub(crate) completion: Arc<TaskCompletion>,
  pub(crate) queue: Arc<MasterQueue>,
  pub(crate) dispatch: Arc<Dispatcher>,
  pub(crate) launches: Arc<Mutex<LaunchState>>,
  /// Serializes the ordered held-run pass through each candidate's process start.
  pub(super) held_run_pass: Arc<tokio::sync::Mutex<()>>,
  pub(crate) recovery: Arc<RecoveryState>,
  pub(super) quota_failures: Arc<Mutex<HashMap<LaunchKey, QuotaFailure>>>,
  /// The members a failover chain has left, keyed by the retry run the failover registered. A token shortage records no
  /// member out, so the chain carries the members its earlier runs left to the next switch.
  pub(super) failover_left: Arc<Mutex<HashMap<LaunchKey, Vec<String>>>>,
}

pub(super) struct RunContinuation {
  pub(super) previous: RunRecord,
  /// The native conversation the run resumes, or `None` when it starts fresh.
  pub(super) native_id: Option<String>,
  /// Why the run starts fresh, which its handoff note states. `None` exactly when `native_id` is set.
  pub(super) reset_reason: Option<String>,
}

/// What one failed run's quota failover did.
pub(super) enum Failover {
  /// The retry run was registered and launched on the next member.
  Moved,
  /// No member of the run's pool is selectable; the message lists every member.
  Exhausted(String),
  /// The session is bound to one model, so no pool serves the run: the run ends failed after the model is recorded out.
  NoMember,
}

/// What a completed work run's review dispatch could do.
pub(crate) enum ReviewSpawnOutcome {
  Pending(String),
  NotEligible,
  NoReviewer(String),
}
