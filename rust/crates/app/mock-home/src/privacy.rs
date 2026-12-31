//! The privacy checks of a generated home, which run as tests. No file of a version 19 home carries a value of the host
//! that generated it: its login name, its host name or its home path. The scan reads every file of the home, so the
//! files that version 19 carries over from earlier versions count with the files it adds. Its Claude credential holds
//! only synthetic values, and no token of a real credential file on this host appears in any file of the home. A version
//! 20 home names its output path in one chat log (`card_target`), and the same checks hold for every other value.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use charliebot_core::claude_credentials::{ACCESS_TOKEN_KEY, OAUTH_KEY, REFRESH_TOKEN_KEY};
use charliebot_core::home::{CLAUDE_CONFIG_DIR_NAME, CREDENTIALS_FILE};
use nix::unistd::User;
use serde_json::Value;
use walkdir::WalkDir;

/// The values of the generating host that a file must not carry, each with its kind: the login name, the home path, the
/// host name, and the session id in the environment. A value the host does not hold is left out.
pub(crate) fn generating_host_values() -> Result<Vec<(&'static str, String)>> {
  let login = User::from_uid(nix::unistd::getuid())?
    .ok_or_else(|| anyhow!("the generating host has no login name for this user"))?;
  let host = charliebot_core::hostname::os_name()?.to_string_lossy().into_owned();
  let home = std::env::var("HOME")?;
  let mut values = vec![("user name", login.name), ("home path", home), ("host name", host)];
  if let Ok(session) = std::env::var("CHARLIEBOT_SESSION_ID") {
    values.push(("session id", session));
  }
  Ok(values)
}

/// The kind of the first of `values` that `text` carries, or `None` when it carries none.
pub(crate) fn leaked(text: &str, values: &[(&'static str, String)]) -> Option<&'static str> {
  values.iter().find(|(_, value)| text.contains(value.as_str())).map(|(kind, _)| *kind)
}

/// Every file under `home` that carries one of `values`, as `path: kind` lines. The walk reads each regular file whole,
/// so a file of any kind counts.
pub(crate) fn leaks_in_home(home: &Path, values: &[(&'static str, String)]) -> Result<Vec<String>> {
  let mut leaks = Vec::new();
  for entry in WalkDir::new(home) {
    let entry = entry?;
    if !entry.file_type().is_file() {
      continue;
    }
    let text = String::from_utf8_lossy(&fs::read(entry.path())?).into_owned();
    if let Some(kind) = leaked(&text, values) {
      leaks.push(format!("{}: {kind}", entry.path().display()));
    }
  }
  Ok(leaks)
}

/// The token values of the real Claude credential files on this host: the default login directory's file under `HOME`,
/// and the one under `CLAUDE_CONFIG_DIR` when that is set. A host with no such file contributes none.
pub(crate) fn real_credential_tokens() -> Result<Vec<(&'static str, String)>> {
  let mut dirs = vec![PathBuf::from(std::env::var("HOME")?).join(CLAUDE_CONFIG_DIR_NAME)];
  if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR") {
    dirs.push(PathBuf::from(dir));
  }
  let mut tokens = Vec::new();
  for dir in dirs {
    let path = dir.join(CREDENTIALS_FILE);
    if !path.exists() {
      continue;
    }
    let data: Value = serde_json::from_str(&fs::read_to_string(&path)?)?;
    for key in [ACCESS_TOKEN_KEY, REFRESH_TOKEN_KEY] {
      if let Some(token) = data[OAUTH_KEY][key].as_str().filter(|token| !token.is_empty()) {
        tokens.push(("real credential token", token.to_string()));
      }
    }
  }
  Ok(tokens)
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::*;
  use charliebot_store::layout;

  use crate::claude_credential;
  use crate::generate::generate;
  use crate::manifest::Manifest;
  use crate::{DataVersion, Language, Shape};

  /// The count and seed of the homes these tests generate: the serve-task-tree shape at the size its token-usage test
  /// uses.
  const SESSIONS: usize = 43;
  const SEED: u64 = 6;

  #[test]
  fn the_host_check_names_each_generating_host_value_a_page_carries() {
    let values = vec![
      ("user name", "pilot".to_string()),
      ("home path", "/srv/depot-home".to_string()),
      ("host name", "bench-07".to_string()),
      ("session id", "0f3a9c21-4d2e".to_string()),
    ];
    assert_eq!(leaked("<p>a plain page</p>", &values), None);
    assert_eq!(leaked("<p>run by pilot</p>", &values), Some("user name"));
    assert_eq!(leaked("<p>under /srv/depot-home</p>", &values), Some("home path"));
    assert_eq!(leaked("<p>on bench-07</p>", &values), Some("host name"));
    assert_eq!(leaked("<p>session 0f3a9c21-4d2e</p>", &values), Some("session id"));
  }

  /// No file of a version 19 home carries a value of the generating host, or the path it was written to. The scan
  /// covers every file, so the files that version 19 carries over from version 18 are checked too.
  #[test]
  #[ignore = "integration"]
  fn version_19_files_carry_no_value_of_the_generating_host() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    generate(&home, SESSIONS, SEED, Shape::ServeTaskTree, Language::Mixed, DataVersion::V19)
      .unwrap();
    let mut values = generating_host_values().unwrap();
    values.push(("output path", fs::canonicalize(&home).unwrap().display().to_string()));
    let leaks = leaks_in_home(&home, &values).unwrap();
    assert!(leaks.is_empty(), "a file of the home carries a value of this host: {leaks:#?}");
  }

  /// The version 19 credential holds only synthetic tokens, and no token of a real credential file on this host or the
  /// `sk-ant-` key prefix appears in any file of the home.
  #[test]
  #[ignore = "integration"]
  fn version_19_credential_holds_only_synthetic_values() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    generate(&home, SESSIONS, SEED, Shape::ServeTaskTree, Language::Mixed, DataVersion::V19)
      .unwrap();
    let credential = claude_credential::credential_path();
    let text = fs::read_to_string(home.join(credential)).unwrap();
    let data: Value = serde_json::from_str(&text).unwrap();
    for key in [ACCESS_TOKEN_KEY, REFRESH_TOKEN_KEY] {
      let token = data[OAUTH_KEY][key].as_str().unwrap();
      assert!(token.starts_with("synthetic-"), "the credential's {key} is not synthetic");
    }
    let mut values = real_credential_tokens().unwrap();
    values.push(("API key prefix", "sk-ant-".to_string()));
    let leaks = leaks_in_home(&home, &values).unwrap();
    assert!(leaks.is_empty(), "a file of the home carries a real credential value: {leaks:#?}");
  }

  /// A version 20 home carries the path it was written to in one file, the card target's chat log, whose links must name
  /// real files. Every other file carries no value of the generating host, and no file carries a real credential.
  #[test]
  #[ignore = "integration"]
  fn version_20_names_its_output_path_in_the_card_target_log_only() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    generate(&home, SESSIONS, SEED, Shape::ServeTaskTree, Language::Mixed, DataVersion::V20)
      .unwrap();
    let target = Manifest::read(&home).unwrap().sessions.pop().unwrap().id;
    let target_log = layout::chat_events_path(&home.join(target));
    let output = vec![("output path", fs::canonicalize(&home).unwrap().display().to_string())];
    assert_eq!(
      leaks_in_home(&home, &output).unwrap(),
      [format!("{}: output path", target_log.display())]
    );
    let mut values = generating_host_values().unwrap();
    values.extend(real_credential_tokens().unwrap());
    values.push(("API key prefix", "sk-ant-".to_string()));
    let leaks = leaks_in_home(&home, &values).unwrap();
    assert!(leaks.is_empty(), "a file of the home carries a value of this host: {leaks:#?}");
  }

  /// A version 18 home still names its output path in its files, as every version before 19 does. Its bytes therefore
  /// hold only at that path.
  #[test]
  #[ignore = "integration"]
  fn version_18_keeps_naming_its_output_path() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    generate(&home, SESSIONS, SEED, Shape::ServeTaskTree, Language::Mixed, DataVersion::V18)
      .unwrap();
    let values = vec![("output path", fs::canonicalize(&home).unwrap().display().to_string())];
    assert!(!leaks_in_home(&home, &values).unwrap().is_empty());
  }
}
