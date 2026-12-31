//! The synthetic Claude credential that a version 19 home holds at its root, in the default Claude login directory's
//! credentials file. The quota panel reads the access token and the refresh token from `claudeAiOauth` and asks the
//! usage endpoint for a reading, so the Claude row of the panel has an account to show.
//!
//! Every value is synthetic. The tokens carry a `synthetic-` prefix, so no value reads as a real token, and the expiry
//! lies past the year 2100. The path is relative to the home root, which the manifest declares (`declared_files`).

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use charliebot_core::claude_credentials::{
  ACCESS_TOKEN_KEY, EXPIRES_AT_KEY, OAUTH_KEY, REFRESH_TOKEN_KEY,
};
use charliebot_core::home::{CLAUDE_CONFIG_DIR_NAME, CREDENTIALS_FILE};
use serde_json::json;

/// The credential's path under the home root: the login directory's credentials file, which the panel reads in the
/// login directory it resolves.
pub(crate) fn credential_path() -> String {
  format!("{CLAUDE_CONFIG_DIR_NAME}/{CREDENTIALS_FILE}")
}

/// The credential's bytes: one `claudeAiOauth` object with synthetic tokens and an expiry in milliseconds.
pub(crate) fn credential_text() -> String {
  let credential = json!({
    (OAUTH_KEY): {
      (ACCESS_TOKEN_KEY): "synthetic-access-token-v19",
      (REFRESH_TOKEN_KEY): "synthetic-refresh-token-v19",
      (EXPIRES_AT_KEY): 4_102_444_800_000_i64
    }
  });
  format!("{credential}\n")
}

/// Writes the credential into `home` at `credential_path()`, creating the login directory beside it.
pub(crate) fn write(home: &Path) -> Result<()> {
  let path = home.join(credential_path());
  let dir = path.parent().context("the credential path names a directory")?;
  fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
  fs::write(&path, credential_text()).with_context(|| format!("cannot write {}", path.display()))
}
