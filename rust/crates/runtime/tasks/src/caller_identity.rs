//! The run that a `CHARLIEBOT_RUN_TOKEN` names: its signature, its run record and its session's task.
//!
//! The landing verbs and the Git push guard both read a caller this way. A missing access key, a token that does not
//! verify, and a run or session record that is missing or unreadable are errors: a caller that cannot be identified is
//! never let through.

use std::path::Path;

use charliebot_core::config::sessions_dir_in;
use charliebot_core::credentials::load_credentials;
use charliebot_core::run_token::{self, RunTokenClaims};
use charliebot_store::layout;
use charliebot_store::metadata::{SessionStatus, TaskSpec, read_session_metadata};
use charliebot_store::run_records::{self, RunRecord};

/// The verified caller: the token's claims, the run record they name, the session's task and its archive status.
pub struct CallerIdentity {
  pub claims: RunTokenClaims,
  pub run: RunRecord,
  pub task: Option<TaskSpec>,
  pub archived: bool,
}

/// Verify `token` with the home's access key, then read the run record and session metadata it names.
pub fn verify(home: &Path, token: &str) -> anyhow::Result<CallerIdentity> {
  let key = load_credentials(home)?.require_access_key()?;
  let claims = run_token::verify_run_token(token, &key)
    .map_err(|error| anyhow::anyhow!("the run token does not verify: {error}"))?;
  let session_dir = sessions_dir_in(home).join(&claims.session_id);
  let path =
    layout::runs_dir(&session_dir).join(&claims.run_id).join(run_records::RUN_METADATA_NAME);
  let run = run_records::read_run_record_file(&path).map_err(|error| {
    anyhow::anyhow!("reading the caller run record {}: {error}", path.display())
  })?;
  let metadata_path = layout::metadata_path(&session_dir);
  let meta = read_session_metadata(&metadata_path)
    .map_err(|error| anyhow::anyhow!("{}: {error}", metadata_path.display()))?
    .ok_or_else(|| anyhow::anyhow!("{} has no session metadata", metadata_path.display()))?;
  Ok(CallerIdentity {
    claims,
    run,
    task: meta.task,
    archived: meta.status == SessionStatus::Archived,
  })
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn a_missing_run_record_and_session_metadata_are_errors() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("sessions").join("synthetic-session").join("data"))
      .unwrap();
    std::fs::write(
      home.path().join("credentials.yaml"),
      "charliebot:\n  access_key: synthetic-key\n",
    )
    .unwrap();
    let token = run_token::sign_run_token(
      &RunTokenClaims {
        session_id: "synthetic-session".to_string(),
        run_id: "synthetic-run".to_string(),
        agent: "worker".to_string(),
      },
      "synthetic-key",
    )
    .unwrap();
    let error = verify(home.path(), &token).err().expect("a missing run record fails the read");
    assert!(format!("{error:#}").contains("synthetic-run"), "{error:#}");

    let run_dir = home
      .path()
      .join("sessions")
      .join("synthetic-session")
      .join("data")
      .join("runs")
      .join("synthetic-run");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(
      run_dir.join("metadata.json"),
      json!({"id": "synthetic-run", "session_id": "synthetic-session"}).to_string(),
    )
    .unwrap();
    let error =
      verify(home.path(), &token).err().expect("a missing session metadata fails the read");
    assert!(format!("{error:#}").contains("has no session metadata"), "{error:#}");
  }

  #[test]
  fn a_token_that_does_not_verify_is_an_error() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
      home.path().join("credentials.yaml"),
      "charliebot:\n  access_key: synthetic-key\n",
    )
    .unwrap();
    let error = verify(home.path(), "not-a-token").err().expect("a malformed token fails the read");
    assert!(format!("{error:#}").contains("does not verify"), "{error:#}");
  }
}
