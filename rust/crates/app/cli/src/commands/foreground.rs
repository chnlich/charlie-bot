//! The foreground command cap's three subcommands: `foreground-cap`, the `PreToolUse` hook that rewrites a shell command;
//! `foreground-call`, the call entry that runs the rewritten command under its parent cgroup; and `foreground-guard`,
//! the guard unit that ends a call at its deadline. The mechanism lives in `charliebot_agents::foreground`.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::exit;
use std::time::Duration;

use crate::commands::secret_mask::report_uncovered;
use charliebot_agents::foreground::call::{
  CallSpec, GUARD_SUBCOMMAND, call_id_from_cgroup, is_guard_start_failure, run_call,
};
use charliebot_agents::foreground::guard::{CgroupGuardHost, run_guard};
use charliebot_agents::foreground::hook::answer;
use charliebot_agents::foreground::{
  FOREGROUND_DEADLINE_SECS, FOREGROUND_STOP_SECS, REFUSAL_MARKER, SESSION_CGROUP_ENV,
  call_parent_dir, decode_hex,
};
use charliebot_cli_common::client::post;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::home;
use charliebot_core::run_token::SESSION_ID_ENV;
use charliebot_core::secret_mask::SecretMask;
use charliebot_diag::GUARD_START_FAILURE_PATH;
use clap::Parser;
use serde_json::json;

use super::hook_io;

/// The exit status that tells a `PreToolUse` hook to block the call, with its stderr as the reason.
const HOOK_BLOCK_EXIT: i32 = 2;

#[derive(Parser)]
#[command(
  name = "foreground-call",
  about = "Run one agent shell command under the foreground deadline"
)]
struct CallCli {
  /// The shell command, hex-encoded as the `foreground-cap` hook writes it
  #[arg(long)]
  cmd_hex: String,
  /// Seconds until the command is ended; the code constant unless a test injects a shorter one
  #[arg(long, hide = true, default_value_t = FOREGROUND_DEADLINE_SECS)]
  deadline_secs: u64,
  /// Seconds from SIGTERM to the kill; the code constant unless a test injects a shorter one
  #[arg(long, hide = true, default_value_t = FOREGROUND_STOP_SECS)]
  stop_secs: u64,
}

#[derive(Parser)]
#[command(name = GUARD_SUBCOMMAND, about = "Hold one foreground call's deadline")]
struct GuardCli {
  /// The call cgroup directory
  #[arg(long)]
  cgroup: PathBuf,
  /// The session this call belongs to
  #[arg(long)]
  session_id: Option<String>,
  /// Seconds until SIGTERM
  #[arg(long)]
  deadline_secs: u64,
  /// Seconds from SIGTERM to `cgroup.kill`
  #[arg(long)]
  stop_secs: u64,
}

/// `foreground-cap`: read one hook event on stdin and write its answer. A hook error blocks the call with exit 2, so a
/// failed rewrite never runs the command without its deadline.
pub fn cap_main() {
  let event = match hook_io::read_event(std::io::stdin().lock()) {
    Ok(event) => event,
    Err(error) => block(&format!("foreground-cap: {error}")),
  };
  let session_cgroup_set =
    std::env::var_os(SESSION_CGROUP_ENV).is_some_and(|value| !value.is_empty());
  match answer(&event, session_cgroup_set) {
    Ok(Some(answer)) => {
      if let Err(error) = hook_io::write_line(&mut std::io::stdout().lock(), &answer) {
        block(&format!("foreground-cap: could not write the hook answer: {error}"));
      }
    }
    Ok(None) => {}
    Err(error) => block(&format!("foreground-cap: {error}")),
  }
}

/// `foreground-call`: run the command under the call cgroup and exit with the status the agent sees. The call's cgroup
/// sits under the session cgroup the launch names, or under the user's cgroup base when the launch names none.
pub fn call_main(args: &[OsString]) {
  let cli = parse::<CallCli>("foreground-call", args);
  let command = match decode_hex(&cli.cmd_hex) {
    Ok(command) => command,
    Err(error) => refuse(&format!("foreground-call: {error}")),
  };
  let session_cgroup =
    std::env::var_os(SESSION_CGROUP_ENV).filter(|value| !value.is_empty()).map(PathBuf::from);
  let session_id = match std::env::var_os(SESSION_ID_ENV) {
    Some(value) if !value.is_empty() => Some(
      value
        .into_string()
        .unwrap_or_else(|_| refuse(&format!("{SESSION_ID_ENV} is not valid UTF-8"))),
    ),
    _ => None,
  };
  let guard_exe = match std::env::current_exe() {
    Ok(path) => path,
    Err(error) => {
      refuse(&format!("foreground-call: cannot locate the charliebot executable: {error}"))
    }
  };
  let mask = home::charliebot_home_dir()
    .map_err(|error| error.to_string())
    .and_then(|home| SecretMask::load(&home).map_err(|error| error.to_string()))
    .unwrap_or_else(|error| {
      // The command still runs: a broken credentials file is often what the agent is there to repair.
      eprintln!("foreground-call: {error}");
      SecretMask::default()
    });
  report_uncovered("foreground-call", &mask);
  let spec = CallSpec {
    mask,
    parent: call_parent_dir(session_cgroup),
    command,
    session_id,
    deadline_secs: cli.deadline_secs,
    stop_secs: cli.stop_secs,
    guard_exe,
  };
  match run_call(&spec) {
    Ok(code) => exit(code),
    Err(error) => refuse_call(&error),
  }
}

/// The refusal of a call that never ran. A guard unit that did not start is also reported to the server, which alerts
/// the host owner after a streak of such failures. A report that does not land is named after the refusal.
fn refuse_call(error: &io::Error) -> ! {
  let mut message = format!("foreground-call: {error}");
  if is_guard_start_failure(error)
    && let Err(report) = report_guard_start_failure(&error.to_string())
  {
    message = format!("{message}; the failure report did not reach the server: {}", report.body);
  }
  refuse(&message)
}

/// Post one guard unit's start failure to the server, which counts it in its streak.
fn report_guard_start_failure(message: &str) -> Result<(), CliExit> {
  post(GUARD_START_FAILURE_PATH, json!({ "error": message }), None, &[]).map(|_| ())
}

/// `foreground-guard`: hold one call's deadline. Run by the guard unit that `foreground-call` starts.
pub fn guard_main(args: &[OsString]) {
  let cli = parse::<GuardCli>(GUARD_SUBCOMMAND, args);
  let call_id = call_id_from_cgroup(&cli.cgroup)
    .unwrap_or_else(|error| fail(&format!("foreground-guard: {error}")));
  let mut host = CgroupGuardHost::new(&cli.cgroup);
  let deadline = Duration::from_secs(cli.deadline_secs);
  let stop = Duration::from_secs(cli.stop_secs);
  if let Err(error) = run_guard(&mut host, call_id, cli.session_id.as_deref(), deadline, stop) {
    fail(&format!("foreground-guard: {error}"));
  }
}

fn parse<T: Parser>(name: &str, args: &[OsString]) -> T {
  let argv =
    std::iter::once(OsString::from(format!("charliebot {name}"))).chain(args.iter().cloned());
  match T::try_parse_from(argv) {
    Ok(cli) => cli,
    Err(error) => error.exit(),
  }
}

fn fail(message: &str) -> ! {
  eprintln!("{message}");
  exit(1)
}

/// A call that never ran: its refusal carries [`REFUSAL_MARKER`], so the server reads the run's tool result as a
/// command that did not run.
fn refuse(message: &str) -> ! {
  eprintln!("{REFUSAL_MARKER}{message}");
  exit(1)
}

fn block(message: &str) -> ! {
  eprintln!("{REFUSAL_MARKER}{message}");
  exit(HOOK_BLOCK_EXIT)
}
