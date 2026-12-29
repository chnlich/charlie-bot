//! The `/bin/sh` wrapper that holds a gated agent child until its spawn callback has recorded the child's identity.

use std::ffi::OsString;
use std::io;

use super::{identity, spawn};

/// The `$0` of the gate shell. Its errors start with this name.
const RUN_GATE_NAME: &str = "charliebot-run-gate";

/// The gate. It stops itself until the spawner, or a later server's re-attach (`resume_if_held`), resumes it. It then
/// waits until `$1` is ready: it resolves and is executable. A bare name resolves on `PATH`, where the shell's search
/// already skips a file without the execute permission; `command -v` accepts such a file at an explicit path, so a path
/// also gets `-x`. A dangling symlink is missing. An npm upgrade that replaces a CLI leaves it missing, or not yet
/// executable, for about 3 seconds, so a target that is not ready gets 40 checks 0.25 seconds apart before `exec` runs
/// it anyway and reports the error: exit code 127 for a missing program, 126 for one it may not execute. The checks use
/// builtins only, so a ready target starts no other process. The script stays on one line so that exec's error keeps
/// the `charliebot-run-gate: 1:` prefix.
const RUN_GATE_SCRIPT: &str = r#"kill -STOP $$; i=0; while [ "$i" -lt 40 ]; do if command -v "$1" >/dev/null 2>&1 && case $1 in */*) [ -x "$1" ];; esac; then break; fi; sleep 0.25; i=$((i + 1)); done; exec "$@""#;

/// The argv that runs `program args` behind the gate: `/bin/sh -c <gate> charliebot-run-gate program args...`.
pub(crate) fn gated_argv(program: OsString, args: Vec<OsString>) -> (OsString, Vec<OsString>) {
  let mut gated = vec![
    OsString::from("-c"),
    OsString::from(RUN_GATE_SCRIPT),
    OsString::from(RUN_GATE_NAME),
    program,
  ];
  gated.extend(args);
  (OsString::from("/bin/sh"), gated)
}

/// Resumes a recorded process that is still stopped, as the gate leaves it when its server ends between the record and
/// the resume. The signal goes only to the process that holds both `pid` and `pid_start`; a running one gets none.
pub fn resume_if_held(pid: u32, pid_start: &str) -> io::Result<()> {
  if identity::read_pid_stat(pid)
    .is_some_and(|stat| stat.pid_start == pid_start && stat.state == "T")
  {
    spawn::continue_stopped_child(pid)?;
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn gated_argv_runs_the_gate_script_before_the_program() {
    let (program, args) =
      gated_argv(OsString::from("/usr/bin/claude"), vec![OsString::from("--print")]);
    assert_eq!(program, OsString::from("/bin/sh"));
    assert_eq!(
      args,
      vec![
        OsString::from("-c"),
        OsString::from(RUN_GATE_SCRIPT),
        OsString::from("charliebot-run-gate"),
        OsString::from("/usr/bin/claude"),
        OsString::from("--print"),
      ]
    );
  }
}
