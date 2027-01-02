//! The `session trigger` verb: register a wake that fires when the watched
//! targets finish or `--max-wait` elapses, or start `--cmd` detached and register the wake on its wrapper.
//! `session trigger cancel TRIGGER_ID` cancels one pending trigger of the caller's own session.
//!
//! Under `--cmd` the wrapper starts held at its gate: the server accepts the registration first, and only an accepted
//! registration releases the command. A refusal or failed readback aborts the held wrapper before any release, so its
//! command never starts. A failed release aborts the wrapper too, which ends any command that the release started.
//!
//! Exit codes: 0 registered or cancelled; 2 usage error, a refused or unverified registration; 3 an ssh start, a remote
//! PID parse or an ssh release failed; 1 the client contract, which covers a cancel refusal, and a local `--cmd` start
//! or release that fails. After a failed release the server's accepted trigger fires when its aborted PID ends.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use charliebot_cli_common::args::with_infer_long_args;
use charliebot_cli_common::base_url;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_cli_common::json_out;
use charliebot_cli_common::resolve;
use charliebot_cli_common::route;
use charliebot_compat::host_auth_page::LOGIN_ROW_PREFIX;
use charliebot_core::config;
use charliebot_core::int_text;
use charliebot_core::proc_identity::PID_START_FIELD;
use charliebot_core::secret_mask::SecretMask;
use charliebot_core::text_repr;
use charliebot_core::timefmt;
use charliebot_store::trigger_files::{
  EXIT_FILE_FIELD, FIRE_AT_FIELD, GithubRef, LOCAL_PID_KIND, LOGIN_KIND, REMOTE_PID_KIND,
  SLURM_JOB_KIND, WatchTarget,
};
use charliebot_store::{layout, metadata, trigger_files};
use charliebot_triggers::triggers;
use charliebot_web_reply::pending_wake;
use clap::{Arg, ArgMatches, Command};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::commands::session_trigger_request::TriggerRequest;
use crate::commands::shell_lexer::{Bodies, lex};
use crate::launcher::{self, Launch, LaunchError};
use crate::session_cgroup;

const ENDPOINT: &str = triggers::SCHEDULE_TRIGGER_PATH;

/// Exit code for a refused or unverified registration: the usage-error code, as the 422 mapping uses.
const EXIT_VERIFY_REJECTED: i32 = 2;

/// How long a `--cmd` registration waits for a command that ends at once.
const EARLY_END_WAIT: Duration = Duration::from_secs(5);

/// The most log lines and bytes that the answer shows for an ended command.
const TAIL_MAX_LINES: usize = 20;
const TAIL_MAX_BYTES: usize = 2_000;

/// Exit code when the `--cmd` start over ssh failed or the remote PID did not parse.
const EXIT_SSH_FAILED: i32 = 3;

/// One `--watch` target: the key order here is the order on the wire.
#[derive(Clone, Debug, PartialEq, Eq)]
enum WatchSpec {
  LocalPid { pid: i64 },
  RemotePid { host: String, pid: i64 },
  SlurmJob { host: Option<String>, job_id: i64 },
  Login { name: String },
  GithubTests { repo: String, at: GithubRef },
}

impl WatchSpec {
  fn to_json(&self) -> Value {
    match self {
      WatchSpec::LocalPid { pid } => json!({ "kind": LOCAL_PID_KIND, "pid": pid }),
      WatchSpec::RemotePid { host, pid } => {
        json!({ "kind": REMOTE_PID_KIND, "host": host, "pid": pid })
      }
      WatchSpec::SlurmJob { host: None, job_id } => {
        json!({ "kind": SLURM_JOB_KIND, (triggers::JOB_ID_FIELD): job_id })
      }
      WatchSpec::SlurmJob { host: Some(host), job_id } => {
        json!({ "kind": SLURM_JOB_KIND, "host": host, (triggers::JOB_ID_FIELD): job_id })
      }
      WatchSpec::Login { name } => json!({ "kind": LOGIN_KIND, "name": name }),
      WatchSpec::GithubTests { repo, at } => github_target_json(repo, at),
    }
  }

  /// `_target_matches`: a stored target has this target's kind, pid or job id, and host. A requested target with no
  /// host matches only a stored target whose host is null.
  fn matches_stored(&self, stored: &Value) -> bool {
    if let WatchSpec::GithubTests { repo, at } = self {
      return *stored == github_target_json(repo, at);
    }
    if let WatchSpec::Login { name } = self {
      return stored.get("kind").and_then(Value::as_str) == Some(LOGIN_KIND)
        && stored.get("name").and_then(Value::as_str) == Some(name.as_str());
    }
    let (kind, pid, job_id, host) = match self {
      WatchSpec::LocalPid { pid } => (LOCAL_PID_KIND, Some(*pid), None, None),
      WatchSpec::RemotePid { host, pid } => {
        (REMOTE_PID_KIND, Some(*pid), None, Some(host.as_str()))
      }
      WatchSpec::SlurmJob { host, job_id } => {
        (SLURM_JOB_KIND, None, Some(*job_id), host.as_deref())
      }
      WatchSpec::Login { .. } | WatchSpec::GithubTests { .. } => {
        unreachable!("a login or GitHub target matched above")
      }
    };
    if stored.get("kind").and_then(Value::as_str) != Some(kind) {
      return false;
    }
    if pid.is_some_and(|pid| stored.get("pid").and_then(Value::as_i64) != Some(pid)) {
      return false;
    }
    if job_id.is_some_and(|job_id| {
      stored.get(triggers::JOB_ID_FIELD).and_then(Value::as_i64) != Some(job_id)
    }) {
      return false;
    }
    match host {
      Some(host) => stored.get("host").and_then(Value::as_str) == Some(host),
      None => stored.get("host").is_none_or(Value::is_null),
    }
  }
}

/// The wire and stored shape of a GitHub target, as the store serializes it.
fn github_target_json(repo: &str, at: &GithubRef) -> Value {
  serde_json::to_value(WatchTarget::GithubTests { repo: repo.to_string(), at: at.clone() })
    .expect("a watch target serializes")
}

/// What one registration call asks the server for: the sent-but-lost readback and the post-registration check both
/// look for a stored trigger with these fields.
#[derive(Clone)]
struct TriggerKey {
  session_id: String,
  message: String,
  watch_targets: Vec<WatchSpec>,
}

impl TriggerKey {
  /// `_readback_trigger`: the newest pending trigger of the session with this message and these targets, in the
  /// endpoint's response shape. Fired triggers stay on disk and a renewed watch repeats its message, so only a pending
  /// record proves that this call landed.
  fn readback(&self, sessions_dir: &Path) -> Option<Value> {
    let triggers_dir = layout::triggers_dir(&sessions_dir.join(&self.session_id));
    if !triggers_dir.is_dir() {
      return None;
    }
    let files = match trigger_files::iter_trigger_file_stats(&triggers_dir) {
      Ok(files) => files,
      Err(error) => {
        eprintln!("warning: could not list {}: {error}", triggers_dir.display());
        return None;
      }
    };
    let mut candidates = Vec::new();
    for (path, _) in files {
      // A file that cannot be read or parsed is skipped.
      let Ok(stored) = metadata::read_metadata_value(&path) else { continue };
      if stored.get("status").and_then(Value::as_str) != Some("pending") {
        continue;
      }
      if stored.get("message").and_then(Value::as_str) != Some(self.message.as_str()) {
        continue;
      }
      let stored_targets = stored
        .get(triggers::WATCH_TARGETS_FIELD)
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
      if stored_targets.len() != self.watch_targets.len() {
        continue;
      }
      let all_matched = self
        .watch_targets
        .iter()
        .all(|requested| stored_targets.iter().any(|target| requested.matches_stored(target)));
      if all_matched {
        candidates.push(stored);
      }
    }
    // The newest by `created_at`, comparing the stored string.
    let newest = candidates
      .iter()
      .filter_map(|stored| Some((stored.get("created_at")?.as_str()?, stored)))
      .max_by_key(|(created_at, _)| *created_at)
      .map(|(_, stored)| stored)?;
    Some(
      json!({ (triggers::TRIGGER_ID_FIELD): newest.get("id")?, (FIRE_AT_FIELD): newest.get(FIRE_AT_FIELD)? }),
    )
  }
}

/// The parsed flags. `max_wait` and the watch specs are validated by their parsers.
struct Args {
  session: Option<String>,
  max_wait: i64,
  message: String,
  watch: Option<Vec<WatchSpec>>,
  cmd: Option<String>,
  host: Option<String>,
  cwd: Option<String>,
  /// The delegate body of `delegate --when`, sent with the registration.
  delegate: Option<Value>,
}

impl Args {
  fn from_matches(matches: &ArgMatches) -> Args {
    Args {
      session: matches.get_one::<String>("session").cloned(),
      max_wait: *matches.get_one::<i64>("max-wait").expect("clap requires --max-wait"),
      message: matches.get_one::<String>("message").cloned().expect("clap requires --message"),
      watch: matches.get_many::<WatchSpec>("watch").map(|specs| specs.cloned().collect()),
      cmd: matches.get_one::<String>("cmd").cloned(),
      host: matches.get_one::<String>("host").cloned(),
      cwd: matches.get_one::<String>("cwd").cloned(),
      delegate: None,
    }
  }
}

/// The trigger verb's parser for the `session` command: unique long-option prefixes, and the last
/// value of a repeated flag. The `cancel` subcommand takes no registration flag, so `--max-wait` and `--message`
/// stay required for a registration and a cancel refuses them.
pub fn command() -> Command {
  with_infer_long_args(
    Command::new("trigger")
      .about("Schedule a delayed trigger for a CharlieBot session; `trigger cancel` cancels a pending one")
      .long_about(format!(
        "Schedule a delayed trigger for a CharlieBot session; `trigger cancel` cancels a pending one. A session holds at \
         most {} pending triggers; a registration past that limit is refused, so pass every target to one trigger: \
         --watch A B.",
        triggers::MAX_PENDING_TRIGGERS
      ))
      .args_conflicts_with_subcommands(true)
      .subcommand_negates_reqs(true)
      .subcommand(cancel_command())
      .arg(
        Arg::new("session")
          .long("session")
          .value_name("SESSION_ID")
          .help("Session ID (optional; taken from the CHARLIEBOT_SESSION_ID the server writes)")
          .overrides_with("session"),
      )
      .arg(
        Arg::new("max-wait")
          .long("max-wait")
          .value_name("SECONDS")
          .required(true)
          .allow_negative_numbers(true)
          .value_parser(parse_max_wait)
          .overrides_with("max-wait")
          .help(format!(
            "Latest wake, in seconds from now. With --watch or --cmd: at most {} (seven days); set it to the \
             longest the job may run. Past {} (four hours) the server checks the targets every four hours and keeps \
             waiting without a wake while they answer; a target that does not answer wakes as a timeout. Without \
             a watch: at most {}. A longer wait is refused",
            triggers::MAX_WATCH_WAIT_SECONDS,
            triggers::MAX_TRIGGER_DELAY_SECONDS,
            triggers::MAX_TRIGGER_DELAY_SECONDS
          )),
      )
      .arg(
        Arg::new("message")
          .long("message")
          .value_name("MESSAGE")
          .required(true)
          .value_parser(parse_message)
          .overrides_with("message")
          .help(format!(
            "Short label naming which watch fired, at most {} characters",
            triggers::MAX_TRIGGER_MESSAGE_CHARS
          )),
      )
      .arg(
        Arg::new("watch")
          .long("watch")
          .value_name("SPEC")
          .num_args(1..)
          .value_parser(parse_watch_target)
          .overrides_with("watch")
          .help(
            "Targets to watch: PID, HOST:PID, slurm:JOBID, HOST:slurm:JOBID, login:NAME, or the tests of a GitHub \
             pull request (octo/app#12) or commit (octo/app@0123456789abcdef0123456789abcdef01234567)",
          ),
      )
      .arg(
        Arg::new("cmd")
          .long("cmd")
          .value_name("CMD")
          .overrides_with("cmd")
          .help("Start CMD detached and watch the started process. Mutually exclusive with --watch.")
          .long_help(CMD_LONG_HELP),
      )
      .arg(
        Arg::new("host")
          .long("host")
          .value_name("HOST")
          .overrides_with("host")
          .help("Run --cmd on this ssh host. Requires --cmd."),
      )
      .arg(
        Arg::new("cwd")
          .long("cwd")
          .value_name("DIR")
          .overrides_with("cwd")
          .help("Working directory for --cmd. Requires --cmd."),
      ),
  )
}

/// The `--cmd` help that `--help` shows. The process that `--cmd` starts inherits a run token, and that token stops
/// working when its run ends, so the help states the contract such a process is written to.
const CMD_LONG_HELP: &str = "\
Start CMD detached and watch the started process. The server accepts the registration before CMD runs, so a refused
registration starts nothing. Mutually exclusive with --watch.

The answer comes when CMD ends, or after 5 seconds. A CMD that has ended by then adds exit_code and log_tail to it; the
registration stays, so the wake still comes.

The contract for CMD: CMD may outlive the run that registers it. Once that run has ended, the server refuses a CharlieBot
API call that CMD makes with the run token, with `run token does not reference an active run`. So CMD writes its result
to a file and exits; the trigger wakes the session, and the woken run reads the file and makes the call. To start a
written task once CMD exits 0 without a wake, use `charliebot delegate --when CMD`.

On a `keep_improving` line a CMD that is one `sleep` and nothing else is refused: register a plain delay (--max-wait
without --cmd), and use the time before it for other work.";

/// The `cancel` subcommand: one trigger id.
fn cancel_command() -> Command {
  Command::new("cancel")
    .about("Cancel one of this session's pending triggers by id")
    .long_about(CANCEL_LONG_ABOUT)
    .arg(
      Arg::new("trigger-id")
        .value_name("TRIGGER_ID")
        .required(true)
        .help("The trigger_id that registration printed"),
    )
}

/// The `cancel` help. The cancel is the server's: it stops the wake, and it ends the `--cmd` command of the trigger.
const CANCEL_LONG_ABOUT: &str = "\
Cancel the pending trigger TRIGGER_ID of the caller's own session, as registration resolves the session.

A cancel stops the wake. A `--cmd` trigger's command ends with it: its whole process group stops, on this host or on
the remote host. A `--watch` target is never ended; the process or job it watches keeps running.

A refusal exits 1 and prints the server's reason: a trigger of another session, an unknown trigger, or a trigger that
has already fired or been cancelled.

A cancel whose `--cmd` command could not be ended also exits 1. The trigger stays cancelled, and the answer names the
host and process that may still run; cancel the trigger again to retry the end once the host answers.";

/// Run one parsed `session trigger` invocation: the registration, or the `cancel` subcommand.
pub fn run(matches: &ArgMatches) -> Result<(), CliExit> {
  if let Some(("cancel", cancel_matches)) = matches.subcommand() {
    return cancel_trigger(cancel_matches);
  }
  let args = Args::from_matches(matches);
  if args.cmd.is_some() && args.watch.is_some() {
    return Err(CliExit::usage(
      "--cmd and --watch are mutually exclusive: the trigger watches the one process --cmd starts",
    ));
  }
  if args.host.is_some() && args.cmd.is_none() {
    return Err(CliExit::usage(
      "--host requires --cmd: it names the host the started command runs on",
    ));
  }
  if args.cwd.is_some() && args.cmd.is_none() {
    return Err(CliExit::usage(
      "--cwd requires --cmd: it names the started command's working directory",
    ));
  }
  // The parser admits the watch limit. A pure delay has the shorter one, which only the whole flag set can tell.
  let watched = args.cmd.is_some() || args.watch.is_some();
  if args.max_wait > triggers::max_delay_seconds(watched) {
    return Err(CliExit::usage(format!(
      "argument --max-wait: {} exceeds the {} second limit of a trigger without --watch or --cmd",
      args.max_wait,
      triggers::MAX_TRIGGER_DELAY_SECONDS
    )));
  }
  // Before `--cmd` starts anything: a round refuses here, so no command runs that the registration cannot watch.
  base_url::refuse_in_round()?;
  let session_id = resolve::resolve_from_env(args.session.as_deref())?;
  let sessions_dir = config::sessions_dir_in(&charliebot_home_or_exit()?);
  if args.cmd.as_deref().is_some_and(is_one_sleep) {
    refuse_sleep_on_marked_line(&sessions_dir, &session_id)?;
  }
  match &args.cmd {
    Some(cmd) => start_and_register(&sessions_dir, &session_id, &args, cmd),
    None => register_watch(&sessions_dir, &session_id, &args),
  }
}

/// The registration of `delegate --when`: CMD starts and is watched as `--cmd` does it, up to the watch limit, and the
/// server stores `delegate` to start when CMD exits 0.
pub fn register_when(session_id: &str, cmd: &str, delegate: Value) -> Result<(), CliExit> {
  base_url::refuse_in_round()?;
  let sessions_dir = config::sessions_dir_in(&charliebot_home_or_exit()?);
  if is_one_sleep(cmd) {
    refuse_sleep_on_marked_line(&sessions_dir, session_id)?;
  }
  let summary = text_repr::one_line_text(cmd);
  let mut message = format!("delegate --when: {summary}");
  if let Some((end, _)) = message.char_indices().nth(triggers::MAX_TRIGGER_MESSAGE_CHARS - 1) {
    message.truncate(end);
  }
  let args = Args {
    session: None,
    max_wait: triggers::MAX_WATCH_WAIT_SECONDS,
    message,
    watch: None,
    cmd: Some(cmd.to_string()),
    host: None,
    cwd: None,
    delegate: Some(delegate),
  };
  start_and_register(&sessions_dir, session_id, &args, cmd)
}

/// Whether `cmd` is one `sleep` command and nothing else.
fn is_one_sleep(cmd: &str) -> bool {
  let Ok(parsed) = lex(cmd, 1, Bodies::Data) else {
    return false;
  };
  let [command] = parsed.commands.as_slice() else {
    return false;
  };
  let [program, durations @ ..] = command.words.as_slice() else {
    return false;
  };
  command.redirects.is_empty()
    && matches!(program.as_str(), "sleep" | "/bin/sleep" | "/usr/bin/sleep")
    && !durations.is_empty()
    && durations.iter().all(|word| is_sleep_duration(word))
}

/// Whether `word` is one duration that `sleep` takes: a number with an optional unit, or `infinity`.
fn is_sleep_duration(word: &str) -> bool {
  let number = word.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(word);
  matches!(word, "inf" | "infinity")
    || (number.chars().all(|c| c.is_ascii_digit() || c == '.') && number.parse::<f64>().is_ok())
}

/// A watched `sleep` would pass for work that a marked line waits on, so it is refused there. A mark that cannot be
/// read refuses nothing.
fn refuse_sleep_on_marked_line(sessions_dir: &Path, session_id: &str) -> Result<(), CliExit> {
  match pending_wake::covered(|id| sessions_dir.join(id), session_id) {
    Ok(true) => Err(CliExit::usage(
      "--cmd that only sleeps is refused on a keep_improving line: register a plain delay instead \
       (--max-wait <seconds> without --cmd). The time before it is for other work",
    )),
    Ok(false) => Ok(()),
    Err(error) => {
      eprintln!("warning: could not read the keep_improving mark: {error:#}");
      Ok(())
    }
  }
}

/// Register the delay, or the watched targets, without starting anything.
fn register_watch(sessions_dir: &Path, session_id: &str, args: &Args) -> Result<(), CliExit> {
  let watch_targets = args.watch.clone().unwrap_or_default();
  let request = TriggerRequest {
    session_id,
    delay_seconds: args.max_wait,
    message: &args.message,
    watch_targets: args.watch.as_ref().map(|watch| watch.iter().map(WatchSpec::to_json).collect()),
    delegate: None,
  };
  let key =
    TriggerKey { session_id: session_id.to_string(), message: args.message.clone(), watch_targets };
  let result = post_registration(&request, &key, sessions_dir)?;
  json_out::print_result(&result);
  Ok(())
}

/// Start `--cmd` held at its gate and register its wake on the held wrapper's PID. The server accepts the registration
/// before the command runs. A refused or unverified registration aborts the held wrapper before any release. A release
/// that fails aborts it too, which leaves no command running.
fn start_and_register(
  sessions_dir: &Path,
  session_id: &str,
  args: &Args,
  cmd: &str,
) -> Result<(), CliExit> {
  let started_at = OffsetDateTime::now_utc();
  let started_text = timefmt::isoformat(started_at).replace("+00:00", "Z");
  let launch_id = launcher::mint_launch_id(started_at);
  let (mut held, cwd) = match &args.host {
    None => {
      // `args.cwd or os.getcwd()`: an empty --cwd names the current directory.
      let cwd = match args.cwd.as_deref().filter(|dir| !dir.is_empty()) {
        Some(dir) => dir.to_string(),
        None => std::env::current_dir().map_err(io_failure)?.display().to_string(),
      };
      let launch_dir = launch_dir(sessions_dir, session_id, &launch_id);
      // Resolved before the start: a session without its cgroup path starts nothing.
      let procs = session_cgroup::procs_from_env().map_err(io_failure)?;
      let held = launcher::launch_local(
        cmd,
        Path::new(&cwd),
        &launch_dir.join("log"),
        &launch_dir.join("exit"),
        &procs,
      )
      .map_err(launch_failure)?;
      (held, cwd)
    }
    Some(host) => {
      let held = launcher::launch_remote(host, cmd, args.cwd.as_deref(), &launch_id)
        .map_err(launch_failure)?;
      // The record's "~" names the ssh login directory: without --cwd no local path describes it.
      (held, args.cwd.clone().filter(|dir| !dir.is_empty()).unwrap_or_else(|| "~".to_string()))
    }
  };

  // The registration binds to the held wrapper's PID, which is the process that the release starts CMD in.
  let registered = register_held(&held.launch, session_id, args, sessions_dir)
    .and_then(|ids| held.release().map_err(launch_failure).map(|()| ids));
  let (trigger_id, fire_at) = match registered {
    Ok(ids) => ids,
    Err(error) => {
      launcher::abort_launch(&held.launch).map_err(launch_failure)?;
      return Err(error);
    }
  };
  let launch = held.launch;
  let record = json!({
    "launch_id": launch_id,
    "session_id": session_id,
    "host": launch.host,
    "pid": launch.pid,
    "cwd": cwd,
    "cmd": cmd,
    "started_at": started_text,
    "log": launch.log,
    (EXIT_FILE_FIELD): launch.exit_file,
    (triggers::TRIGGER_ID_FIELD): trigger_id,
  });
  let Value::Object(record) = record else { unreachable!("the record literal is an object") };
  let dir = launch_dir(sessions_dir, session_id, &launch_id);
  fs::create_dir_all(&dir).map_err(io_failure)?;
  let record_text =
    text_repr::json_dumps(&Value::Object(record.clone()), &text_repr::COMPACT_ASCII_JSON);
  fs::write(launch_record_path(&dir), format!("{record_text}\n")).map_err(io_failure)?;

  // The output object: trigger_id and fire_at first, then the record's fields (its trigger_id keeps the first slot).
  let mut output = Map::new();
  output.insert(triggers::TRIGGER_ID_FIELD.to_string(), trigger_id);
  output.insert(FIRE_AT_FIELD.to_string(), fire_at);
  for (key, value) in record {
    output.insert(key, value);
  }
  report_early_end(&launch, &mut output);
  json_out::print_result(&Value::Object(output));
  Ok(())
}

/// Add `exit_code` and `log_tail` to the answer when the command has ended within [`EARLY_END_WAIT`]. The registration
/// stands, so a wait or read that fails is a warning and the answer goes without them.
fn report_early_end(launch: &Launch, output: &mut Map<String, Value>) {
  let ended = match launcher::await_end(launch, EARLY_END_WAIT) {
    Ok(Some(ended)) => ended,
    Ok(None) => return,
    Err(LaunchError::Ssh(error) | LaunchError::Io(error)) => {
      eprintln!("warning: could not check whether the command has ended: {error}");
      return;
    }
  };
  output.insert("exit_code".to_string(), json!(ended.exit_code));
  // The log goes out only under the mask: without it the answer names the exit code alone.
  let mask = charliebot_core::home::charliebot_home_dir()
    .map_err(|error| error.to_string())
    .and_then(|home| SecretMask::load(&home).map_err(|error| error.to_string()));
  // A value the mask cannot cover may be in the log, so an incomplete mask shows nothing either.
  let mask = mask.and_then(|mask| match mask.uncovered() {
    [] => Ok(mask),
    uncovered => Err(uncovered.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ")),
  });
  match mask {
    Ok(mask) => {
      let masked = mask.mask_str(&ended.log_end).unwrap_or(ended.log_end);
      output.insert("log_tail".to_string(), json!(tail_lines(&masked)));
    }
    Err(error) => eprintln!("warning: the log is not shown: {error}"),
  }
}

/// The last lines of `text`: at most [`TAIL_MAX_LINES`] and [`TAIL_MAX_BYTES`], newlines counted.
fn tail_lines(text: &str) -> Vec<&str> {
  let mut start = text.len().saturating_sub(TAIL_MAX_BYTES);
  while !text.is_char_boundary(start) {
    start += 1;
  }
  let lines: Vec<&str> = text[start..].lines().collect();
  lines[lines.len().saturating_sub(TAIL_MAX_LINES)..].to_vec()
}

/// `session trigger cancel TRIGGER_ID`: the server cancels the trigger if it is pending in the caller's own session.
fn cancel_trigger(matches: &ArgMatches) -> Result<(), CliExit> {
  base_url::refuse_in_round()?;
  let session_id = resolve::resolve_from_env(None)?;
  let trigger_id =
    matches.get_one::<String>("trigger-id").expect("clap requires the trigger id").clone();
  let sessions_dir = config::sessions_dir_in(&charliebot_home_or_exit()?);
  let endpoint =
    route::fill(triggers::CANCEL_TRIGGER_PATH, &[session_id.as_str(), trigger_id.as_str()]);
  let record = trigger_files::trigger_path(&sessions_dir.join(&session_id), &trigger_id);
  client::post(&endpoint, json!({}), Some(Box::new(move || Ok(cancelled_on_disk(&record)))), &[])?;
  json_out::print_result(
    &json!({ (triggers::TRIGGER_ID_FIELD): trigger_id, "status": "cancelled" }),
  );
  Ok(())
}

/// The readback of a cancel whose response was lost: a trigger file that reads `cancelled` means the cancel landed.
/// Any other state answers None, and the client reports the outcome as unknown.
fn cancelled_on_disk(record: &Path) -> Option<Value> {
  let stored = match trigger_files::read_trigger_value(record) {
    Ok(stored) => stored,
    Err(error) => {
      eprintln!("warning: could not read {}: {error}", record.display());
      return None;
    }
  };
  (stored.get("status").and_then(Value::as_str) == Some("cancelled")).then(|| json!({ "ok": true }))
}

/// The registration POST under the client contract: a 422 exits 2, and a sent-but-lost call reads back.
fn post_registration(
  payload: &TriggerRequest<'_>,
  key: &TriggerKey,
  sessions_dir: &Path,
) -> Result<Value, CliExit> {
  let readback_key = key.clone();
  let readback_dir = sessions_dir.to_path_buf();
  client::post_typed(
    ENDPOINT,
    payload,
    Some(Box::new(move || Ok(readback_key.readback(&readback_dir)))),
    &[(422, EXIT_VERIFY_REJECTED)],
  )
}

/// Post the registration that watches the held wrapper, then read back the pending trigger it made. Returns the trigger
/// id and fire time that the server answered with. A refusal, a failed readback or an answer without those fields is an
/// error, and the caller aborts the wrapper.
fn register_held(
  launch: &Launch,
  session_id: &str,
  args: &Args,
  sessions_dir: &Path,
) -> Result<(Value, Value), CliExit> {
  let key = TriggerKey {
    session_id: session_id.to_string(),
    message: args.message.clone(),
    watch_targets: vec![launch_watch(launch)],
  };
  let request = TriggerRequest {
    session_id,
    delay_seconds: args.max_wait,
    message: &args.message,
    watch_targets: Some(vec![launch_target(launch)]),
    delegate: args.delegate.as_ref(),
  };
  let result = post_registration(&request, &key, sessions_dir)
    .map_err(|failure| CliExit::contract(failure.body, EXIT_VERIFY_REJECTED))?;
  if key.readback(sessions_dir).is_none() {
    return Err(CliExit::usage(
      "registration rejected: no pending trigger watching the started pid on readback",
    ));
  }
  let trigger_id = response_field(&result, triggers::TRIGGER_ID_FIELD)?.clone();
  let fire_at = response_field(&result, FIRE_AT_FIELD)?.clone();
  Ok((trigger_id, fire_at))
}

/// The `watch_targets` entry the POST carries: the target shape plus the two paths its wake reads.
fn launch_target(launch: &Launch) -> Value {
  match &launch.host {
    None => json!({
      "kind": LOCAL_PID_KIND,
      "pid": launch.pid,
      (EXIT_FILE_FIELD): launch.exit_file,
      "log": launch.log,
      (PID_START_FIELD): launch.pid_start
    }),
    Some(host) => {
      json!({
        "kind": REMOTE_PID_KIND,
        "host": host,
        "pid": launch.pid,
        (EXIT_FILE_FIELD): launch.exit_file,
        "log": launch.log,
        (PID_START_FIELD): launch.pid_start
      })
    }
  }
}

/// The target the readback matches the stored trigger against: the kind, pid and host of the launch.
fn launch_watch(launch: &Launch) -> WatchSpec {
  let pid = i64::from(launch.pid);
  match &launch.host {
    None => WatchSpec::LocalPid { pid },
    Some(host) => WatchSpec::RemotePid { host: host.clone(), pid },
  }
}

fn launch_dir(sessions_dir: &Path, session_id: &str, launch_id: &str) -> PathBuf {
  layout::launches_dir(&sessions_dir.join(session_id)).join(launch_id)
}

/// The launch record's file name in a launch directory. Only this command writes the record; the
/// `job_notices` handler reads it to find a job's session. Its name is the metadata file name the core owns.
const LAUNCH_RECORD_FILE_NAME: &str = charliebot_core::metadata_slot::METADATA_FILE_NAME;

/// The launch record's path in one launch directory.
fn launch_record_path(launch_dir: &Path) -> PathBuf {
  launch_dir.join(LAUNCH_RECORD_FILE_NAME)
}

fn launch_failure(error: LaunchError) -> CliExit {
  match error {
    LaunchError::Ssh(message) => CliExit::contract(json!({ "error": message }), EXIT_SSH_FAILED),
    LaunchError::Io(message) => CliExit::error(message),
  }
}

fn io_failure(error: io::Error) -> CliExit {
  CliExit::error(error.to_string())
}

fn response_field<'a>(response: &'a Value, key: &str) -> Result<&'a Value, CliExit> {
  response.get(key).ok_or_else(|| CliExit::error(format!("the response lacks {key}")))
}

/// Refuses a wait past the watch limit here, before `--cmd` starts anything the registration would have to kill.
/// `run` refuses a pure delay past its shorter limit.
fn parse_max_wait(text: &str) -> Result<i64, String> {
  let seconds = int_text::int_value(text).ok_or_else(|| {
    format!("argument --max-wait: invalid int value: {}", text_repr::str_repr(text))
  })?;
  if seconds > triggers::MAX_WATCH_WAIT_SECONDS {
    return Err(format!(
      "argument --max-wait: {seconds} exceeds the {} second limit",
      triggers::MAX_WATCH_WAIT_SECONDS
    ));
  }
  Ok(seconds)
}

/// `--message` is a short label: `_validate_message` counts characters, not bytes.
fn parse_message(value: &str) -> Result<String, String> {
  let count = value.chars().count();
  if count > triggers::MAX_TRIGGER_MESSAGE_CHARS {
    return Err(format!(
      "--message must be a short label at most {} characters (got {count})",
      triggers::MAX_TRIGGER_MESSAGE_CHARS
    ));
  }
  Ok(value.to_string())
}

/// `_parse_watch_target`: `PID`, `HOST:PID`, `slurm:JOB`, `HOST:slurm:JOB`, `login:NAME`, `OWNER/REPO#NUMBER` or
/// `OWNER/REPO@SHA`. A host named `slurm` or `login` is not a target. A GitHub target holds a `/` and no `:`, which no
/// other spelling does.
fn parse_watch_target(raw: &str) -> Result<WatchSpec, String> {
  if let Some(name) = raw.strip_prefix(LOGIN_ROW_PREFIX) {
    if name.is_empty() {
      return Err(format!(
        "--watch login name must be non-empty (got {})",
        text_repr::str_repr(raw)
      ));
    }
    return Ok(WatchSpec::Login { name: name.to_string() });
  }
  if raw.contains('/') && !raw.contains(':') {
    return parse_github_target(raw);
  }
  let Some((scheme, rest)) = raw.split_once(':') else {
    return Ok(WatchSpec::LocalPid { pid: positive_int(raw, raw, "pid")? });
  };
  if scheme == "slurm" {
    return Ok(WatchSpec::SlurmJob {
      host: None,
      job_id: positive_int(rest, raw, "slurm job id")?,
    });
  }
  if scheme.is_empty() {
    return Err(format!("--watch host must be non-empty (got {})", text_repr::str_repr(raw)));
  }
  if let Some(job) = rest.strip_prefix("slurm:") {
    let job_id = positive_int(job, raw, "slurm job id")?;
    return Ok(WatchSpec::SlurmJob { host: Some(scheme.to_string()), job_id });
  }
  Ok(WatchSpec::RemotePid { host: scheme.to_string(), pid: positive_int(rest, raw, "pid")? })
}

/// `OWNER/REPO#NUMBER` or `OWNER/REPO@SHA`, with a full commit id.
fn parse_github_target(raw: &str) -> Result<WatchSpec, String> {
  let (repo, at) = if let Some((repo, number)) = raw.split_once('#') {
    let number = positive_int(number, raw, "pull request number")?;
    (repo, GithubRef::Pull(number.unsigned_abs()))
  } else if let Some((repo, sha)) = raw.split_once('@') {
    (repo, GithubRef::Commit(sha.to_string()))
  } else {
    return Err(format!(
      "--watch takes a pull request as owner/repo#NUMBER and a commit as owner/repo@SHA (got {})",
      text_repr::str_repr(raw)
    ));
  };
  match at.refusal(repo) {
    Some(refusal) => Err(format!("--watch {refusal}")),
    None => Ok(WatchSpec::GithubTests { repo: repo.to_string(), at }),
  }
}

/// `_positive_int`: an int above zero, with the watch spec named in the error.
fn positive_int(value: &str, raw: &str, what: &str) -> Result<i64, String> {
  let number = int_text::int_value(value)
    .ok_or_else(|| format!("--watch {what} must be int (got {})", text_repr::str_repr(raw)))?;
  if number <= 0 {
    return Err(format!("--watch {what} must be positive (got {})", text_repr::str_repr(raw)));
  }
  Ok(number)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn watch_specs_take_the_dict_shape() {
    assert_eq!(parse_watch_target("12345"), Ok(WatchSpec::LocalPid { pid: 12345 }));
    assert_eq!(
      parse_watch_target("host-a:12345"),
      Ok(WatchSpec::RemotePid { host: "host-a".to_string(), pid: 12345 })
    );
    assert_eq!(
      parse_watch_target("slurm:98765"),
      Ok(WatchSpec::SlurmJob { host: None, job_id: 98765 })
    );
    assert_eq!(
      parse_watch_target("host-a:slurm:98765"),
      Ok(WatchSpec::SlurmJob { host: Some("host-a".to_string()), job_id: 98765 })
    );
    assert_eq!(
      parse_watch_target("login:github-ssh-cert"),
      Ok(WatchSpec::Login { name: "github-ssh-cert".to_string() })
    );
    assert_eq!(
      WatchSpec::Login { name: "github-ssh-cert".to_string() }.to_json(),
      json!({ "kind": LOGIN_KIND, "name": "github-ssh-cert" })
    );
    assert!(
      WatchSpec::Login { name: "github-ssh-cert".to_string() }
        .matches_stored(&json!({ "kind": "login", "name": "github-ssh-cert" }))
    );
    assert!(
      !WatchSpec::Login { name: "github-ssh-cert".to_string() }
        .matches_stored(&json!({ "kind": "login", "name": "okta" }))
    );
    assert_eq!(
      parse_watch_target("octo/app#12"),
      Ok(WatchSpec::GithubTests { repo: "octo/app".to_string(), at: GithubRef::Pull(12) })
    );
    let sha = "0123456789abcdef0123456789abcdef01234567";
    assert_eq!(
      parse_watch_target(&format!("octo/app@{sha}")).map(|spec| spec.to_json()),
      Ok(json!({ "kind": "github_tests", "repo": "octo/app", "commit": sha }))
    );
    assert!(parse_watch_target("octo/app@0123456").is_err_and(|error| error.contains("40")));
    assert!(parse_watch_target("0").is_err());
    assert!(parse_watch_target(":12").is_err());
    assert!(parse_watch_target("host-a:abc").is_err());
    assert!(parse_watch_target("login:").is_err());
  }

  #[test]
  fn cancel_takes_one_trigger_id_and_refuses_registration_flags() {
    let matches =
      command().try_get_matches_from(["trigger", "cancel", "tr-1"]).expect("cancel parses");
    let (name, cancel) = matches.subcommand().expect("cancel is the subcommand");
    assert_eq!(name, "cancel");
    assert_eq!(cancel.get_one::<String>("trigger-id").map(String::as_str), Some("tr-1"));
    assert!(
      command()
        .try_get_matches_from([
          "trigger",
          "--max-wait",
          "60",
          "--message",
          "wake",
          "cancel",
          "tr-1"
        ])
        .is_err(),
      "a cancel next to registration flags is refused, not silently ignored"
    );
    assert!(
      command().try_get_matches_from(["trigger", "--message", "wake"]).is_err(),
      "a registration without --max-wait is still refused"
    );
  }

  #[test]
  fn max_wait_takes_the_watch_limit_and_refuses_past_it() {
    assert_eq!(parse_max_wait("604800"), Ok(604_800));
    assert!(parse_max_wait("604801").is_err());
  }

  #[test]
  fn message_limit_counts_characters() {
    assert!(parse_message(&"中".repeat(triggers::MAX_TRIGGER_MESSAGE_CHARS)).is_ok());
    assert!(parse_message(&"中".repeat(triggers::MAX_TRIGGER_MESSAGE_CHARS + 1)).is_err());
  }

  #[test]
  fn trigger_long_help_states_the_cmd_ended_run_contract() {
    let help = command().render_long_help().to_string();
    assert!(help.contains("outlive the run that registers it"), "{help}");
    assert!(help.contains(charliebot_core::run_token::RUN_IDENTITY_UNKNOWN_DETAIL), "{help}");
    assert!(help.contains("writes its result"), "{help}");
    assert!(help.contains("woken run reads the file and makes the call"), "{help}");
  }
}
