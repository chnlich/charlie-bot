//! The per-launch Devin config that carries the guards. `--config` replaces the user's config file, so the written file
//! holds the user's settings with a `PostToolUse` secret mask and three `PreToolUse` entries added: the scan guard for the shell and file tools, the kill
//! guard for the shell tool, then the foreground cap for the shell tool. The guards run before the cap, so each reads
//! the command before the cap rewrites it.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use charliebot_core::event_types::{DEVIN_EDIT_TOOL, DEVIN_SHELL_TOOL, DEVIN_WRITE_TOOL};
use charliebot_core::hooks::{POST_TOOL_USE_HOOK_EVENT, PRE_TOOL_USE_HOOK_EVENT};
use charliebot_core::paths;
use charliebot_store::layout;
use serde_json::{Map, Value, json};

use super::hook::{
  DEVIN_SECRET_MASK_COMMAND, KILL_GUARD_COMMAND, SCAN_GUARD_COMMAND, pre_tool_use_command_entry,
  pre_tool_use_entry,
};

/// The matcher of the scan guard: the shell tool and the two file tools, each named exactly. Devin matches a matcher as a
/// regular-expression search, so the anchors keep it to these three names.
fn scan_guard_matcher() -> String {
  format!("^({DEVIN_SHELL_TOOL}|{DEVIN_WRITE_TOOL}|{DEVIN_EDIT_TOOL})$")
}

/// The user's Devin config file: `$XDG_CONFIG_HOME/devin/config.json`, or `~/.config/devin/config.json` when that is unset.
pub fn user_devin_config_path() -> io::Result<PathBuf> {
  let config_home = match std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
    Some(config_home) => PathBuf::from(config_home),
    None => {
      let home = paths::process_home().filter(|home| !home.is_empty()).ok_or_else(|| {
        io::Error::other("HOME is unset, so the Devin config file cannot be located")
      })?;
      PathBuf::from(home).join(".config")
    }
  };
  Ok(config_home.join("devin/config.json"))
}

/// The Devin session store: `$XDG_DATA_HOME/devin/cli/sessions.db`, or `~/.local/share/devin/cli/sessions.db` when that
/// is unset. Its step-boundary rows show a turn's progress; the silence rule opens it read-only.
pub fn devin_session_database() -> io::Result<PathBuf> {
  let data_home = match std::env::var_os(paths::XDG_DATA_HOME_ENV).filter(|value| !value.is_empty())
  {
    Some(data_home) => PathBuf::from(data_home),
    None => {
      let home = paths::process_home().filter(|home| !home.is_empty()).ok_or_else(|| {
        io::Error::other("HOME is unset, so the Devin session store cannot be located")
      })?;
      PathBuf::from(home).join(".local/share")
    }
  };
  Ok(devin_session_database_in(&data_home))
}

/// The Devin session store under the XDG data directory `data_home`, which a Devin login with its own `XDG_DATA_HOME`
/// writes to.
pub fn devin_session_database_in(data_home: &Path) -> PathBuf {
  data_home.join("devin/cli/sessions.db")
}

/// The Devin config path in the CharlieBot session directory that owns `run_dir`.
pub fn session_devin_config_path(run_dir: &Path) -> io::Result<PathBuf> {
  let session_dir = layout::session_dir_of_run(run_dir).ok_or_else(|| {
    io::Error::other(format!("Devin run directory {} is not under data/runs", run_dir.display()))
  })?;
  Ok(session_dir.join("devin_config.json"))
}

/// Write the per-launch config to `target`: the user config at `user_config` (an absent file is an empty config, as Devin
/// reads it) with the scan guard, the kill guard and the cap appended to its `PreToolUse` hooks, in that order, and the
/// secret mask appended to its `PostToolUse` hooks.
pub fn write_devin_config(target: &Path, user_config: &Path) -> io::Result<()> {
  let mut root = match fs::read_to_string(user_config) {
    Ok(text) => serde_json::from_str::<Value>(&text).map_err(|error| {
      io::Error::other(format!("Devin config {} is not JSON: {error}", user_config.display()))
    })?,
    Err(error) if error.kind() == ErrorKind::NotFound => Value::Object(Map::new()),
    Err(error) => return Err(error),
  };
  let config = root.as_object_mut().ok_or_else(|| {
    io::Error::other(format!("Devin config {} is not a JSON object", user_config.display()))
  })?;
  let hooks = config.entry("hooks").or_insert_with(|| json!({}));
  let hooks = hooks.as_object_mut().ok_or_else(|| {
    io::Error::other(format!(
      "the hooks of Devin config {} are not an object",
      user_config.display()
    ))
  })?;
  let post_tool_use = hooks.entry(POST_TOOL_USE_HOOK_EVENT).or_insert_with(|| json!([]));
  post_tool_use
    .as_array_mut()
    .ok_or_else(|| {
      io::Error::other(format!(
        "the {POST_TOOL_USE_HOOK_EVENT} hooks of Devin config {} are not an array",
        user_config.display()
      ))
    })?
    .push(pre_tool_use_command_entry("", DEVIN_SECRET_MASK_COMMAND));
  let pre_tool_use = hooks.entry(PRE_TOOL_USE_HOOK_EVENT).or_insert_with(|| json!([]));
  pre_tool_use
    .as_array_mut()
    .ok_or_else(|| {
      io::Error::other(format!(
        "the {PRE_TOOL_USE_HOOK_EVENT} hooks of Devin config {} are not an array",
        user_config.display()
      ))
    })?
    .extend([
      pre_tool_use_command_entry(&scan_guard_matcher(), SCAN_GUARD_COMMAND),
      pre_tool_use_command_entry(DEVIN_SHELL_TOOL, KILL_GUARD_COMMAND),
      pre_tool_use_entry(DEVIN_SHELL_TOOL),
    ]);
  let text = serde_json::to_string_pretty(&root).map_err(io::Error::other)? + "\n";
  fs::write(target, text)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn mask_entry() -> Value {
    pre_tool_use_command_entry("", "charliebot secret-mask --devin")
  }

  fn scan_guard_entry() -> Value {
    pre_tool_use_command_entry("^(exec|write|edit)$", "charliebot scan-guard")
  }

  fn kill_guard_entry() -> Value {
    pre_tool_use_command_entry("exec", "charliebot kill-guard")
  }

  #[test]
  fn an_absent_user_config_becomes_a_config_with_the_guards_then_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("devin_config.json");
    write_devin_config(&target, &dir.path().join("missing/config.json")).unwrap();
    let written: Value = serde_json::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
    assert_eq!(
      written,
      json!({
        "hooks": {
          "PostToolUse": [mask_entry()],
          "PreToolUse": [scan_guard_entry(), kill_guard_entry(), pre_tool_use_entry("exec")]
        }
      })
    );
  }

  #[test]
  fn the_user_settings_and_their_hooks_are_kept_around_the_three_entries() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("config.json");
    let existing = json!({"model": "m", "hooks": {"PreToolUse": [{"matcher": "read", "hooks": []}], "Stop": []}});
    fs::write(&user, existing.to_string()).unwrap();
    let target = dir.path().join("devin_config.json");
    write_devin_config(&target, &user).unwrap();
    let written: Value = serde_json::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
    assert_eq!(written["model"], json!("m"));
    assert_eq!(written["hooks"]["Stop"], json!([]));
    assert_eq!(written["hooks"]["PostToolUse"], json!([mask_entry()]));
    assert_eq!(
      written["hooks"]["PreToolUse"],
      json!([
        {"matcher": "read", "hooks": []},
        scan_guard_entry(),
        kill_guard_entry(),
        pre_tool_use_entry("exec")
      ])
    );
  }

  #[test]
  fn a_user_config_that_is_not_json_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("config.json");
    fs::write(&user, "not json").unwrap();
    let error = write_devin_config(&dir.path().join("out.json"), &user).unwrap_err();
    assert!(error.to_string().contains("is not JSON"));
  }

  #[test]
  fn the_per_launch_config_lives_in_its_session_directory() {
    let run_dir = Path::new("/profile/sessions/session-1/data/runs/run-1");
    assert_eq!(
      session_devin_config_path(run_dir).unwrap(),
      Path::new("/profile/sessions/session-1/devin_config.json")
    );
  }

  #[test]
  fn a_run_directory_outside_the_session_store_has_no_config_path() {
    let error = session_devin_config_path(Path::new("/tmp/charliebot-run-1")).unwrap_err();
    assert!(error.to_string().contains("not under data/runs"));
  }
}
