//! The foreground command cap: every shell command an agent runs ends at the deadline.
//!
//! A `PreToolUse` hook rewrites the command into `charliebot foreground-call`, which runs it in a call cgroup under the
//! session cgroup, or under the user's cgroup base when the launch names no session cgroup. A guard transient unit,
//! outside the call cgroup, ends the call at the deadline. The call entry also masks the stored secret values out of the
//! command's output (`masked_output`), and names at the end of that
//! output each `charliebot` command whose failure the call's exit status hides (`exit_notes`). The call entry, the guard
//! and the hook answers live in the submodules; each backend reaches them through the re-exports below and the hook subcommand.

pub mod agy_hooks;
pub mod call;
pub mod devin_config;
pub mod exit_notes;
pub mod guard;
pub mod hook;

mod call_line;
mod deadline;
mod masked_output;

pub use agy_hooks::AGY_HOOK_KEY;
pub use call::{REFUSAL_MARKER, call_parent_dir, session_cgroup_dir};
pub use call_line::{call_command, call_line_hex, decode_hex, encode_hex};
pub use charliebot_core::cgroup::SESSION_CGROUP_ENV;
pub use deadline::{
  DEADLINE_EXIT_CODE, FOREGROUND_DEADLINE_SECS, FOREGROUND_STOP_SECS, deadline_error_text,
};
pub use hook::{
  DEVIN_SECRET_MASK_COMMAND, HOOK_COMMAND, KILL_GUARD_COMMAND, SCAN_GUARD_COMMAND,
  SECRET_MASK_COMMAND,
};

#[cfg(test)]
mod tests {
  use std::path::Path;

  use charliebot_core::cgroup::agents_slice_dir;

  use super::*;

  #[test]
  fn the_deadline_and_the_stop_grace_are_the_planned_values() {
    // The 895 + 5 <= 900 bound is a compile-time assertion above, so this test pins the two values.
    assert_eq!(FOREGROUND_DEADLINE_SECS, 895);
    assert_eq!(FOREGROUND_STOP_SECS, 5);
  }

  #[test]
  fn the_error_text_names_the_deadline_the_exit_and_the_session_variable() {
    let text = deadline_error_text(895);
    assert_eq!(
      text,
      "charliebot foreground deadline: command ended at the 895 s limit (exit 143). Background jobs it started \
       ended with it; a job that must outlive it moves into $CHARLIEBOT_SESSION_CGROUP."
    );
    assert!(deadline_error_text(15).contains("at the 15 s limit"));
  }

  #[test]
  fn a_hex_command_round_trips_through_the_call_command() {
    let command = "echo 'BEFORE'; sleep 25 \"x\" && echo \u{e9}";
    let line = call_command(command);
    let hex = line
      .strip_prefix("charliebot foreground-call --cmd-hex ")
      .expect("the call line names the entry");
    assert_eq!(decode_hex(hex).unwrap(), command);
  }

  #[test]
  fn an_odd_or_non_hex_command_is_refused() {
    assert!(decode_hex("abc").unwrap_err().contains("odd length"));
    assert!(decode_hex("zz").unwrap_err().contains("invalid digit"));
  }

  #[test]
  fn the_session_cgroup_dir_sits_under_the_agents_slice() {
    let dir = session_cgroup_dir(Path::new("/base"), "abcd1234-ef56-7890-abcd-ef1234567890");
    assert_eq!(dir.parent().unwrap(), agents_slice_dir(Path::new("/base")));
    assert!(dir.file_name().unwrap().to_string_lossy().starts_with("charliebot-sess-"));
  }
}
