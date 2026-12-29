//! The dispatcher: `charliebot --help` exits 0 and lists each subcommand a caller can run, and a command whose reader
//! closed its pipe still ends as it would with a reader.

use std::fs::Permissions;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

use serde_json::json;

use super::stub::start_stub;
use super::support::{Sandbox, run};

/// Run `command` with a stdout whose reader is already gone; its exit code and stderr.
fn run_with_closed_stdout(command: &mut Command) -> (Option<i32>, String) {
  let (reader, writer) = std::io::pipe().expect("a pipe");
  drop(reader);
  let output = command.stdout(writer).stderr(Stdio::piped()).output().expect("the CLI runs");
  (output.status.code(), String::from_utf8_lossy(&output.stderr).into_owned())
}

#[test]
#[ignore = "integration"]
fn test_a_read_only_command_ends_quietly_when_its_reader_closed_the_pipe() {
  let sandbox = Sandbox::new();
  let row = json!({"id": "sess-1", "name": "Ship it", "state": "idle", "created_at": "2026-01-02T03:04:05Z", "text": "g"});
  let found = json!({"body": {"matches": [row], "total": 1, "more": false}});
  let stub = start_stub(&[found.clone(), found]);
  sandbox.configure(stub.port, "");

  let (code, stderr) =
    run_with_closed_stdout(&mut sandbox.charliebot(&["session", "find", "ship"]));

  assert_eq!((code, stderr.as_str()), (Some(0), ""));
}

#[test]
#[ignore = "integration"]
fn test_a_command_completes_its_change_with_a_closed_stdout() {
  let sandbox = Sandbox::new();
  sandbox.write(
    "home/config.yaml",
    &format!("paths:\n  worktree_dir: {}\n", sandbox.root().join("wt").display()),
  );
  sandbox.write("wt/.trash/charliebot-task-a/diff.txt", "content");

  // `gc-trash` lists the entries before it deletes them.
  let (code, stderr) = run_with_closed_stdout(&mut sandbox.charliebot(&["gc-trash", "--yes"]));

  assert_eq!((code, stderr.as_str()), (Some(0), ""));
  assert!(!sandbox.root().join("wt/.trash/charliebot-task-a").exists());
}

#[test]
#[ignore = "integration"]
fn test_a_command_completes_its_change_with_a_closed_stderr() {
  let sandbox = Sandbox::new();
  sandbox.write(
    "home/config.yaml",
    &format!("paths:\n  worktree_dir: {}\n", sandbox.root().join("wt").display()),
  );
  sandbox.write("wt/.trash/charliebot-task-a/locked/file", "content");
  sandbox.write("wt/.trash/charliebot-task-b/diff.txt", "content");
  let locked = sandbox.root().join("wt/.trash/charliebot-task-a/locked");
  std::fs::set_permissions(&locked, Permissions::from_mode(0o500)).unwrap();

  // `gc-trash` reports the entry it cannot delete on stderr, between two deletions.
  let (reader, writer) = std::io::pipe().expect("a pipe");
  drop(reader);
  let status = sandbox
    .charliebot(&["gc-trash", "--yes"])
    .stdout(writer.try_clone().expect("a second writer"))
    .stderr(writer)
    .status()
    .expect("the CLI runs");
  std::fs::set_permissions(&locked, Permissions::from_mode(0o700)).unwrap();

  assert_eq!(status.code(), Some(1));
  assert!(!sandbox.root().join("wt/.trash/charliebot-task-b").exists());
}

#[test]
#[ignore = "integration"]
fn test_a_listener_launcher_starts_its_program_with_a_closed_stdout() {
  let sandbox = Sandbox::new();
  let socket = sandbox.root().join("no-holder.sock");
  let marker = sandbox.root().join("started");

  // `take-listener` prints and flushes its handoff line before it starts the program.
  let (code, stderr) = run_with_closed_stdout(
    sandbox
      .charliebot(&["switch-helper", "take-listener"])
      .arg(&socket)
      .args(["--", "touch"])
      .arg(&marker),
  );

  assert_eq!((code, stderr.as_str()), (Some(0), ""));
  assert!(marker.exists());
}

#[test]
#[ignore = "integration"]
fn test_checked_write_keeps_its_failure_status() {
  let sandbox = Sandbox::new();
  let (input, mut writer) = std::io::pipe().unwrap();
  Write::write_all(&mut writer, b"answer\n").unwrap();
  drop(writer);
  let (code, stderr) =
    run_with_closed_stdout(sandbox.charliebot(&["release-helper", "redact-stdin"]).stdin(input));
  assert_eq!(code, Some(1));
  assert!(stderr.contains("Broken pipe"), "{stderr}");
}

#[test]
#[ignore = "integration"]
fn test_help_lists_discord() {
  let sandbox = Sandbox::new();

  let finished = run(&mut sandbox.charliebot(&["--help"]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert!(finished.stdout.lines().any(|line| line.trim() == "discord"), "{}", finished.stdout);
}
