//! The trigger types, constants and helpers that the manager and its submodules share.

use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::path::PathBuf;
use std::process::ExitStatus;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::Duration;

use charliebot_compat::extract;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::trigger_files::{GithubRef, PendingTrigger, WatchTarget};
use charliebot_tasks::dispatch::Dispatcher;
use charliebot_tasks::task_runtime::TaskRuntime;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use super::github_state::GithubWatches;
use super::renewal_record::RenewalState;
use crate::end_record::{EndSource, PidProbeRead, RemoteTargetEnd, SacctProbePrefix};
use crate::held_session::HeldSessions;
use crate::trigger_index::TriggerIndexRow;

/// The maximum number of pending triggers for one session.
pub const MAX_PENDING_TRIGGERS: usize = 5;

pub(super) const REMOTE_PROBE_INTERVALS: [u64; 6] = [10, 20, 40, 80, 160, 320];
pub(super) const REMOTE_PROBE_PLATEAU_SECONDS: u64 = 600;
pub(super) const REMOTE_PROBE_NOISE_MAX_SECONDS: u64 = 10;
pub(super) const SACCT_POLL_INTERVAL_SECONDS: u64 = 30;
pub(super) const REMOTE_SACCT_UNREACHABLE_GRACE_SECONDS: u64 = 900;
pub(super) const DORMANCY_CHECK_SECONDS: u64 = 60;
pub(super) const SSH_OVERALL_TIMEOUT_SECONDS: u64 = 60;

/// The answer one remote `kill -0` probe gives about a watched pid.
///
/// The probe script echoes [`PROBE_ALIVE_WORD`] or [`PROBE_DEAD_WORD`]. A probe that could not start, or whose output
/// names neither word, answers `Error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProbeStatus {
  Alive,
  Dead,
  Error,
}

/// The word the remote `kill -0` script echoes while the pid lives.
pub(super) const PROBE_ALIVE_WORD: &str = "ALIVE";
/// The word the remote `kill -0` script echoes once the pid is gone.
pub(super) const PROBE_DEAD_WORD: &str = "DEAD";
/// The report word for a probe that gave no answer.
pub(super) const PROBE_ERROR_WORD: &str = "ERROR";

impl Display for ProbeStatus {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    f.write_str(match self {
      Self::Alive => PROBE_ALIVE_WORD,
      Self::Dead => PROBE_DEAD_WORD,
      Self::Error => PROBE_ERROR_WORD,
    })
  }
}

/// Why the trigger code starts one remote ssh process. The `remote_ssh_started` log line carries it, so counting a
/// wake's ssh processes across restarts reads one row per process.
#[derive(Clone, Copy, Debug)]
pub(super) enum SshPurpose {
  /// The verify-on-create probe that guards a registration.
  Verify,
  /// One interval probe of a pending watch.
  Probe,
  /// The liveness check that decides whether a watch past its check interval is renewed.
  Check,
  /// The ssh that reads a finished `--cmd` target's exit file back.
  Readback,
  /// The ssh that ends a cancelled trigger's `--cmd` process group after its identity check.
  End,
}

impl Display for SshPurpose {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    f.write_str(match self {
      Self::Verify => "verify",
      Self::Probe => "probe",
      Self::Check => "check",
      Self::Readback => "readback",
      Self::End => "end",
    })
  }
}

/// The end recorder one verify-on-create ssh starts for a pid-only target, with the trigger's max wait as its
/// bound.
pub(super) struct RecorderStart<'a> {
  pub(super) trigger_id: &'a str,
  pub(super) max_wait_seconds: i64,
}

/// What one remote pid probe answered, with the end-file and date lines the end readback reads.
pub(super) struct PidProbeOutcome {
  pub(super) status: ProbeStatus,
  pub(super) raw: String,
  pub(super) read: PidProbeRead,
  /// The probe ssh's local midpoint, in server-clock epoch ns.
  pub(super) local_mid_ns: Option<i128>,
}

impl PidProbeOutcome {
  pub(super) fn error(raw: String) -> Self {
    PidProbeOutcome {
      status: ProbeStatus::Error,
      raw,
      read: PidProbeRead { now_ns: None, end_ns: None },
      local_mid_ns: None,
    }
  }
}

/// One remote ssh process the trigger code ran, with the local midpoint its offset math needs.
pub(super) struct SshRun {
  pub(super) result: Result<ProbeOutput, String>,
  pub(super) local_mid_ns: Option<i128>,
}

#[cfg(test)]
pub(super) static PROGRAM_SEARCHES: AtomicUsize = AtomicUsize::new(0);
/// The SLURM watch target's job-number field name. The `session trigger` command reads and writes it through this
/// constant, and the SLURM target's serde field must carry the same name.
pub const JOB_ID_FIELD: &str = "job_id";

/// The session trigger body field that lists the targets a trigger watches. The `session trigger` command writes it
/// through this constant, and the schedule request's serde field must carry the same name.
pub const WATCH_TARGETS_FIELD: &str = "watch_targets";

/// The session trigger body field that holds the wait before the wake fires. The `session trigger` command writes it
/// through this constant, and the schedule request's serde field must carry the same name.
pub const DELAY_SECONDS_FIELD: &str = "delay_seconds";

/// The response field of a registered trigger that holds the new trigger's id. The create route writes it, and the
/// `session trigger` command reads it into its output and its launch record, so neither crate spells the name on its
/// own.
pub const TRIGGER_ID_FIELD: &str = "trigger_id";

/// The longest `message` a scheduled-trigger registration accepts, counted in characters. The `session trigger`
/// command checks `--message` against the same limit, so neither crate spells it on its own.
pub const MAX_TRIGGER_MESSAGE_CHARS: usize = 200;

pub(super) const SLURM_ACTIVE_STATES: [&str; 7] =
  ["PENDING", "RUNNING", "CONFIGURING", "COMPLETING", "REQUEUED", "RESIZING", "SUSPENDED"];

/// The Slurm states a held job can report while it waits: a held job stays PENDING, and a job whose launch failed is
/// requeued and then held. The reason decides the hold. These states keep a held reason on a running job from firing.
pub(super) const SLURM_HELD_STATES: [&str; 2] = ["PENDING", "REQUEUED"];

/// The line between the sacct rows and the squeue rows of one probe's output. The remote ssh runs both queries so one
/// probe measures the state and the pending reason, and the marker tells the parser where one ends and the other
/// begins.
pub(super) const SQUEUE_SECTION_MARKER: &str = "@@charliebot-squeue@@";

/// The line squeue's exit status follows its rows on, so a failed reason query is loud instead of looking like a job
/// with no reason. Its one tolerated code is 1: `squeue -j` answers it for a job id the controller no longer holds.
pub(super) const SQUEUE_STATUS_PREFIX: &str = "@@charliebot-squeue-exit ";
pub(super) const SQUEUE_STATUS_SUFFIX: &str = "@@";

/// The status `squeue -j` answers for a job id the controller no longer knows. A terminal job's row still comes from
/// sacct, so that status alone never hides a finished job.
pub(super) const SQUEUE_UNKNOWN_JOB_EXIT: i32 = 1;

/// Whether one pending reason is Slurm's hold: a user, admin or system hold carries a `JobHeld` reason, and a job
/// whose launch failed is requeued and held under `JobLaunchFailure`. Every other pending reason waits for the
/// scheduler to start the job.
pub(super) fn is_slurm_hold_reason(reason: &str) -> bool {
  reason.starts_with("JobHeld") || reason == "JobLaunchFailure"
}

/// The request body for `POST /api/internal/schedule-trigger`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleTriggerRequest {
  /// The session that receives the scheduled input.
  pub session_id: String,
  /// Seconds from registration until the deadline.
  pub delay_seconds: i64,
  /// The short wake label.
  #[serde(deserialize_with = "extract::max_chars::<MAX_TRIGGER_MESSAGE_CHARS, _>")]
  pub message: String,
  /// Targets that must all finish before the trigger fires.
  #[serde(default)]
  pub watch_targets: Option<Vec<WatchTarget>>,
  /// The delegate request body to start when the watched commands exit 0, for `delegate --when`.
  #[serde(default)]
  pub delegate: Option<Value>,
}

/// A trigger creation refusal, with the status the schedule route answers for it.
#[derive(Debug)]
pub enum TriggerCreateError {
  /// A verify-on-create check — a local, remote PID, SLURM job or login row — refused the request.
  Verify(String),
  /// The target task is dormant.
  Archived(String),
  /// The session already has the maximum number of pending triggers.
  PendingLimit(String),
  /// A runtime prerequisite such as pidfd or local `sacct` is unavailable.
  Runtime(String),
  /// A filesystem, store, or serialization operation failed.
  Failure(anyhow::Error),
}

impl Display for TriggerCreateError {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Verify(message)
      | Self::Archived(message)
      | Self::PendingLimit(message)
      | Self::Runtime(message) => f.write_str(message),
      Self::Failure(error) => write!(f, "{error:#}"),
    }
  }
}

impl std::error::Error for TriggerCreateError {}

/// The runtime that persists, recovers, waits for, and fires triggers.
pub struct TriggerManager {
  pub(super) features: Arc<FeatureContext>,
  /// The dispatcher a task-tree trigger admits its message through.
  pub(super) dispatcher: Arc<Dispatcher>,
  pub(super) tasks: StdMutex<HashMap<String, JoinHandle<()>>>,
  pub(super) create_locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
  pub(super) probe_programs: ProbePrograms,
  pub(super) ssh_control_dir: Option<PathBuf>,
  pub(super) timing: Timing,
  pub(super) held: HeldSessions,
  /// The check interval of the watches, and the lock every trigger-file write holds.
  pub(super) renewal: RenewalState,
  /// The GitHub reader of the `github_tests` watches, and what each one last read.
  pub(super) github: GithubWatches,
  /// The task objects that start a stored delegation, bound once at boot.
  pub(super) delegate_runtime: OnceLock<Weak<TaskRuntime>>,
}

#[derive(Clone)]
pub(super) struct ProbePrograms {
  pub(super) ssh: String,
  pub(super) sacct: String,
}

#[derive(Clone)]
pub(super) struct Timing {
  pub(super) remote_intervals: Vec<Duration>,
  pub(super) remote_plateau: Duration,
  pub(super) sacct_interval: Duration,
  pub(super) remote_sacct_grace: Duration,
  pub(super) dormancy_interval: Duration,
  pub(super) noise_max_seconds: u64,
  /// The interval between cached login-row reads of a `login` watch.
  pub(super) login_poll: Duration,
}

/// Why a trigger's wait ended. Every watched target finished, a `--cmd` watch ended without exit 0, a watched Slurm
/// job is held and will not start on its own, or the deadline came first.
///
/// `Display` writes the words that `fire_reason` carries in the trigger file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WaitReason {
  Completed,
  WatchFailed,
  Held,
  Timeout,
}

impl Display for WaitReason {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    f.write_str(match self {
      Self::Completed => "completed",
      Self::WatchFailed => "watch failed",
      Self::Held => "held",
      Self::Timeout => "timeout",
    })
  }
}

pub(super) struct WaitOutcome {
  pub(super) reason: WaitReason,
  pub(super) finished: Vec<String>,
  /// The watched Slurm jobs Slurm reports as held, with the state and reason it reports.
  pub(super) held: Vec<String>,
  pub(super) still_alive: Vec<String>,
  /// One entry per remote target the server saw gone during the wait.
  pub(super) remote_ends: Vec<RemoteTargetEnd>,
}

/// One Slurm wait group's answer: what it settled, what it still waits on, the held jobs that end the wait, and the
/// remote ends it recorded. It also names whether a settled `--cmd` target ended without exit 0.
pub(super) struct WaitGroupOutcome {
  pub(super) finished: Vec<String>,
  pub(super) still_alive: Vec<String>,
  pub(super) held: Vec<String>,
  pub(super) remote_ends: Vec<RemoteTargetEnd>,
  /// The still-alive targets a renewed leg can watch, one per label. A group that stopped watching leaves it empty.
  pub(super) renewable: Vec<WatchTarget>,
  pub(super) watch_failed: bool,
}

/// One leg's outcome, with the targets a renewal would keep watching and whether a `--cmd` target that settled in
/// the leg failed its watch.
pub(super) struct LegOutcome {
  pub(super) outcome: WaitOutcome,
  pub(super) renewable: Vec<WatchTarget>,
  pub(super) watch_failed: bool,
}

/// One watched target that finished: its label, and whether that end failed the watch.
pub(super) struct Finish {
  pub(super) label: String,
  pub(super) failed: bool,
}

/// Whether a finished target failed its watch. Only a `--cmd` target (one with an exit file) can fail: its command must
/// exit 0, and an unreadable exit code counts as a failure. A pid-only target's end is its completion.
pub(super) fn failed_watch_end(exit_file: Option<&str>, code: Option<&str>) -> bool {
  exit_file.is_some() && code != Some("0")
}

/// One Slurm probe's answer. It carries the sacct rows and squeue pending reasons the fire decision reads, plus the
/// clock and zone lines that convert a terminal row's `End` column. It also carries the readback ssh's local
/// midpoint.
pub(super) struct SacctReading {
  pub(super) states: HashMap<i64, SlurmRow>,
  pub(super) reasons: HashMap<i64, String>,
  pub(super) error: Option<String>,
  pub(super) prefix: SacctProbePrefix,
  pub(super) local_mid_ns: Option<i128>,
}

impl SacctReading {
  pub(super) fn error(error: String) -> Self {
    SacctReading {
      states: HashMap::new(),
      reasons: HashMap::new(),
      error: Some(error),
      prefix: SacctProbePrefix { now_ns: None, zone_seconds: None },
      local_mid_ns: None,
    }
  }

  /// The hold reason of one job whose state still waits: set when Slurm reports the job in a held state with a hold
  /// reason. An ordinary pending job has a reason like `Priority` and answers `None`.
  pub(super) fn held_reason(&self, job_id: i64, state_key: &str) -> Option<&str> {
    let reason = self.reasons.get(&job_id)?;
    (SLURM_HELD_STATES.contains(&state_key) && is_slurm_hold_reason(reason))
      .then_some(reason.as_str())
  }
}

/// One sacct row: the state and exit code the fire decision reads, and the `End` column the end readback reads.
#[derive(Debug)]
pub(super) struct SlurmRow {
  pub(super) state: String,
  pub(super) exit_code: String,
  pub(super) end_raw: Option<String>,
}

/// The remote-end fields one `trigger_fired` line of a remote-target trigger gains. `end` is set when at least one
/// remote target recorded an end. `seen_gone_at` is set when the server saw any remote target gone.
pub(super) struct FireLog {
  pub(super) seen_gone_at: Option<OffsetDateTime>,
  pub(super) end: Option<EndFields>,
  pub(super) recovered: bool,
  pub(super) wait_s: f64,
}

/// The end-derived fields: they appear on the `trigger_fired` line only when an end was recorded.
pub(super) struct EndFields {
  pub(super) end_at: OffsetDateTime,
  pub(super) source: EndSource,
  pub(super) lag_ms: i64,
  pub(super) clock_offset_ms: i64,
}

pub(super) enum WaitGroup {
  Local(Vec<LocalPid>),
  Remote(Vec<RemotePid>),
  Slurm(Vec<SlurmJob>),
  Login(Vec<LoginWatch>),
  GithubTests(Vec<GithubWatch>),
}

/// One watched pull request or commit.
#[derive(Clone, Debug)]
pub(super) struct GithubWatch {
  pub(super) repo: String,
  pub(super) at: GithubRef,
}

/// One watched `host_auth.browser_logins` row.
#[derive(Clone, Debug)]
pub(super) struct LoginWatch {
  /// The row's `name`.
  pub(super) name: String,
}

/// One watched process on the server host.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LocalPid {
  /// The discriminator value.
  pub kind: String,
  /// The process id.
  pub pid: i64,
  /// The wrapper's exit-code file, when the process came from `--cmd`.
  pub exit_file: Option<String>,
  /// The wrapper's log path, when the process came from `--cmd`.
  pub log: Option<String>,
  /// The process's start tick, when the process came from `--cmd`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub pid_start: Option<String>,
}

/// One watched process on a remote host.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RemotePid {
  /// The discriminator value.
  pub kind: String,
  /// The SSH host.
  pub host: String,
  /// The process id.
  pub pid: i64,
  /// The wrapper's remote exit-code file, when the process came from `--cmd`.
  pub exit_file: Option<String>,
  /// The wrapper's log path, when the process came from `--cmd`.
  pub log: Option<String>,
  /// The remote process's start tick, when the process came from `--cmd`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub pid_start: Option<String>,
}

/// One watched SLURM job.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SlurmJob {
  /// The discriminator value.
  pub kind: String,
  /// The SSH host, or `None` for the server host.
  pub host: Option<String>,
  /// The SLURM job id.
  pub job_id: i64,
}

#[derive(Debug)]
pub(super) struct ProbeOutput {
  pub(super) stdout: Vec<u8>,
  pub(super) stderr: Vec<u8>,
  pub(super) status: ExitStatus,
}

/// One Slurm probe's parsed answer: the sacct row of each job and the squeue pending reason of each job.
#[derive(Debug)]
pub(super) struct SlurmProbe {
  pub(super) states: HashMap<i64, SlurmRow>,
  pub(super) reasons: HashMap<i64, String>,
}

/// The per-session trigger-recovery time over which the boot logs. A boot slower than it names the session whose
/// trigger files it waited on, without growing the log on a healthy one.
pub(super) const SLOW_TRIGGER_RECOVERY_MS: u64 = 1000;

/// One session's trigger files, each with its load result, in the stat walk's order.
pub(super) struct SessionTriggers {
  pub(super) dir: PathBuf,
  pub(super) triggers: Vec<(PathBuf, anyhow::Result<PendingTrigger>)>,
  /// The non-pending files this session's walk proved, for the next boot's index.
  pub(super) index_rows: Vec<TriggerIndexRow>,
  pub(super) read_time: Duration,
  /// Why the session's pending triggers are withheld from `triggers`; it fails the walk.
  pub(super) withheld: Option<anyhow::Error>,
}

/// The sessions [`read_session_triggers`] read, the rows they proved, and how the walk ended: an error ends it at the
/// session it names.
pub(super) struct TriggerWalk {
  pub(super) sessions: Vec<SessionTriggers>,
  pub(super) index_rows: Vec<TriggerIndexRow>,
  pub(super) end: anyhow::Result<()>,
}

/// The route path that the `session trigger` command posts to. The router and `ROUTE_PATTERNS` use it, and so does the
/// CLI.
pub const SCHEDULE_TRIGGER_PATH: &str = "/api/internal/schedule-trigger";

/// The route path that `session trigger cancel` posts to, with the session and trigger ids in its two parameters.
pub const CANCEL_TRIGGER_PATH: &str = "/api/internal/triggers/{session_id}/{trigger_id}/cancel";

/// The route patterns `routes` mounts. The registry's trailing-slash redirect matches a path against them.
pub const ROUTE_PATTERNS: &[&str] = &[SCHEDULE_TRIGGER_PATH, CANCEL_TRIGGER_PATH];

pub(super) fn remaining_until(deadline: UtcDateTime) -> Duration {
  let remaining = deadline.into_inner() - OffsetDateTime::now_utc();
  let nanos = remaining.whole_nanoseconds().max(0).min(u64::MAX as i128) as u64;
  Duration::from_nanos(nanos)
}
