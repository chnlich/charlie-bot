//! The stand-in's shared definitions: the server, its behavior and state, and the consts its modules name. The
//! crate root keeps the request handling and `ready_actions` the five ready actions' routes; both use these types,
//! so they live in this leaf module.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

use serde::Deserialize;
use serde_json::Value;

/// The probe session's id.
pub(crate) const PROBE_SESSION: &str = "probe-session";
/// The delegation check's parent session.
pub(crate) const PARENT_SESSION: &str = "delegation-session";

/// The ready actions' fields of `Behavior`, flattened into it so behavior.json keeps its flat shape.
#[derive(Deserialize)]
pub(crate) struct ActionsBehavior {
  /// The voice backend the page's menu offers. Empty offers none, as a host that never set voice up does.
  pub(crate) voice_backend: String,
  /// What a scheduled task's fire does: `fires` starts the task's run, and `refused` answers without a run, as
  /// `refuse_fire` does.
  pub(crate) cron_fire: String,
  /// What a registered trigger does: `fires` starts the session's run, `hangs` starts a run that never ends, and
  /// `never` delivers nothing.
  pub(crate) wake_fire: String,
}

/// What the ready actions' requests have done so far: the scheduled task's and the wake trigger's names and
/// messages, and whether each fired.
#[derive(Default)]
pub(crate) struct ActionState {
  pub(crate) cron_name: String,
  /// How many scheduled tasks have fired: each fire is a new run.
  pub(crate) cron_fires: u64,
  pub(crate) wake_message: String,
  /// How many triggers have fired: each fire is a new run.
  pub(crate) wake_fires: u64,
}

/// One message the probe session took.
pub(crate) struct ProbeMessage {
  pub(crate) content: String,
  pub(crate) answered: bool,
}

/// What one test sets for this server. Every field is required: the test writes the full set.
#[derive(Deserialize)]
pub(crate) struct Behavior {
  pub(crate) check_config: String,
  /// A file under CHARLIEBOT_REPO_ROOT that `--check-config` requires, as the agent gh wrapper is. Empty requires none.
  pub(crate) check_config_requires: String,
  pub(crate) adopt: bool,
  pub(crate) run_state: String,
  pub(crate) output: String,
  pub(crate) output_after_polls: u64,
  pub(crate) cancel: String,
  pub(crate) followup: String,
  pub(crate) message_status: u16,
  pub(crate) archive_runs_delay: f64,
  pub(crate) archive_runs_delay_after: u64,
  /// Seconds the probe session's archive waits before it answers, as an archive does on a loaded server. Zero answers at
  /// once.
  pub(crate) archive_delay: f64,
  pub(crate) ignore_sigterm: bool,
  pub(crate) delegate: String,
  pub(crate) task_state: String,
  pub(crate) worktree: String,
  pub(crate) task_error: String,
  /// The first tool result written to the delegated run's event log.
  /// Its value is `none`, `ok` (a shell command that did not error and printed output), `ok-no-output` (a shell
  /// command that did not error and printed nothing), `failed` (a shell command that errored) or `not-command`
  /// (another tool).
  pub(crate) first_command: String,
  /// The event-log dialect the delegated run's rows are written in: `claude` (Claude Code's init event and
  /// assistant/user blocks), `devin-export` (Devin's print/export flat rows, whose exec input names `workdir`) or
  /// `devin-acp` (the ACP flat rows, whose input names no workdir).
  pub(crate) first_command_shape: String,
  /// A top-level key appended to config.yaml when the server starts, as an edit another session makes during a switch.
  /// Empty appends nothing.
  pub(crate) adds_config_key: String,
  /// Whether the server gets to `server_ready`. `false` exits before it listens.
  pub(crate) reaches_ready: bool,
  /// A top-level key that `--check-config` refuses when config.yaml names it. Empty refuses nothing.
  pub(crate) refuses_config_key: String,
  /// A top-level key required when the server starts. Empty requires none.
  pub(crate) start_requires_config_key: String,
  /// The probe run's error event, written to its event log as the server writes a launch failure. Empty writes none.
  pub(crate) probe_error: String,
  /// The probe session's assistant_error chat event, written to the session's chat events as the dispatch layer
  /// writes a turn-level failure the run never launched for. Empty writes none.
  pub(crate) probe_chat_error: String,
  /// What the delegated session does after the check's clear pass, its first listing of the session's runs that is
  /// not newest first. `none` changes nothing. `running` starts a failover run of the task in the task's worktree, as
  /// the server does when a quota failure moves a run to another backend. `unreadable` answers every later listing
  /// of the session with a server error, and `garbled` with a 200 body that is not a runs page.
  pub(crate) failover_after_clear: String,
  /// Whether the probe run ends success once its answer is out, as a chat turn ends after its reply. `false` leaves
  /// the run open until the probe's wait or a stop ends it.
  pub(crate) probe_run_settles: bool,
  /// What a session does with an input after its first: `answers` as the first did, or `starts_no_run`. The probe
  /// session also takes `ends_without_answer`, a run that ends success and says nothing.
  pub(crate) later_input: String,
  /// What a reopen of an archived session answers: `accepts`, or `refused`.
  pub(crate) reopen: String,
  /// Which probe messages and which delegate requests are refused, each kind counted from 1 over the server's life.
  pub(crate) refused_uses: Vec<u64>,
  /// Seconds from the probe's message until the probe run ends success, as a turn ends once its reply and its follow-up
  /// work are done. Zero ends the run as `probe_run_settles` says.
  pub(crate) probe_run_ends_after_s: f64,
  /// Whether the delegated task ends success once its first command passed, as a script-run ends after its answer.
  /// `false` leaves the task open until a stop ends it.
  pub(crate) task_settles: bool,
  /// How many newest-first listings of the delegated session answer the task still running before it settles. The
  /// listing after that one answers success.
  pub(crate) task_settles_after_reads: u64,
  /// How many assistant messages the delegated session's bootstrap holds, as the task's run leaves them in the
  /// session's transcript. A healthy run leaves one.
  pub(crate) task_assistant_messages: u64,
  /// The route whose requests this server leaves unanswered: `none`, or one of `create`, `message`, `runs`,
  /// `delegated_runs`, `bootstrap`, `delegate` and `archive`. `delegated_runs` is the runs listing of the delegated
  /// session alone. The server reads each such request and drops the connection with no response, which curl reports
  /// as HTTP 000, as a server busy after boot does.
  pub(crate) unanswered_route: String,
  /// How many requests to `unanswered_route` go unanswered. Requests after that count are answered as the behavior says.
  pub(crate) unanswered_count: u64,
  /// The kind of the run that the caller session's runs listing answers, which a run token names. The switch's caller
  /// check reads it. Empty leaves the caller session unknown, so the listing answers no run.
  pub(crate) caller_run_kind: String,
  /// What the server does with the version route. `answers` answers it. `silent` reads the request and holds its
  /// connection with no answer. `stops` stops this process (SIGSTOP) after `server_ready`, before it accepts any
  /// connection, so a request waits unread in the kernel. `boot_stops` stops before readiness.
  pub(crate) version_route: String,
  /// The ready actions' behavior fields.
  #[serde(flatten)]
  pub(crate) actions: ActionsBehavior,
}

/// One run of the probe session, in the order the server created it.
pub(crate) struct RunRecord {
  pub(crate) id: String,
  pub(crate) state: String,
}

/// What the server has done so far: the probe session's runs, the read counts, and the delegated task with its
/// failover run, and the answer that every later listing of the delegated session gets once the behavior breaks it.
#[derive(Default)]
pub(crate) struct State {
  pub(crate) runs: Vec<RunRecord>,
  pub(crate) bootstrap_reads: u64,
  pub(crate) run_listings: u64,
  /// The newest-first listings of the delegated session, which the task's settle counts.
  pub(crate) task_reads: u64,
  /// Whether the probe's bootstrap has shown its answer. The probe run settles on the first listing after this.
  pub(crate) probe_answered: bool,
  /// When the probe's message was accepted, which a timed probe run ends from.
  pub(crate) probe_sent_at: Option<Instant>,
  pub(crate) task: Option<Value>,
  pub(crate) failover: Option<Value>,
  pub(crate) child_broken_answer: Option<(u16, Value)>,
  /// The requests to the unanswered route that this server has left unanswered so far.
  pub(crate) unanswered: u64,
  pub(crate) action_state: ActionState,
  /// The sessions this server created, which it reopens.
  pub(crate) created: HashSet<String>,
  /// The messages the probe session took, oldest first.
  pub(crate) probe_messages: Vec<ProbeMessage>,
  /// The probe messages and the delegate requests so far; a created session does not reset them.
  pub(crate) probe_uses: u64,
  pub(crate) delegate_uses: u64,
}

pub(crate) struct Server {
  pub(crate) dir: PathBuf,
  pub(crate) home: PathBuf,
  pub(crate) key: String,
  pub(crate) behavior: Behavior,
  pub(crate) state: Mutex<State>,
}
