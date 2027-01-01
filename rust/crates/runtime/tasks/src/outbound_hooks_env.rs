//! The outbound check of every agent run that is not a repository work run: manager turns, review runs, work runs
//! without a repository and the other run kinds.
//!
//! The run's environment names a system-level Git configuration in `GIT_CONFIG_SYSTEM`. It includes the host's own
//! system configuration and sets `core.hooksPath` to a directory under the profile home. System level is the lowest
//! precedence, so a repository that names its own hook path keeps it, the user's global configuration applies, and no
//! file of either is written.
//!
//! Git reads no `.git/hooks` while `core.hooksPath` is set, so the directory holds a stand-in for each hook Git looks
//! up there, which runs the repository's own. `pre-push` runs `charliebot push-guard`, which makes the
//! check first. `push-to-checkout` must also handle Git's default checkout update.

use std::env::VarError;
use std::fs;
use std::path::Path;

use charliebot_agents::hook_commands::PUSH_GUARD_SUBCOMMAND;
use charliebot_core::fsutil;
use charliebot_core::git::{COMMIT_MSG_HOOK, PRE_COMMIT_HOOK, PRE_PUSH_HOOK};
use charliebot_core::paths;
use charliebot_core::shell_word;
use charliebot_services::backend::Env;

/// The hook directory under the profile home.
pub const HOOKS_DIR: &str = "run/outbound-hooks";
/// The system-level configuration file, in `HOOKS_DIR`.
const CONFIG_FILE: &str = "gitconfig";
/// The Git variable that names the system-level configuration file.
pub const CONFIG_SYSTEM: &str = "GIT_CONFIG_SYSTEM";
/// The system-level configuration of a Git whose environment names none.
const HOST_SYSTEM_CONFIG: &str = "/etc/gitconfig";
/// Every hook Git runs from the hook directory, apart from `pre-push`.
const STAND_IN_HOOKS: [&str; 26] = [
  "applypatch-msg",
  "pre-applypatch",
  "post-applypatch",
  PRE_COMMIT_HOOK,
  "pre-merge-commit",
  "prepare-commit-msg",
  COMMIT_MSG_HOOK,
  "post-commit",
  "pre-rebase",
  "post-checkout",
  "post-merge",
  "pre-receive",
  "update",
  "proc-receive",
  "post-receive",
  "post-update",
  "reference-transaction",
  "pre-auto-gc",
  "post-rewrite",
  "sendemail-validate",
  "push-to-checkout",
  "p4-pre-submit",
  "p4-changelist",
  "p4-prepare-changelist",
  "p4-post-changelist",
  "post-index-change",
];

/// Write the hooks and their configuration under `home`, and name the configuration in `env`.
pub fn apply(env: &mut Env, home: &Path, cli: &Path) -> anyhow::Result<()> {
  let hooks_dir = home.join(HOOKS_DIR);
  let config = hooks_dir.join(CONFIG_FILE);
  let inherited = match std::env::var(CONFIG_SYSTEM) {
    // A server that a run started inherits this file, which must not include itself.
    Ok(path) if Path::new(&path) != config => path,
    Ok(_) | Err(VarError::NotPresent) => HOST_SYSTEM_CONFIG.to_string(),
    Err(error) => anyhow::bail!("{CONFIG_SYSTEM} is not valid Unicode: {error}"),
  };
  write(&hooks_dir, home, cli, &inherited)?;
  env.insert(CONFIG_SYSTEM.to_string(), config.to_string_lossy().into_owned());
  Ok(())
}

fn write(hooks_dir: &Path, home: &Path, cli: &Path, inherited: &str) -> anyhow::Result<()> {
  fs::create_dir_all(hooks_dir)
    .map_err(|error| anyhow::anyhow!("creating {}: {error}", hooks_dir.display()))?;
  for hook in STAND_IN_HOOKS {
    write_if_changed(&hooks_dir.join(hook), &stand_in_text(hook), 0o755)?;
  }
  write_if_changed(&hooks_dir.join(PRE_PUSH_HOOK), &pre_push_text(home, cli), 0o755)?;
  let text = format!(
    "[include]\n\tpath = {}\n[core]\n\thooksPath = {}\n",
    config_quoted(inherited),
    config_quoted(&hooks_dir.to_string_lossy())
  );
  write_if_changed(&hooks_dir.join(CONFIG_FILE), &text, 0o644)
}

/// Replace `path` in one step unless it already holds `text` with `mode`'s executable bit, so a live run never reads
/// a partial file.
fn write_if_changed(path: &Path, text: &str, mode: u32) -> anyhow::Result<()> {
  if fs::read_to_string(path).is_ok_and(|existing| existing == text)
    && paths::is_executable(path) == (mode & 0o111 != 0)
  {
    return Ok(());
  }
  fsutil::atomic_write_mode(path, text.as_bytes(), mode)
    .map_err(|error| anyhow::anyhow!("writing {}: {error}", path.display()))
}

/// A quoted value of a Git configuration file.
fn config_quoted(value: &str) -> String {
  format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn pre_push_text(home: &Path, cli: &Path) -> String {
  let cli = shell_word::quoted(&cli.to_string_lossy());
  let home = shell_word::quoted(&home.to_string_lossy());
  format!(
    "#!/bin/sh\n\
     # The outbound check of a CharlieBot run, then the repository's own pre-push hook.\n\
     exec {cli} {PUSH_GUARD_SUBCOMMAND} {home} \"$@\"\n"
  )
}

fn stand_in_text(hook: &str) -> String {
  // Git skips its built-in updateInstead handling whenever push-to-checkout exists. Follow
  // Git's push-to-checkout.sample when the receiving repository supplies no override.
  let fallback = if hook == "push-to-checkout" {
    r#"set -e
git update-index -q --ignore-submodules --refresh
git diff-files --quiet --ignore-submodules --
head=$(git rev-parse --verify -q HEAD || git hash-object -t tree --stdin </dev/null)
git diff-index --quiet --cached --ignore-submodules "$head" --
exec git read-tree -u -m "$1"
"#
  } else {
    ""
  };
  format!(
    "#!/bin/sh\n\
     # Stands in for the repository's own {hook} hook in a CharlieBot run.\n\
     common=$(git rev-parse --git-common-dir) || exit 1\n\
     [ ! -x \"$common/hooks/{hook}\" ] || exec \"$common/hooks/{hook}\" \"$@\"\n{fallback}"
  )
}
