//! `charliebot secret run` hands a named secret to a program, and starts nothing for an unknown name.

use std::path::Path;
use std::process::{Command, Output};

const VALUE: &str = "synthetic value with $ and 'quotes' 0123";
const LINE: &str = "synthetic-one-line-0123456789";

fn run(home: &Path, arguments: &[&str]) -> Output {
  Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args(["secret", "run"])
    .args(arguments)
    .env("CHARLIEBOT_HOME", home)
    .output()
    .unwrap()
}

#[test]
#[ignore = "integration"]
fn a_named_secret_reaches_the_program_and_an_unknown_name_starts_nothing() {
  let home = tempfile::tempdir().unwrap();
  let file = home.path().join("token");
  std::fs::write(&file, format!("{LINE}\n")).unwrap();
  let config = format!("paths:\n  secret_files: [{}]\n", file.display());
  std::fs::write(home.path().join("config.yaml"), config).unwrap();
  let credentials = format!("s:\n  api_key: \"{VALUE}\"\n");
  std::fs::write(home.path().join("credentials.yaml"), credentials).unwrap();

  let listed = format!("B={}#value", file.display());
  let script = "printf '%s|%s' \"$A\" \"$B\"; exit 7";
  let output =
    run(home.path(), &["--env", "A=s.api_key", "--env", &listed, "--", "sh", "-c", script]);
  assert_eq!(output.status.code(), Some(7));
  assert_eq!(String::from_utf8(output.stdout).unwrap(), format!("{VALUE}|{LINE}"));

  let marker = home.path().join("started");
  let touch = marker.to_str().unwrap();
  let output = run(home.path(), &["--env", "A=s.other", "--", "touch", touch]);
  assert!(!output.status.success() && !marker.exists());
  let stderr = String::from_utf8(output.stderr).unwrap();
  assert!(stderr.contains("s.api_key") && stderr.contains("#value"), "{stderr}");
  assert!(!stderr.contains(VALUE) && !stderr.contains(LINE), "{stderr}");
}
