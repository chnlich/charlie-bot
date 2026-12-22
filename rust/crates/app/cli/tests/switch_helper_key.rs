//! The switch helper's access-key reads: `home-helper config` prints the port and no other line, and `home-helper
//! access-key` writes the key to the file the caller names. Neither command writes the key to stdout or stderr.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

use tempfile::TempDir;

/// A synthetic access key. The tests assert that no helper output carries it.
const ACCESS_KEY: &str = "switch-helper-synthetic-access-key";

struct Home {
  _temp: TempDir,
  home: PathBuf,
}

impl Home {
  fn with_credentials(credentials: &str) -> Self {
    let temp = tempfile::tempdir().expect("the test temp directory is created");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).expect("the CharlieBot home is created");
    fs::write(home.join("credentials.yaml"), credentials).expect("credentials.yaml is written");
    Self { _temp: temp, home }
  }

  fn helper(&self, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_charliebot"))
      .args(["switch-helper", "home-helper"])
      .args(args)
      .env("CHARLIEBOT_HOME", &self.home)
      .output()
      .expect("the charliebot binary runs")
  }

  fn home_arg(&self) -> String {
    self.home.display().to_string()
  }
}

#[test]
fn config_prints_the_port_and_never_the_access_key() {
  let home = Home::with_credentials(&format!("charliebot:\n  access_key: {ACCESS_KEY}\n"));

  let run = home.helper(&["config", &home.home_arg()]);

  let stdout = String::from_utf8_lossy(&run.stdout);
  let stderr = String::from_utf8_lossy(&run.stderr);
  assert_eq!(run.status.code(), Some(0), "stderr: {stderr}");
  assert!(!stdout.contains(ACCESS_KEY), "stdout carries the access key");
  assert!(!stderr.contains(ACCESS_KEY), "stderr carries the access key");
  assert_eq!(stdout.lines().count(), 1, "config prints one line, the port");
  assert!(stdout.trim().parse::<u16>().is_ok(), "the line is a port: {stdout:?}");
}

#[test]
fn access_key_writes_the_key_to_the_named_file_and_prints_nothing() {
  let home = Home::with_credentials(&format!("charliebot:\n  access_key: {ACCESS_KEY}\n"));
  let file = home.home.parent().expect("the test temp directory").join("access-key");

  let run = home.helper(&["access-key", &home.home_arg(), &file.display().to_string()]);

  let stdout = String::from_utf8_lossy(&run.stdout);
  let stderr = String::from_utf8_lossy(&run.stderr);
  assert_eq!(run.status.code(), Some(0), "stderr: {stderr}");
  assert!(stdout.is_empty(), "access-key prints to stdout: {stdout:?}");
  assert!(stderr.is_empty(), "access-key prints to stderr: {stderr:?}");
  assert_eq!(fs::read_to_string(&file).expect("the key file"), format!("{ACCESS_KEY}\n"));
  assert_eq!(
    fs::metadata(&file).expect("the key file's metadata").permissions().mode() & 0o777,
    0o600
  );
}

#[test]
fn access_key_refuses_an_empty_key_and_writes_no_file() {
  let home = Home::with_credentials("charliebot:\n  access_key: \"\"\n");
  let file = home.home.parent().expect("the test temp directory").join("access-key");

  let run = home.helper(&["access-key", &home.home_arg(), &file.display().to_string()]);

  let stdout = String::from_utf8_lossy(&run.stdout);
  let stderr = String::from_utf8_lossy(&run.stderr);
  assert_eq!(run.status.code(), Some(1), "stdout: {stdout}");
  assert!(stderr.contains("no charliebot.access_key"), "{stderr}");
  assert!(!file.exists(), "a refused key leaves a file behind");
}
