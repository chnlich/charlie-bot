//! The scan-guard refusal of a write that adds a secret's mask text to an existing file. Each case runs the built
//! `charliebot scan-guard` with a synthetic `CHARLIEBOT_HOME` and synthetic values, and reads the decision it prints.

use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

use charliebot_core::run_token::RUN_TOKEN_ENV;
use serde_json::{Value, json};
use tempfile::TempDir;

const VALUE: &str = "synthetic-value-0123456789";
const MASK: &str = "<masked: credentials.yaml demo.api_key>";

/// A profile home with `credentials.yaml`, a file `held` that holds the same value, and a document that quotes the mask.
struct Home(TempDir);

impl Home {
  fn new() -> Home {
    let home = Home(tempfile::tempdir().expect("the temporary home is created"));
    home.put("credentials.yaml", &format!("demo:\n  api_key: {VALUE}\n  note: a\n"));
    home.put("held", &format!("key={VALUE}\nother=a\n"));
    home.put("doc.md", &format!("Output shows {MASK}.\nother=a\n"));
    home.put("book.ipynb", &json!({"cells": [{"id": "c1", "source": [VALUE]}]}).to_string());
    home
  }

  fn put(&self, name: &str, text: &str) {
    fs::write(self.0.path().join(name), text).expect("the file is written");
  }

  /// The reason the hook refuses the call, or `None` when the hook lets it run. No reason holds the value.
  fn refusal(&self, tool: &str, input: Value) -> Option<String> {
    let event = json!({"tool_name": tool, "tool_input": input, "cwd": self.0.path()});
    let mut child = Command::new(env!("CARGO_BIN_EXE_charliebot"))
      .args(["scan-guard"])
      .env("CHARLIEBOT_HOME", self.0.path())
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
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    if output.stdout.is_empty() {
      return None;
    }
    let decision: Value = serde_json::from_slice(&output.stdout).expect("the decision is JSON");
    let reason = decision["hookSpecificOutput"]["permissionDecisionReason"]
      .as_str()
      .expect("the decision has a reason")
      .to_string();
    assert!(!reason.contains(VALUE));
    Some(reason)
  }

  fn refused(&self, tool: &str, input: Value) {
    let reason = self.refusal(tool, input.clone());
    assert!(reason.is_some_and(|reason| reason.contains("demo.api_key")), "{tool} {input}");
  }

  fn allowed(&self, tool: &str, input: Value) {
    assert_eq!(self.refusal(tool, input.clone()), None, "{tool} {input}");
  }

  /// `held` still holds its value: no call the guard decided wrote it.
  fn assert_held_unchanged(&self) {
    assert_eq!(
      fs::read_to_string(self.0.path().join("held")).unwrap(),
      format!("key={VALUE}\nother=a\n")
    );
  }

  /// The command cases one shell tool gets: writes of the mask into an existing file, refused, and commands that
  /// only read the mask or write a new file, allowed.
  fn shell_cases(&self, tool: &str) {
    let run = |command: String| json!({"command": command});
    self.refused(tool, run(format!("cat > held <<'EOF'\nkey={MASK}\nEOF")));
    self.refused(tool, run(format!("echo 'key={MASK}' > held")));
    self.refused(tool, run(format!("echo 'x: {MASK}' > credentials.yaml")));
    self.allowed(tool, run(format!("grep '{MASK}' doc.md 2>/dev/null")));
    self.allowed(tool, run(format!("echo '{MASK}' > new-file")));
    self.allowed(tool, run("sed -i s/other=a/other=b/ held".to_string()));
  }
}

fn write(path: &str) -> Value {
  json!({"file_path": path, "content": format!("key={MASK}\n")})
}

fn edit(path: &str, old: &str, new: &str) -> Value {
  json!({"file_path": path, "old_string": old, "new_string": new})
}

fn patch(body: &str) -> Value {
  json!({"command": format!("*** Begin Patch\n{body}\n*** End Patch")})
}

#[test]
fn a_write_tool_that_adds_the_mask_is_refused_and_other_writes_pass() {
  let home = Home::new();
  for tool in ["Write", "write"] {
    home.refused(tool, write("held"));
    home.allowed(tool, write("new-file"));
    home.allowed(tool, write("doc.md"));
  }
  home.assert_held_unchanged();
}

#[test]
fn an_edit_tool_that_adds_the_mask_is_refused_and_other_edits_pass() {
  let home = Home::new();
  let masked_line = format!("key={MASK}");
  for tool in ["Edit", "edit"] {
    home.refused(tool, edit("held", "other=a", &masked_line));
    home.allowed(tool, edit("held", "other=a", "other=b"));
    home.allowed(tool, edit("doc.md", &format!("Output shows {MASK}."), &format!("See {MASK}.")));
  }
  home.assert_held_unchanged();
}

#[test]
fn a_multi_edit_or_notebook_edit_that_adds_the_mask_is_refused() {
  let home = Home::new();
  let masked_line = format!("key={MASK}");
  home.refused(
    "MultiEdit",
    json!({"file_path": "held", "edits": [
      {"old_string": "other=a", "new_string": "other=b"},
      {"old_string": "key=x", "new_string": masked_line}
    ]}),
  );
  let cell = |mode: &str| json!({"notebook_path": "book.ipynb", "cell_id": "c1", "new_source": MASK, "edit_mode": mode});
  home.refused("NotebookEdit", cell("replace"));
  home.refused("NotebookEdit", cell("insert"));
  home.assert_held_unchanged();
}

#[test]
fn an_apply_patch_that_adds_the_mask_is_refused_and_other_patches_pass() {
  let home = Home::new();
  home.refused("apply_patch", patch(&format!("*** Add File: held\n+key={MASK}")));
  home.refused("apply_patch", patch(&format!("*** Update File: held\n@@\n-other=a\n+key={MASK}")));
  home.allowed("apply_patch", patch(&format!("*** Add File: new-file\n+key={MASK}")));
  home.allowed("apply_patch", patch("*** Update File: held\n@@\n-other=a\n+other=b"));
  home.allowed(
    "apply_patch",
    patch(&format!("*** Update File: doc.md\n@@\n-Output shows {MASK}.\n+See {MASK}.")),
  );
  home.assert_held_unchanged();
}

#[test]
fn the_credentials_file_is_guarded_by_the_mask_form_even_when_it_does_not_parse() {
  let home = Home::new();
  let content =
    "x: <masked: credentials.yaml demo.api_key>\ny: <masked: credentials.yaml gone.token>\n";
  home.refused("Write", json!({"file_path": "credentials.yaml", "content": content}));
  home.put("credentials.yaml", "demo: [\n");
  home.refused("Write", write("credentials.yaml"));
  home.refused("Edit", edit("credentials.yaml", "demo", MASK));
  // Elsewhere a broken file leaves no value to count.
  home.allowed("Write", write("held"));
}

#[test]
fn a_bash_command_that_holds_the_mask_and_writes_an_existing_file_is_refused() {
  let home = Home::new();
  home.shell_cases("Bash");
  home.assert_held_unchanged();
}

#[test]
fn an_exec_command_that_holds_the_mask_and_writes_an_existing_file_is_refused() {
  let home = Home::new();
  home.shell_cases("exec");
  home.assert_held_unchanged();
}
