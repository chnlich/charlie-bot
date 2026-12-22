//! The scan-guard hooks' verdicts depend on their own config section only. A host_auth row that fails rule R1h makes
//! the full config load fail, and no hook refuses a command for it: the ssh GPU guard, the tmpfs guard and the worktree
//! guard still decide each command from their own rules. Each case runs the built `charliebot scan-guard` with a
//! synthetic `CHARLIEBOT_HOME`. Hosts, logins and the working directory are synthetic.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use charliebot_core::paths;
use charliebot_core::run_token::RUN_TOKEN_ENV;
use serde_json::{Value, json};
use tempfile::TempDir;

const CWD: &str = "/home/synthetic/worktree";
const POOL_HOST: &str = "gpu-node-01";
const OTHER_HOST: &str = "cpu-node-02";
const REFUSAL: &str = "Submit GPU jobs through the cluster queue.";

/// The `ssh_gpu_guard:` section with one pool host. Its own rules are valid.
const GUARD_SECTION: &str =
  "ssh_gpu_guard:\n  hosts: [gpu-node-01]\n  refusal: Submit GPU jobs through the cluster queue.\n";

/// A `host_auth:` section whose readback is an ssh call to a Tailscale check-mode host with no open master, which fails
/// rule R1h at the full load.
const HOST_AUTH_R1H: &str = r#"host_auth:
  tailscale_check_hosts: [ts-host-01]
  browser_logins:
    - name: synthetic-login
      label: Synthetic login
      host: ts-host-01
      login_command: [synthetic-approve, ts-host-01]
      approval_url_pattern: 'https://\S+'
      readback_command: [ssh, -o, BatchMode=yes, ts-host-01, "true"]
"#;

fn home_with(config: &str) -> TempDir {
  let home = tempfile::tempdir().expect("the temporary home is created");
  fs::write(home.path().join("config.yaml"), config).expect("the config is written");
  home
}

/// The error the full config load gives `home`. The load must fail for the fixture to test anything.
fn full_load_error(home: &Path) -> String {
  let output = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args(["config", "get", "ssh_gpu_guard"])
    .env("CHARLIEBOT_HOME", home)
    .output()
    .expect("the charliebot binary runs");
  let text = format!(
    "{}{}",
    String::from_utf8_lossy(&output.stdout),
    String::from_utf8_lossy(&output.stderr)
  );
  assert!(!output.status.success(), "the full load accepted the fixture: {text}");
  text
}

/// The reason the hook refuses `command` under `home`, or `None` when the hook lets it run.
fn hook_reason(home: &Path, command: &str) -> Option<String> {
  let event =
    json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": CWD}).to_string();
  let mut child = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args(["scan-guard"])
    .env("CHARLIEBOT_HOME", home)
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
    .write_all(event.as_bytes())
    .expect("the hook event is written");
  let output = child.wait_with_output().expect("the hook finishes");
  assert!(output.status.success(), "the hook failed: {}", String::from_utf8_lossy(&output.stderr));
  if output.stdout.is_empty() {
    return None;
  }
  let decision: Value = serde_json::from_slice(&output.stdout).expect("the decision is JSON");
  let reason = &decision["hookSpecificOutput"]["permissionDecisionReason"];
  Some(reason.as_str().expect("the decision has a reason").to_string())
}

#[test]
fn a_host_auth_defect_refuses_no_command_of_the_ssh_guard_or_the_tmpfs_guard() {
  let home = home_with(&format!("{HOST_AUTH_R1H}{GUARD_SECTION}"));
  let load_error = full_load_error(home.path());
  assert!(
    load_error.contains("browser_logins[0].readback_command") && load_error.contains("R1h"),
    "{load_error}"
  );

  assert_eq!(hook_reason(home.path(), "ls -la"), None);
  assert_eq!(hook_reason(home.path(), &format!("ssh {OTHER_HOST} uptime")), None);
  let reason = hook_reason(home.path(), &format!("ssh {POOL_HOST} 'torchrun train.py'"))
    .expect("a GPU launch on the pool host is still refused");
  assert!(reason.contains(POOL_HOST) && reason.contains(REFUSAL), "{reason}");
  let reason = hook_reason(home.path(), "UV_CACHE_DIR=/tmp/synthetic-cache uv sync")
    .expect("a cache under a tmpfs root is still refused");
  assert!(reason.contains("/tmp/synthetic-cache"), "{reason}");
}

#[test]
fn the_worktree_root_is_read_from_the_paths_section_alone() {
  let home =
    home_with(&format!("{HOST_AUTH_R1H}paths:\n  worktree_dir: /synthetic/worktree-root\n"));
  let reason = hook_reason(home.path(), "git worktree add /synthetic/elsewhere/wt")
    .expect("a worktree outside the configured root is refused");
  assert!(reason.contains("/synthetic/worktree-root"), "{reason}");
  assert_eq!(hook_reason(home.path(), "git worktree add /synthetic/worktree-root/wt"), None);
}

#[test]
fn an_omitted_paths_section_names_the_default_worktree_root() {
  let home = home_with("ssh_gpu_guard:\n  hosts: []\n");
  let default_root = paths::expanduser("~/worktrees");
  let reason = hook_reason(home.path(), "git worktree add /synthetic/elsewhere/wt")
    .expect("a worktree outside the default root is refused");
  assert!(reason.contains(&default_root), "{reason}");
}

#[test]
fn a_defect_in_the_ssh_guard_section_refuses_an_ssh_command_and_no_other() {
  let home = home_with("ssh_gpu_guard:\n  hosts: [gpu-node-01]\n");
  let reason = hook_reason(home.path(), &format!("ssh {POOL_HOST} uptime"))
    .expect("an ssh command under a defective guard section is refused");
  assert!(reason.contains("refusal is required"), "{reason}");
  assert_eq!(hook_reason(home.path(), "ls -la"), None);
}
