//! The `charliebot` CLI dispatcher.
//!
//! The vocabulary is every subcommand with a caller. No argument, `-h` or `--help` prints the
//! usage block and exits 0; an unknown name exits 2; a vocabulary name with no dispatch arm prints
//! the not-ported JSON error and exits 1.

#[macro_use(println, eprint, eprintln)]
extern crate charliebot_core;

use charliebot_cli::{commands, exit_note, host};
use charliebot_core::running_release::BINARY_NAME;

use std::ffi::OsString;
use std::path::Path;
use std::process::exit;

use charliebot_agents::cli_host::LazyHost;
use charliebot_agents::foreground::call::GUARD_SUBCOMMAND;
use charliebot_agents::hook_commands::{
  COMPACTION_CONTEXT_SUBCOMMAND, FOREGROUND_CALL_SUBCOMMAND, FOREGROUND_CAP_SUBCOMMAND,
  KILL_GUARD_SUBCOMMAND, OUTBOUND_GUARD_SUBCOMMAND, PUSH_GUARD_SUBCOMMAND, READ_BUDGET_SUBCOMMAND,
  READ_ONLY_GUARD_SUBCOMMAND, SCAN_GUARD_SUBCOMMAND, SECRET_MASK_SUBCOMMAND, WAIT_GUARD_SUBCOMMAND,
};
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::json_out;
use serde_json::Value;

/// The subcommand vocabulary, sorted: every registered command with a
/// caller. A caller-less name is an unknown name here.
const COMMANDS: [&str; 53] = [
  "artifact",
  "backend",
  "backup",
  "browser",
  "closed-task-roots",
  COMPACTION_CONTEXT_SUBCOMMAND,
  "compile-run",
  "config",
  "delegate",
  "discord",
  "disk-sweep",
  "feishu",
  "files",
  FOREGROUND_CALL_SUBCOMMAND,
  FOREGROUND_CAP_SUBCOMMAND,
  GUARD_SUBCOMMAND,
  "gc-trash",
  "git-read",
  "github",
  "google",
  "host-auth",
  "improve",
  "kill-check",
  KILL_GUARD_SUBCOMMAND,
  "land",
  "linear",
  "memory",
  OUTBOUND_GUARD_SUBCOMMAND,
  "plan",
  "preflight-charlie-code",
  "publish",
  PUSH_GUARD_SUBCOMMAND,
  READ_BUDGET_SUBCOMMAND,
  READ_ONLY_GUARD_SUBCOMMAND,
  "release-helper",
  "router",
  SCAN_GUARD_SUBCOMMAND,
  "scan-run",
  "screenshots",
  "secret",
  SECRET_MASK_SUBCOMMAND,
  "session",
  "session-files",
  "setup",
  "slack",
  "state",
  commands::switch_helper::SUBCOMMAND,
  "taste",
  "triage",
  "usage",
  "voice",
  WAIT_GUARD_SUBCOMMAND,
  "web",
];

/// Commands that backend hooks and the transient guard call, rather than users.
const INTERNAL_COMMANDS: [&str; 6] = [
  FOREGROUND_CALL_SUBCOMMAND,
  FOREGROUND_CAP_SUBCOMMAND,
  GUARD_SUBCOMMAND,
  OUTBOUND_GUARD_SUBCOMMAND,
  PUSH_GUARD_SUBCOMMAND,
  READ_ONLY_GUARD_SUBCOMMAND,
];

fn public_commands() -> impl Iterator<Item = &'static str> {
  COMMANDS.iter().copied().filter(|command| !INTERNAL_COMMANDS.contains(command))
}

fn main() {
  charliebot_core::config::source::set_config_star_evaluator(charliebot_config_star::evaluate);
  let mut argv = std::env::args_os();
  let program =
    argv.next().map(|argv0| program_name(&argv0)).unwrap_or_else(|| BINARY_NAME.to_string());
  let args: Vec<OsString> = argv.collect();

  if let Some(code) = charliebot_wiring::helper_entry::run(&args) {
    exit(code.into());
  }

  if args
    .first()
    .is_some_and(|arg| arg == charliebot_agents::transport::final_stdout::SUPERVISOR_ARG)
  {
    match charliebot_agents::transport::final_stdout::supervise(&args[1..]) {
      Ok(()) => exit(0),
      Err(error) => {
        eprintln!("final-stdout supervisor: {error:#}");
        exit(1);
      }
    }
  }

  // The internal commands stay unarmed: `foreground-call` relays its command's output.
  if !args.first().is_some_and(|arg| INTERNAL_COMMANDS.iter().any(|name| arg == *name)) {
    charliebot_core::cli_output::enable();
  }

  if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
    print_help(&program);
    exit(0);
  }

  exit_note::register(&args);

  let subcommand = args[0].to_string_lossy().into_owned();
  if !COMMANDS.contains(&subcommand.as_str()) {
    let available = public_commands().collect::<Vec<_>>().join(", ");
    eprintln!(
      "{program}: unknown subcommand {}. Available subcommands: {}",
      charliebot_core::text_repr::str_repr(&subcommand),
      available
    );
    exit(2);
  }

  let host = LazyHost::new(host::compose);
  let result = run_subcommand(&subcommand, &args[1..], &host);
  if let Err(failure) = result {
    eprint!("{}", json_out::render(&failure.body, None));
    exit(failure.code);
  }
}

fn run_subcommand(subcommand: &str, args: &[OsString], host: &LazyHost) -> Result<(), CliExit> {
  match subcommand {
    "artifact" => charliebot_artifacts::cli::artifact::main(args, host),
    "backend" => commands::backend::main(args, host),
    "backup" => commands::backup::main(args, host),
    "browser" => charliebot_browser::cli::main(args),
    "closed-task-roots" => commands::closed_task_roots::main(args),
    COMPACTION_CONTEXT_SUBCOMMAND => commands::compaction_context::main(args),
    "compile-run" => commands::compile_run::main(args),
    "config" => commands::config::main(args),
    "delegate" => commands::delegate::main(args, host),
    "discord" => charliebot_chat_threads::platforms::discord::cli::main(args, host),
    "disk-sweep" => commands::disk_sweep::main(args, host),
    "feishu" => charliebot_chat_threads::platforms::feishu::cli::main(args, host),
    "files" => commands::files::main(args),
    FOREGROUND_CALL_SUBCOMMAND => {
      commands::foreground::call_main(args);
      Ok(())
    }
    FOREGROUND_CAP_SUBCOMMAND => {
      commands::foreground::cap_main();
      Ok(())
    }
    GUARD_SUBCOMMAND => {
      commands::foreground::guard_main(args);
      Ok(())
    }
    "gc-trash" => commands::gc_trash::main(args, host),
    "git-read" => commands::git_read::main(args),
    "github" => charliebot_github::cli::main(args, host),
    "google" => charliebot_google::cli::main(args),
    "host-auth" => charliebot_host_auth::cli::main(args),
    "improve" => charliebot_improve::cli::improve_main(args),
    "kill-check" => commands::kill_check::main(args),
    KILL_GUARD_SUBCOMMAND => commands::kill_guard::main(args),
    "land" => commands::land::main(args),
    "linear" => commands::linear::main(args),
    "memory" => charliebot_memory::cli::main(args, &commands::memory::workspace_dirs),
    OUTBOUND_GUARD_SUBCOMMAND => {
      commands::outbound_guard::main(args);
      Ok(())
    }
    "plan" => charliebot_artifacts::cli::plan::main(args, host),
    "preflight-charlie-code" => commands::preflight_charlie_code::main(args),
    "publish" => charliebot_artifacts::cli::publish::main(args, host),
    PUSH_GUARD_SUBCOMMAND => {
      commands::push_guard::main(args);
      Ok(())
    }
    READ_BUDGET_SUBCOMMAND => commands::read_budget::main(args),
    READ_ONLY_GUARD_SUBCOMMAND => commands::read_only_guard::main(args),
    "release-helper" => commands::release_helper::main(args),
    "router" => {
      commands::router::main(args);
      Ok(())
    }
    SCAN_GUARD_SUBCOMMAND => commands::scan_guard::main(args),
    "scan-run" => commands::scan_run::main(args),
    "state" => commands::state::main(args),
    "screenshots" => commands::screenshots::main(args),
    "secret" => commands::secret::main(args),
    SECRET_MASK_SUBCOMMAND => commands::secret_mask::main(args),
    "session-files" => commands::session_files::main(args, host),
    "session" => commands::session::main(args),
    "setup" => commands::setup::main(args),
    "slack" => charliebot_chat_threads::platforms::slack::cli::main(args, host),
    commands::switch_helper::SUBCOMMAND => commands::switch_helper::main(args),
    "taste" => {
      // The plan registry is composed only when `candidates` reads a session's notes.
      let read_plans = |session_dir: &Path| -> anyhow::Result<Option<Vec<Value>>> {
        host.get()?.registry.plan_registry_reader()?(session_dir)
      };
      charliebot_taste::cli::main(args, read_plans)
    }
    "triage" => commands::triage::main(args, host),
    "usage" => commands::usage::main(args),
    "voice" => commands::voice::main(args, host),
    WAIT_GUARD_SUBCOMMAND => commands::wait_guard::main(args),
    "web" => charliebot_web_reply::cli::main(args, host),
    name => Err(CliExit::error(format!("{name} is not ported to the Rust CLI yet"))),
  }
}

fn program_name(argv0: &OsString) -> String {
  Path::new(argv0).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

fn print_help(program: &str) {
  println!("usage: {program} <subcommand> [args...]");
  println!();
  println!("Available subcommands:");
  for command in public_commands() {
    println!("  {command}");
  }
}

#[cfg(test)]
mod tests {
  use std::ffi::OsString;
  use std::sync::Mutex;

  use charliebot_agents::cli_host::CliHost;

  use super::*;

  #[test]
  fn foreground_commands_are_registered_but_not_advertised_as_user_commands() {
    for command in INTERNAL_COMMANDS {
      assert!(COMMANDS.contains(&command));
      assert!(!public_commands().any(|public| public == command));
    }
  }

  static ENVIRONMENT_LOCK: Mutex<()> = Mutex::new(());

  struct EnvironmentReset {
    home: Option<OsString>,
    repo_root: Option<OsString>,
  }

  impl EnvironmentReset {
    fn set(home: &Path, repo_root: &Path) -> EnvironmentReset {
      let previous = EnvironmentReset {
        home: std::env::var_os(charliebot_core::home::CHARLIEBOT_HOME_ENV),
        repo_root: std::env::var_os(charliebot_core::repo_root::REPO_ROOT_ENV),
      };
      // SAFETY: every test that sets these variables holds `ENVIRONMENT_LOCK`, so no two of them write them at once.
      unsafe {
        std::env::set_var(charliebot_core::home::CHARLIEBOT_HOME_ENV, home);
        std::env::set_var(charliebot_core::repo_root::REPO_ROOT_ENV, repo_root);
      }
      previous
    }
  }

  impl Drop for EnvironmentReset {
    fn drop(&mut self) {
      // SAFETY: the guard drops while its test holds `ENVIRONMENT_LOCK`, so no other test writes these variables.
      unsafe {
        match &self.home {
          Some(value) => std::env::set_var(charliebot_core::home::CHARLIEBOT_HOME_ENV, value),
          None => std::env::remove_var(charliebot_core::home::CHARLIEBOT_HOME_ENV),
        }
        match &self.repo_root {
          Some(value) => std::env::set_var(charliebot_core::repo_root::REPO_ROOT_ENV, value),
          None => std::env::remove_var(charliebot_core::repo_root::REPO_ROOT_ENV),
        }
      }
    }
  }

  fn unexpected_host_composition() -> anyhow::Result<CliHost> {
    panic!("compaction-context does not need the CLI host")
  }

  #[test]
  fn a_no_backend_verb_does_not_compose_the_cli_host() {
    let _lock = ENVIRONMENT_LOCK.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let repo_root = tempfile::tempdir().unwrap();
    let session = home.path().join("sessions").join("synthetic-session").join("data");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(session.join("chat_events.jsonl"), "").unwrap();
    let metadata = r#"{"name": "synthetic", "profile": "worker"}"#;
    std::fs::write(session.with_file_name("metadata.json"), metadata).unwrap();
    let _environment = EnvironmentReset::set(home.path(), repo_root.path());
    let host = LazyHost::new(unexpected_host_composition);
    let args = ["--session", "synthetic-session", "--slot", "1"].map(OsString::from);

    run_subcommand(COMPACTION_CONTEXT_SUBCOMMAND, &args, &host).unwrap();
  }
}
