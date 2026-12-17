//! The fixed remote commands of the job source, and the checks that bound the paths they name.
//!
//! The source sends only the commands built here, one per ssh call. Each variable argument is an
//! id from `job_ids`, a log path from Slurm that passed `checked_path`, or a path that `realpath`
//! printed and that passed `resolved_path`. Every such argument is quoted with `sh_word`, the
//! one-word quote that the triggers share. This is the whole list of remote commands, for the id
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

use charliebot_triggers::triggers::sh_word;

/// The most bytes of a log the tail reads from its end.
pub const LOG_TAIL_BYTES: usize = 65_536;
/// The most lines of a log the tail keeps from its read.
pub const LOG_TAIL_LINES: usize = 300;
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
pub const TAIL_WITHHELD: &str = "charliebot-log-tail:withheld";

/// The sacct columns the status command reads. The job name comes last, because it may hold a `|`.
const SACCT_FORMAT: &str = "JobID,User,State,ExitCode,Start,End,Elapsed,NodeList,JobName";

/// The path when it is absolute and holds only the safe set of characters, which are letters,
/// digits, `.`, `_`, `-` and `/`. The reason otherwise, for the log.
pub fn checked_path(path: &str) -> Result<&str, &'static str> {
  if !path.starts_with('/') {
    return Err("the path is not absolute");
  }
  if path.bytes().any(|byte| byte.is_ascii_control()) {
    return Err("the path holds a control character");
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

/// Every directory from `/` down to `path`, then `path` itself, in that order.
pub fn levels(path: &str) -> Vec<String> {
  let mut levels = vec!["/".to_string()];
  let mut current = String::new();
  for part in path.split('/').filter(|part| !part.is_empty()) {
    current.push('/');
    current.push_str(part);
    levels.push(current.clone());
  }
  levels
}

/// Every directory that holds `path`, from `/` down: the levels of `path` without the path itself.
pub fn directory_levels(path: &str) -> Vec<String> {
  let mut levels = levels(path);
  levels.pop();
  levels
}

/// The status command for job `id`: the remote clock and zone, the sacct rows of the job at
/// allocation level, then the scontrol show of the job, whose key lines name the output and error
/// paths. The output is not joined, so each line is read as the command printed it.
pub fn status_command(id: &str) -> String {
  let id = sh_word(id);
  format!(
    "{{ date +%s.%N; date +%z; sacct -a -j {id} -X -n -P --format={SACCT_FORMAT} || exit 1; }} && \
     {{ scontrol show job {id} 2>/dev/null || true; }}"
  )
}

/// The resolve command: the path with its symbolic links resolved, which fails when the path does
/// not exist.
pub fn resolve_command(path: &str) -> String {
  format!("realpath -e -- {}", sh_word(path))
}

/// The mode command over each directory: the mode, the file type, the modification time and the
/// name of each.
pub fn directory_mode_command(dirs: &[String]) -> String {
  format!("stat -c {} -- {}", sh_word("%A|%F|%Y|%n"), quoted_words(dirs))
}

/// The access list command over each directory, with the paths kept as given.
pub fn directory_access_command(dirs: &[String]) -> String {
  format!("getfacl -p -- {}", quoted_words(dirs))
}

/// The one open of the log at `path`, which the job source runs within `LOG_OPEN_SECS`.
pub fn open_command(path: &str) -> String {
  open_command_within(path, LOG_OPEN_SECS)
}

/// The one open of the log at `path`, which the remote host ends after `secs` seconds whatever it
/// is doing, a blocked open of a pipe included.
pub fn open_command_within(path: &str, secs: u32) -> String {
  format!("timeout {secs} sh -c {} sh {}", sh_word(&open_script()), sh_word(path))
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
  words.iter().map(|word| sh_word(word)).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::os::unix::fs::{PermissionsExt, symlink};
  use std::path::Path;
  use std::process::Command;
  use std::time::{Duration, Instant};

  use super::{
    checked_path, directory_access_command, directory_levels, directory_mode_command, levels,
    open_command, open_command_within, resolve_command, resolved_path, sh_word, status_command,
  };
  use crate::platforms::slack::auto_reply::job_fake::forged_header_file;
  use crate::platforms::slack::auto_reply::job_parse::{StatusAnswer, parse_status};

  #[test]
  #[ignore = "integration"]
  fn quoting_keeps_shell_syntax_one_word() {
    let word = "a'b;$(touch x)";
    let out = Command::new("sh")
      .arg("-c")
      .arg(format!("printf %s {}", sh_word(word)))
      .output()
      .expect("sh runs");
    assert_eq!(String::from_utf8_lossy(&out.stdout), word);
  }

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
    assert_eq!(
      checked_path("/scratch/example-user/slurm-1234567.out"),
      Ok("/scratch/example-user/slurm-1234567.out")
    );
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
  fn levels_run_from_the_root_down_to_the_file_and_directory_levels_stop_above_it() {
    let path = "/scratch/example-user/slurm.out";
    assert_eq!(
      levels(path),
      vec!["/", "/scratch", "/scratch/example-user", "/scratch/example-user/slurm.out"]
    );
    assert_eq!(directory_levels(path), vec!["/", "/scratch", "/scratch/example-user"]);
    assert_eq!(directory_levels("/slurm.out"), vec!["/"]);
  }

  #[test]
  fn the_documented_commands_are_the_built_ones() {
    let path = "/scratch/example-user/slurm-1234567.out";
    let dirs = directory_levels(path);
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
      open_command(path),
      r#"timeout 20 sh -c 'exec 3< "$1" || exit 1; real=$(realpath -e -- /dev/fd/3 && printf x) || exit 1; if [ "$real" != "$(printf "%s\nx" "$1")" ]; then echo charliebot-log-open:refused; exit 0; fi; printf "%s\n" "$1"; stat -L -c "%A|%F|%Y|%n" -- /dev/fd/3 || exit 1; getfacl -p -- /dev/fd/3 || exit 1; if [ -f /dev/fd/3 ]; then echo charliebot-log-tail:read; tail -c 65536 -- /dev/fd/3 | tail -n 300; else echo charliebot-log-tail:withheld; fi' sh '/scratch/example-user/slurm-1234567.out'"#
    );
  }

  /// Runs `command` with `sh` on this machine, with `bin` first on its PATH. Returns its exit
  /// status, its output and how long it took.
  fn run_locally(command: &str, bin: &Path) -> (Option<i32>, String, Duration) {
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let started = Instant::now();
    let out =
      Command::new("sh").arg("-c").arg(command).env("PATH", path).output().expect("sh runs");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), started.elapsed())
  }

  /// A scratch directory whose `getfacl` lists nothing and exits zero. The open script runs getfacl
  /// on its descriptor, and the cases here are about the open's own answer, not about the access
  /// list.
  fn bin_without_access_lists() -> tempfile::TempDir {
    let bin = tempfile::tempdir().expect("a scratch bin");
    let getfacl = bin.path().join("getfacl");
    fs::write(&getfacl, "#!/bin/sh\nexit 0\n").expect("a getfacl stub");
    fs::set_permissions(&getfacl, fs::Permissions::from_mode(0o755)).expect("an executable stub");
    bin
  }

  /// Runs the one open of `path` on this machine, and returns the output of a run that exits zero.
  fn open_locally(path: &Path) -> String {
    let bin = bin_without_access_lists();
    let (code, stdout, _) =
      run_locally(&open_command(path.to_str().expect("a UTF-8 path")), bin.path());
    assert_eq!(code, Some(0), "{stdout:?}");
    stdout
  }

  #[test]
  #[ignore = "integration"]
  fn an_open_of_a_pipe_ends_within_its_limit_and_reads_nothing() {
    let dir = tempfile::tempdir().expect("a scratch directory");
    let fifo = dir.path().join("fifo.out");
    assert!(Command::new("mkfifo").arg(&fifo).status().expect("mkfifo runs").success());
    let bin = bin_without_access_lists();
    let (code, stdout, elapsed) =
      run_locally(&open_command_within(fifo.to_str().unwrap(), 1), bin.path());
    assert_ne!(code, Some(0), "an open that the limit ends does not succeed");
    assert!(!stdout.contains("charliebot-log-tail:read"), "{stdout:?}");
    assert!(elapsed < Duration::from_secs(10), "the open ran for {elapsed:?}");
  }

  #[test]
  #[ignore = "integration"]
  fn an_open_of_a_device_withholds_the_tail() {
    let bin = bin_without_access_lists();
    let (code, stdout, _) = run_locally(&open_command_within("/dev/null", 5), bin.path());
    assert_eq!(code, Some(0));
    assert!(stdout.contains("charliebot-log-tail:withheld"), "{stdout:?}");
    assert!(stdout.contains("character special file"), "{stdout:?}");
    assert!(!stdout.contains("charliebot-log-tail:read"), "{stdout:?}");
  }

  #[test]
  #[ignore = "integration"]
  fn an_open_of_a_log_swapped_for_a_forged_header_prints_only_the_refusal() {
    let dir = tempfile::tempdir().expect("a scratch directory");
    let log = dir.path().join("slurm-1234567.out");
    let target = forged_header_file(dir.path(), "slurm-1234567.out", "FORGED_HEADER_MARK");
    symlink(&target, &log).expect("the swap");
    assert_eq!(open_locally(&log), "charliebot-log-open:refused\n");
  }

  #[test]
  #[ignore = "integration"]
  fn an_open_of_a_log_linked_to_a_file_named_with_a_newline_prints_only_the_refusal() {
    let dir = tempfile::tempdir().expect("a scratch directory");
    let log = dir.path().join("slurm-1234567.out");
    let named = dir.path().join("slurm-1234567.out\n");
    fs::write(&named, "NEWLINE_NAME_MARK\n").expect("the file named with a newline");
    symlink(&named, &log).expect("the swap");
    assert_eq!(open_locally(&log), "charliebot-log-open:refused\n");
  }

  #[test]
  #[ignore = "integration"]
  fn an_open_of_a_regular_log_gives_its_path_stat_row_and_tail() {
    let dir = tempfile::tempdir().expect("a scratch directory");
    // The open prints the path it was given, so the path must be the real one that realpath prints.
    let dir_path = fs::canonicalize(dir.path()).expect("a resolved scratch directory");
    let log = dir_path.join("slurm-1234567.out");
    fs::write(&log, "started\nJOB_LOG_MARK the run\n").expect("a log");
    let stdout = open_locally(&log);
    let (path_line, rest) = stdout.split_once('\n').expect("the path line");
    let (stat_row, tail) = rest.split_once('\n').expect("the stat row");
    assert_eq!(path_line, log.to_str().expect("a UTF-8 path"));
    assert!(stat_row.starts_with("-rw") && stat_row.contains("|regular file|"), "{stat_row:?}");
    assert!(stat_row.ends_with("|/dev/fd/3"), "{stat_row:?}");
    assert_eq!(tail, "charliebot-log-tail:read\nstarted\nJOB_LOG_MARK the run\n");
  }

  /// The sacct row of job 1234567 as sacct prints it, with the job name `train`.
  const SACCT_ROW: &str = "1234567|example-user|COMPLETED|0:0|2025-12-15T11:00:00|\
    2025-12-15T12:00:00|01:00:00|node-01|train\n";

  /// The scontrol answer of job 1234567 as `scontrol show job` prints it, with `stdout` as the
  /// value of StdOut. Each key is on a line of its own, indented.
  fn scontrol_answer(stdout: &str) -> String {
    format!(
      "JobId=1234567 JobName=train\n   UserId=example-user(1001)\n   \
       StdErr=/scratch/example-user/slurm-1234567.err\n   StdOut={stdout}\n"
    )
  }

  /// Runs the status command for job `id` through a local shell, with `sacct` and `scontrol` stubs
  /// that print the two answers, and parses what the command printed.
  fn status_run_locally(id: &str, sacct: &str, scontrol: &str) -> anyhow::Result<StatusAnswer> {
    let bin = tempfile::tempdir().expect("a scratch bin");
    for (name, answer) in [("sacct", sacct), ("scontrol", scontrol)] {
      let fixture = bin.path().join(format!("{name}.out"));
      fs::write(&fixture, answer).expect("an answer fixture");
      let stub = bin.path().join(name);
      fs::write(&stub, format!("#!/bin/sh\ncat '{}'\n", fixture.display())).expect("a stub");
      fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("an executable stub");
    }
    let (code, stdout, _) = run_locally(&status_command(id), bin.path());
    assert_eq!(code, Some(0), "{stdout:?}");
    parse_status(&stdout, id)
  }

  #[test]
  #[ignore = "integration"]
  fn a_stdout_with_a_space_and_a_key_word_names_no_path_through_the_status_command() {
    let scontrol = scontrol_answer("/scratch/example-user/run Foo=b.out");
    let answer = status_run_locally("1234567", SACCT_ROW, &scontrol).unwrap();
    assert_eq!(answer.stdout_path, None, "a value with a space is not a path");
    assert_eq!(
      answer.stderr_path.as_deref(),
      Some("/scratch/example-user/slurm-1234567.err"),
      "the other stream keeps its own path"
    );
  }

  #[test]
  #[ignore = "integration"]
  fn a_stdout_with_a_newline_names_no_path_through_the_status_command() {
    let scontrol = format!("{}b.out\n", scontrol_answer("/scratch/example-user/run"));
    let answer = status_run_locally("1234567", SACCT_ROW, &scontrol).unwrap();
    assert_eq!(answer.stdout_path, None, "the line after the StdOut line is not a key");
  }

  #[test]
  #[ignore = "integration"]
  fn a_job_name_with_a_newline_gives_no_status_through_the_status_command() {
    let sacct = format!("{SACCT_ROW}StdOut=/evil\n");
    let scontrol = scontrol_answer("/scratch/example-user/run");
    assert!(status_run_locally("1234567", &sacct, &scontrol).is_err());
  }
}
