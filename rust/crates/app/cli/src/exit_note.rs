//! Inside an agent's shell call, note at process exit a command that ends with a code other than 0, for the call entry
//! to name (`charliebot_agents::foreground::exit_notes`). Outside such a call this does nothing.

use std::ffi::{OsString, c_int, c_void};

use charliebot_agents::foreground::call::GUARD_SUBCOMMAND;
use charliebot_agents::foreground::exit_notes::{EXIT_NOTES_ENV, append_note};
use charliebot_agents::hook_commands::{
  FOREGROUND_CALL_SUBCOMMAND, FOREGROUND_CAP_SUBCOMMAND, KILL_GUARD_SUBCOMMAND,
  PUSH_GUARD_SUBCOMMAND, READ_ONLY_GUARD_SUBCOMMAND, SCAN_GUARD_SUBCOMMAND, WAIT_GUARD_SUBCOMMAND,
};

use crate::commands::switch_helper;

/// Commands that are never noted.
const UNNOTED: [&str; 19] = [
  // The operator chose another check for this one.
  "delegate",
  // Hooks and the call machinery: a block is their normal answer, and the call passes its command's code through.
  FOREGROUND_CALL_SUBCOMMAND,
  FOREGROUND_CAP_SUBCOMMAND,
  GUARD_SUBCOMMAND,
  KILL_GUARD_SUBCOMMAND,
  PUSH_GUARD_SUBCOMMAND,
  READ_ONLY_GUARD_SUBCOMMAND,
  SCAN_GUARD_SUBCOMMAND,
  WAIT_GUARD_SUBCOMMAND,
  // Answer yes or no by the exit code, or pass another program's code through.
  "browser",
  "discord check",
  "feishu check",
  "slack check",
  "release-helper",
  "compile-run",
  "scan-run",
  "screenshots check",
  "state check",
  switch_helper::SUBCOMMAND,
];

/// The command words that take a verb word after them.
const VERB_GROUPS: [&str; 31] = [
  "artifact",
  "backend",
  "backup",
  "config",
  "discord",
  "disk-sweep",
  "feishu",
  "files",
  "github",
  "google",
  "host-auth",
  "improve",
  "land",
  "land queue",
  "linear",
  "memory",
  "plan",
  "screenshots",
  "secret",
  "session",
  "session-files",
  "session trigger",
  "slack",
  "slack auto-reply",
  "state",
  "taste",
  "triage",
  "usage",
  "voice",
  "web",
  "web status",
];

unsafe extern "C" {
  /// glibc: run `function` at `exit` with the exit status, which covers a return from `main` and every `process::exit`.
  fn on_exit(function: extern "C" fn(c_int, *mut c_void), arg: *mut c_void) -> c_int;
}

struct Note {
  env_value: String,
  command: String,
}

/// Register the exit note of the command that `args` names, when this process runs inside an agent's shell call.
pub fn register(args: &[OsString]) {
  let Ok(env_value) = std::env::var(EXIT_NOTES_ENV) else {
    return;
  };
  let Some(command) = command_words(args) else {
    return;
  };
  let note = Box::into_raw(Box::new(Note { env_value, command }));
  // SAFETY: `write_note` matches the signature, and `note` stays allocated until the process ends. A registration that
  // fails (no memory) only loses the note.
  unsafe {
    on_exit(write_note, note.cast());
  }
}

extern "C" fn write_note(status: c_int, note: *mut c_void) {
  // The parent reads the low byte of the status.
  let code = status & 0xff;
  if code != 0 {
    // SAFETY: `register` passed a leaked `Note`.
    let note = unsafe { &*note.cast::<Note>() };
    append_note(&note.env_value, &note.command, code);
  }
}

/// The subcommand words of `args` without arguments, or `None` for a command that is not noted.
fn command_words(args: &[OsString]) -> Option<String> {
  let mut words = String::new();
  for arg in args {
    let word = arg.to_str().filter(|word| {
      word.starts_with(|c: char| c.is_ascii_lowercase())
        && word.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    });
    let Some(word) = word else {
      break;
    };
    if !words.is_empty() {
      words.push(' ');
    }
    words.push_str(word);
    if !VERB_GROUPS.contains(&words.as_str()) {
      break;
    }
  }
  let unnoted = UNNOTED.iter().any(|name| {
    words.strip_prefix(name).is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
  });
  (!words.is_empty() && !unnoted).then_some(words)
}
