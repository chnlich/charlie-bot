//! `charliebot scan-run` as processes: two scans never overlap, and a killed one frees the lock only once its command
//! has ended.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// `scan-run` of a shell script under the synthetic home `home`, with the script's stdout piped.
fn scan(home: &Path, script: &str) -> Child {
  Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args(["scan-run", "--", "sh", "-c", script])
    .env("CHARLIEBOT_HOME", home)
    .env_remove("CHARLIEBOT_SCAN_LOCK_HELD")
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .spawn()
    .expect("charliebot starts")
}

fn first_line(child: &mut Child) -> String {
  let mut line = String::new();
  BufReader::new(child.stdout.as_mut().expect("stdout is piped")).read_line(&mut line).unwrap();
  line.trim().to_string()
}

#[test]
#[ignore = "integration"]
fn a_second_scan_starts_after_the_first_ends_also_when_the_first_is_killed() {
  let home = tempfile::tempdir().unwrap();
  let log = home.path().join("order");
  let log = log.display();
  // `exec` keeps one process, so the kill ends the whole first command.
  let mut first = scan(home.path(), "echo held; exec sleep 30");
  assert_eq!(first_line(&mut first), "held");
  let mut second = scan(home.path(), &format!("echo second >> {log}; exit 7"));
  std::thread::sleep(Duration::from_secs(1));
  assert!(second.try_wait().unwrap().is_none(), "the second scan waits for the first");
  assert!(!home.path().join("order").exists(), "the second command has not started");
  first.kill().unwrap();
  first.wait().unwrap();
  assert_eq!(second.wait().unwrap().code(), Some(7), "the command's exit code passes through");
  assert_eq!(std::fs::read_to_string(home.path().join("order")).unwrap(), "second\n");
}

#[test]
#[ignore = "integration"]
fn a_scan_inside_a_scan_does_not_wait_for_itself() {
  let home = tempfile::tempdir().unwrap();
  let inner = format!("{} scan-run -- echo inner", env!("CARGO_BIN_EXE_charliebot"));
  let output = scan(home.path(), &inner).wait_with_output().unwrap();
  assert_eq!(String::from_utf8_lossy(&output.stdout), "inner\n");
}
