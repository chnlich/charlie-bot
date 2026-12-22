//! The scan-guard refusal of a write to a registered plan version. Each case runs the built `charliebot scan-guard` with a
//! synthetic `CHARLIEBOT_HOME` that holds one session's `plans.json`, and reads the decision the hook prints. The session,
//! its files and the tool events are synthetic.

use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use charliebot_artifacts::plans::{lineage_entry, version_entry, write_registry};
use charliebot_core::run_token::RUN_TOKEN_ENV;
use serde_json::{Value, json};
use tempfile::TempDir;

const SESSION: &str = "0f4c2a8e-1b2c-4d3e-8f40-516273849501";
const BOUND: &str = "artifacts/plan_demo_v1.html";
const REFUSAL: &str = "registered plan version";

/// A profile home with one session. The session's registry binds `BOUND` as the plan's first version.
struct Home {
  root: TempDir,
}

impl Home {
  fn new() -> Home {
    let root = tempfile::tempdir().expect("the temporary home is created");
    let home = Home { root };
    fs::create_dir_all(home.session().join("artifacts"))
      .expect("the artifacts directory is created");
    fs::write(home.session().join(BOUND), "v1\n").expect("the bound version is written");
    let version = version_entry(
      json!(1),
      BOUND,
      "2026-12-01T00:00:00+00:00",
      "initial",
      Value::Null,
      Value::Null,
    );
    let plans = [lineage_entry(json!(1), "Demo plan", vec![version])];
    write_registry(&home.session().join("plans.json"), &plans).expect("the registry is written");
    home
  }

  fn path(&self) -> &Path {
    self.root.path()
  }

  fn session(&self) -> PathBuf {
    self.path().join("sessions").join(SESSION)
  }

  fn bound(&self) -> PathBuf {
    self.session().join(BOUND)
  }

  fn bound_bytes(&self) -> Vec<u8> {
    fs::read(self.bound()).expect("the bound version reads")
  }
}

/// The reason the hook refuses `event`, or `None` when the hook lets it run.
fn refusal(home: &Home, event: &Value) -> Option<String> {
  let mut child = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args(["scan-guard"])
    .env("CHARLIEBOT_HOME", home.path())
    .env("DEVIN_PROJECT_DIR", home.session())
    .env_remove(RUN_TOKEN_ENV)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .expect("the charliebot binary starts");
  child
    .stdin
    .take()
    .expect("stdin is piped")
    .write_all(event.to_string().as_bytes())
    .expect("the event is written");
  let output = child.wait_with_output().expect("the hook finishes");
  assert!(output.status.success(), "the hook failed: {}", String::from_utf8_lossy(&output.stderr));
  if output.stdout.is_empty() {
    return None;
  }
  let decision: Value = serde_json::from_slice(&output.stdout).expect("the decision is JSON");
  Some(
    decision["hookSpecificOutput"]["permissionDecisionReason"]
      .as_str()
      .expect("the decision has a reason")
      .into(),
  )
}

/// A Claude Code shell event run in the session directory.
fn bash(home: &Home, command: &str) -> Value {
  json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": home.session()})
}

/// A Claude Code file-tool event run in the session directory.
fn file_tool(home: &Home, tool: &str, file_path: &str) -> Value {
  json!({"tool_name": tool, "tool_input": {"file_path": file_path, "content": "x"}, "cwd": home.session()})
}

fn assert_refused(home: &Home, event: &Value) {
  let reason = refusal(home, event).unwrap_or_else(|| panic!("the write was allowed: {event}"));
  assert!(reason.contains(REFUSAL), "{event}: {reason}");
}

fn assert_allowed(home: &Home, event: &Value) {
  assert_eq!(refusal(home, event), None, "{event}");
}

#[test]
fn a_file_tool_write_or_edit_of_a_registered_version_is_refused_and_its_bytes_stay() {
  let home = Home::new();
  let absolute = home.bound().display().to_string();
  assert_refused(&home, &file_tool(&home, "Write", &absolute));
  assert_refused(&home, &file_tool(&home, "Edit", BOUND));
  assert_refused(&home, &file_tool(&home, "MultiEdit", &absolute));
  assert_eq!(home.bound_bytes(), b"v1\n");
}

#[test]
fn a_devin_write_or_edit_of_a_registered_version_is_refused() {
  let home = Home::new();
  let absolute = home.bound().display().to_string();
  assert_refused(
    &home,
    &json!({"tool_name": "write", "tool_input": {"file_path": absolute, "content": "x"}}),
  );
  assert_refused(
    &home,
    &json!({"tool_name": "edit", "tool_input": {"file_path": absolute, "old_string": "v1"}}),
  );
  assert_eq!(home.bound_bytes(), b"v1\n");
}

#[test]
fn a_shell_rewrite_of_a_registered_version_is_refused() {
  let home = Home::new();
  let absolute = home.bound().display().to_string();
  let commands = [
    format!("echo x > {BOUND}"),
    format!("echo x >> {absolute}"),
    format!("sed -i 's/v1/v2/' {BOUND}"),
    format!("cp /dev/null {BOUND}"),
    format!("echo x | tee {BOUND}"),
    format!("python3 -I -c \"open('{BOUND}', 'w').write('x')\""),
    format!("python3 -I -c \"open('{absolute}', 'w').write('x')\""),
  ];
  for command in commands {
    assert_refused(&home, &bash(&home, &command));
  }
  assert_eq!(home.bound_bytes(), b"v1\n");
}

#[test]
fn a_devin_exec_rewrite_of_a_registered_version_is_refused() {
  let home = Home::new();
  let command = format!("echo x > {}", home.bound().display());
  assert_refused(&home, &json!({"tool_name": "exec", "tool_input": {"command": command}}));
}

#[test]
fn a_symlink_to_a_registered_version_is_the_same_write() {
  let home = Home::new();
  symlink(home.bound(), home.session().join("artifacts/alias.html"))
    .expect("the symlink is created");
  assert_refused(&home, &file_tool(&home, "Write", "artifacts/alias.html"));
  assert_refused(&home, &bash(&home, "echo x > artifacts/alias.html"));
  assert_eq!(home.bound_bytes(), b"v1\n");
}

#[test]
fn reads_of_a_registered_version_and_writes_to_an_unbound_file_pass() {
  let home = Home::new();
  assert_allowed(&home, &file_tool(&home, "Write", "artifacts/plan_demo_v2.html"));
  assert_allowed(&home, &bash(&home, "echo x > artifacts/plan_demo_v2.html"));
  assert_allowed(&home, &bash(&home, &format!("cp {BOUND} artifacts/plan_demo_v2.html")));
  assert_allowed(&home, &bash(&home, &format!("cat {BOUND}")));
  assert_allowed(&home, &bash(&home, &format!("rg -n v1 {BOUND}")));
  assert_allowed(&home, &bash(&home, &format!("python3 -I -c \"print(open('{BOUND}').read())\"")));
  assert_allowed(&home, &file_tool(&home, "Read", BOUND));
}

#[test]
fn a_session_without_a_registry_passes_every_write() {
  let home = Home::new();
  fs::remove_file(home.session().join("plans.json")).expect("the registry is removed");
  assert_allowed(&home, &file_tool(&home, "Write", BOUND));
  assert_allowed(&home, &bash(&home, &format!("echo x > {BOUND}")));
}

#[test]
fn a_registry_that_does_not_read_refuses_writes_under_its_session() {
  let home = Home::new();
  fs::write(home.session().join("plans.json"), "{not json").expect("the registry is overwritten");
  let reason = refusal(&home, &file_tool(&home, "Write", "artifacts/plan_demo_v2.html"))
    .expect("the write under an unreadable registry is refused");
  assert!(reason.contains("does not read"), "{reason}");
  assert!(reason.contains("plans.json"), "{reason}");
}
