//! The `charliebot switch-helper` subcommands: the reads `scripts/switch-server.sh` performs on the profile home, on
//! a run record and on an API response body, and the file and git steps the switch takes that shell code would
//! otherwise repeat.
//!
//! The switch script runs the `charliebot` binary of the release it reads with (see the script's header). Every
//! read prints exactly what the switch compares and exits with the code it branches on. A read that matched prints
//! nothing and exits 0. One that did not match exits 1. Each name takes the arguments the switch passes.
//! `reattach REPO SHA BACKEND_TYPE` is an operator's check of one backend type's re-attachment declaration at a build.
//! The switch does not call it.
//!
//! The switch tests run this same code through their stand-in `charliebot`, so the group lives in the library target.

mod access_key;
mod api;
mod common;
mod cron_prompts;
mod delegation_removal;
mod ended_runs;
mod home;
mod listener_holder;
mod live_runs;
mod missing_settings;
mod prewarm;
mod prior_record;
mod probe_backend;
mod process;
mod scan;
mod state_decides;
mod switch_config;

use std::ffi::OsString;

use charliebot_cli_common::exit::CliExit;

/// The subcommand name that the CLI dispatcher routes to [`main`].
pub const SUBCOMMAND: &str = "switch-helper";

/// The entry point that runs one switch helper. `--help` exits 0 so that the switch can tell whether a release's
/// binary carries the subcommand at all. An unknown name is a usage error.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let Some(name) = args.first().and_then(|argument| argument.to_str()) else {
    return Err(CliExit::usage(common::USAGE));
  };
  let rest = &args[1..];
  match name {
    "-h" | "--help" => {
      println!("{}", common::USAGE);
      Ok(())
    }
    "home-helper" => home::main(rest),
    "reattach" => home::reattach(rest),
    "json-field" => api::json_field(rest),
    "newest-run-fields" => api::newest_run_fields(rest),
    // A no-match exits 1 in both cases, but only a bad call prints a diagnostic. The switch calls this helper on a
    // poll, so a silent no-match keeps the launch log free of errors.
    "launch-has" => api::launch_has(rest),
    "assistant-messages" => api::assistant_messages(rest),
    "run-states" => api::run_states(rest),
    "delegation-body" => api::delegation_body(rest),
    "spent-quota" => api::spent_quota(rest),
    "run-error" => api::run_error(rest),
    "run-first-command" => api::run_first_command(rest),
    "prior-stop-line" => prior_record::stop_line(rest),
    "new-server-logs" => prior_record::new_server_logs(rest),
    "runs-missing" => live_runs::missing(rest),
    "cron-prompts" => cron_prompts::main(rest),
    "missing-settings" => missing_settings::main(rest),
    "config-check" => switch_config::check(rest),
    "config-backup" => switch_config::backup(rest),
    "config-replace" => switch_config::replace(rest),
    "config-view" => switch_config::view(rest),
    "delegation-remove" => delegation_removal::remove(rest),
    "probe-backend" => probe_backend::main(rest),
    "state-decides" => state_decides::main(rest),
    "prewarm-checkpoints" => prewarm::main(rest),
    "hold-listener" => listener_holder::hold(rest),
    "take-listener" => listener_holder::take(rest),
    other => Err(CliExit::usage(format!("unknown switch helper {other:?}. {}", common::USAGE))),
  }
}
