//! Contracts the hook kinds share: the backend and launch types, the serve and usage-resolver types, the reader types
//! for host logins and scheduled rounds, and the home-card and prompt-source types.

use crate::child_env::Env;
use crate::hooks::RuntimeHooks;
use crate::member_failure::MemberFailure;
use crate::midturn_delivery::{DeliveryState, ExitedProbe};
use crate::output_keys::KeyRecorder;
use crate::route_claims::RouteClaims;
use axum::extract::ws::WebSocketUpgrade;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::hot_reload::HotReload;
use charliebot_store::Store;
use charliebot_store::metadata::{SessionMetadata, TaskSpec, UtcDateTime};
use charliebot_store::run_records::RunKind;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};
use serde_yaml::Mapping;
use std::any::Any;
use std::ffi::OsString;
use std::fmt::{self, Display, Formatter};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use time::OffsetDateTime;
use tokio::io::AsyncWrite;
use tokio::sync::RwLock;
use tokio::sync::watch::Receiver;

/// A hook refused: a second entry for a single-entry hook, a duplicate name, or a backend type that a type already
/// serves. The static wiring in `app/wiring` names the hook that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookError(pub String);

impl Display for HookError {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    f.write_str(&self.0)
  }
}

impl std::error::Error for HookError {}

/// The entries of one named hook kind, in the order the wiring registers them. A name is unique within its kind.
pub(crate) struct HookTable<T> {
  /// The hook kind as an error message names it.
  pub(crate) kind: &'static str,
  pub(crate) entries: Vec<(&'static str, T)>,
}

impl<T> HookTable<T> {
  pub(crate) fn new(kind: &'static str) -> HookTable<T> {
    HookTable { kind, entries: Vec::new() }
  }

  /// The addition of an entry; a name that another entry of this kind holds fails.
  pub(crate) fn insert(&mut self, key: &'static str, value: T) -> Result<(), HookError> {
    if self.entries.iter().any(|(existing, _)| *existing == key) {
      return Err(HookError(format!("{} {key:?} is already registered", self.kind)));
    }
    self.entries.push((key, value));
    Ok(())
  }

  /// The addition of the one entry this kind allows; a second one fails.
  pub(crate) fn insert_single(&mut self, key: &'static str, value: T) -> Result<(), HookError> {
    if !self.entries.is_empty() {
      return Err(HookError(format!("the {} is already registered", self.kind)));
    }
    self.insert(key, value)
  }

  pub(crate) fn get(&self, key: &str) -> Option<&T> {
    self.entries.iter().find(|(existing, _)| *existing == key).map(|(_, value)| value)
  }

  /// Every value with its name, in registration order.
  pub(crate) fn pairs(&self) -> impl Iterator<Item = (&'static str, &T)> {
    self.entries.iter().map(|(key, value)| (*key, value))
  }

  pub(crate) fn values(&self) -> impl Iterator<Item = &T> {
    self.entries.iter().map(|(_, value)| value)
  }
}

/// How a backend type resumes its conversation: a CLI flag, the backend's own session id in its constructor, or no way
/// to resume at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeStyle {
  CliFlag,
  NativeId,
  Unsupported,
}

/// How a backend type's review runs read an image, and which record format shows the read. The reviewer selection
/// offers a review only to a type that reads images, and the screenshot check reads the record in the named format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewImageReads {
  /// The type's review runs cannot read an image.
  None,
  /// The review runs read images with the `Read` tool. The raw event stream records each read as a `tool_use` named
  /// `Read`, answered by a `tool_result` of the same id. `per_option` is true when the option's
  /// `enable_review_image_reads` key can deny the reads; a type without that key always reads.
  ReadTool { per_option: bool },
  /// The review runs view images with `view_image`. The Codex session file of the run's thread records each view as
  /// an `ImageView` item, and the backend type that writes that file supplies its reader.
  ViewImage(ViewImageReader),
}

/// The reader of the image paths that one review run viewed. It takes the Codex home that holds the run's session file
/// and the run's raw event record.
#[derive(Clone, Copy, Debug)]
pub struct ViewImageReader(
  pub fn(codex_home: &Path, record: &Path) -> anyhow::Result<Vec<PathBuf>>,
);

impl PartialEq for ViewImageReader {
  fn eq(&self, other: &Self) -> bool {
    std::ptr::fn_addr_eq(self.0, other.0)
  }
}

impl Eq for ViewImageReader {}

/// The behaviors that runtime code reads by backend type (`backend_type_registration.BackendTraits`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackendTraits {
  pub resume: ResumeStyle,
  /// How the type's review runs read images. See [`ReviewImageReads`].
  pub review_image_reads: ReviewImageReads,
  /// True when a restarted server can follow the process of an interrupted run.
  pub restart_reattach: bool,
  /// True when the runtime chooses the session id of a task run before the process starts.
  pub preassigned_session_id: bool,
  /// The id prefix that names the type's family of backend ids; `None` when the type has no family.
  pub family_prefix: Option<&'static str>,
  /// True when the backend runs a `/compact` chat message as a manual compaction.
  pub manual_compact: bool,
  /// The compact button's title on a backend without manual compaction; `None` takes the page's generic title.
  pub compact_hint: Option<&'static str>,
  /// True when a resumed manager conversation receives the instruction text of the launch that resumes it. A type
  /// whose resumed conversation holds the text of its first launch sets this false, and a manager turn whose
  /// instruction text changed then starts a fresh conversation on that type.
  pub resume_reloads_instructions: bool,
  /// True when a resumed worker conversation receives the instruction text of the launch that resumes it. A worker's
  /// launch can carry the text over another channel than a manager's, so it is declared apart. A worker follow-up whose
  /// instruction text changed starts a fresh conversation on a type that sets this false.
  pub worker_resume_reloads_instructions: bool,
}

/// Validates one `backends.options[]` entry's type-specific keys.
pub type OptionModel = fn(&Mapping) -> Result<(), String>;

/// Edits one agent child process's environment in place (`backend_lifecycle_registration.register_child_env`).
pub type ChildEnvFn = fn(&mut Env);

/// The registry file of a session directory: the file a [`PlanRegistryFn`] reads.
pub const PLAN_REGISTRY_FILE: &str = "plans.json";

/// The reader of one session directory's plan registry: the `plans` list of its `plans.json`, or `None` when it
/// has none.
pub type PlanRegistryFn = fn(&Path) -> anyhow::Result<Option<Vec<Value>>>;

/// The open work a session's stored web status lists. A session with no stored status lists none.
pub struct StatusHolds {
  /// Whether the Waiting on you list holds an item, whatever its kind.
  pub waiting: bool,
  /// The texts of the Remaining items.
  pub remaining: Vec<String>,
}

/// The open work of the session's stored web status. An unreadable stored status is an error that names the session.
pub type StatusHoldsFn = fn(&SessionMetadata) -> anyhow::Result<StatusHolds>;

/// The reader of one session's `/plans` answer: a `{"plans": [...], "errors": [...]}` body.
/// `read` takes the session directory and the session id. `files` names the session-directory
/// files the answer reads, so a bootstrap memo moves when one of them changes.
#[derive(Clone, Copy)]
pub struct PlanAnswer {
  pub read: fn(&Path, &str) -> anyhow::Result<Value>,
  pub files: &'static [&'static str],
}

/// The genre name of a page, from its file name's `<genre>_` prefix, or `None` when the name carries no genre.
pub type PageGenreFn = fn(page: &Path) -> Option<&'static str>;

/// One derived Waiting on you item of an open session, as `features/cron` reports it and `features/web_reply` lists
/// it beside the stored items. The registry carries the row between the two features.
#[derive(Clone, Debug, serde::Serialize)]
pub struct OpenWaitingRow {
  pub session_id: String,
  pub text: String,
  pub context: Option<String>,
  pub link: Option<String>,
  pub since: UtcDateTime,
  /// The scheduled task whose fire derives the row, when a task holds it.
  pub task: Option<String>,
}

/// One probed host's login record as `features/host_auth` keeps it in `host_auth.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct HostLogin {
  pub alias: String,
  /// The last probe's verdict: `ok`, `needs-okta`, `needs-interactive-auth` or `unreachable`.
  pub status: String,
  /// The probe output's first line, with the first URL line after it.
  pub detail: String,
  /// When the verdict last changed, as an ISO timestamp.
  pub last_change_at: String,
  /// True when the verdict waits for the user to approve the host's login.
  pub awaits_approval: bool,
}

/// The open-decision test of one sudo request, by its id: whether it is still pending, whatever its age.
pub type SudoIsPendingFn = fn(&str) -> anyhow::Result<bool>;

/// The kind of a scheduled task, as a bound delegate reads it: a prompt task (its round runs a worker), a `mode: master`
/// prompt task (its input is its own prompt), a steps task, or a handler task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduledKind {
  Prompt,
  Master,
  Steps,
  Handler,
}

/// What a bound delegate reads of a scheduled task before it starts a round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduledBinding {
  /// The session the task's file binds, or `None` when the file names none.
  pub session_id: Option<String>,
  pub kind: ScheduledKind,
  /// Whether the task names a repo. A session note needs one.
  pub has_repo: bool,
  /// The reason the task's host awaits login approval. Only a prompt task on a host can hold.
  pub host_hold: Option<String>,
}

/// The round a bound delegate starts for a scheduled task: the worker's request id, its task spec, and the backends
/// the worker's session and run keep.
#[derive(Clone, Debug)]
pub struct ScheduledRound {
  pub request_id: String,
  pub task_spec: TaskSpec,
  /// The pool id the worker's session keeps, or `None` when the task names an options id.
  pub session_backend: Option<String>,
  /// The options id the work run launches on.
  pub run_backend: String,
  pub model: Option<String>,
}

/// The outcome of starting a scheduled task's round: the round, or the reason it cannot start now, carried as its text.
#[derive(Clone, Debug)]
pub enum ScheduledRoundStart {
  Ready(Box<ScheduledRound>),
  /// The reason this round cannot start now.
  Refused(String),
}

/// The runner of one page's fork assertions, each failure as `(assertion name, detail)`. `None` means the page's file
/// name carries no genre prefix, so no assertion set applies to it.
pub type ForkAssertionsFn =
  fn(page: &Path, home: &Path) -> anyhow::Result<Option<Vec<(String, String)>>>;

/// The removal of one finished run's worktree, which `runtime.tasks` registers.
pub type WorktreeRemovalFn = crate::worktree_removal::WorktreeRemovalFn;

/// The removal of one path in a closed session's storage, which the session runtime registers.
pub type SessionPathRemovalFn = crate::session_path_removal::SessionPathRemovalFn;

/// The days a closed session's run files last under `config`, or `None` while nothing removes them.
pub type RunFilesRetentionFn = fn(&CharlieBotConfig) -> Option<u64>;

/// The context limits of one reading kind. `declared_window` is `None` when the reading carries the window itself;
/// `compact_reserve` is `None` when the compaction point is unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextLimits {
  pub declared_window: Option<u64>,
  pub compact_reserve: Option<u64>,
}

/// The limits of one reading kind (`backend_lifecycle_registration.register_reading_limits`).
pub type ReadingLimitsFn = fn(RunKind) -> ContextLimits;

/// A reading kind's limits from one backend option (`register_backend_reading_limits`).
pub type BackendReadingLimitsFn = fn(&BackendOption, RunKind) -> ContextLimits;

/// One context-limits provider registered for a backend type and reading kind.
pub(crate) struct BackendReadingLimitsRegistration {
  pub backend_type: &'static str,
  pub reading_kind: &'static str,
  pub limits: BackendReadingLimitsFn,
}

/// The reader of one backend type's usage from the backend's own records
/// (`register_usage_resolver`). A resolver returns the usage object for the session, or `None`. It
/// takes no session events: loading them reads the whole log, so a resolver that needs an event
/// searches the log itself.
pub trait UsageResolver: Send + Sync {
  fn resolve(
    &self,
    session_id: &str,
    meta: &SessionMetadata,
  ) -> anyhow::Result<Option<Map<String, Value>>>;
}

/// The server values a backend usage-resolver constructor can retain.
pub struct UsageResolverHost {
  pub config: Arc<HotReload<CharlieBotConfig>>,
  pub store: Arc<Store>,
}

/// Constructs a backend type's usage resolver for one usage owner.
pub type UsageResolverConstructor =
  Arc<dyn Fn(&UsageResolverHost) -> Arc<dyn UsageResolver> + Send + Sync>;

/// Where a round's agent process starts: the improve launcher of the served checkout, which carries the process to
/// `host` and runs it there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteLaunch {
  /// The launcher, `dev/improve/remote-launch.sh` under the checkout the server serves.
  pub launcher: PathBuf,
  /// The ssh alias of the host the round runs on. The launcher reads it as `IMPROVE_REMOTE_HOST`.
  pub host: String,
}

/// The keyword arguments the runtime passes to a backend factory: the shared launch arguments and the per-type ones.
#[derive(Clone, Debug, Default)]
pub struct LaunchArgs {
  pub extra_flags: Vec<String>,
  pub buffer_limit: Option<usize>,
  pub instructions_content: Option<String>,
  pub instructions_file: Option<PathBuf>,
  pub resume_session_id: Option<String>,
  pub log_dir: Option<PathBuf>,
  pub cgroup_session_id: Option<String>,
  /// The launcher and host of a round that runs on another host. `None` runs the process on this host.
  pub remote_launch: Option<RemoteLaunch>,
  /// The per-process arguments of the launch plan, such as `claude_session_id` or the account directory.
  pub backend_kwargs: Map<String, Value>,
  /// Whether this launch is a manager turn. The manager path sets it; a worker run and a one-shot call leave it false.
  pub manager_turn: bool,
}

/// The factory of the per-process backend of one launch (`factory(option, cfg, **launch_kwargs)`).
pub trait BackendFactory: Send + Sync {
  /// The build of one process's backend for a launch. `option` is `None` only for the translate-fallback type.
  fn build(
    &self,
    option: Option<&BackendOption>,
    cfg: &CharlieBotConfig,
    launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>>;

  /// Whether this backend type has a native one-shot that runs without tools. The CLI checks this before building the
  /// backend, so an unsupported type is refused even when its executable is unavailable.
  fn one_shot_is_tool_less(&self) -> bool {
    false
  }

  /// Whether this backend type has a lookup run ([`AgentBackend::lookup`]), checked before the backend is built.
  fn has_lookup(&self) -> bool {
    false
  }
}

/// One lookup run: a prompt answered by an agent that may read and may not change anything.
pub struct LookupRequest<'a> {
  pub prompt: &'a str,
  pub system: &'a str,
  /// The files that hold credentials on this host, which the run must not read.
  pub secret_files: &'a [PathBuf],
  /// Called for each step of the run, in order.
  pub on_step: Arc<dyn Fn(LookupStep) + Send + Sync>,
}

/// One step of a lookup run before its answer: a tool call's start or end, or a text that the agent wrote on the way.
/// A text is as the model wrote it: whoever shows it masks it first.
pub enum LookupStep {
  Started { id: String, tool: String, input: Value },
  Ended { id: String, refused: bool },
  Wrote(String),
}

/// How the runner reads a process's output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
  /// The process writes a raw event log.
  RawLog,
  /// The process writes its answer to stdout and exits; the runner reads the whole output after the exit.
  FinalStdout,
  /// The process serves over a local protocol (opencode).
  Serve,
}

/// What a final-stdout backend makes of its finished process. The runner emits `events`, records `exit_code`, and
/// then fails the run with `guard_error` when it is set.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct FinalStdoutOutcome {
  pub events: Vec<Value>,
  pub exit_code: i32,
  pub guard_error: Option<String>,
}

/// The mapping of one raw event of a backend's output to the runtime's events.
pub trait Translate: Send {
  fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>>;
}

/// The per-process pieces of the backend template method. The runner in `charliebot-agents` drives them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryAfter {
  /// The minimum duration before a retry may start.
  pub after: Duration,
  /// The absolute reset stated by the backend, or calculated from its relative reset text.
  pub resets_at: OffsetDateTime,
  /// Whether the run itself already waited for this refusal on its own session, so no caller reruns the input for it.
  pub waited_in_run: bool,
}

pub trait AgentBackend: Send {
  /// The reset stated by a retryable backend error, or `None` when it has no supported reset form.
  fn retry_after(&self, _error_text: &str) -> Option<RetryAfter> {
    None
  }

  /// The instructions file name and the log event that reports writing it, or `None` when the backend takes none.
  fn instructions_target(&self) -> Option<(&'static str, &'static str)>;
  fn prepare_transport(&mut self, log_dir: &Path) -> anyhow::Result<()>;
  fn build_command(&self, prompt: &str) -> anyhow::Result<Vec<String>>;
  fn prepare_env(&self, env: Env) -> anyhow::Result<Env>;
  fn stdin_prompt(&self, prompt: &str) -> Option<String>;
  /// The run id whose stdin this backend keeps open for mid-turn delivery (`midturn_delivery`), or `None` for the
  /// plain-text path.
  fn midturn_run_id(&self) -> Option<String> {
    None
  }
  /// The live-input state of this process, when the turn takes live user input (`midturn_delivery`). The runner
  /// sets its run directory and resumes it before the initial prompt is written.
  fn midturn_state(&self) -> Option<Arc<DeliveryState>> {
    None
  }
  /// Whether the process reads its input from the named pipe the runner creates in the run directory, rather than from
  /// an anonymous pipe. Only a backend with live input takes it.
  fn input_is_fifo(&self) -> bool {
    false
  }
  /// Whether the runner writes the run's first stdin payload itself, from a thread that its spawn starts, instead of
  /// through `write_stdin_prompt`. A backend whose first write follows a handshake keeps the default.
  fn uses_thread_stdin_prompt(&self) -> bool {
    false
  }
  /// The write of the run's first stdin payload, with its stdin left open for mid-turn writes. `exited` reports the
  /// child's exit and `cwd` is the directory the process runs in. The runner writes `stdin_prompt` and closes stdin
  /// when this returns `None`.
  fn write_stdin_prompt(
    &self,
    _stdin: Box<dyn AsyncWrite + Send + Unpin>,
    _exited: ExitedProbe,
    _prompt: &str,
    _cwd: &Path,
  ) -> Option<BoxFuture<'static, anyhow::Result<()>>> {
    None
  }
  /// The handling of one translated event before the run's consumer sees it, or `None`.
  fn on_event<'a>(&'a self, _event: &'a Value) -> Option<BoxFuture<'a, anyhow::Result<()>>> {
    None
  }
  fn translator(&self) -> Box<dyn Translate>;
  fn transport(&self) -> TransportKind;
  /// The local session store whose rows show a `FinalStdout` turn's progress, as its database path. The silence rule
  /// opens it read-only. The default is `None`: the backend keeps no such store.
  fn session_store(&self) -> anyhow::Result<Option<PathBuf>> {
    Ok(None)
  }
  /// The span that ends a `RawLog` turn whose model has not answered at all, when the backend's raw log marks the
  /// model's first answer. It applies to the turn this process launches, not to one a restart takes over. `None` keeps every turn on `TURN_SILENCE_LIMIT` alone.
  fn no_output_silence_limit(&self) -> Option<Duration> {
    None
  }
  /// The model string written in a new session-store row, used to identify a first `FinalStdout` session before its
  /// native id is available. The default is `None`: the backend does not create rows in such a store.
  fn session_store_model(&self) -> Option<&str> {
    None
  }
  /// The check of the run's uploaded files before any process starts. The default ignores them. `Err` ends the run with
  /// exactly one error event and no process.
  fn accept_uploads(&mut self, _uploaded_files: &[Value]) -> Result<(), String> {
    Ok(())
  }
  /// The reader of the output of a `FinalStdout` process once it has exited. Only a backend whose transport is
  /// `FinalStdout` implements it; the runner calls it for no other.
  fn finish_final_stdout(
    &mut self,
    _stdout: &str,
    _stderr: &str,
    _exit_code: i32,
  ) -> FinalStdoutOutcome {
    panic!("finish_final_stdout is called only for a FinalStdout transport")
  }
  /// The CLI-native one-shot, or `None` when the backend has none. The dispatcher
  /// `charliebot_agents::one_shot_text` runs the tool-capable one-shot for `None`.
  fn one_shot_text<'a>(
    &'a mut self,
    _base_env: &'a Env,
    _prompt: &'a str,
    _system: &'a str,
    _timeout: Option<Duration>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    None
  }
  /// The lookup run of `request`, to its final answer, or `None` when the backend has none. It runs until it answers;
  /// dropping the future ends its process.
  fn lookup<'a>(
    &'a mut self,
    _base_env: &'a Env,
    _request: LookupRequest<'a>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    None
  }
}

/// A launch refused by the backend: the run ends with `message`. `failure` is the shared sort of the member
/// failure, and `resets_at` names when the member runs again, when the backend says.
#[derive(Clone, Debug)]
pub struct LaunchRefused {
  pub message: String,
  pub failure: MemberFailure,
  pub resets_at: Option<UtcDateTime>,
}

impl Display for LaunchRefused {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    f.write_str(&self.message)
  }
}

impl std::error::Error for LaunchRefused {}

/// Which run a launch belongs to: a master turn or a task run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchKind {
  Turn,
  Task,
}

/// The writer of one event for the user. On a turn it persists and broadcasts the event; on a task it writes the
/// run's log.
pub type EmitFn = Arc<dyn Fn(Value) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

/// Persists the account label on the session.
pub type RecordAccountFn =
  Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

/// The reader of the metadata of every other session with a running manager turn.
pub type RunningTurnsFn = Arc<dyn Fn() -> Vec<SessionMetadata> + Send + Sync>;

/// The session's context tokens and the time of its last request.
pub type ContextStateFn = Arc<
  dyn Fn() -> BoxFuture<'static, anyhow::Result<(Option<i64>, Option<UtcDateTime>)>> + Send + Sync,
>;

/// One compaction process a backend runs (`claude_compaction.CompactionRun`): its command line, the account
/// directory it reads and the chat event triggers of its outcome.
pub struct CompactionRun<'a> {
  pub argv: Vec<String>,
  pub env: Env,
  pub cwd: &'a Path,
  pub config_dir: &'a Path,
  /// The Claude session id: the transcript file name under `config_dir` and the `--resume` value.
  pub session_id: &'a str,
  pub family: &'a str,
  pub model: &'a str,
  pub trigger: &'a str,
  pub failure_trigger: Option<&'a str>,
  pub pre_tokens: Option<i64>,
  pub emit: &'a EmitFn,
  pub cfg: &'a CharlieBotConfig,
  /// The CharlieBot session id, naming the compaction process's cgroup and its per-session hooks.
  pub session_cgroup_id: Option<&'a str>,
  pub account_label: &'a str,
  pub timeout_duration: Duration,
}

/// What one compaction process did (`claude_compaction.CompactionOutcome`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionOutcome {
  pub ok: bool,
  pub error: Option<String>,
  pub models: Vec<String>,
  pub post_tokens: Option<i64>,
  pub cache_read_tokens: Option<i64>,
}

/// The run of one compaction process (`claude_compaction.run_compaction` in the Claude Code backend).
pub type CompactionRunFn = Arc<
  dyn for<'a> Fn(CompactionRun<'a>) -> BoxFuture<'a, anyhow::Result<CompactionOutcome>>
    + Send
    + Sync,
>;

/// A session's context tokens and the time of its last request, as the usage owner reads them.
pub type SessionContextStateFn =
  Arc<dyn Fn(&SessionMetadata) -> anyhow::Result<(Option<i64>, Option<UtcDateTime>)> + Send + Sync>;

/// The queue's control over one session's idle-compaction start.
pub trait IdleStartGate: Send + Sync {
  /// The session's start reservation, taken only while no turn is running or queued. `true` means it was taken.
  fn reserve(&self, session_id: &str) -> anyhow::Result<bool>;
  /// The release of the reservation a started compaction took.
  fn release(&self, session_id: &str) -> anyhow::Result<()>;
}

/// What the runtime gives a lifecycle for one run.
pub struct LaunchContext {
  pub cfg: Arc<CharlieBotConfig>,
  pub option: BackendOption,
  /// Shared turn metadata, updated when the run records a new Claude account label.
  pub session_meta: Arc<Mutex<SessionMetadata>>,
  pub kind: LaunchKind,
  pub run_kind: RunKind,
  pub cwd: PathBuf,
  /// The base agent environment owned by the startup state.
  pub base_env: Arc<Env>,
  /// The conversation this run may resume. `None` starts fresh.
  pub held_native_id: Option<String>,
  /// For a task run, the conversation id the runtime chose for its first process.
  pub preassigned_native_id: Option<String>,
  pub emit: EmitFn,
  pub record_account: RecordAccountFn,
  pub context_state: ContextStateFn,
  /// Present for manager turns; task launches carry `None`.
  pub running_turns: Option<RunningTurnsFn>,
  /// The task-tree Run id, when the turn belongs to a Run (`backend_lifecycle.LaunchContext.run_id`).
  pub run_id: Option<String>,
  /// Whether the delegation gate allows task delegation on this turn.
  pub can_delegate: bool,
  /// Whether the launch resumes a manager turn whose process already ran to its end, the survivor of a restart. Such a
  /// launch continues on the login that process ran on, so the lifecycle does not choose a login for it.
  pub resumed: bool,
}

/// The login facts that a lead turn's launch record names beyond the login's label.
#[derive(Clone, Debug, PartialEq)]
pub struct LoginRecord {
  /// The login's latest utilization reading, `None` when no reading is held.
  pub utilization: Option<f64>,
  /// The other sessions whose running turns run on the login at the launch, sorted by session id. Empty when none.
  pub holders: Vec<String>,
}

/// The plan for one process of a run: the factory arguments, the conversation to resume, and after a relay the
/// prompt to send.
#[derive(Clone)]
pub struct Launch {
  pub backend_kwargs: Map<String, Value>,
  pub resume_id: Option<String>,
  /// Replaces the run's prompt when set. A relay sets the continuation prompt.
  pub prompt: Option<String>,
  /// The login that the run's log lines name.
  pub account_label: Option<String>,
  /// The login facts of a lead turn's launch on a pooled login. `None` for every other launch.
  pub login_record: Option<LoginRecord>,
  /// Lifecycle-private state, such as a relay count. The runtime does not read it.
  pub private: Option<Arc<dyn Any + Send + Sync>>,
}

/// The session conversation that a side question forks: the option and login that the conversation's run uses, so the
/// fork sends the same cached prefix.
pub struct SideForkRequest<'a> {
  pub registry: Arc<RuntimeHooks>,
  pub cfg: &'a CharlieBotConfig,
  pub option: &'a BackendOption,
  pub account_label: Option<&'a str>,
  pub session_id: &'a str,
  /// The backend's own id of the conversation.
  pub native_id: &'a str,
  pub base_env: &'a Env,
  /// The time of the session's last model request, which dates the conversation's prompt cache.
  pub last_request_at: Option<UtcDateTime>,
}

/// Why a conversation cannot be forked without paying for its whole prompt again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SideRefusal {
  NoConversation,
  CacheExpired,
}

/// The newest model request of a conversation, as the backend's own files prove it.
pub struct RecordedRequest {
  /// The login the request ran on, or `None` for a backend option without a login.
  pub account_label: Option<String>,
  pub model: String,
  pub at: UtcDateTime,
}

/// The process of one side question. The question goes to its stdin.
pub struct SideCommand {
  pub argv: Vec<String>,
  pub env: Env,
}

/// The token counts of one side question, summed over its requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SideUsage {
  pub cache_read: u64,
  pub cache_write: u64,
  pub input: u64,
  pub output: u64,
}

#[derive(Debug)]
pub struct SideAnswer {
  pub answer: String,
  /// The question's own tokens, or `None` when the backend cannot separate them from the conversation's.
  pub usage: Option<SideUsage>,
  /// The list price of the call, or `None` for a model without one and for an answer without `usage`.
  pub cost_usd: Option<f64>,
}

/// One backend's fork of a live conversation: it changes nothing, and leaves the conversation as it was. One value
/// serves one question, so `command` may keep what `answer` needs.
pub trait SideFork: Send + Sync {
  /// The fork process, or the reason there is none.
  fn command(
    &self,
    request: SideForkRequest<'_>,
  ) -> anyhow::Result<Result<SideCommand, SideRefusal>>;
  /// The sentences of the question's preamble that say what the fork can do.
  fn tools_note(&self) -> &'static str;
  /// The login `option` pins its conversations to, or `None` when it runs on whichever login holds them.
  fn pinned_login(&self, option: &BackendOption) -> anyhow::Result<Option<String>>;
  /// The login that holds the conversation `option` runs, given the one the session records.
  fn held_login(
    &self,
    option: &BackendOption,
    recorded: Option<String>,
  ) -> anyhow::Result<Option<String>>;
  /// Whether the running turns record this backend's requests. When not, `recorded_request` alone proves one.
  fn records_requests(&self) -> bool;
  /// The newest model request of the conversation `native_id` that `option` runs, read from disk. `None` when the
  /// files cannot prove its login or its model. `base_env` is the environment an agent process starts from.
  fn recorded_request(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    native_id: &str,
    base_env: &Env,
  ) -> anyhow::Result<Option<RecordedRequest>>;
  /// How long a prompt cache lives after its last request.
  fn cache_ttl(&self) -> Duration;
  /// Whether a prompt cache whose last request ran at `last_request_at` has expired.
  fn cache_expired(&self, last_request_at: Option<UtcDateTime>) -> bool;
  /// The answer in the finished process's stdout.
  fn answer(&self, stdout: &str, model: &str) -> anyhow::Result<SideAnswer>;
}

/// Folds one process's events and exit into the decision to start a next process.
pub trait LaunchWatch: Send {
  /// Starts share this lock through spawn. A backend can take it exclusively to update login state.
  fn spawn_lock(&self) -> Option<Arc<RwLock<()>>> {
    None
  }
  /// The record of one event. `true` stops the process now, at a safe relay point.
  fn observe(&mut self, event: &Value) -> bool;
  /// Whether the run continues in a next process, which `next_launch` plans; `true` continues.
  fn wants_next(&self, exit_code: i32, stderr: &str) -> bool;
  /// Whether the watch has already decided that the run moves on: a rejection, a warning at the line, or a lost login.
  /// The process's own error for the same quota then belongs to the watch, which relays when the process exits.
  fn decided_relay(&self) -> bool {
    false
  }
}

/// How the runner runs a turn of a serve backend type. The runner takes the turn's run plan before it spawns the
/// process, then runs the turn in that process.
pub trait ServeTransport: Send + Sync {
  /// The run plan that the backend registered for the process `command` starts. An error ends the run before
  /// any process starts.
  fn take_turn(&self, command: &[String]) -> anyhow::Result<Box<dyn ServeTurn>>;
  /// Finishes the turn whose process is `pid`, when that turn has registered its session.
  fn finish_active_turn(&self, pid: u32) -> BoxFuture<'static, anyhow::Result<()>>;
  /// The rejection of a raw event this backend cannot answer headless, ending the run. Called for every followed event
  /// of a
  /// recovered turn.
  fn reject_event(&self, event: &Value) -> anyhow::Result<()>;
}

/// One turn of a serve transport, run in the process that the runner spawned for it.
pub trait ServeTurn: Send {
  /// The detached identity process that owns this turn. `None` uses the backend command as the identity process.
  fn identity_process(
    &self,
    _command: &[String],
    _run_directory: &Path,
  ) -> anyhow::Result<Option<ServeProcessSpec>> {
    Ok(None)
  }

  /// The turn run to its end in the process that `args` describes.
  fn run(
    self: Box<Self>,
    args: ServeTurnArgs,
  ) -> BoxFuture<'static, anyhow::Result<ServeTurnResult>>;
}

/// A process command chosen by a serve backend to carry one run's identity.
pub struct ServeProcessSpec {
  pub program: OsString,
  pub args: Vec<OsString>,
  pub env: Env,
}

/// What the runner gives a serve turn once its process has spawned.
pub struct ServeTurnArgs {
  pub prompt: String,
  pub cwd: PathBuf,
  pub run_directory: PathBuf,
  pub raw_log: PathBuf,
  pub raw_cursor: PathBuf,
  pub buffer_limit: usize,
  pub post_result_timeout: Duration,
  pub env: Env,
  pub uploaded_files: Vec<Value>,
  /// The turn process's pid. `ServeTransport::finish_active_turn` finds the turn by it.
  pub process_id: u32,
  /// The directory of the session cgroup that the process runs in, when it runs in one.
  pub cgroup_path: Option<PathBuf>,
  /// The turn process's exit: `None` while it runs, then its exit code or the error that ended it.
  pub exit: Receiver<Option<Result<i32, String>>>,
  pub on_event: EmitFn,
  /// The recorder of the run's output, which the turn's follow of `raw_log` hands each line.
  pub recorder: Option<KeyRecorder>,
}

/// The exit code that a serve turn chose, when it chose one.
pub struct ServeTurnResult {
  pub exit_code: Option<i32>,
}

/// Whether a request path falls under one of a router's routes, whatever the method. The trailing-slash redirect
/// asks it of every router, as it asks the server's own route families.
pub type PathMatch = fn(&str) -> bool;

/// The request data a registered WebSocket route receives after the gate authorizes its upgrade.
pub struct WebSocketRequest {
  /// The decoded request path.
  pub path: String,
  /// The decoded path segments captured by `*`, in pattern order.
  pub segments: Vec<String>,
  /// The raw query string, or an empty string when the request has no query.
  pub query: String,
  /// The upgrade that the route accepts to start its WebSocket connection.
  pub upgrade: WebSocketUpgrade,
}

/// Which request paths a router claims, whatever the method. The trailing-slash redirect asks every router.
pub enum PathClaim {
  /// The route patterns the router mounts.
  Patterns(RouteClaims),
  /// A predicate over the decoded path, for a router whose claims are not route patterns.
  Predicate(PathMatch),
}

/// When a service starts: `Early` right after the crash-recovery step starts, `Ready` after the trigger step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
  Early,
  Ready,
}

/// A config check (`config_registry.register_config_check`) runs after every config load. It fails with its message.
pub type CheckFn = fn(&CharlieBotConfig) -> Result<(), String>;

/// A diff root (`wiring.register_diff_root`): the diff view also accepts repositories under the path it returns.
pub type DiffRootFn = fn(&CharlieBotConfig) -> PathBuf;

/// How long a template global's value holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemplateGlobalScope {
  /// The value reads other live state, such as the search path or the checkout, so the engine evaluates it at every
  /// render.
  Live,
  /// The value depends only on the config and the credentials, so the engine reuses it until either file moves.
  Stable,
}

/// One `/home` page card (`page_render.register_home_card`). Cards list in registration order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HomeCard {
  pub name: &'static str,
  pub url: &'static str,
  pub description: &'static str,
}

/// Where an instruction segment's text came from, as the runtime's prompt assembly records it (`PromptSource`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptSource {
  pub scope: String,
  pub source_ref: String,
  pub source_session_id: Option<String>,
}

/// One ordered instruction unit (`task_prompts.RuleSegment`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleSegment {
  pub text: String,
  pub sources: Vec<PromptSource>,
  pub delivery: String,
}

/// The renderer of one persisted event type for the chat: the event in, the message out.
pub type EventRenderer = fn(&Value) -> Value;

/// A chat place a link names, as the platform reads it when a listener attaches: the key of its listener file, the
/// read-point key the place starts at (the thread id of a thread, `""` for a channel's top-level floor), the display
/// label and the newest message id in it when it has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPlace {
  pub key: String,
  pub read_key: String,
  pub label: String,
  pub newest: Option<String>,
}

/// How a platform names its places in the listener files: the file key of a thread origin, the key of the channel that
/// holds the thread, the thread id that keys the read point, and the origin a thread's file key names. None from any of
/// them means the origin or key does not name that place.
#[derive(Clone, Copy, Debug)]
pub struct ListenerPlace {
  /// The listener file key of the thread `origin` names: its address fields joined by `-`.
  pub key_of: fn(&Value) -> Option<String>,
  /// The listener file key of the channel that holds the thread `origin` names.
  pub channel_key_of: fn(&Value) -> Option<String>,
  /// The thread id that keys the read point of the thread `origin` names (`read_points` in the listener file).
  pub thread_of: fn(&Value) -> Option<String>,
  /// The origin a thread's listener file key names.
  pub origin_of_key: fn(&str) -> Option<Value>,
  /// The origin of one thread of the channel a channel's listener file key names: the thread id is the reply target.
  pub thread_origin_in_channel: fn(&str, &str) -> Option<Value>,
}

/// One platform's listener hook. The hook reads its platform through the handles it captured when it was registered, so
/// its methods take no feature context; a server holds one hook per platform, and each test home holds its own.
pub trait ListenerPlatform: Send + Sync {
  /// The place functions of the platform's thread origins.
  fn place(&self) -> &'static ListenerPlace;

  /// The session metadata field that holds the platform's thread origin.
  fn origin_field(&self) -> &'static str;

  /// Resolve a link into the place it names and read that place from the platform. None when the link is not one of
  /// this platform's; `Some(Err)` when the platform cannot read the place it names.
  fn resolve_link<'a>(
    &'a self,
    link: &'a str,
  ) -> BoxFuture<'a, Option<anyhow::Result<ResolvedPlace>>>;

  /// The label prefix of this platform's thread wake records.
  fn wake_prefix(&self) -> &'static str;

  /// The label of a thread wake record. A wake only wakes: the messages it batches are already stored as inputs.
  fn wake_label(&self) -> String;

  /// Catch the session's listened places of this platform up, after the session was reopened from archive. A session
  /// that listens to no place of the platform does nothing. `request_id` is the request the reopen ran under; a
  /// mention's request id names the message that mentioned the bot, so the catch-up can store it as the mention it is.
  fn session_reopened<'a>(
    &'a self,
    session_id: &'a str,
    request_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>>;

  /// Whether `sender`, the platform user id of a message's author, is the operator's account on this platform. The
  /// turn rule reads a message from any other sender as not the operator's; a bot's post is marked by its stored block,
  /// not by a missing sender.
  fn is_operator(&self, sender: &str) -> anyhow::Result<bool>;

  /// The platform user ids that the config lists as the operator's accounts. A platform that lists none answers empty.
  fn operator_ids(&self) -> anyhow::Result<Vec<String>> {
    Ok(Vec::new())
  }

  /// Whether the listener file `key` names the operator's direct-message place, read from the stored key alone. The
  /// pending-wake check asks it without a platform call; a platform whose keys cannot show it answers false.
  fn operator_dm_place(&self, _key: &str) -> bool {
    false
  }

  /// The scope of the place the listener file `key` names: `thread` for a key that reads back as a thread's origin, and
  /// `channel` for the whole channel.
  fn scope_of_key(&self, key: &str) -> &'static str {
    if (self.place().origin_of_key)(key).is_some() { "thread" } else { "channel" }
  }

  /// Whether a session that listens to a place of this platform waits to archive itself until the place leaves it.
  fn holds_archive(&self) -> bool {
    false
  }

  /// Whether a worker run that asks to listen for its own session attaches the place to the manager above it.
  fn listens_for_manager(&self) -> bool {
    false
  }
}
