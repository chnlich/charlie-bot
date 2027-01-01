//! The agent `gh` wrapper: text-carrying GitHub writes use the App token when configured, otherwise the host login.
//!
//! The wrapper script is `rust/crates/runtime/agents/gh_wrapper/gh`, in the directory this module owns.
//! `agent_environment` puts its directory first on the PATH of every agent process and records the script path in the
//! environment. The spawn path (`AgentRunner.run`) calls [`require_gh_wrapper`] once after the backend's own
//! environment edits. It then moves the wrapper directory back to the front and refuses a process whose PATH resolves
//! `gh` anywhere else. A backend's shell tool can still hand each command an environment the spawn check never saw —
//! a Devin command's shell carries `~/.local/bin` ahead of the guard directories, whatever the shell files say — so
//! `foreground-call` calls [`repair_command_path`] on every command's environment and hands bash the directory's
//! [`BASH_ENV_FILE_NAME`] through `BASH_ENV`, which repeats the repair inside each non-interactive login shell the
//! command starts. The script sends each text-carrying GitHub write to the App through the token command named
//! by [`TOKEN_COMMAND_VAR`] (the host config's `github.app_token_command`) when configured. A text-carrying
//! write that reaches the script without the variable on a host whose configuration names the command is
//! refused: it would go out as the host's personal login past the checks. With no command configured anywhere,
//! every call passes through as the host's personal login. The script refuses a review verdict on either route.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use charliebot_core::gh::GH_PROGRAM;
use charliebot_services::backend::Env;

/// The repository directory that holds the wrapper script.
pub const WRAPPER_REPO_DIR: &str = "rust/crates/runtime/agents/gh_wrapper";
/// The environment variable that names the wrapper script for the spawn check. `agent_environment` sets it. An
/// environment without it was not built by the server and carries no wrapper contract.
pub const WRAPPER_PATH_VAR: &str = "CHARLIEBOT_GH_WRAPPER";
/// The file in the wrapper directory that a non-interactive bash sources through `BASH_ENV`. In a login shell it
/// repeats the PATH repair of [`repair_command_path`] after the profile ran, so a command the agent starts inside a
/// login shell keeps the guard directories ahead of the profile's own bin directories. Any other bash keeps its PATH.
pub const BASH_ENV_FILE_NAME: &str = "bash-env";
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
  dir.join(GH_PROGRAM)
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
  let metadata = fs::metadata(&script)
    .with_context(|| format!("the agent gh wrapper must exist at {}", script.display()))?;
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
    bail!(
      "{WRAPPER_PATH_VAR} is not set, so the spawn has no agent gh wrapper; refusing to start the agent process"
    );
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

/// Repair the PATH of a backend's shell-tool environment and require `gh` to resolve to the wrapper.
///
/// [`require_gh_wrapper`] checks the environment once, when the agent process spawns. A backend's shell tool can
/// still hand each command a different environment: a Devin command's shell carries `~/.local/bin` ahead of the
/// guard directories the spawn built, whatever the shell files say. The agent PATH stays a suffix of
/// that result, so the entries ahead of the wrapper directory, up to the last one that holds another `gh`, move to
/// the end; the git stash guard, the ssh guard, the local work guard and the server directory stay behind the
/// wrapper, ahead of the moved directories. An entry ahead of the wrapper with no `gh` behind it keeps its place: a
/// backend's own guard directory (Claude Code's `rm` guard) leads there. A login shell's own conditional profile
/// prepends then skip the directories
/// the repaired PATH already carries, and [`BASH_ENV_FILE_NAME`] repeats the repair inside each non-interactive
/// login bash the command starts.
///
/// An environment without [`WRAPPER_PATH_VAR`] carries no wrapper contract and is left unchanged. One whose PATH
/// still cannot resolve `gh` to the wrapper fails, naming the program it resolves.
pub fn repair_command_path(env: &mut Env) -> anyhow::Result<()> {
  let Some(wrapper) = env.get(WRAPPER_PATH_VAR).cloned() else {
    return Ok(());
  };
  let wrapper_path = PathBuf::from(&wrapper);
  let Some(wrapper_dir) = wrapper_path.parent() else {
    bail!("the agent gh wrapper path {wrapper} names no directory");
  };
  let Some(path) = env.get("PATH").cloned() else {
    bail!("PATH is not set, so gh cannot resolve to the agent gh wrapper at {wrapper}");
  };
  let mut entries: Vec<PathBuf> = std::env::split_paths(&path).collect();
  match entries.iter().position(|entry| entry == wrapper_dir) {
    Some(index) => {
      let holds_gh = |entry: &PathBuf| {
        charliebot_core::paths::executable_on_path(GH_PROGRAM, entry.as_os_str()).is_some()
      };
      if let Some(last) = entries[..index].iter().rposition(holds_gh) {
        entries.rotate_left(last + 1);
      }
    }
    None => entries.insert(0, wrapper_dir.to_path_buf()),
  }
  let rewritten = std::env::join_paths(&entries)
    .context("the agent shell PATH entries join with the path separator")?
    .into_string()
    .map_err(|_| anyhow::anyhow!("the agent shell PATH is not valid Unicode"))?;
  env.insert("PATH".to_string(), rewritten);
  match resolve_gh(&env["PATH"]) {
    Some(found) if is_same_file(&found, &wrapper_path) => Ok(()),
    Some(found) => bail!(
      "the agent shell PATH resolves gh to {}, not the agent gh wrapper at {wrapper}",
      found.display()
    ),
    None => bail!("no gh on the agent shell PATH; the agent gh wrapper is at {wrapper}"),
  }
}

/// The `BASH_ENV` file of the wrapper directory `wrapper` names, when the launch's checkout carries it.
pub fn bash_env_script(wrapper: &str) -> Option<PathBuf> {
  let script = Path::new(wrapper).parent()?.join(BASH_ENV_FILE_NAME);
  script.is_file().then_some(script)
}

/// The first executable `gh` on a PATH value, or `None` when no entry holds one.
fn resolve_gh(path: &str) -> Option<PathBuf> {
  charliebot_core::paths::executable_on_path(GH_PROGRAM, OsStr::new(path))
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
  let wrapper_dir = base.join("gh-wrapper");
  fs::create_dir_all(&wrapper_dir).expect("the stub wrapper directory creates");
  let wrapper = script_path(&wrapper_dir);
  charliebot_shell_harness::write_executable(&wrapper, "#!/bin/sh\n");
  Env::from([
    ("PATH".to_string(), format!("{}:{path}", wrapper_dir.display())),
    (WRAPPER_PATH_VAR.to_string(), wrapper.display().to_string()),
  ])
}

#[cfg(test)]
mod tests;
