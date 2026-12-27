//! Refuses a `systemd-analyze` call that starts a test user manager on the live runtime directory.
//!
//! In user scope, `verify`, `condition` and `security --offline=yes` start a test manager (systemd 255, the three
//! callers of `manager_new` under `src/analyze/`). Its startup unlinks and binds
//! `$XDG_RUNTIME_DIR/systemd/private`, and it then exits. The real user manager keeps listening on the unlinked
//! socket, so `systemctl --user` gets "Connection refused" until that manager starts again. A call passes when the
//! command gives it another `XDG_RUNTIME_DIR`, by a prefix assignment, `env`, or an earlier assignment or `export`.
//!
//! The guard reads command text. A verb or option held in a variable, an abbreviated long option, and a variable that
//! holds the live directory are not seen.

use std::ops::ControlFlow;

use super::remote;
use crate::commands::scan_guard::command::{
  base_name, each_lexed_command_in_scope, export_assignments, nested_text, unwrap,
};
use crate::commands::shell_lexer::{Bodies, lex};

const PROGRAM: &str = "systemd-analyze";

const RUNTIME_DIR: &str = "XDG_RUNTIME_DIR";

const REASON: &str = "In user scope, `systemd-analyze` `verify`, `condition` and `security --offline=yes` start a test user manager that replaces the live socket `$XDG_RUNTIME_DIR/systemd/private`, so `systemctl --user` fails on that host until the user manager restarts. Give the call a private directory: `XDG_RUNTIME_DIR=$(mktemp -d) systemd-analyze --user verify <unit>`.";

/// The long options of `systemd-analyze` that take a separate argument word when written without `=`.
const LONG_ARGUMENT_OPTIONS: &[&str] = &[
  "base-time",
  "from-pattern",
  "fuzz",
  "host",
  "image",
  "image-policy",
  "iterations",
  "json",
  "machine",
  "offline",
  "profile",
  "recursive-errors",
  "root",
  "security-policy",
  "threshold",
  "to-pattern",
  "unit",
];

/// The refusal for a Bash command that starts a test user manager on the live runtime directory, here or in the
/// remote command of an `ssh` call.
pub(super) fn refusal(command: &str) -> Option<&'static str> {
  refuses(command, None).then_some(REASON)
}

/// Whether a command text holds such a call. `runtime_dir` is the value the surrounding command gave
/// `XDG_RUNTIME_DIR`, `None` when it gave none.
fn refuses(text: &str, runtime_dir: Option<String>) -> bool {
  if !text.contains(PROGRAM) {
    return false;
  }
  // A text the reader cannot read passes: the name alone, as in a search for it, starts nothing.
  let Ok(lexed) = lex(text, 1, Bodies::Script) else {
    return false;
  };
  let found = each_lexed_command_in_scope(lexed.commands, runtime_dir, |command, exported| {
    let Ok(call) = unwrap(&command.words) else {
      return Ok(ControlFlow::Continue(()));
    };
    let prefix = runtime_dir_of(&call.env);
    // An assignment with no command, or an `export`, changes the variable for the commands after it.
    if call.argv.is_empty() {
      *exported = prefix.or(exported.take());
      return Ok(ControlFlow::Continue(()));
    }
    if let Some(value) = runtime_dir_of(&export_assignments(&call.argv)) {
      *exported = Some(value);
    }
    let effective = prefix.or_else(|| exported.clone());
    let refused = match nested_text(&call.argv) {
      Some(nested) => refuses(&nested, effective),
      None => {
        base_name(&call.argv[0]) == PROGRAM
          && starts_test_user_manager(&call.argv[1..])
          && effective.is_none_or(|value| is_live(&value))
      }
    };
    Ok(if refused { ControlFlow::Break(()) } else { ControlFlow::Continue(()) })
  });
  // The remote shell gets none of the local variables.
  matches!(found, Ok(Some(())))
    || remote::remote_commands(text).iter().any(|remote| refuses(&remote.text, None))
}

fn runtime_dir_of(env: &[(String, String)]) -> Option<String> {
  env.iter().rev().find(|(name, _)| name == RUNTIME_DIR).map(|(_, value)| value.clone())
}

/// Whether a value of `XDG_RUNTIME_DIR` names the live directory: the variable itself, or `/run/user/<uid>`. A
/// directory below it is another directory.
fn is_live(value: &str) -> bool {
  let value = value.trim_end_matches('/');
  value == "$XDG_RUNTIME_DIR"
    || value == "${XDG_RUNTIME_DIR}"
    || value.starts_with("${XDG_RUNTIME_DIR:")
    || value.strip_prefix("/run/user/").is_some_and(|uid| !uid.contains('/'))
}

/// Whether the arguments of one `systemd-analyze` call select user scope and a verb that starts a test manager.
fn starts_test_user_manager(args: &[String]) -> bool {
  let mut user = false;
  let mut offline = false;
  let mut verb = None;
  let mut options_done = false;
  let mut args = args.iter().map(String::as_str);
  while let Some(arg) = args.next() {
    if options_done || !arg.starts_with('-') || arg == "-" {
      verb = verb.or(Some(arg));
    } else if arg == "--" {
      options_done = true;
    } else if let Some(long) = arg.strip_prefix("--") {
      let (name, inline) =
        long.split_once('=').map_or((long, None), |(name, value)| (name, Some(value)));
      let value =
        inline.or_else(|| LONG_ARGUMENT_OPTIONS.contains(&name).then(|| args.next()).flatten());
      match name {
        "help" | "version" => return false,
        "user" => user = true,
        "system" | "global" => user = false,
        "offline" => {
          offline = !matches!(value, Some("0" | "no" | "n" | "false" | "f" | "off"));
        }
        _ => {}
      }
    } else if arg.starts_with("-h") {
      return false;
    } else if matches!(arg, "-H" | "-M" | "-U") {
      args.next();
    }
  }
  match verb {
    Some("verify" | "condition") => user,
    Some("security") => user && offline,
    _ => false,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn refuses_a_test_user_manager_on_the_live_runtime_directory() {
    for command in [
      "systemd-analyze --user verify a.service",
      "systemd-analyze verify --user a.service",
      "cd units && systemd-analyze --user verify a.service; echo $?",
      "timeout 5 /usr/bin/systemd-analyze --user --man=no verify a.service 2>&1 | head",
      "bash -c 'systemd-analyze --user verify a.service'",
      "ssh build-host 'systemd-analyze --user verify a.service'",
      "bash <<'EOF'\nsystemd-analyze --user verify a.service\nEOF",
      "systemd-analyze --user --root /x condition 'ConditionPathExists=/y'",
      "systemd-analyze --user security --offline=yes a.service",
      "systemd-analyze --user --offline true security a.service",
      "XDG_RUNTIME_DIR=/run/user/$(id -u) systemd-analyze --user verify a.service",
      "XDG_RUNTIME_DIR=\"$XDG_RUNTIME_DIR\" systemd-analyze --user verify a.service",
      "(export XDG_RUNTIME_DIR=/tmp/x); systemd-analyze --user verify a.service",
      "XDG_RUNTIME_DIR=/tmp/x true; systemd-analyze --user verify a.service",
    ] {
      assert!(refusal(command).is_some(), "{command}");
    }
  }

  #[test]
  fn passes_a_private_runtime_directory_and_calls_that_start_no_user_manager() {
    for command in [
      "XDG_RUNTIME_DIR=$(mktemp -d) systemd-analyze --user verify a.service",
      "export XDG_RUNTIME_DIR=$(mktemp -d); systemd-analyze --user verify a.service",
      "export XDG_RUNTIME_DIR=/tmp/x && systemd-analyze --user verify a.service",
      "d=$(mktemp -d); XDG_RUNTIME_DIR=$d; systemd-analyze --user verify a.service",
      "env XDG_RUNTIME_DIR=/tmp/x systemd-analyze --user verify a.service",
      "XDG_RUNTIME_DIR=/tmp/x bash -c 'systemd-analyze --user verify a.service'",
      "systemd-analyze calendar '*-*-* 11:25:00 UTC'",
      "systemd-analyze --user calendar daily",
      "systemd-analyze --user timespan 5min",
      "systemd-analyze verify a.service",
      "systemd-analyze --user --system verify a.service",
      "systemd-analyze --user security a.service",
      "systemd-analyze --user security --offline=no a.service",
      "systemd-analyze --user verify --help",
      "echo 'systemd-analyze --user verify a.service'",
      "grep -rn 'systemd-analyze --user verify' docs",
    ] {
      assert_eq!(refusal(command), None, "{command}");
    }
  }
}
