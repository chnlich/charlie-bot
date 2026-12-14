//! The `/bin/sh` wrapper that holds a gated agent child until its spawn callback has recorded the child's identity.

use std::ffi::OsString;

/// The `$0` of the gate shell. Its errors start with this name.
const RUN_GATE_NAME: &str = "charliebot-run-gate";

/// The gate. It stops itself until the spawner resumes it. It then checks whether `$1` resolves, which covers a bare
/// name on `PATH` and an explicit path, and treats a dangling symlink as missing. A CLI that an npm upgrade is
/// replacing is missing for about 3 seconds, so a missing target gets 40 checks 0.25 seconds apart before `exec`
/// runs it anyway, and `exec` then reports the missing program with exit code 127. The script stays on one line so
/// that exec's error keeps the `charliebot-run-gate: 1:` prefix.
const RUN_GATE_SCRIPT: &str = r#"kill -STOP $$; if ! command -v "$1" >/dev/null 2>&1; then i=0; while [ "$i" -lt 40 ] && ! command -v "$1" >/dev/null 2>&1; do sleep 0.25; i=$((i + 1)); done; fi; exec "$@""#;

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
