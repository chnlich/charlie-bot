//! The kept read of a page, for a record that a refused run token could not write.
//!
//! A worker's `artifact check` records its finished read in the session that holds the page. A check that runs in a
//! trigger job after its worker's run has ended carries a run token that the server refuses as an ended run, so the
//! record is refused. The finished read is then kept under the page's sha256 in that session's data directory: the
//! check prints its report and exits non-zero, naming the rerun. The rerun in the woken turn finds the kept read of the
//! same page bytes, genre and trigger, and records it without a cold read. A record that lands removes the kept read.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::fields::SESSION_ID;
use charliebot_core::config::sessions_dir_in;
use charliebot_core::paths;
use charliebot_core::run_token::RUN_IDENTITY_UNKNOWN_DETAIL;
use charliebot_store::layout;
use charliebot_tasks::cold_read;
use charliebot_tasks::page_read;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The probe's outcome, the page bytes' sha256 included.
pub(super) struct ProbeResult {
  pub(super) attempts: Vec<(String, String)>,
  pub(super) backend_id: Option<String>,
  pub(super) answer: Option<String>,
  pub(super) page_sha256: String,
}

/// The name, under a session's data directory, of the directory that holds its kept reads.
const KEPT_READS_DIR: &str = "cold_read_kept";

/// A kept read. Its page is the file's name, the page's sha256, so the file holds no page field.
#[derive(Serialize, Deserialize)]
struct KeptRead {
  genre: String,
  trigger: String,
  attempts: Vec<(String, String)>,
  backend_id: String,
  answer: String,
}

/// The read to record for `artifact`: the kept read of the same page bytes, genre and trigger when one exists, else the
/// cold read that `cold` runs. A page outside every session has no record to keep, so it always reads cold.
pub(super) fn read_or_kept(
  home: &Path,
  artifact: &Path,
  genre: &str,
  trigger: &str,
  cold: impl FnOnce() -> Result<ProbeResult, CliExit>,
) -> Result<ProbeResult, CliExit> {
  let Some(session_id) = holding_session(home, artifact)? else {
    return cold();
  };
  let page_sha256 = cold_read::page_sha256(&read_page(artifact)?);
  let Some(kept) = load(&kept_path(home, &session_id, &page_sha256), genre, trigger)? else {
    return cold();
  };
  Ok(ProbeResult {
    attempts: kept.attempts,
    backend_id: Some(kept.backend_id),
    answer: Some(kept.answer),
    page_sha256,
  })
}

/// Records the finished `read` of `artifact` in the session that holds the page, through the cold-read route. A record
/// that the server refuses for an ended run keeps the read for the rerun and fails, naming the rerun. A record that
/// lands removes the kept read of the page. Any other refusal fails as the server gave it.
pub(super) fn record(
  home: &Path,
  artifact: &Path,
  genre: &str,
  trigger: &str,
  read: &ProbeResult,
) -> Result<(), CliExit> {
  record_with(home, artifact, genre, trigger, read, |payload| {
    client::post(page_read::COLD_READ_CHECK_PATH, payload, None, &[])
  })
}

/// `record` with its POST as a parameter, so a test answers as a refusing server does.
fn record_with(
  home: &Path,
  artifact: &Path,
  genre: &str,
  trigger: &str,
  read: &ProbeResult,
  post: impl FnOnce(Value) -> Result<Value, CliExit>,
) -> Result<(), CliExit> {
  let (Some(backend), Some(answer)) = (&read.backend_id, &read.answer) else {
    return Ok(());
  };
  let Some(session_id) = holding_session(home, artifact)? else {
    return Ok(());
  };
  let path = kept_path(home, &session_id, &read.page_sha256);
  let payload = json!({
    (SESSION_ID): session_id,
    "name": cold_read::PAGE,
    "backend": backend,
    "page": paths::display(artifact),
    "answer": answer,
  });
  match post(payload) {
    Ok(_) => remove(&path),
    Err(refusal) if is_ended_run_refusal(&refusal) => {
      let kept = KeptRead {
        genre: genre.to_string(),
        trigger: trigger.to_string(),
        attempts: read.attempts.clone(),
        backend_id: backend.clone(),
        answer: answer.clone(),
      };
      save(&path, &kept)?;
      Err(rerun_exit(&path))
    }
    Err(refusal) => Err(refusal),
  }
}

/// Whether the server refused the record because the run token's run has ended.
fn is_ended_run_refusal(refusal: &CliExit) -> bool {
  refusal.body["error"].as_str() == Some(RUN_IDENTITY_UNKNOWN_DETAIL)
}

/// The failure that names the rerun. It keeps the read at `path` for the woken turn's rerun of the same check.
fn rerun_exit(path: &Path) -> CliExit {
  CliExit::error(format!(
    "the record was refused because this run has ended ({RUN_IDENTITY_UNKNOWN_DETAIL}); \
     the finished read is kept at {}. Rerun the same `charliebot artifact check` in the woken turn: \
     it records the kept read with no cold read",
    paths::display(path)
  ))
}

/// The session that holds `artifact`, or `None` for a page outside every session.
fn holding_session(home: &Path, artifact: &Path) -> Result<Option<String>, CliExit> {
  page_read::owning_session(home, artifact).map_err(|error| CliExit::error(format!("{error:#}")))
}

/// The kept read's file: the page's sha256 under the holding session's data directory.
fn kept_path(home: &Path, session_id: &str, page_sha256: &str) -> PathBuf {
  layout::data_dir(&sessions_dir_in(home).join(session_id))
    .join(KEPT_READS_DIR)
    .join(format!("{page_sha256}.json"))
}

fn read_page(artifact: &Path) -> Result<Vec<u8>, CliExit> {
  fs::read(artifact)
    .map_err(|error| CliExit::error(format!("cannot read {}: {error}", paths::display(artifact))))
}

/// The kept read at `path` when its genre and trigger are the ones asked for; `None` when no file is there or the file
/// was read for another genre or trigger.
fn load(path: &Path, genre: &str, trigger: &str) -> Result<Option<KeptRead>, CliExit> {
  let text = match fs::read_to_string(path) {
    Ok(text) => text,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => {
      return Err(CliExit::error(format!(
        "cannot read the kept read {}: {error}",
        paths::display(path)
      )));
    }
  };
  let kept: KeptRead = serde_json::from_str(&text).map_err(|error| {
    CliExit::error(format!("the kept read {} is not valid: {error}", paths::display(path)))
  })?;
  Ok((kept.genre == genre && kept.trigger == trigger).then_some(kept))
}

fn save(path: &Path, kept: &KeptRead) -> Result<(), CliExit> {
  let directory = path.parent().expect("a kept read's file lies in its directory");
  fs::create_dir_all(directory).map_err(|error| {
    CliExit::error(format!("cannot create {}: {error}", paths::display(directory)))
  })?;
  let text = serde_json::to_string(kept).expect("a kept read serializes");
  fs::write(path, text).map_err(|error| {
    CliExit::error(format!("cannot save the kept read {}: {error}", paths::display(path)))
  })
}

fn remove(path: &Path) -> Result<(), CliExit> {
  match fs::remove_file(path) {
    Ok(()) => Ok(()),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
    Err(error) => {
      Err(CliExit::error(format!("cannot remove the kept read {}: {error}", paths::display(path))))
    }
  }
}

#[cfg(test)]
mod tests {
  use std::cell::Cell;

  use super::*;

  /// The page of a session `sess-1`, in a fresh home.
  fn session_page(home: &Path) -> PathBuf {
    let artifacts = sessions_dir_in(home).join("sess-1").join("artifacts");
    fs::create_dir_all(&artifacts).unwrap();
    let page = artifacts.join("plan.html");
    fs::write(&page, "<p>a plan</p>").unwrap();
    page
  }

  /// A read of the page `<p>a plan</p>`, answered by beta after one failed attempt.
  fn probe_with(answer: &str) -> ProbeResult {
    ProbeResult {
      attempts: vec![("alpha".to_string(), "RuntimeError: timed out".to_string())],
      backend_id: Some("beta".to_string()),
      answer: Some(answer.to_string()),
      page_sha256: cold_read::page_sha256(b"<p>a plan</p>"),
    }
  }

  /// The server's refusal of a run token whose run has ended, as the client returns it.
  fn ended_run_refusal() -> CliExit {
    CliExit::contract(
      json!({"error": RUN_IDENTITY_UNKNOWN_DETAIL, "code": "server_error", "effect": "none"}),
      1,
    )
  }

  #[test]
  fn a_refused_record_keeps_the_read_and_names_the_rerun() {
    let home = tempfile::tempdir().unwrap();
    let page = session_page(home.path());
    let read = probe_with("(1) a plan");

    let exit =
      record_with(home.path(), &page, "plan", "fix it", &read, |_| Err(ended_run_refusal()))
        .expect_err("the refused record fails the check");

    assert_eq!(exit.code, 1);
    let message = exit.body["error"].as_str().unwrap();
    assert!(
      message.contains("Rerun the same `charliebot artifact check` in the woken turn"),
      "{message}"
    );
    assert!(kept_path(home.path(), "sess-1", &read.page_sha256).is_file());
  }

  #[test]
  fn a_rerun_on_the_same_page_hash_records_the_kept_read_without_a_cold_read() {
    let home = tempfile::tempdir().unwrap();
    let page = session_page(home.path());
    let read = probe_with("(1) a plan");
    record_with(home.path(), &page, "plan", "fix it", &read, |_| Err(ended_run_refusal()))
      .unwrap_err();

    let rerun =
      read_or_kept(home.path(), &page, "plan", "fix it", || panic!("a rerun starts no cold read"))
        .unwrap();
    assert_eq!(rerun.answer, read.answer);
    assert_eq!(rerun.attempts, read.attempts);
    assert_eq!(rerun.page_sha256, read.page_sha256);

    let mut recorded = None;
    record_with(home.path(), &page, "plan", "fix it", &rerun, |payload| {
      recorded = Some(payload);
      Ok(json!({}))
    })
    .unwrap();
    let payload = recorded.expect("the rerun posts the record");
    assert_eq!(payload["backend"], json!("beta"));
    assert_eq!(payload["answer"], json!("(1) a plan"));
    assert!(!kept_path(home.path(), "sess-1", &read.page_sha256).exists());
  }

  #[test]
  fn a_rerun_after_the_page_changes_starts_a_new_cold_read() {
    let home = tempfile::tempdir().unwrap();
    let page = session_page(home.path());
    let read = probe_with("(1) a plan");
    record_with(home.path(), &page, "plan", "fix it", &read, |_| Err(ended_run_refusal()))
      .unwrap_err();
    fs::write(&page, "<p>a changed plan</p>").unwrap();

    let cold_reads = Cell::new(0);
    let fresh = read_or_kept(home.path(), &page, "plan", "fix it", || {
      cold_reads.set(cold_reads.get() + 1);
      Ok(probe_with("(1) a fresh read"))
    })
    .unwrap();

    assert_eq!(cold_reads.get(), 1);
    assert_eq!(fresh.answer.as_deref(), Some("(1) a fresh read"));
  }

  #[test]
  fn a_kept_read_is_reused_only_for_the_same_genre_and_trigger() {
    let home = tempfile::tempdir().unwrap();
    let page = session_page(home.path());
    let read = probe_with("(1) a plan");
    record_with(home.path(), &page, "plan", "fix it", &read, |_| Err(ended_run_refusal()))
      .unwrap_err();

    let cold_reads = Cell::new(0);
    for (genre, trigger) in [("plan", "fix the table"), ("taste", "fix it")] {
      read_or_kept(home.path(), &page, genre, trigger, || {
        cold_reads.set(cold_reads.get() + 1);
        Ok(probe_with("(1) a fresh read"))
      })
      .unwrap();
    }

    assert_eq!(cold_reads.get(), 2);
  }

  #[test]
  fn a_refusal_for_another_reason_keeps_nothing_and_fails_as_the_server_gave_it() {
    let home = tempfile::tempdir().unwrap();
    let page = session_page(home.path());
    let read = probe_with("(1) a plan");

    let exit =
      record_with(home.path(), &page, "plan", "fix it", &read, |_| Err(CliExit::error("boom")))
        .expect_err("the refused record fails the check");

    assert_eq!(exit.body["error"], json!("boom"));
    assert!(!kept_path(home.path(), "sess-1", &read.page_sha256).exists());
  }
}
