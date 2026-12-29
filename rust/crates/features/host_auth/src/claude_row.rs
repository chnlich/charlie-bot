//! The row of one `accounts.claude` login. Its credentials file alone states it, and reading it runs no process.

use std::path::Path;

use charliebot_core::claude_credentials::{self, ClaudeCredentialState};
use time::OffsetDateTime;

use crate::attention::{Finding, RowState};

/// The state and detail of the row of the login in `config_dir`, and when that login ends.
pub(crate) fn state(
  config_dir: &Path,
  now: OffsetDateTime,
) -> (RowState, String, Option<OffsetDateTime>) {
  let login = match claude_credentials::read_login(config_dir, now) {
    Ok(login) => login,
    Err(error) => return (RowState::Broken, error.to_string(), None),
  };
  let (state, detail) = match login.state {
    ClaudeCredentialState::Present => (RowState::Ok, ""),
    ClaudeCredentialState::Absent => (RowState::NeedsUser, "Claude credentials are absent."),
    ClaudeCredentialState::Expired => (RowState::NeedsUser, "Claude credentials have expired."),
  };
  (state, detail.to_string(), login.ends_at)
}

/// What a check of the row finds.
pub(crate) fn check(config_dir: &Path, now: OffsetDateTime) -> Finding {
  match state(config_dir, now).0 {
    RowState::Ok => Finding::Check { exit: Some(0) },
    RowState::Broken => Finding::CannotRun,
    _ => Finding::Check { exit: Some(1) },
  }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use charliebot_core::config::{CONFIG_FILENAME, ConfigSchema, load_config};
  use charliebot_core::home::CREDENTIALS_FILE;
  use serde_json::json;

  use super::*;
  use crate::config::BrowserLoginConfig;
  use crate::rows::{check_row, rows};
  use crate::timestamps;

  fn configured_claude_login(config_dir: &Path) -> BrowserLoginConfig {
    let home = tempfile::tempdir().expect("the profile home is created");
    let config_yaml = format!(
      "accounts:\n  claude:\n    - label: main\n      config_dir: {:?}\n",
      config_dir.display().to_string()
    );
    fs::write(home.path().join(CONFIG_FILENAME), config_yaml).expect("the config writes");
    let schema =
      ConfigSchema { sections: vec![crate::config::section()], ..ConfigSchema::default() };
    let cfg = load_config(home.path(), &schema).expect("the Claude account config loads");
    crate::config::browser_logins(&cfg)
      .expect("the Claude account produces a browser login")
      .remove(0)
  }

  #[tokio::test]
  async fn a_claude_account_row_tracks_absent_valid_and_expired_credentials() {
    let config_dir = tempfile::tempdir().expect("the Claude config directory is created");
    let login = configured_claude_login(config_dir.path());
    let now = timestamps::parse("2026-12-17T18:10:00+00:00").expect("the timestamp parses");
    let state = crate::state_file::empty_state();

    let missing = rows(&state, None, std::slice::from_ref(&login), &[], now)
      .expect("the missing credential state builds")
      .remove(0);
    assert_eq!(missing["id"], json!("login:claude-main"));
    assert_eq!(missing["state"], json!("needs_user"));
    assert!(missing["start_url"].as_str().is_some_and(|url| url.contains("claude-main")));

    let credentials = config_dir.path().join(CREDENTIALS_FILE);
    let future_expiry = (now.unix_timestamp() + 3600) * 1000;
    fs::write(
      &credentials,
      format!(r#"{{"claudeAiOauth":{{"accessToken":"synthetic","expiresAt":{future_expiry}}}}}"#),
    )
    .expect("the valid credential file writes");
    let signed_in = rows(&state, None, std::slice::from_ref(&login), &[], now)
      .expect("the signed-in row builds")
      .remove(0);
    assert_eq!(signed_in["state"], json!("ok"));

    let expired_expiry = (now.unix_timestamp() - 1) * 1000;
    fs::write(
      &credentials,
      format!(r#"{{"claudeAiOauth":{{"accessToken":"synthetic","expiresAt":{expired_expiry}}}}}"#),
    )
    .expect("the expired credential file writes");
    let before = fs::read(&credentials).expect("the file reads");
    let expired = rows(&state, None, std::slice::from_ref(&login), &[], now)
      .expect("the expired row builds")
      .remove(0);
    assert_eq!(expired["state"], json!("needs_user"));

    // A check of the row, link probe included, starts no process and leaves the file as it was.
    let dir = tempfile::tempdir().expect("a temporary home");
    let answer = check_row(
      &dir.path().join("state.json"),
      &dir.path().join("ssh_config"),
      &[login],
      &[],
      "login:claude-main",
      true,
      |_alias| std::future::ready(Ok((0, String::new()))),
    )
    .await
    .expect("the check reads the file");
    assert_eq!(answer.map(|(state, _)| state), Some(RowState::NeedsUser));
    assert_eq!(fs::read(&credentials).expect("the file reads"), before);
  }

  #[test]
  fn a_claude_row_states_an_expired_login_by_whether_it_can_renew() {
    let config_dir = tempfile::tempdir().expect("the Claude config directory is created");
    let login = configured_claude_login(config_dir.path());
    let now = timestamps::parse("2026-12-17T18:10:00+00:00").expect("the timestamp parses");
    let state = crate::state_file::empty_state();
    let credentials = config_dir.path().join(CREDENTIALS_FILE);
    let live_ms = (now.unix_timestamp() + 3600) * 1000;
    let past_ms = (now.unix_timestamp() - 3600) * 1000;
    let oauth = |access_expiry: i64, refresh: &str| {
      format!(
        r#"{{"claudeAiOauth":{{"accessToken":"synthetic","expiresAt":{access_expiry}{refresh}}}}}"#
      )
    };
    let live_refresh = format!(r#","refreshToken":"synthetic","refreshTokenExpiresAt":{live_ms}"#);
    let no_expiry_refresh = r#","refreshToken":"synthetic""#;
    let expired_refresh =
      format!(r#","refreshToken":"synthetic","refreshTokenExpiresAt":{past_ms}"#);
    let cases: Vec<(&str, Option<String>, &str)> = vec![
      ("an absent file", None, "needs_user"),
      ("a valid access token", Some(oauth(live_ms, "")), "ok"),
      (
        "an expired access token with a live refresh token",
        Some(oauth(past_ms, &live_refresh)),
        "ok",
      ),
      (
        "an expired access token whose refresh token states no expiry",
        Some(oauth(past_ms, no_expiry_refresh)),
        "ok",
      ),
      (
        "an expired access token with an expired refresh token",
        Some(oauth(past_ms, &expired_refresh)),
        "needs_user",
      ),
      ("an expired access token with no refresh token", Some(oauth(past_ms, "")), "needs_user"),
      ("a malformed file", Some("{\"claudeAiOauth\":".to_string()), "broken"),
    ];
    for (name, contents, expected) in cases {
      match contents {
        Some(contents) => fs::write(&credentials, contents).expect("the credential file writes"),
        None => {
          let _ = fs::remove_file(&credentials);
        }
      }
      let row = rows(&state, None, std::slice::from_ref(&login), &[], now)
        .expect("the row builds")
        .remove(0);
      assert_eq!(row["state"], json!(expected), "{name}");
    }
  }

  #[test]
  fn a_claude_row_ends_when_its_file_says_and_is_soon_under_three_days() {
    let config_dir = tempfile::tempdir().expect("the Claude config directory is created");
    let login = configured_claude_login(config_dir.path());
    let now = timestamps::parse("2026-12-17T18:10:00+00:00").expect("the timestamp parses");
    let state = crate::state_file::empty_state();
    let credentials = config_dir.path().join(CREDENTIALS_FILE);
    let at = |hours: i64| now.unix_timestamp() + hours * 3600;
    let row_of = |fields: String| {
      let contents = format!(r#"{{"claudeAiOauth":{{"accessToken":"synthetic",{fields}}}}}"#);
      fs::write(&credentials, contents).expect("the credential file writes");
      rows(&state, None, std::slice::from_ref(&login), &[], now).expect("the row builds").remove(0)
    };
    let access = |hours: i64| format!(r#""expiresAt":{}"#, at(hours) * 1000);
    let refresh = |hours: i64| {
      format!(
        r#"{},"refreshToken":"synthetic","refreshTokenExpiresAt":{}"#,
        access(1),
        at(hours) * 1000
      )
    };
    let cases = [
      ("a refresh token with 2 d 23 h left", refresh(71), Some(71), true),
      ("a refresh token with 3 d 1 h left", refresh(73), Some(73), false),
      ("no refresh token", access(8), Some(8), true),
      ("an ended login", access(-1), Some(-1), false),
      (
        "a refresh token that states no end",
        format!(r#"{},"refreshToken":"synthetic""#, access(8)),
        None,
        false,
      ),
    ];
    for (name, fields, ends_in, soon) in cases {
      let row = row_of(fields);
      assert_eq!(row["expires_unix"], json!(ends_in.map(at)), "{name}");
      assert_eq!(row["expiry_soon"], json!(soon), "{name}");
      let state = if ends_in == Some(-1) { "needs_user" } else { "ok" };
      assert_eq!(row["state"], json!(state), "{name}");
    }
  }

  #[test]
  fn an_unreadable_claude_credential_breaks_only_its_own_row() {
    let config_dir = tempfile::tempdir().expect("the Claude config directory is created");
    let login = configured_claude_login(config_dir.path());
    let other: BrowserLoginConfig = serde_json::from_value(json!({
      "name": "plain-login",
      "label": "Plain login",
      "login_command": ["/bin/true"],
      "approval_url_pattern": "https://device\\.example\\S*",
      "readback_command": ["/bin/true"],
    }))
    .expect("the login config parses");
    fs::write(config_dir.path().join(CREDENTIALS_FILE), "{\"claudeAiOauth\":")
      .expect("the malformed credential file writes");
    let state = crate::state_file::empty_state();
    let now = timestamps::parse("2026-12-17T18:10:00+00:00").expect("the timestamp parses");

    let table = rows(&state, None, &[login, other], &[], now)
      .expect("one malformed credential file does not fail the table");
    assert_eq!(table.len(), 2);
    let claude_row = table
      .iter()
      .find(|row| row["id"] == json!("login:claude-main"))
      .expect("the Claude row renders");
    assert_eq!(claude_row["state"], json!("broken"));
    assert!(
      claude_row["detail"].as_str().expect("the detail is text").contains("not valid JSON"),
      "the row shows the read error"
    );
    assert!(
      claude_row["next"].as_str().expect("the next step is text").contains(".credentials.json"),
      "the next step names the Claude credential file"
    );
    assert!(
      table.iter().any(|row| row["id"] == json!("login:plain-login")),
      "every other row renders"
    );
  }
}
