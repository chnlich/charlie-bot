//! The fixed remote commands of the job source, and the checks that bound the paths they name.
//!
//! The source sends only the commands built here, one per ssh call. Each variable argument is an
//! id from `job_ids`, a log path from Slurm that passed `checked_path`, or a path that `realpath`
//! printed and that passed `resolved_path`. Every such argument is quoted with
//! `shell_word::quoted` of `charliebot_core`. This is the whole list of remote commands, for the id
//! `1234567` and the output path `/scratch/example-user/slurm-1234567.out`. Each command line is
//! written out exactly as the code builds it:
//!
//! - status, once per host and id. The sacct rows and the scontrol show are read line by line, as
//!   the commands print them, so a line that a job name or a log path splits is read as it is:
//!   `{ date +%s.%N; date +%z; sacct -a -j '1234567' -X -n -P --format=JobID,User,State,ExitCode,Start,End,Elapsed,NodeList,JobName || exit 1; } && { scontrol show job '1234567' 2>/dev/null || true; }`
//!   Unconfirmed on a real cluster, because no run has been made there: the `-a` flag, which lets
//!   sacct show another user's job where the cluster allows it; the line form of
//!   `scontrol show job`, with each key on its own indented line; `getfacl`; `realpath -e`; and
//!   `timeout`.
//! - resolve, once per log path: `realpath -e -- '/scratch/example-user/slurm-1234567.out'`
//! - directory mode, once per resolved path, over each directory from `/` down to the log's
//!   directory: `stat -c '%A|%F|%Y|%n' -- '/' '/scratch' '/scratch/example-user'`
//! - directory access list, over the same directories:
//!   `getfacl -p -- '/' '/scratch' '/scratch/example-user'`
//! - one open of the log, once per resolved path whose directories passed:
//!   `timeout 20 sh -c '<script>' sh '/scratch/example-user/slurm-1234567.out'`.
//!   The `<script>` is the text that `open_script` builds, and the test below spells it out in
//!   full. The open holds the log on descriptor 3 and compares the descriptor's real path with the
//!   checked path before it prints anything else. When they differ it prints
//!   `charliebot-log-open:refused` and nothing else. Otherwise it prints the path, the mode, type
//!   and modification time, then the access list, then `charliebot-log-tail:read` followed by the
//!   last 300 lines of the last 65536 bytes when the descriptor is a regular file. Otherwise it
//!   prints `charliebot-log-tail:withheld`.
//!
//! The test `the_documented_commands_are_the_built_ones` holds this list to the code.

use charliebot_core::shell_word;

/// The most bytes of a log the tail reads from its end.
const LOG_TAIL_BYTES: usize = 65_536;
/// The most lines of a log the tail keeps from its read.
const LOG_TAIL_LINES: usize = 300;
/// The longest the one open of a log may take on the remote host, from the start of its shell to
/// its end.
pub const LOG_OPEN_SECS: u32 = 20;
/// The descriptor that the open holds the log on. Each command of the open reads the log through
/// it.
pub const DESCRIPTOR: &str = "/dev/fd/3";
/// The whole output of the open when the descriptor's real path is not the checked path.
pub const OPEN_REFUSED: &str = "charliebot-log-open:refused";
/// The line that the open prints before the tail, when it reads the tail.
pub const TAIL_READ: &str = "charliebot-log-tail:read";
/// The line that the open prints in place of the tail, when it withholds the tail.
const TAIL_WITHHELD: &str = "charliebot-log-tail:withheld";

/// The sacct columns the status command reads. The job name comes last, because it may hold a `|`.
const SACCT_FORMAT: &str = "JobID,User,State,ExitCode,Start,End,Elapsed,NodeList,JobName";

/// The path when it is absolute and holds only the safe set of characters, which are letters,
/// digits, `.`, `_`, `-` and `/`. The reason otherwise, for the log.
pub fn checked_path(path: &str) -> Result<&str, &'static str> {
  if !path.starts_with('/') {
    return Err("the path is not absolute");
  }
  if !path
    .bytes()
    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/'))
  {
    return Err("the path holds a character outside the safe set");
  }
  Ok(path)
}

/// The path that `realpath` printed, which is the one line of `stdout` with its newline removed.
/// Any other newline in the path, and any path that fails `checked_path`, refuses it.
pub fn resolved_path(stdout: &str) -> Result<&str, &'static str> {
  let Some(path) = stdout.strip_suffix('\n') else {
    return Err("the resolved path does not end in a newline");
  };
  checked_path(path)
}

/// Every directory that holds the absolute `path`, from `/` down.
pub fn directory_levels(path: &str) -> Vec<String> {
  path.match_indices('/').map(|(at, _)| path[..at.max(1)].to_string()).collect()
}

/// The status command for job `id`: the remote clock and zone, the sacct rows of the job at
/// allocation level, then the scontrol show of the job, whose key lines name the output and error
/// paths. The output is not joined, so each line is read as the command printed it.
pub fn status_command(id: &str) -> String {
  let id = shell_word::quoted(id);
  format!(
    "{{ date +%s.%N; date +%z; sacct -a -j {id} -X -n -P --format={SACCT_FORMAT} || exit 1; }} && \
     {{ scontrol show job {id} 2>/dev/null || true; }}"
  )
}

/// The resolve command: the path with its symbolic links resolved, which fails when the path does
/// not exist.
pub fn resolve_command(path: &str) -> String {
  format!("realpath -e -- {}", shell_word::quoted(path))
}

/// The mode command over each directory: the mode, the file type, the modification time and the
/// name of each.
pub fn directory_mode_command(dirs: &[String]) -> String {
  format!("stat -c {} -- {}", shell_word::quoted("%A|%F|%Y|%n"), quoted_words(dirs))
}

/// The access list command over each directory, with the paths kept as given.
pub fn directory_access_command(dirs: &[String]) -> String {
  format!("getfacl -p -- {}", quoted_words(dirs))
}

/// The one open of the log at `path`, which the remote host ends after `secs` seconds whatever it
/// is doing, a blocked open of a pipe included.
pub fn open_command(path: &str, secs: u32) -> String {
  format!(
    "timeout {secs} sh -c {} sh {}",
    shell_word::quoted(&open_script()),
    shell_word::quoted(path)
  )
}

/// The script of the one open. It runs with the log's resolved path as `$1`, and it holds no
/// single quote, so that its quoted form stays readable.
fn open_script() -> String {
  [
    r#"exec 3< "$1" || exit 1; "#,
    &format!(r#"real=$(realpath -e -- {DESCRIPTOR} && printf x) || exit 1; "#),
    r#"if [ "$real" != "$(printf "%s\nx" "$1")" ]; then "#,
    &format!("echo {OPEN_REFUSED}; exit 0; fi; "),
    r#"printf "%s\n" "$1"; "#,
    &format!(r#"stat -L -c "%A|%F|%Y|%n" -- {DESCRIPTOR} || exit 1; "#),
    &format!("getfacl -p -- {DESCRIPTOR} || exit 1; "),
    &format!("if [ -f {DESCRIPTOR} ]; then echo {TAIL_READ}; "),
    &format!("tail -c {LOG_TAIL_BYTES} -- {DESCRIPTOR} | tail -n {LOG_TAIL_LINES}; "),
    &format!("else echo {TAIL_WITHHELD}; fi"),
  ]
  .concat()
}

fn quoted_words(words: &[String]) -> String {
  words.iter().map(|word| shell_word::quoted(word)).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::os::unix::fs::symlink;
  use std::path::Path;
  use std::process::Command;

  use charliebot_shell_harness::write_executable;

  use super::{
    LOG_OPEN_SECS, checked_path, directory_access_command, directory_levels,
    directory_mode_command, open_command, resolve_command, resolved_path, status_command,
  };
  use crate::platforms::slack::auto_reply::job_fake::forged_header_file;

  #[test]
  fn paths_with_shell_syntax_or_a_bar_or_a_leading_dash_or_no_root_are_refused() {
    for path in [
      "/logs/a'b.out",
      "/logs/a\"b.out",
      "/logs/a;touch-x",
      "/logs/$(touch-x).out",
      "/logs/`touch-x`.out",
      "/logs/a\nb.out",
      "/logs/a\rb.out",
      "/logs/a|b.out",
      "/logs/a b.out",
      "/logs/slurm-%j.out",
      "-leading.out",
      "relative/slurm.out",
      "",
    ] {
      assert!(checked_path(path).is_err(), "{path:?}");
    }
  }

  #[test]
  fn a_resolved_path_is_one_line_of_the_safe_set() {
    assert_eq!(resolved_path("/scratch/a.out\n"), Ok("/scratch/a.out"));
    for stdout in [
      "/scratch/a.out",
      "/scratch/a.out\n\n",
      "/scratch/a.out \n",
      "/scratch/a\nb.out\n",
      "/scratch/a\tb.out\n",
    ] {
      assert!(resolved_path(stdout).is_err(), "{stdout:?}");
    }
  }

  #[test]
  fn the_documented_commands_are_the_built_ones() {
    let path = "/scratch/example-user/slurm-1234567.out";
    let dirs = directory_levels(path);
    assert_eq!(directory_levels("/slurm.out"), ["/"]);
    assert_eq!(
      status_command("1234567"),
      r#"{ date +%s.%N; date +%z; sacct -a -j '1234567' -X -n -P --format=JobID,User,State,ExitCode,Start,End,Elapsed,NodeList,JobName || exit 1; } && { scontrol show job '1234567' 2>/dev/null || true; }"#
    );
    assert_eq!(resolve_command(path), "realpath -e -- '/scratch/example-user/slurm-1234567.out'");
    assert_eq!(
      directory_mode_command(&dirs),
      "stat -c '%A|%F|%Y|%n' -- '/' '/scratch' '/scratch/example-user'"
    );
    assert_eq!(
      directory_access_command(&dirs),
      "getfacl -p -- '/' '/scratch' '/scratch/example-user'"
    );
    assert_eq!(
      open_command(path, LOG_OPEN_SECS),
      r#"timeout 20 sh -c 'exec 3< "$1" || exit 1; real=$(realpath -e -- /dev/fd/3 && printf x) || exit 1; if [ "$real" != "$(printf "%s\nx" "$1")" ]; then echo charliebot-log-open:refused; exit 0; fi; printf "%s\n" "$1"; stat -L -c "%A|%F|%Y|%n" -- /dev/fd/3 || exit 1; getfacl -p -- /dev/fd/3 || exit 1; if [ -f /dev/fd/3 ]; then echo charliebot-log-tail:read; tail -c 65536 -- /dev/fd/3 | tail -n 300; else echo charliebot-log-tail:withheld; fi' sh '/scratch/example-user/slurm-1234567.out'"#
    );
  }

  /// Runs the one open of `path` with `sh` on this machine, under a limit of `secs` seconds, and
  /// returns its exit status and its output. `getfacl` lists nothing: the cases here are about the
  /// open's own answer, not about the access list.
  fn open_locally(path: &Path, secs: u32) -> (Option<i32>, String) {
    let bin = tempfile::tempdir().expect("a scratch bin");
    write_executable(&bin.path().join("getfacl"), "#!/bin/sh\nexit 0\n");
    let search = format!("{}:{}", bin.path().display(), std::env::var("PATH").unwrap_or_default());
    let command = open_command(path.to_str().expect("a UTF-8 path"), secs);
    let out = Command::new("sh").args(["-c", &command]).env("PATH", search).output();
    let out = out.expect("sh runs");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
  }

  #[test]
  #[ignore = "integration"]
  fn an_open_of_a_pipe_ends_at_its_limit_and_one_of_a_device_withholds_the_tail() {
    let dir = tempfile::tempdir().expect("a scratch directory");
    let fifo = dir.path().join("fifo.out");
    assert!(Command::new("mkfifo").arg(&fifo).status().expect("mkfifo runs").success());
    assert_eq!(open_locally(&fifo, 1), (Some(124), String::new()));
    let (code, stdout) = open_locally(Path::new("/dev/null"), 5);
    assert_eq!(code, Some(0));
    assert!(stdout.contains("|character special file|"), "{stdout:?}");
    assert!(stdout.ends_with("|/dev/fd/3\ncharliebot-log-tail:withheld\n"), "{stdout:?}");
  }

  #[test]
  #[ignore = "integration"]
  fn an_open_reads_the_log_at_its_own_path_and_refuses_one_swapped_for_a_link() {
    let dir = tempfile::tempdir().expect("a scratch directory");
    // The open compares the path with the real one that realpath prints.
    let dir = fs::canonicalize(dir.path()).expect("a resolved scratch directory");
    let log = dir.join("slurm-1234567.out");
    fs::write(&log, "started\nthe run\n").expect("a log");
    let (code, stdout) = open_locally(&log, LOG_OPEN_SECS);
    assert_eq!(code, Some(0));
    let (path_line, rest) = stdout.split_once('\n').expect("the path line");
    assert_eq!(path_line, log.to_str().expect("a UTF-8 path"));
    assert!(rest.starts_with("-rw") && rest.contains("|regular file|"), "{rest:?}");
    assert!(rest.ends_with("|/dev/fd/3\ncharliebot-log-tail:read\nstarted\nthe run\n"), "{rest:?}");

    let newline_named = dir.join("slurm-1234567.out\n");
    fs::write(&newline_named, "hidden\n").expect("the file named with a newline");
    for target in [newline_named, forged_header_file(&dir, "slurm-1234567.out", "hidden")] {
      fs::remove_file(&log).expect("the log is replaced");
      symlink(&target, &log).expect("the swap");
      let refused = (Some(0), "charliebot-log-open:refused\n".to_string());
      assert_eq!(open_locally(&log, LOG_OPEN_SECS), refused, "{target:?}");
    }
  }
}
