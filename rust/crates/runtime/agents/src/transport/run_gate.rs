//! The shell wrapper that holds a spawned child stopped until its spawn callback resumes it.

use std::ffi::OsString;

/// The script the gate runs under `sh -c`. `$1` is the program and `$@` the program with its arguments. The gate stops
/// itself until the spawn callback continues it. A program that is not yet resolvable is polled for about 10 s, because
/// an `npm install -g` of the program retires its binary for a few seconds. Then `exec` runs it, and a program that
/// still does not exist fails with the shell's `not found` error and exit code 127.
const RUN_GATE_SCRIPT: &str = r#"kill -STOP $$
if ! command -v "$1" >/dev/null 2>&1; then
  attempt=0
  while [ "$attempt" -lt 40 ] && ! command -v "$1" >/dev/null 2>&1; do
    sleep 0.25
    attempt=$((attempt + 1))
  done
fi
exec "$@""#;

/// The program and argument vector that start `program` with `args` behind the run gate.
pub fn gate_spawn_command(program: OsString, args: Vec<OsString>) -> (OsString, Vec<OsString>) {
  let mut gated = vec!["-c".into(), RUN_GATE_SCRIPT.into(), "charliebot-run-gate".into(), program];
  gated.extend(args);
  ("/bin/sh".into(), gated)
}
