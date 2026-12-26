//! The profile home: the one reader of `CHARLIEBOT_HOME`.
//!
//! Every home fact a crate needs comes from this module: the profile home, the default home, and the explicit
//! home the terminal passes to its panes. The environment is read only in [`raw_env_value`]. The rules are pure
//! functions of the raw value, so tests pass that value in and set no environment variable.

use std::fmt::{self, Display, Formatter};
use std::path::{Path, PathBuf};

use crate::{paths, text_repr};

pub mod startup_rows;

pub const CHARLIEBOT_HOME_ENV: &str = "CHARLIEBOT_HOME";

/// The default home's directory name under the user's home, used when `CHARLIEBOT_HOME` is unset.
pub const DEFAULT_HOME_DIR_NAME: &str = ".charliebot";

/// The profile home as a message writes it: the variable's name in place of the machine-specific path.
pub const DISPLAY_HOME: &str = "$CHARLIEBOT_HOME";

/// A path under the profile home in the form [`DISPLAY_HOME`] writes. An empty `relative` is the home itself.
pub fn display_path(relative: &str) -> String {
  if relative.is_empty() { DISPLAY_HOME.to_string() } else { format!("{DISPLAY_HOME}/{relative}") }
}

/// A directory under the profile home in the form [`DISPLAY_HOME`] writes, with its trailing slash.
pub fn display_dir(relative: &str) -> String {
  format!("{}/", display_path(relative))
}

/// Claude Code's configuration directory name: the default login directory under the user's home, which
/// `CLAUDE_CONFIG_DIR` names a path in place of, and an excluded name wherever a profile backup meets one.
pub const CLAUDE_CONFIG_DIR_NAME: &str = ".claude";

/// The file in a Claude login directory that holds the login's `claudeAiOauth` tokens. The profile home's own secrets
/// file is `config::CREDENTIALS_FILENAME`.
pub const CREDENTIALS_FILE: &str = ".credentials.json";

/// The file that holds a skill's header and body, one per skill directory under a `skills` directory: the repository's,
/// the profile home's and the synced global skills'. The skill catalog and the compaction hook read it by this name.
pub const SKILL_FILE_NAME: &str = "SKILL.md";

/// The codex home's directory name under a home directory: `~/.codex` holds the rollouts and the run profiles.
pub const CODEX_HOME_DIR_NAME: &str = ".codex";

/// The environment variable that names the codex home in place of `~/.codex`.
pub const CODEX_HOME_ENV: &str = "CODEX_HOME";

/// The directory under the codex home that holds the rollout files: `sessions/YYYY/MM/DD/rollout-<time>-<thread id>.jsonl`.
pub const CODEX_SESSIONS_DIR_NAME: &str = "sessions";

/// The start of a rollout file's name, before the time and the thread id.
pub const CODEX_ROLLOUT_PREFIX: &str = "rollout-";

/// The charlie-code CLI's home directory name under a home directory, which holds its sessions.
pub const CHARLIE_CODE_HOME_DIR_NAME: &str = ".charlie-code";

/// The directory under the charlie-code home that holds one `<session id>.json` transcript per session.
pub const CHARLIE_CODE_SESSIONS_DIR_NAME: &str = "sessions";

/// The profile's opencode store directory name, under the profile home.
pub const OPENCODE_DIR_NAME: &str = "opencode";
/// The `data` directory under the OpenCode store, which OpenCode itself lays out as its `XDG_DATA_HOME`.
pub const OPENCODE_XDG_DATA_DIR_NAME: &str = "data";
/// The `state` directory under the OpenCode store, which OpenCode itself lays out as its `XDG_STATE_HOME`.
pub const OPENCODE_XDG_STATE_DIR_NAME: &str = "state";

/// The installed program releases under the user's tools directory, outside the profile home.
pub const RELEASES_HOME_RELATIVE_PATH: &str = "tools/charliebot-releases";
/// The release log directory under the profile home.
pub const RELEASE_LOGS_DIR_NAME: &str = "logs/release";
/// The server log directory under the profile home: the launcher's default `CHARLIEBOT_LOG_DIR`.
pub const SERVER_LOGS_DIR_NAME: &str = "logs/server";
/// The profile directory that holds runtime state.
pub const RUN_STATE_DIR_NAME: &str = "run";
/// The host release lock's file name under [`RUN_STATE_DIR_NAME`].
pub const RELEASE_LOCK_FILE_NAME: &str = "release.lock";
/// The Slack auto-reply file under the profile home: the operator's preferences, which the writer reads, and the
/// correction rules, which the operator's corrections append to.
pub const SLACK_AUTO_REPLY_FILE_NAME: &str = "slack_auto_reply.md";
/// The directory of published files under the profile home.
pub const PUBLISH_DIR_NAME: &str = "publish";
/// The profile directory for run records created on this host.
pub const REMOTE_RUNS_DIR_NAME: &str = "remote-runs";

/// The installed program releases under `user_home/tools/charliebot-releases`.
pub fn releases_home_dir_for(user_home: &Path) -> PathBuf {
  user_home.join(RELEASES_HOME_RELATIVE_PATH)
}

/// The release logs under the profile home.
pub fn release_logs_dir(home: &Path) -> PathBuf {
  home.join(RELEASE_LOGS_DIR_NAME)
}

/// The server logs under the profile home.
pub fn server_logs_dir(home: &Path) -> PathBuf {
  home.join(SERVER_LOGS_DIR_NAME)
}

/// The host release lock under the profile home.
pub fn release_lock_file(home: &Path) -> PathBuf {
  home.join(RUN_STATE_DIR_NAME).join(RELEASE_LOCK_FILE_NAME)
}

/// The published files under the profile home.
pub fn publish_dir(home: &Path) -> PathBuf {
  home.join(PUBLISH_DIR_NAME)
}

/// The run records created on this host under the profile home.
pub fn remote_runs_dir(home: &Path) -> PathBuf {
  home.join(REMOTE_RUNS_DIR_NAME)
}

/// The directory under the profile home that holds the immutable rule bodies, one `<sha256>.md` per body.
pub const PROMPT_BODIES_DIR_NAME: &str = "prompt_bodies";

/// The file name of the rule body that `reference` names, in [`PROMPT_BODIES_DIR_NAME`].
pub fn prompt_body_file_name(reference: &str) -> String {
  format!("{reference}.md")
}

/// A `CHARLIEBOT_HOME` value that names no usable home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeError {
  raw: String,
}

impl Display for HomeError {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    write!(
      f,
      "{CHARLIEBOT_HOME_ENV} must be an absolute path or start with '~'; got {}",
      text_repr::str_repr(&self.raw)
    )
  }
}

impl std::error::Error for HomeError {}

/// The raw `CHARLIEBOT_HOME` value, or `""` when the variable is unset.
fn raw_env_value() -> String {
  // Unset reads as "".
  std::env::var_os(CHARLIEBOT_HOME_ENV)
    .map(|value| value.to_string_lossy().into_owned())
    .unwrap_or_default()
}

/// The state directory this process belongs to.
///
/// `CHARLIEBOT_HOME` unset or blank selects [`default_charliebot_home`]. A set value must be absolute or start
/// with `~`, and resolves through `expanduser` then `realpath`. A relative value is an error, since
/// each process would resolve it against its own working directory.
pub fn charliebot_home_dir() -> Result<PathBuf, HomeError> {
  resolve_home(&raw_env_value())
}

/// The state directory used when `CHARLIEBOT_HOME` is unset: the user's home joined with
/// [`DEFAULT_HOME_DIR_NAME`], not resolved.
pub fn default_charliebot_home() -> PathBuf {
  process_home_dir().join(DEFAULT_HOME_DIR_NAME)
}

/// The user's home as this process reads it: `HOME`, or the password database's entry when `HOME` is unset.
pub fn process_home_dir() -> PathBuf {
  PathBuf::from(paths::expanduser("~"))
}

/// The codex home a Codex process resolves: `codex_home` when the caller read `CODEX_HOME` as set, else the
/// `.codex` directory under `home`. `None` when neither is given.
pub fn codex_home_dir(codex_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
  match codex_home {
    Some(dir) => Some(dir.to_path_buf()),
    None => home.map(|home| home.join(CODEX_HOME_DIR_NAME)),
  }
}

/// The profile home when `CHARLIEBOT_HOME` is set and not blank, or `None` when it is not.
///
/// This is the second read of the variable, separate from [`charliebot_home_dir`]. The terminal passes the home to
/// each new tmux pane only when a profile is set. A pane inherits the tmux server's environment rather than this
/// process's.
/// A set value that names no usable home is an error, as in [`charliebot_home_dir`].
pub fn explicit_charliebot_home() -> Result<Option<PathBuf>, HomeError> {
  explicit_home(&raw_env_value())
}

/// The home a raw `CHARLIEBOT_HOME` value names; a blank value names the default home.
pub(crate) fn resolve_home(raw: &str) -> Result<PathBuf, HomeError> {
  resolve_home_with(raw, process_home_dir)
}

/// [`resolve_home`] with the user's home read through `user_home`, which runs only when the rule needs it: a blank
/// value names the default home beneath it, and a `~` or `~/` prefix expands to it. A caller that reads the variables
/// through its own lookup passes that lookup's home.
pub fn resolve_home_with(raw: &str, user_home: impl Fn() -> PathBuf) -> Result<PathBuf, HomeError> {
  let raw = raw.trim();
  if raw.is_empty() {
    return Ok(user_home().join(DEFAULT_HOME_DIR_NAME));
  }
  if !raw.starts_with('~') && !raw.starts_with('/') {
    return Err(HomeError { raw: raw.to_string() });
  }
  Ok(paths::realpath(&expand_home_prefix(raw, &user_home)))
}

/// `raw` with a leading `~` or `~/` replaced by the user's home. `~user` and an absolute path expand as
/// `paths::expanduser` expands them.
fn expand_home_prefix(raw: &str, user_home: &impl Fn() -> PathBuf) -> PathBuf {
  match raw.strip_prefix('~') {
    Some(rest) if rest.is_empty() || rest.starts_with('/') => {
      user_home().join(rest.trim_start_matches('/'))
    }
    _ => PathBuf::from(paths::expanduser(raw)),
  }
}

/// [`resolve_home`] for the explicit-home fact: a blank value gives `None` rather than the default home.
fn explicit_home(raw: &str) -> Result<Option<PathBuf>, HomeError> {
  if raw.trim().is_empty() {
    return Ok(None);
  }
  resolve_home(raw).map(Some)
}

/// The opencode 2.0 database, `<store>/data/opencode/opencode.db`: read by the usage source.
pub fn opencode_db() -> Result<PathBuf, HomeError> {
  Ok(opencode_db_in(&charliebot_home_dir()?))
}

fn opencode_store_in(home: &Path) -> PathBuf {
  home.join(OPENCODE_DIR_NAME)
}

fn opencode_data_in(home: &Path) -> PathBuf {
  opencode_store_in(home).join(OPENCODE_XDG_DATA_DIR_NAME)
}

fn opencode_db_in(home: &Path) -> PathBuf {
  opencode_data_in(home).join("opencode").join("opencode.db")
}

/// The home's `state` directory: the writer fence's files and the files a boot leaves for the next boot.
pub const STATE_DIR_NAME: &str = "state";

/// The boot's recovery marker: the start of the last pass that reconciled the task tree, and the nodes whose pass
/// failed in it.
pub const BOOT_RECOVERY_FILE_NAME: &str = "boot_recovery.json";

/// The boot's skip proof: one row per task node the last pass skipped, with the identities its verdict was proven
/// from.
pub const BOOT_SKIP_PROOF_FILE_NAME: &str = "boot_skip_proof.json";

/// The boot's trigger index: one row per trigger file a boot proved not pending.
pub const BOOT_TRIGGER_INDEX_FILE_NAME: &str = "boot_trigger_index.json";

/// The persisted quota ledger: the cooldown of each quota bucket, keyed by its canonical bucket key.
pub const QUOTA_LEDGER_FILE_NAME: &str = "quota_ledger.json";

/// The run records a release switch's live-run scans read as ended, which its later scans do not read again.
pub const SWITCH_ENDED_RUNS_FILE_NAME: &str = "switch_ended_runs";

/// The quota panel's last reading of each account, keyed `<provider>:<label>`, so that the readings outlive a restart.
pub const QUOTA_READINGS_FILE_NAME: &str = "quota_readings.json";

/// The causes the owner was told about and that have not recovered, so one cause sends one message across sessions
/// and across a restart.
pub const MODEL_ALERTS_FILE_NAME: &str = "model_alerts.json";

/// The home's `state` directory.
pub fn state_dir(home: &Path) -> PathBuf {
  home.join(STATE_DIR_NAME)
}

/// The path of `file_name` in the home's `state` directory, relative to the home: the form a home walk reports.
pub fn state_rel_path(file_name: &str) -> String {
  format!("{STATE_DIR_NAME}/{file_name}")
}

/// The boot's recovery marker.
pub fn boot_recovery_marker_path(home: &Path) -> PathBuf {
  state_dir(home).join(BOOT_RECOVERY_FILE_NAME)
}

/// The boot's skip proof.
pub fn boot_skip_proof_path(home: &Path) -> PathBuf {
  state_dir(home).join(BOOT_SKIP_PROOF_FILE_NAME)
}

/// The boot's trigger index.
pub fn boot_trigger_index_path(home: &Path) -> PathBuf {
  state_dir(home).join(BOOT_TRIGGER_INDEX_FILE_NAME)
}

/// The ended runs a switch's scans keep.
pub fn switch_ended_runs_path(home: &Path) -> PathBuf {
  state_dir(home).join(SWITCH_ENDED_RUNS_FILE_NAME)
}

/// The persisted quota ledger.
pub fn quota_ledger_path(home: &Path) -> PathBuf {
  state_dir(home).join(QUOTA_LEDGER_FILE_NAME)
}

/// The quota panel's stored readings.
pub fn quota_readings_path(home: &Path) -> PathBuf {
  state_dir(home).join(QUOTA_READINGS_FILE_NAME)
}

/// The record of the model causes the owner was told about.
pub fn model_alerts_path(home: &Path) -> PathBuf {
  state_dir(home).join(MODEL_ALERTS_FILE_NAME)
}

/// The must-schedule record: the JSON array of must-be-scheduled handlers that a cron file named at an earlier server
/// start. A handler in it that no cron file names later is reported.
pub const CRON_HANDLERS_SEEN_FILE_NAME: &str = "cron_handlers_seen.json";

/// The must-schedule record.
pub fn cron_handlers_seen_path(home: &Path) -> PathBuf {
  state_dir(home).join(CRON_HANDLERS_SEEN_FILE_NAME)
}

/// The usage ledger of the profile home.
pub fn default_ledger_path(charliebot_home: &Path) -> PathBuf {
  charliebot_home.join("usage").join("ledger.sqlite3")
}

/// The memory store's root directory under the profile home.
pub const MEMORY_DIR_NAME: &str = "memory";

/// The memory store's directory of labeled entries, one directory per topic, under the store root.
pub const MEMORY_ENTRIES_DIR_NAME: &str = "entries";

/// The memory store's entries directory under the profile home: `<home>/memory/entries`.
pub fn memory_entries_dir(home: &Path) -> PathBuf {
  home.join(MEMORY_DIR_NAME).join(MEMORY_ENTRIES_DIR_NAME)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn host_paths_separate_the_installed_programs_from_profile_data() {
    let user_home = Path::new("/synthetic/user");
    let profile = Path::new("/synthetic/profile");

    assert_eq!(
      releases_home_dir_for(user_home),
      Path::new("/synthetic/user/tools/charliebot-releases")
    );
    assert_eq!(release_logs_dir(profile), Path::new("/synthetic/profile/logs/release"));
    assert_eq!(release_lock_file(profile), Path::new("/synthetic/profile/run/release.lock"));
    assert_eq!(publish_dir(profile), Path::new("/synthetic/profile/publish"));
    assert_eq!(remote_runs_dir(profile), Path::new("/synthetic/profile/remote-runs"));
  }

  #[test]
  fn opencode_store_paths_derive_from_the_profile() {
    let home = Path::new("/synthetic/profile");
    assert_eq!(opencode_store_in(home), PathBuf::from("/synthetic/profile/opencode"));
    assert_eq!(opencode_data_in(home), PathBuf::from("/synthetic/profile/opencode/data"));
    assert_eq!(
      opencode_db_in(home),
      PathBuf::from("/synthetic/profile/opencode/data/opencode/opencode.db")
    );
  }

  #[test]
  fn boot_state_paths_derive_from_the_profile() {
    let home = Path::new("/synthetic/profile");
    assert_eq!(state_dir(home), PathBuf::from("/synthetic/profile/state"));
    assert_eq!(
      boot_recovery_marker_path(home),
      PathBuf::from("/synthetic/profile/state/boot_recovery.json")
    );
    assert_eq!(
      boot_skip_proof_path(home),
      PathBuf::from("/synthetic/profile/state/boot_skip_proof.json")
    );
    assert_eq!(
      boot_trigger_index_path(home),
      PathBuf::from("/synthetic/profile/state/boot_trigger_index.json")
    );
    assert_eq!(
      state_rel_path(BOOT_SKIP_PROOF_FILE_NAME),
      format!("{STATE_DIR_NAME}/{BOOT_SKIP_PROOF_FILE_NAME}")
    );
  }

  #[test]
  fn a_relative_home_is_refused_with_the_message() {
    let error = resolve_home("rel/home").unwrap_err();
    assert_eq!(
      error.to_string(),
      "CHARLIEBOT_HOME must be an absolute path or start with '~'; got 'rel/home'"
    );
  }

  #[test]
  fn an_absolute_home_resolves() {
    let dir = tempfile::tempdir().unwrap();
    let home = resolve_home(dir.path().to_str().unwrap()).unwrap();
    assert_eq!(home, paths::realpath(dir.path()));
  }

  #[test]
  fn a_trailing_slash_does_not_change_the_home() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    std::fs::create_dir(&profile).unwrap();
    assert_eq!(
      resolve_home(&format!("{}/", profile.display())).unwrap(),
      paths::realpath(&profile)
    );
  }

  #[test]
  fn a_blank_home_selects_the_default_home() {
    let default = PathBuf::from(paths::expanduser("~")).join(DEFAULT_HOME_DIR_NAME);
    assert_eq!(default_charliebot_home(), default);
    assert_eq!(resolve_home("").unwrap(), default);
    assert_eq!(resolve_home("   ").unwrap(), default);
  }

  #[test]
  fn a_tilde_home_expands_under_the_user_home() {
    let expected = paths::realpath(&PathBuf::from(paths::expanduser("~/dbg")));
    assert_eq!(resolve_home("~/dbg").unwrap(), expected);
  }

  #[test]
  fn an_explicit_home_is_none_when_unset_or_blank() {
    assert_eq!(explicit_home("").unwrap(), None);
    assert_eq!(explicit_home("   ").unwrap(), None);
  }

  #[test]
  fn an_explicit_home_resolves_a_set_value_and_refuses_a_relative_one() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
      explicit_home(dir.path().to_str().unwrap()).unwrap(),
      Some(paths::realpath(dir.path()))
    );
    assert_eq!(explicit_home("rel/home").unwrap_err(), HomeError { raw: "rel/home".to_string() });
  }
}
