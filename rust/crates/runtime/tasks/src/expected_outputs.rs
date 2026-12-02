//! Parsing and checking the outputs declared by a task spec.

use std::path::Path;

use anyhow::{Context, bail};
use tokio::process::Command;

use charliebot_store::Store;
use charliebot_store::StoreResult;
use charliebot_store::metadata::{SessionMetadata, TaskSpec};
use charliebot_store::run_records::{RUN_EVENTS_NAME, RunRecord};

use crate::completion_evidence::{CompletionEvidence, RUN_REF_PREFIX, SequenceCloseOutcome};

const FORMAT: &str = "task spec requires ## Expected Outputs with one '- <output path or glob>' or '- ref:refs/<full git ref>' per line, or only '- (none)'";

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
    let fetch = Command::new("git").arg("-C").arg(repo).args(["fetch", "origin"]).output().await?;
    if !fetch.status.success() {
      bail!("git fetch failed: {}", String::from_utf8_lossy(&fetch.stderr));
    }
  }
  let mut missing = Vec::new();
  for entry in entries {
    if let Some(reference) = entry.strip_prefix("ref:") {
      let repo = repo.expect("reference repository was checked");
      let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["ls-remote", "--exit-code", "--refs", "origin", reference])
        .output()
        .await?;
      match output.status.code() {
        Some(0)
          if String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split_once('\t').map(|(_, name)| name))
            .any(|name| name == reference) => {}
        Some(2) => missing.push(entry.clone()),
        Some(0) => missing.push(entry.clone()),
        _ => bail!("git ls-remote failed for {reference}: {}", String::from_utf8_lossy(&output.stderr)),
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

struct OutputCheck {
  missing: Vec<String>,
  declaration_missing: bool,
}

/// Check the work runs of a successfully completed sequence before closing its child.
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
      summary: format!(
        "checking expected outputs failed: run {run_id} not found\n\ncharliebot session conclusion --session {} --run {run_id}",
        meta.id
      ),
      blockers: vec![format!("run {run_id} not found")],
    },
    Err(error) => Assessment {
      summary: format!(
        "checking expected outputs failed: {error}\n\ncharliebot session conclusion --session {} --run {run_id}",
        meta.id
      ),
      blockers: vec![format!("{error}")],
    },
  };
  let mut blockers = assessment.blockers;
  let additional = assess_additional_outputs(store, &meta, &evidence.run_ids, run_id).await;
  let mut summary = assessment.summary;
  if !additional.summary.is_empty() {
    summary.push_str(&format!("\n\n{}", additional.summary));
  }
  blockers.extend(additional.blockers);
  evidence.summary = summary;
  let outcome = if blockers.is_empty() { outcome } else { SequenceCloseOutcome::Blocked };
  Ok((outcome, evidence))
}

/// Check the output declarations pinned to other successful runs included in one automatic delivery.
pub async fn assess_additional_outputs(
  store: &Store,
  meta: &SessionMetadata,
  run_ids: &[String],
  primary_run_id: &str,
) -> Assessment {
  let mut assessment = Assessment { summary: String::new(), blockers: Vec::new() };
  let mut add_line = |line: String, blocked: bool| {
    if !assessment.summary.is_empty() {
      assessment.summary.push('\n');
    }
    assessment.summary.push_str(&line);
    if blocked {
      assessment.blockers.push(line);
    }
  };
  for run_id in run_ids.iter().filter(|run_id| run_id.as_str() != primary_run_id) {
    let run = match store.read_run_sync(&meta.id, run_id) {
      Ok(Some(run)) => run,
      Ok(None) => {
        add_line(format!("run {run_id} not found while checking expected outputs"), true);
        continue;
      }
      Err(error) => {
        add_line(format!("checking expected outputs failed for run {run_id}: {error}"), true);
        continue;
      }
    };
    match check_expected_outputs(store, meta, &run).await {
      Ok(check) => {
        if check.declaration_missing {
          add_line(
            format!("run {run_id}: task spec has no ## Expected Outputs section; treated as no declared outputs"),
            false,
          );
        }
        for entry in check.missing {
          add_line(format!("run {run_id}: missing expected output: {entry}"), true);
        }
      }
      Err(error) => add_line(format!("checking expected outputs failed for run {run_id}: {error:#}"), true),
    }
  }
  assessment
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

/// Inspect the primary run and any other run refs included in an automatic delivery.
pub async fn assess_automatic_delivery(
  store: &Store,
  meta: &SessionMetadata,
  run: &RunRecord,
  result_refs: &[String],
  report: Option<&str>,
) -> Assessment {
  let mut assessment = assess_delivery(store, meta, run).await;
  if let Some(report) = report.filter(|report| !report.is_empty()) {
    assessment.summary = format!("{report}\n\n{}", assessment.summary);
  }
  let run_ids = result_refs
    .iter()
    .filter_map(|reference| reference.strip_prefix(RUN_REF_PREFIX).map(str::to_string))
    .collect::<Vec<_>>();
  let additional = assess_additional_outputs(store, meta, &run_ids, &run.id).await;
  if !additional.summary.is_empty() {
    assessment.summary.push_str(&format!("\n\n{}", additional.summary));
  }
  assessment.blockers.extend(additional.blockers);
  assessment
}

/// Inspect the pinned task spec and the conclusion of the work run.
pub async fn assess(store: &Store, meta: &SessionMetadata, run: &RunRecord) -> anyhow::Result<Assessment> {
  let run_dir = store.run_dir(&meta.id, &run.id);
  let checked = check_expected_outputs(store, meta, run).await;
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
  let mut notes = Vec::new();
  let mut blockers = match checked {
    Ok(check) => {
      if check.declaration_missing {
        notes.push("task spec has no ## Expected Outputs section; treated as no declared outputs".to_string());
      }
      check.missing.into_iter().map(|entry| format!("missing expected output: {entry}")).collect::<Vec<_>>()
    }
    Err(error) => vec![format!("checking expected outputs failed: {error:#}")],
  };
  let paragraph = match conclusion.as_deref().map(str::trim).filter(|text| !text.is_empty()) {
    Some(text) => first_paragraph(text).chars().take(600).collect::<String>(),
    None => {
      blockers.push("run conclusion is empty".to_string());
      "Run conclusion is empty.".to_string()
    }
  };
  let mut summary = format!("{paragraph}\n\ncharliebot session conclusion --session {} --run {}", meta.id, run.id);
  if !notes.is_empty() {
    summary.push_str(&format!("\n\n{}", notes.join("\n")));
  }
  if !blockers.is_empty() {
    summary.push_str(&format!("\n\n{}", blockers.join("\n")));
  }
  Ok(Assessment { summary, blockers })
}

fn first_paragraph(text: &str) -> String {
  text
    .lines()
    .skip_while(|line| line.trim().is_empty())
    .take_while(|line| !line.trim().is_empty())
    .collect::<Vec<_>>()
    .join("\n")
}

async fn check_expected_outputs(store: &Store, meta: &SessionMetadata, run: &RunRecord) -> anyhow::Result<OutputCheck> {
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
  let parsed = parse(&spec)?;
  let declaration_missing = parsed.is_none();
  let entries = parsed.unwrap_or_default();
  let repo = run.repo_path.as_deref().map(Path::new);
  Ok(OutputCheck { missing: missing(&entries, &store.run_dir(&meta.id, &run.id), repo).await?, declaration_missing })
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

  #[test]
  fn conclusion_paragraph_stops_on_crlf_and_whitespace_only_lines() {
    assert_eq!(first_paragraph("First line\r\ncontinued\r\n  \r\nSecond paragraph."), "First line\ncontinued");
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
  async fn relative_globs_escape_metacharacters_in_the_run_directory() {
    let root = tempfile::tempdir().unwrap();
    let run_dir = root.path().join("run-[wild]*?");
    std::fs::create_dir(&run_dir).unwrap();
    std::fs::write(run_dir.join("result.txt"), "evidence").unwrap();
    assert!(missing(&["result.txt".to_string()], &run_dir, None).await.unwrap().is_empty());
  }

  #[tokio::test]
  #[ignore = "integration"]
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
    let output = vec!["ref:refs/heads/main".to_string(), "ref:refs/tags/release".to_string()];
    assert_eq!(missing(&output, dir.path(), Some(&repo)).await.unwrap(), output[1..]);
    git(&repo, &["tag", "release"]);
    git(&repo, &["push", "origin", "refs/tags/release"]);
    git(&repo, &["tag", "-d", "release"]);
    assert!(missing(&output, dir.path(), Some(&repo)).await.unwrap().is_empty());
  }
}
