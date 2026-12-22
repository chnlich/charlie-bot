//! The scan guard's Devin cases: the shell tool `exec` and the file tools `write` and `edit`. A Devin hook event carries
//! no `cwd`, so each case reads its directory from `DEVIN_PROJECT_DIR` or the process directory. Only these two are set
//! here: the profile home stays as the other cases see it, because a parallel case reads `CHARLIEBOT_HOME` unlocked.

use std::ffi::OsString;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde_json::{Value, json};

use super::run;

/// Held by every case that sets `DEVIN_PROJECT_DIR` or the process directory, so no two of them write those at once.
static ENVIRONMENT_LOCK: Mutex<()> = Mutex::new(());

/// The variable and the process directory one case sets, restored when the case ends.
struct Environment {
  _lock: MutexGuard<'static, ()>,
  project_dir: Option<OsString>,
  process_dir: Option<PathBuf>,
}

impl Environment {
  /// Locks the environment, then sets `DEVIN_PROJECT_DIR` to `project_dir` (unset for `None`) and enters `process_dir`
  /// when one is given.
  fn set(project_dir: Option<&Path>, process_dir: Option<&Path>) -> Environment {
    let lock = ENVIRONMENT_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
    let previous_project = std::env::var_os("DEVIN_PROJECT_DIR");
    let previous_dir =
      process_dir.map(|_| std::env::current_dir().expect("the test has a working directory"));
    // SAFETY: every case that sets this variable holds `ENVIRONMENT_LOCK`, so no two of them write it at once.
    unsafe {
      match project_dir {
        Some(dir) => std::env::set_var("DEVIN_PROJECT_DIR", dir),
        None => std::env::remove_var("DEVIN_PROJECT_DIR"),
      }
    }
    if let Some(dir) = process_dir {
      std::env::set_current_dir(dir).expect("the test enters an existing directory");
    }
    Environment { _lock: lock, project_dir: previous_project, process_dir: previous_dir }
  }
}

impl Drop for Environment {
  fn drop(&mut self) {
    if let Some(dir) = &self.process_dir {
      std::env::set_current_dir(dir).expect("the test returns to its directory");
    }
    // SAFETY: the guard drops while its case holds `ENVIRONMENT_LOCK`, so no other case writes this variable.
    unsafe {
      match &self.project_dir {
        Some(dir) => std::env::set_var("DEVIN_PROJECT_DIR", dir),
        None => std::env::remove_var("DEVIN_PROJECT_DIR"),
      }
    }
  }
}

/// Runs the hook on `event` under `project_dir` and the process directory `process_dir`. Returns the decision the hook
/// wrote, or `None` when it let the call run, and the error message when the hook failed.
fn hook(
  project_dir: Option<&Path>,
  process_dir: Option<&Path>,
  event: Value,
) -> Result<Option<Value>, String> {
  let _environment = Environment::set(project_dir, process_dir);
  let mut output = Vec::new();
  if let Err(exit) = run(Cursor::new(event.to_string()), &mut output) {
    return Err(exit.body["error"].as_str().unwrap_or_default().to_string());
  }
  Ok(if output.is_empty() {
    None
  } else {
    Some(serde_json::from_slice(&output).expect("the decision is JSON"))
  })
}

/// The refusal reason of a case that must be refused.
fn refused(project_dir: Option<&Path>, process_dir: Option<&Path>, event: Value) -> String {
  let decision = hook(project_dir, process_dir, event.clone())
    .unwrap_or_else(|error| panic!("expected a refusal for {event}, got the error {error}"))
    .unwrap_or_else(|| panic!("expected a refusal for {event}, the call passed"));
  assert_eq!(decision["hookSpecificOutput"]["permissionDecision"], "deny", "{event}");
  decision["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().to_string()
}

fn allowed(project_dir: Option<&Path>, process_dir: Option<&Path>, event: Value) {
  if let Some(decision) =
    hook(project_dir, process_dir, event.clone()).expect("the hook reads the event")
  {
    panic!("expected {event} to pass, refused with {decision}");
  }
}

/// A Devin `exec` event: a command with no `cwd`, as Devin sends it.
fn exec(command: &str) -> Value {
  json!({"hook_event_name": "PreToolUse", "tool_name": "exec", "tool_input": {"command": command}})
}

/// A Devin file-tool event: `write` or `edit`, with its `file_path` and no `cwd`.
fn file(tool: &str, file_path: &str) -> Value {
  json!({"hook_event_name": "PreToolUse", "tool_name": tool, "tool_input": {"file_path": file_path, "content": "x"}})
}

/// The real profile home's session store, as the metadata cases of this crate name it. The guard reads its path text
/// only, so the store need not exist.
fn real_store() -> String {
  charliebot_core::home::charliebot_home_dir()
    .expect("the store home resolves")
    .display()
    .to_string()
}

/// The real process home, which every `~/` case names through `HOME`.
fn real_home() -> PathBuf {
  PathBuf::from(std::env::var("HOME").expect("the test names the home through HOME"))
}

/// A name no home directory holds, so a `~/` write to it is a new home entry.
fn new_home_entry() -> String {
  format!("charliebot-devin-guard-{}", std::process::id())
}

/// A session directory of the real store, which the metadata cases name as their project directory.
fn real_session() -> PathBuf {
  PathBuf::from(real_store()).join("sessions/s1")
}

#[test]
fn devin_exec_writes_to_a_metadata_file_are_refused_absolute_relative_and_by_script() {
  let store = real_store();
  let session = real_session();
  for command in [
    format!("echo x > {store}/sessions/s1/metadata.json"),
    "echo x > metadata.json".to_string(),
    "echo x > ./metadata.json".to_string(),
    "echo x > ../s1/metadata.json".to_string(),
    format!("python3 -I -c \"open('{store}/sessions/s1/metadata.json', 'w').write('x')\""),
  ] {
    refused(Some(&session), None, exec(&command));
  }
}

#[test]
fn devin_exec_mkdir_of_a_new_home_entry_is_refused() {
  let reason = refused(Some(&real_home()), None, exec(&format!("mkdir ~/{}", new_home_entry())));
  assert!(reason.contains("Refused home path"), "{reason}");
}

#[test]
fn devin_exec_tmpfs_environment_is_refused() {
  refused(Some(&real_home()), None, exec("UV_CACHE_DIR=/tmp/uv-cache uv sync"));
}

#[test]
fn devin_exec_unbounded_scan_of_the_session_store_is_refused_from_a_relative_directory() {
  // The scan rule names the store by its default home, `$HOME/.charliebot`, so the project directory is that store's
  // session directory. The check reads text only, so the directory need not exist.
  let sessions = real_home().join(".charliebot/sessions");
  refused(Some(&sessions), None, exec("find . -name metadata.json"));
}

#[test]
fn devin_exec_unbounded_scan_is_refused_from_the_process_directory_when_the_project_dir_is_unset() {
  // The process directory is the real home, which exists everywhere; `.charliebot/sessions` is the store relative to it.
  refused(None, Some(&real_home()), exec("find .charliebot/sessions -name metadata.json"));
}

#[test]
fn devin_exec_ssh_gpu_launch_on_a_configured_host_is_refused() {
  // The ssh rule reads its hosts from the profile home's `config.yaml`. The home is a temporary one, checked directly,
  // because the hook reads `CHARLIEBOT_HOME` and a parallel case reads it unlocked.
  let home = tempfile::tempdir().expect("create a temporary profile home");
  std::fs::write(
    home.path().join("config.yaml"),
    "ssh_gpu_guard:\n  hosts: [gpu-node-01]\n  launchers: [train.entry]\n  refusal: Submit GPU jobs through the cluster queue.\n",
  )
  .unwrap();
  let refusal = super::ssh_gpu::check_in_home(
    home.path(),
    "ssh gpu-node-01 'CUDA_VISIBLE_DEVICES=0 python cal.py'",
  );
  assert!(refusal.unwrap().is_some(), "the configured GPU host is refused");
}

#[test]
fn devin_write_and_edit_of_a_metadata_file_by_absolute_path_are_refused() {
  let store = real_store();
  for tool in ["write", "edit"] {
    for path in [
      format!("{store}/sessions/s1/metadata.json"),
      format!("{store}/sessions/s1/data/runs/r1/metadata.json"),
    ] {
      refused(Some(&real_session()), None, file(tool, &path));
    }
  }
}

#[test]
fn devin_write_and_edit_of_a_metadata_file_by_relative_path_are_refused() {
  let session = real_session();
  for tool in ["write", "edit"] {
    for path in
      ["metadata.json", "./metadata.json", "../s1/metadata.json", "data/runs/r1/metadata.json"]
    {
      refused(Some(&session), None, file(tool, path));
    }
  }
}

#[test]
fn devin_write_and_edit_of_a_new_home_entry_by_absolute_and_relative_path_are_refused() {
  let home = real_home();
  let entry = new_home_entry();
  for tool in ["write", "edit"] {
    refused(Some(&home), None, file(tool, &format!("{}/{entry}/file.txt", home.display())));
    refused(Some(&home), None, file(tool, &format!("{entry}/file.txt")));
  }
  // The project directory is a sub-directory of the home that need not exist: `..` folds back into the home.
  let sub = home.join(format!("{entry}-sub"));
  for tool in ["write", "edit"] {
    refused(Some(&sub), None, file(tool, &format!("../{entry}/file.txt")));
  }
}

#[test]
fn devin_write_to_a_new_home_entry_is_refused_from_the_process_directory_when_the_project_dir_is_unset()
 {
  let entry = new_home_entry();
  refused(None, Some(&real_home()), file("edit", &format!("{entry}/file.txt")));
}

#[test]
fn devin_calls_inside_the_worktree_and_non_guarded_tools_pass() {
  let tree = tempfile::tempdir().expect("create a temporary worktree");
  std::fs::create_dir(tree.path().join("src")).unwrap();
  std::fs::write(tree.path().join("src/main.rs"), "fn main() {}").unwrap();
  let project = Some(tree.path());
  allowed(project, None, exec("git status"));
  allowed(project, None, file("write", "notes.md"));
  allowed(project, None, file("edit", "./src/main.rs"));
  allowed(project, None, file("write", &format!("{}/src/new.rs", tree.path().display())));
  allowed(project, None, json!({"tool_name": "read", "tool_input": {"file_path": "/etc/hosts"}}));
}

#[test]
fn a_claude_code_bash_event_without_cwd_stays_fail_closed_even_with_the_devin_project_dir_set() {
  let event =
    json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "ls"}});
  let error = hook(Some(&real_home()), None, event).unwrap_err();
  assert_eq!(error, "Bash hook input must include a string cwd");
}

#[test]
fn a_malformed_devin_event_fails_closed() {
  let home = real_home();
  let no_command = json!({"tool_name": "exec", "tool_input": {"timeout": 1000}});
  assert!(
    hook(Some(&home), None, no_command)
      .unwrap_err()
      .contains("must include a string tool_input.command")
  );
  let no_path = json!({"tool_name": "write", "tool_input": {"content": "x"}});
  assert!(
    hook(Some(&home), None, no_path)
      .unwrap_err()
      .contains("must include a string tool_input.file_path")
  );
}
