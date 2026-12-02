//! Parsing and checking the outputs declared by a task spec.

use std::path::Path;

use anyhow::{Context, bail};
use tokio::process::Command;

use charliebot_store::Store;
use charliebot_store::metadata::{SessionMetadata, TaskSpec};
use charliebot_store::run_records::{RUN_EVENTS_NAME, RunRecord};
use charliebot_store::StoreResult;

use crate::completion::{CompletionEvidence, SequenceCloseOutcome};

const FORMAT: &str = "task spec requires ## Expected Outputs with one '- <path or glob>' or '- ref:refs/<full git ref>' per line, or only '- (none)'";

/// Parse the declared outputs. A missing section is returned separately for tasks already in flight.
pub fn parse(spec: &str) -> anyhow::Result<Option<Vec<String>>> {
  if spec.lines().filter(|line| line.trim_end() == "## Expected Outputs").count() > 1 {
    bail!(FORMAT);
  }
  let mut lines = spec.lines();
  if !lines.any(|line| line.trim_end() == "## Expected Outputs") {
    return Ok(None);
  }
  let mut entries = Vec::new();
  for line in lines.take_while(|line| !line.starts_with("## ")) {
    let line = line.trim();
    if line.is_empty() {
      continue;
    }
    let Some(entry) = line.strip_prefix("- ").map(str::trim).filter(|entry| !entry.is_empty()) else {
      bail!(FORMAT);
    };
    if let Some(reference) = entry.strip_prefix("ref:") {
      if !reference.starts_with("refs/")
        || !std::process::Command::new("git").args(["check-ref-format", reference]).status()?.success()
      {
        bail!(FORMAT);
      }
    } else if entry != "(none)" {
      glob::Pattern::new(entry).with_context(|| format!("invalid expected output glob {entry}"))?;
    }
    entries.push(entry.to_string());
  }
  if entries.is_empty() || (entries.len() > 1 && entries.iter().any(|entry| entry == "(none)")) {
    bail!(FORMAT);
  }
  if entries == ["(none)"] {
    entries.clear();
  }
  Ok(Some(entries))
}

/// Require a valid declaration when admitting a new task.
pub fn validate(spec: &str, repo: Option<&str>) -> anyhow::Result<()> {
  let entries = parse(spec)?.context(FORMAT)?;
  if repo.is_none() && entries.iter().any(|entry| entry.starts_with("ref:")) {
    bail!("expected git references require --repo");
  }
  Ok(())
}

/// Check each output against the run directory and, for references, the fetched task repository.
pub async fn missing(entries: &[String], run_dir: &Path, repo: Option<&Path>) -> anyhow::Result<Vec<String>> {
  if entries.iter().any(|entry| entry.starts_with("ref:")) {
    let repo = repo.context("expected git references require a task repository")?;
    let fetch = Command::new("git").arg("-C").arg(repo).args(["fetch", "--prune", "--tags", "origin"]).output().await?;
    if !fetch.status.success() {
      bail!("git fetch failed: {}", String::from_utf8_lossy(&fetch.stderr));
    }
  }
  let mut missing = Vec::new();
  for entry in entries {
    if let Some(reference) = entry.strip_prefix("ref:") {
      let output = Command::new("git")
        .arg("-C")
        .arg(repo.expect("reference repository was checked"))
        .args(["show-ref", "--verify", "--quiet", reference])
        .status()
        .await?;
      match output.code() {
        Some(0) => {}
        Some(1) => missing.push(entry.clone()),
        _ => bail!("git show-ref failed for {reference}: {output}"),
      }
    } else {
      let pattern = if Path::new(entry).is_absolute() {
        entry.clone()
      } else {
        format!("{}/{}", glob::Pattern::escape(run_dir.to_str().context("run path is not UTF-8")?), entry)
      };
      let mut found = false;
      for result in glob::glob(&pattern)? {
        if result?.is_file() {
          found = true;
          break;
        }
      }
      if !found {
        missing.push(entry.clone());
      }
    }
  }
  Ok(missing)
}

/// The automatic delivery summary and any reason the delivery cannot be completed.
pub struct Assessment {
  pub summary: String,
  pub blockers: Vec<String>,
}

/// Check the final work run of a successfully completed sequence before closing its child.
pub async fn assess_sequence(
  store: &Store,
  session_id: &str,
  outcome: SequenceCloseOutcome,
  evidence: &CompletionEvidence,
) -> StoreResult<(SequenceCloseOutcome, CompletionEvidence)> {
  let mut evidence = evidence.clone();
  if outcome != SequenceCloseOutcome::Completed || evidence.run_ids.is_empty() {
    return Ok((outcome, evidence));
  }
  let run_id = evidence.run_ids.last().expect("the list is nonempty");
  let meta = store.load_task_meta(session_id).await?;
  let assessment = match store.read_run_sync(session_id, run_id) {
    Ok(Some(run)) => assess_delivery(store, &meta, &run).await,
    Ok(None) => Assessment {
      summary: format!("checking expected outputs failed: run {run_id} not found"),
      blockers: vec![format!("run {run_id} not found")],
    },
    Err(error) => Assessment {
      summary: format!("checking expected outputs failed: {error}"),
      blockers: vec![format!("{error}")],
    },
  };
  evidence.summary = assessment.summary;
  let outcome = if assessment.blockers.is_empty() { outcome } else { SequenceCloseOutcome::Blocked };
  Ok((outcome, evidence))
}

/// Turn a failed inspection into a blocked delivery with its diagnostic.
pub async fn assess_delivery(store: &Store, meta: &SessionMetadata, run: &RunRecord) -> Assessment {
  match assess(store, meta, run).await {
    Ok(assessment) => assessment,
    Err(error) => {
      let blocker = format!("checking expected outputs or conclusion failed: {error:#}");
      Assessment {
        summary: format!("{blocker}\n\ncharliebot session conclusion --session {} --run {}", meta.id, run.id),
        blockers: vec![blocker],
      }
    }
  }
}

/// Inspect the pinned task spec and the conclusion of the work run.
pub async fn assess(store: &Store, meta: &SessionMetadata, run: &RunRecord) -> anyhow::Result<Assessment> {
  let run_dir = store.run_dir(&meta.id, &run.id);
  let spec = match &run.task_spec_ref {
    Some(path) => {
      let text = std::fs::read_to_string(path).with_context(|| format!("reading task spec {path}"))?;
      if text.trim_start().starts_with('{') {
        serde_json::from_str::<TaskSpec>(&text).with_context(|| format!("parsing task spec {path}"))?.goal
      } else {
        text
      }
    }
    None => meta.task.as_ref().map(|task| task.goal.clone()).unwrap_or_default(),
  };
  let entries = parse(&spec)?.unwrap_or_default();
  let repo = run.repo_path.as_deref().map(Path::new);
  let checked = missing(&entries, &run_dir, repo).await;
  let mut conclusion = None;
  for name in ["report.md", "findings.md"] {
    let path = run_dir.join(name);
    if path.is_file() {
      let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
      if !text.trim().is_empty() {
        conclusion = Some(text);
        break;
      }
    }
  }
  if conclusion.is_none() {
    conclusion = crate::review::read_worker_summary_file(&run_dir.join(RUN_EVENTS_NAME))?;
  }
  let mut blockers = match checked {
    Ok(missing) => missing.into_iter().map(|entry| format!("missing expected output: {entry}")).collect::<Vec<_>>(),
    Err(error) => vec![format!("checking expected outputs failed: {error:#}")],
  };
  let paragraph = match conclusion.as_deref().map(str::trim).filter(|text| !text.is_empty()) {
    Some(text) => text.split("\n\n").next().unwrap_or(text).chars().take(600).collect::<String>(),
    None => {
      blockers.push("run conclusion is empty".to_string());
      "Run conclusion is empty.".to_string()
    }
  };
  let mut summary = format!("{paragraph}\n\ncharliebot session conclusion --session {} --run {}", meta.id, run.id);
  if !blockers.is_empty() {
    summary.push_str(&format!("\n\n{}", blockers.join("\n")));
  }
  Ok(Assessment { summary, blockers })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn declaration_is_required_and_none_cannot_hide_outputs() {
    assert!(validate("## Goal\nexample", None).is_err());
    assert!(validate("## Expected Outputs\n", None).is_err());
    assert!(validate("## Expected Outputs\n- (none)\n- x", None).is_err());
    assert!(validate("## Expected Outputs\n- ref:refs/heads/invalid name", None).is_err());
    assert!(validate("## Expected Outputs\n- ref:refs/tags/v1", None).is_err());
    assert!(validate("## Expected Outputs\n- (none)\n## Expected Outputs\n- x", None).is_err());
    assert_eq!(parse("## Expected Outputs\n- (none)\n").unwrap(), Some(vec![]));
    assert_eq!(parse("old task").unwrap(), None);
  }

  #[tokio::test]
  async fn files_must_match_regular_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("artifacts")).unwrap();
    std::fs::write(dir.path().join("artifacts/gate.txt"), "evidence").unwrap();
    let entries = vec!["artifacts/*.txt".to_string(), "artifacts/missing*".to_string(), "artifacts".to_string()];
    assert_eq!(missing(&entries, dir.path(), None).await.unwrap(), entries[1..]);
  }

  #[tokio::test]
  async fn references_are_checked_after_fetching_the_remote() {
    fn git(dir: &Path, args: &[&str]) {
      let output = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
      assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    let repo = dir.path().join("repo");
    std::fs::create_dir(&remote).unwrap();
    std::fs::create_dir(&repo).unwrap();
    git(&remote, &["init", "--bare"]);
    git(&repo, &["init"]);
    git(
      &repo,
      &["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "--allow-empty", "-m", "base"],
    );
    git(&repo, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&repo, &["push", "origin", "HEAD:refs/heads/main"]);
    let output = vec!["ref:refs/tags/release".to_string()];
    assert_eq!(missing(&output, dir.path(), Some(&repo)).await.unwrap(), output);
    git(&repo, &["tag", "release"]);
    git(&repo, &["push", "origin", "refs/tags/release"]);
    git(&repo, &["tag", "-d", "release"]);
    assert!(missing(&output, dir.path(), Some(&repo)).await.unwrap().is_empty());
  }
}
