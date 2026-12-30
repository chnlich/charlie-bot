//! The types of the manager-run adapter: its state, the run continuation, the failover record, and the launch key.

use super::disk::FreeDiskProbe;
use super::launch_types::LaunchSettlement;

use crate::dispatch::Dispatcher;
use crate::master_queue::MasterQueue;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::sequence::QuotaFailure;
#[cfg(feature = "test-hooks")]
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::RunRecord;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::sync::atomic::AtomicBool;
#[cfg(feature = "test-hooks")]
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::completion::TaskCompletion;
use charliebot_agents::backend_pool::BackendPool;
use tokio::sync::Notify;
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
  /// Set when the let-go step begins: a launch scheduled after it starts no task.
  pub(super) let_go: bool,
  /// The queued runs that a launch held, each with whether a sequence awaits its settlement. The held-run pass
  /// revisits them; a restart empties the map, and the boot sweep holds again the runs that still wait.
  pub(super) held: HashMap<LaunchKey, bool>,
  /// The held runs whose dispatch the held pass left running after its bounded wait. Each keeps its disk reserve, and no
  /// pass dispatches it again, until the dispatch returns.
  pub(super) dispatching: HashSet<LaunchKey>,
  /// The held runs the held pass started, from the start until each one's process spawns or its launch ends without one.
  /// Each visit counts them as unseen starts, and each one's own admission is skipped, because the pass admitted it.
  pub(super) pass_starts: HashSet<LaunchKey>,
  /// The launches that an unreadable prompt document refused, per run, counted in this process. A run that leaves the
  /// queue drops its count, as `end_held` and a launch that reads its prompts do.
  pub(super) prompt_refusals: HashMap<LaunchKey, u32>,
  /// The runs whose end is open, with the count of open ends of each. An end is open from its start until its
  /// outside-stop decision, so a driver that awaits the run's terminal fact also waits for the continuation.
  pub(super) ends_open: HashMap<LaunchKey, usize>,
  /// Test hook: the gates that hold a run's end at a point of its end, keyed by run id and point.
  #[cfg(feature = "test-hooks")]
  pub(super) end_gates: HashMap<(String, RunEndPoint), Arc<RunEndGate>>,
}

/// Test hook (feature `test-hooks`): the points of a run's end that a gate can hold. `BeforeFinish`
/// lies between the process end and the finish; `AfterFinish` lies between the finish and the
/// outside-stop decision. `ReplayBeforeFacts` holds no end: it holds a session's follow-up replay
/// before the replay reads its facts.
#[cfg(feature = "test-hooks")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RunEndPoint {
  BeforeFinish,
  AfterFinish,
  ReplayBeforeFacts,
}

/// Test hook (feature `test-hooks`): holds a run's end at a point (see `RunEndPoint`), so a test
/// can record a stop fact inside that window. `reached` is signalled when the end arrives at the
/// gate; `released` lets it go on.
#[cfg(feature = "test-hooks")]
#[derive(Default)]
pub struct RunEndGate {
  pub reached: Notify,
  pub released: Notify,
}

/// The end-landing retry's cadence: the first round runs at once and later rounds every interval, with no round limit.
pub const RUN_END_LANDING_RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// How long the held-run pass waits for one held run's dispatch to return before it moves on to the next run.
pub(crate) const HELD_DISPATCH_WAIT: Duration = Duration::from_secs(5);

/// A recovered review run whose replay waits for readiness before its landing read.
pub(crate) struct DeferredLanding {
  pub(crate) session_id: String,
  pub(crate) run: RunRecord,
}

/// The process-local state of the recovery: the resume follows this process drives, the nodes that run an end-landing
/// retry, the nodes whose last pass failed, the nodes whose recorded failure is an upstream refusal, and the recovered review runs whose landing read
/// waits for readiness and for the boot pass's launches. The refused set is the boot marker's `refused_sessions`; every
/// change writes it through to the marker (`recovery.rs`).
#[derive(Default)]
pub(crate) struct RecoveryState {
  pub(crate) resume_follows: Mutex<HashSet<(String, String)>>,
  pub(crate) landing_retries: Mutex<HashSet<String>>,
  /// The boot marker's `failed_sessions` of this process: a pass failed and no retry has succeeded since.
  pub(crate) failed_nodes: Mutex<BTreeSet<String>>,
  pub(crate) refused_nodes: Mutex<BTreeSet<String>>,
  pub(crate) deferred_landings: Mutex<Vec<DeferredLanding>>,
  /// Set from the boot pass's hand-off to its launches until the launches end. The launches run after the port, when
  /// the server is already ready, so readiness alone does not hold a landing read back from them.
  pub(crate) launch_pass_open: AtomicBool,
  #[cfg(feature = "test-hooks")]
  pub(crate) reconcile_node_calls: AtomicUsize,
  #[cfg(feature = "test-hooks")]
  pub(crate) landing_retry_interval: Mutex<Option<Duration>>,
  #[cfg(feature = "test-hooks")]
  pub(crate) held_dispatch_wait: Mutex<Option<Duration>>,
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
      let replaced =
        *self.landing_retry_interval.lock().expect("landing retry interval is not poisoned");
      if let Some(interval) = replaced {
        return interval;
      }
    }
    RUN_END_LANDING_RETRY_INTERVAL
  }

  /// The bound one held-run pass puts on a held run's dispatch: the production constant unless a test hook replaced it.
  pub(crate) fn held_dispatch_wait(&self) -> Duration {
    #[cfg(feature = "test-hooks")]
    {
      let replaced = *self.held_dispatch_wait.lock().expect("held dispatch wait is not poisoned");
      if let Some(wait) = replaced {
        return wait;
      }
    }
    HELD_DISPATCH_WAIT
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
  /// Held by each held-run pass and each new launch that joins the queue, so two of them never admit against the same
  /// free space.
  pub(super) held_run_pass: Arc<tokio::sync::Mutex<()>>,
  pub(crate) recovery: Arc<RecoveryState>,
  pub(super) quota_failures: Arc<Mutex<HashMap<LaunchKey, QuotaFailure>>>,
  /// The members a failover chain has left, keyed by the retry run the failover registered. A token shortage records no
  /// member out, so the chain carries the members its earlier runs left to the next switch.
  pub(super) failover_left: Arc<Mutex<HashMap<LaunchKey, Vec<String>>>>,
  /// The armed timer of each session that waits for quota.
  pub(super) quota_waits: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
  /// Wakes the quota timers when a test moves their clock.
  pub(super) quota_wake: Arc<Notify>,
  /// Test hook: the clock the quota routing reads in place of the wall clock.
  #[cfg(feature = "test-hooks")]
  pub(super) quota_clock: Arc<Mutex<Option<UtcDateTime>>>,
  /// The free GiB the headroom check reads for a path: the filesystem, unless the adapter was built with another
  /// reading.
  pub(super) free_disk: FreeDiskProbe,
}

pub(super) struct RunContinuation {
  pub(super) previous: RunRecord,
  /// The native conversation the run resumes, or `None` when it starts fresh.
  pub(super) native_id: Option<String>,
  /// Why the run starts fresh, which its handoff note states. `None` exactly when `native_id` is set.
  pub(super) reset_reason: Option<String>,
  /// Whether the previous run's prompt snapshot is gone, so the run's resume is dropped and recorded in the chat.
  pub(super) snapshot_missing: bool,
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
