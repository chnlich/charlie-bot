//! The Git hooks an agent run receives: the wrappers of a repository work run, described here, and for every other run
//! the outbound check of `outbound_hooks_env`. `apply` chooses between them.
//!
//! The wrappers live under the profile home, so no repository's `.git/config` or `.git/hooks` changes. A work run's
//! child environment names their directory through `core.hooksPath` in `GIT_CONFIG_*`, which Git applies to that
//! process tree only, with precedence over the repository's own configuration. A review run, a manager turn and every
//! other run that is not a repository work run receive the outbound check instead, below the repository's own
//! configuration: their scripts compare the repository's hook path and push `refs/notes/review`, which the work-run
//! rule must not judge.
//!
//! `pre-push` runs the push decision. `pre-commit` and `commit-msg` run the commit decision, which refuses a script-run
//! task's commits, and otherwise forward to the repository's own hooks, so a work run's commits keep the repository's
//! commit-time checks (a leak scan, a message format). The landing queue's own pushes name `LAND_QUEUE_PUSH_ENV`, which
//! the push decision reads to judge a push of queue refs by the queue rule.

use std::env::VarError;
use std::fs;
use std::path::{Path, PathBuf};

use charliebot_agents::hook_commands::PUSH_GUARD_SUBCOMMAND;
use charliebot_core::fsutil;
use charliebot_core::git::{COMMIT_MSG_HOOK, PRE_COMMIT_HOOK, PRE_PUSH_HOOK};
use charliebot_core::paths;
use charliebot_core::running_release::BINARY_NAME;
use charliebot_core::shell_word;
use charliebot_services::backend::Env;
use charliebot_store::run_records::{RunKind, RunRecord};

use crate::outbound_hooks_env;

/// The wrapper's directory under the profile home.
pub const HOOKS_DIR: &str = "run/push-guard-hooks";
/// The Git variable that counts the configuration entries an environment carries.
pub const CONFIG_COUNT: &str = "GIT_CONFIG_COUNT";
/// The prefix of the Git variable that names one entry's key.
pub const CONFIG_KEY_PREFIX: &str = "GIT_CONFIG_KEY_";
/// The prefix of the Git variable that names one entry's value.
pub const CONFIG_VALUE_PREFIX: &str = "GIT_CONFIG_VALUE_";
/// The Git key that names the hook directory.
pub const HOOKS_PATH_KEY: &str = "core.hooksPath";
/// The environment variable that marks a push the landing queue makes on its own refs. `Site::push` sets it, to
/// `LAND_QUEUE_PUSH_SET`, on the git process of a push whose refs are all queue refs, and on no other push.
pub const LAND_QUEUE_PUSH_ENV: &str = "CHARLIEBOT_LAND_QUEUE_PUSH";
/// The value of `LAND_QUEUE_PUSH_ENV` that marks a landing queue push.
pub const LAND_QUEUE_PUSH_SET: &str = "1";
/// The commit hooks `push-guard --hook` forwards to the repository's own hooks: they carry no push decision.
pub const FORWARD_HOOKS: [&str; 2] = [PRE_COMMIT_HOOK, COMMIT_MSG_HOOK];
/// Every hook the wrapper directory holds: the push guard's `pre-push` and each forwarded commit hook.
const WRAPPER_HOOKS: [&str; 3] = [PRE_PUSH_HOOK, PRE_COMMIT_HOOK, COMMIT_MSG_HOOK];

/// Add to `env` the Git hooks of `run`: the wrapper's `core.hooksPath` entry for a repository work run, and the
/// outbound check for every other run. `inherited_count` is the number of `GIT_CONFIG_*` entries the child environment
/// already carries, so the wrapper's entry extends them.
pub(crate) fn apply(
  env: &mut Env,
  home: &Path,
  run: &RunRecord,
  inherited_count: usize,
) -> anyhow::Result<()> {
  if run.kind != RunKind::Work || run.repo_path.as_deref().is_none_or(str::is_empty) {
    return outbound_hooks_env::apply(env, home, &cli_path()?);
  }
  let hooks_dir = home.join(HOOKS_DIR);
  write_hooks(&hooks_dir, &cli_path()?)?;
  env.insert(CONFIG_COUNT.to_string(), (inherited_count + 1).to_string());
  env.insert(format!("{CONFIG_KEY_PREFIX}{inherited_count}"), HOOKS_PATH_KEY.to_string());
  env.insert(
    format!("{CONFIG_VALUE_PREFIX}{inherited_count}"),
    hooks_dir.to_string_lossy().into_owned(),
  );
  Ok(())
}

/// The number of `GIT_CONFIG_*` entries the agent environment carries, read from the server's process environment
/// that the agent environment is built from.
pub(crate) fn inherited_config_count() -> anyhow::Result<usize> {
  match std::env::var(CONFIG_COUNT) {
    Ok(raw) => {
      raw.parse::<usize>().map_err(|_| anyhow::anyhow!("{CONFIG_COUNT} is not a count: {raw:?}"))
    }
    Err(VarError::NotPresent) => Ok(0),
    Err(error) => Err(anyhow::anyhow!("{CONFIG_COUNT} is not valid Unicode: {error}")),
  }
}

/// The `charliebot` binary beside this process's executable: a release directory holds the server and the CLI.
fn cli_path() -> anyhow::Result<PathBuf> {
  let executable = std::env::current_exe()
    .map_err(|error| anyhow::anyhow!("reading the process executable: {error}"))?;
  let directory = executable.parent().ok_or_else(|| {
    anyhow::anyhow!("the process executable {} names no directory", executable.display())
  })?;
  Ok(directory.join(BINARY_NAME))
}

/// Write each wrapper as `<hooks_dir>/<hook>`, executable, unless it already holds this text with that mode.
pub fn write_hooks(hooks_dir: &Path, cli: &Path) -> anyhow::Result<()> {
  fs::create_dir_all(hooks_dir)
    .map_err(|error| anyhow::anyhow!("creating {}: {error}", hooks_dir.display()))?;
  for hook in WRAPPER_HOOKS {
    let path = hooks_dir.join(hook);
    let text = hook_text(hook, cli);
    if fs::read_to_string(&path).is_ok_and(|existing| existing == text)
      && paths::is_executable(&path)
    {
      continue;
    }
    fsutil::atomic_write_mode(&path, text.as_bytes(), 0o755)
      .map_err(|error| anyhow::anyhow!("writing {}: {error}", path.display()))?;
  }
  Ok(())
}

/// The wrapper's shell text for `hook`. `pre-push` passes Git's two arguments and its stdin through to the push
/// decision; a commit hook names itself so `push-guard` forwards every argument to the repository's own hook.
fn hook_text(hook: &str, cli: &Path) -> String {
  let cli = shell_word::quoted(&cli.to_string_lossy());
  if hook == PRE_PUSH_HOOK {
    format!(
      "#!/bin/sh\n\
       # The CharlieBot pre-push wrapper of a repository work run: `charliebot push-guard` decides every ref.\n\
       exec {cli} {PUSH_GUARD_SUBCOMMAND} \"$@\"\n"
    )
  } else {
    format!(
      "#!/bin/sh\n\
       # The CharlieBot {hook} wrapper of a repository work run: `charliebot push-guard --hook {hook}` forwards to \
       the repository's own hook.\n\
       exec {cli} {PUSH_GUARD_SUBCOMMAND} --hook {hook} \"$@\"\n"
    )
  }
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::PermissionsExt;

  use serde_json::json;

  use super::*;

  fn run(kind: &str, repo_path: Option<&str>) -> RunRecord {
    serde_json::from_value(json!({
      "id": "synthetic-run",
      "session_id": "synthetic-session",
      "kind": kind,
      "repo_path": repo_path,
      "branch_name": "charliebot/task-1794400000-synthetic",
    }))
    .expect("the run record parses")
  }

  #[test]
  fn a_repository_work_run_receives_the_wrappers_and_its_config_entry() {
    let home = tempfile::tempdir().unwrap();
    let mut env = Env::new();
    apply(&mut env, home.path(), &run("work", Some("/synthetic/repo")), 0).unwrap();

    let hooks_dir = home.path().join(HOOKS_DIR);
    assert_eq!(env[CONFIG_COUNT], "1");
    assert_eq!(env[&format!("{CONFIG_KEY_PREFIX}0")], HOOKS_PATH_KEY);
    assert_eq!(env[&format!("{CONFIG_VALUE_PREFIX}0")], hooks_dir.to_string_lossy());
    for hook in WRAPPER_HOOKS {
      let path = hooks_dir.join(hook);
      let metadata = fs::metadata(&path).unwrap();
      assert!(metadata.is_file(), "{hook} is missing");
      assert_eq!(metadata.permissions().mode() & 0o777, 0o755, "{hook} is not executable");
      let text = fs::read_to_string(&path).unwrap();
      assert!(text.contains("charliebot"), "{hook}: {text}");
      assert!(text.contains("\"$@\""), "{hook}: {text}");
      if hook == PRE_PUSH_HOOK {
        assert!(text.contains("push-guard \"$@\""), "{hook}: {text}");
        assert!(!text.contains("--hook"), "{hook}: {text}");
      } else {
        assert!(text.contains(&format!("push-guard --hook {hook} \"$@\"")), "{hook}: {text}");
      }
    }
  }

  #[test]
  fn every_other_run_receives_the_outbound_check_and_no_command_scope_entry() {
    let home = tempfile::tempdir().unwrap();
    let others = RunKind::ALL.into_iter().filter(|kind| *kind != RunKind::Work);
    let kinds = others.map(|kind| (kind, Some("/synthetic/repo"))).chain([(RunKind::Work, None)]);
    for (kind, repo_path) in kinds {
      let kind = serde_json::to_value(kind).unwrap();
      let mut env = Env::new();
      apply(&mut env, home.path(), &run(kind.as_str().unwrap(), repo_path), 0).unwrap();
      assert_eq!(env.keys().collect::<Vec<_>>(), [outbound_hooks_env::CONFIG_SYSTEM], "{kind}");
    }
    assert!(!home.path().join(HOOKS_DIR).exists());
  }

  #[test]
  fn an_inherited_config_count_is_extended_at_its_end() {
    let home = tempfile::tempdir().unwrap();
    let mut env = Env::new();
    apply(&mut env, home.path(), &run("work", Some("/synthetic/repo")), 2).unwrap();
    assert_eq!(env[CONFIG_COUNT], "3");
    assert_eq!(env[&format!("{CONFIG_KEY_PREFIX}2")], HOOKS_PATH_KEY);
    assert!(!env.contains_key(&format!("{CONFIG_KEY_PREFIX}0")));
  }

  #[test]
  fn the_wrapper_quotes_a_cli_path_with_a_space_and_a_quote() {
    let root = tempfile::tempdir().unwrap();
    let hooks_dir = root.path().join("hooks");
    let cli = Path::new("/synthetic/a b'c/charliebot");
    write_hooks(&hooks_dir, cli).unwrap();
    for hook in WRAPPER_HOOKS {
      let text = fs::read_to_string(hooks_dir.join(hook)).unwrap();
      assert!(text.contains("exec '/synthetic/a b'\\''c/charliebot' push-guard"), "{hook}: {text}");
    }
  }

  #[test]
  fn writing_the_wrappers_twice_keeps_the_same_files() {
    let root = tempfile::tempdir().unwrap();
    let hooks_dir = root.path().join("hooks");
    write_hooks(&hooks_dir, Path::new("/synthetic/charliebot")).unwrap();
    let names = |dir: &Path| {
      let mut names: Vec<_> =
        fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name()).collect();
      names.sort();
      names
    };
    let first = names(&hooks_dir);
    write_hooks(&hooks_dir, Path::new("/synthetic/charliebot")).unwrap();
    assert_eq!(names(&hooks_dir), first);
    assert_eq!(first.len(), WRAPPER_HOOKS.len());
  }
}
