//! The agent `gh` wrapper: text-carrying GitHub writes use the App token when configured, otherwise the host login.
//!
//! The wrapper script is `rust/crates/runtime/agents/gh_wrapper/gh`, in the directory this module owns.
//! `agent_environment` puts its directory first on the PATH of every agent process and records the script path in the
//! environment. The spawn path (`AgentRunner.run`) calls [`require_gh_wrapper`] once after the backend's own
//! environment edits. It then moves the wrapper directory back to the front and refuses a process whose PATH resolves
//! `gh` anywhere else. The script sends each text-carrying GitHub write to the App through the token command named by
//! [`TOKEN_COMMAND_VAR`] (the host config's `github.app_token_command`) when configured. Otherwise every call passes
//! through as the host's personal login.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use charliebot_registry::backend::Env;

/// The repository directory that holds the wrapper script.
pub const WRAPPER_REPO_DIR: &str = "rust/crates/runtime/agents/gh_wrapper";
/// The environment variable that names the wrapper script for the spawn check. `agent_environment` sets it. An
/// environment without it was not built by the server and carries no wrapper contract.
pub const WRAPPER_PATH_VAR: &str = "CHARLIEBOT_GH_WRAPPER";
/// The environment variable that names the App token command the wrapper runs. The spawn path sets it from the live
/// host config's `github.app_token_command` (`agent_environment::spawn_base_environment`). When unset, the wrapper
/// uses the host gh login.
pub const TOKEN_COMMAND_VAR: &str = "CHARLIEBOT_GH_APP_TOKEN_CMD";

/// The wrapper directory under `repo_root`.
pub fn dir_under(repo_root: &Path) -> PathBuf {
  repo_root.join(WRAPPER_REPO_DIR)
}

/// The wrapper script in `dir`, the directory [`dir_under`] names. `agent_environment` records this path in
/// [`WRAPPER_PATH_VAR`], so the spawn check and the agent environment name the same file.
pub fn script_path(dir: &Path) -> PathBuf {
  dir.join("gh")
}

/// Set or clear the App token command in an agent environment.
///
/// The host config owns the value. `Some(command)` inserts [`TOKEN_COMMAND_VAR`], and `None` or an empty value
/// removes it. Without the variable, the wrapper uses the host gh login.
pub fn apply_token_command(values: &mut Env, command: Option<&str>) {
  match command {
    Some(command) if !command.is_empty() => {
      values.insert(TOKEN_COMMAND_VAR.to_string(), command.to_string());
    }
    Some(_) | None => {
      values.remove(TOKEN_COMMAND_VAR);
    }
  }
}

/// Refuse a start without an executable wrapper script, the way `require_agent_cli` does for the CLI.
pub fn require_installed(dir: &Path) -> anyhow::Result<()> {
  let script = script_path(dir);
  let metadata =
    fs::metadata(&script).with_context(|| format!("the agent gh wrapper must exist at {}", script.display()))?;
  if !charliebot_core::paths::metadata_is_executable(&metadata) {
    bail!("the agent gh wrapper must be an executable file at {}", script.display());
  }
  Ok(())
}

/// Require a spawn's PATH to resolve `gh` to the wrapper, with the wrapper's directory first in the final PATH.
///
/// A backend's `prepare_env` runs last and can prepend a directory: codex, charlie-code and antigravity put the
/// user's `~/.local/bin` first, where the personal `gh` lives. Moving the wrapper directory back to the front keeps
/// `gh` resolving to the wrapper without changing the other entries. A PATH that does not carry the wrapper
/// directory at all is left alone, so the resolution check below reports the `gh` it does resolve.
///
/// An environment without [`WRAPPER_PATH_VAR`] was not built by an agent environment builder. It carries no wrapper
/// contract, so the spawn fails rather than letting `gh` resolve to the operator's personal login.
pub fn require_gh_wrapper(env: &mut Env) -> anyhow::Result<()> {
  let Some(wrapper) = env.get(WRAPPER_PATH_VAR).cloned() else {
    bail!("{WRAPPER_PATH_VAR} is not set, so the spawn has no agent gh wrapper; refusing to start the agent process");
  };
  let wrapper_path = PathBuf::from(&wrapper);
  let Some(wrapper_dir) = wrapper_path.parent() else {
    bail!("the agent gh wrapper path {wrapper} names no directory");
  };
  let Some(path) = env.get("PATH").cloned() else {
    bail!("PATH is not set, so gh cannot resolve to the agent gh wrapper at {wrapper}");
  };
  let mut entries: Vec<PathBuf> = std::env::split_paths(&path).collect();
  if let Some(index) = entries.iter().position(|entry| entry == wrapper_dir) {
    let directory = entries.remove(index);
    entries.insert(0, directory);
    let rewritten = std::env::join_paths(&entries)
      .context("the spawn PATH entries join with the path separator")?
      .into_string()
      .map_err(|_| anyhow::anyhow!("the spawn PATH is not valid Unicode"))?;
    env.insert("PATH".to_string(), rewritten);
  }
  match resolve_gh(&env["PATH"]) {
    Some(found) if is_same_file(&found, &wrapper_path) => Ok(()),
    Some(found) => bail!(
      "the spawn PATH resolves gh to {}, not the agent gh wrapper at {wrapper}; refusing to start the agent process",
      found.display()
    ),
    None => bail!("no gh on the spawn PATH; the agent gh wrapper is at {wrapper}"),
  }
}

/// The first executable `gh` on a PATH value, or `None` when no entry holds one.
fn resolve_gh(path: &str) -> Option<PathBuf> {
  charliebot_core::paths::executable_on_path("gh", OsStr::new(path))
}

fn is_same_file(found: &Path, wrapper: &Path) -> bool {
  fs::canonicalize(found)
    .is_ok_and(|found| found == fs::canonicalize(wrapper).unwrap_or_else(|_| wrapper.to_path_buf()))
}

/// The spawn environment of a test whose agent must pass [`require_gh_wrapper`]: a stub `gh` under `base`.
///
/// The stub is a `#!/bin/sh` script, so a test never runs it. `path` continues the PATH after the stub's directory,
/// and the PATH puts that directory first, which is the shape [`require_gh_wrapper`] accepts. A test of the wrapper
/// script itself names the checkout's wrapper through [`dir_under`] instead.
#[cfg(any(test, feature = "test-support"))]
pub fn stub_environment(base: &Path, path: &str) -> Env {
  use std::os::unix::fs::PermissionsExt;
  let wrapper_dir = base.join("gh-wrapper");
  fs::create_dir_all(&wrapper_dir).expect("the stub wrapper directory creates");
  let wrapper = script_path(&wrapper_dir);
  fs::write(&wrapper, "#!/bin/sh\n").expect("the stub wrapper script writes");
  let mut permissions = fs::metadata(&wrapper).expect("the stub wrapper script exists").permissions();
  permissions.set_mode(0o755);
  fs::set_permissions(&wrapper, permissions).expect("the stub wrapper script becomes executable");
  Env::from([
    ("PATH".to_string(), format!("{}:{path}", wrapper_dir.display())),
    (WRAPPER_PATH_VAR.to_string(), wrapper.display().to_string()),
  ])
}

#[cfg(test)]
mod tests;
