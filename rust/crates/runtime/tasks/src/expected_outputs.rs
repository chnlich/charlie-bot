//! Parsing and checking the outputs declared by a task spec.

use std::path::Path;

use anyhow::{Context, bail};

use charliebot_store::Store;
use charliebot_store::StoreResult;
use charliebot_store::metadata::{SessionMetadata, TaskSpec};
use charliebot_store::run_records::RunRecord;

use crate::completion_evidence::{CompletionEvidence, RUN_REF_PREFIX, SequenceCloseOutcome};

const FORMAT: &str = "task spec requires ## Expected Outputs with one '- <output path or glob>' or '- ref:refs/<full git ref>' per line, or only '- (none)'";
const ACCEPTABLE_OUTPUT_FORMS: &str = "acceptable forms:\n- put repository changes in Acceptance Tests, not in Expected Outputs\n- write a report in the run directory as a relative path such as artifacts/report.md\n- write any other local file as an absolute path\n- for a remote artifact, write its local result-report path";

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
  let section = lines.take_while(|line| !line.starts_with("## "));
  for line in section {
    let line = line.trim();
    if line.is_empty() {
      continue;
    }
    let Some(entry) = line.strip_prefix("- ").map(str::trim).filter(|entry| !entry.is_empty()) else {
      bail!(FORMAT);
    };
    if let Some(reference) = entry.strip_prefix("ref:") {
      if !reference.starts_with("refs/") || !charliebot_core::git::ref_name_is_valid(reference)? {
        bail!(FORMAT);
      }
    } else if entry != "(none)" {
      if let Some(host) = remote_host_prefix(entry) {
        bail!("expected output '{entry}' is a remote path ({host}:...).\n{ACCEPTABLE_OUTPUT_FORMS}");
      }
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
pub fn validate(spec: &str, repo: Option<&str>, base_branch: Option<&str>) -> anyhow::Result<()> {
  let entries = parse(spec)?.context(FORMAT)?;
  if repo.is_none() && entries.iter().any(|entry| entry.starts_with("ref:")) {
    bail!("expected git references require --repo");
  }
  if let Some(repo) = repo {
    reject_repository_paths(&entries, Path::new(repo), base_branch)?;
  }
  Ok(())
}

/// Refuse a relative output that already names a root entry of the task repository's base tree. The tree read is the
/// repository read a repo task cannot answer without, so a read failure refuses admission rather than passing the path.
fn reject_repository_paths(entries: &[String], repo: &Path, base_branch: Option<&str>) -> anyhow::Result<()> {
  let relative =
    entries.iter().filter(|entry| !entry.starts_with("ref:") && !Path::new(entry).is_absolute()).collect::<Vec<_>>();
  if relative.is_empty() {
    return Ok(());
  }
  let root_entries = base_root_entries(repo, base_branch)?;
  for entry in relative {
    let first = first_segment(entry);
    if root_entries.iter().any(|root_entry| root_entry == first.as_bytes()) {
      bail!("expected output '{entry}' names repository content under '{first}'.\n{ACCEPTABLE_OUTPUT_FORMS}");
    }
  }
  Ok(())
}

/// The first path segment of a run-relative output. Leading `./` parts are spelling, not a segment of the output.
fn first_segment(path: &str) -> &str {
  path.trim_start_matches("./").split('/').next().expect("a nonempty output entry has a first segment")
}

/// The root entry names of the base commit's tree, raw because git file names need not be UTF-8.
fn base_root_entries(repo: &Path, base_branch: Option<&str>) -> anyhow::Result<Vec<Vec<u8>>> {
  let revision = base_tree_revision(repo, base_branch)?;
  let output = charliebot_core::git::output(repo, &["ls-tree", "-z", "--name-only", &revision], &[("LC_ALL", "C")])
    .with_context(|| format!("run git ls-tree in {}", repo.display()))?;
  if !output.status.success() {
    let base = base_branch.map(str::trim).unwrap_or("the remote default branch");
    bail!(
      "cannot read the root tree of base branch '{base}' at {revision} in {}: {}",
      repo.display(),
      String::from_utf8_lossy(&output.stderr).trim()
    );
  }
  Ok(output.stdout.split(|byte| *byte == 0).filter(|entry| !entry.is_empty()).map(Vec::from).collect())
}

/// The local commit revision whose tree admission validation reads. Bare branches follow worktree resolution: the
/// origin tracking ref when the repository has fetched it, otherwise the local branch. No network probe runs here; a
/// missing or unreadable ref fails the validation below.
fn base_tree_revision(repo: &Path, base_branch: Option<&str>) -> anyhow::Result<String> {
  let Some(base_branch) = base_branch else {
    return Ok("origin/HEAD".to_string());
  };
  let branch = base_branch.trim();
  if branch.is_empty() {
    bail!("base branch is empty");
  }
  if crate::git::is_full_sha(branch) {
    return Ok(branch.to_string());
  }
  if let Some(remote_branch) = branch.strip_prefix("origin/") {
    return Ok(format!("refs/remotes/origin/{remote_branch}"));
  }
  let remote = format!("refs/remotes/origin/{branch}");
  if git_ref_exists(repo, &remote)? {
    return Ok(remote);
  }
  Ok(format!("refs/heads/{branch}"))
}

fn git_ref_exists(repo: &Path, reference: &str) -> anyhow::Result<bool> {
  let output = charliebot_core::git::output(repo, &["show-ref", "--verify", "--quiet", reference], &[("LC_ALL", "C")])
    .with_context(|| format!("run git show-ref in {}", repo.display()))?;
  match output.status.code() {
    Some(0) => Ok(true),
    Some(1) => Ok(false),
    _ => bail!("cannot check {reference} in {}: {}", repo.display(), String::from_utf8_lossy(&output.stderr).trim()),
  }
}

/// The host prefix of an scp-style `host:path`: a colon before the first slash, with a host-name-shaped prefix.
fn remote_host_prefix(entry: &str) -> Option<&str> {
  let colon = entry.find(':')?;
  let first_slash = entry.find('/').unwrap_or(entry.len());
  if colon == 0 || colon >= first_slash {
    return None;
  }
  let host = &entry[..colon];
  let mut bytes = host.bytes();
  if !bytes.next().is_some_and(|byte| byte.is_ascii_alphanumeric()) {
    return None;
  }
  bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')).then_some(host)
}

/// Check each output against the run directory and, for references, the fetched task repository.
pub async fn missing(entries: &[String], run_dir: &Path, repo: Option<&Path>) -> anyhow::Result<Vec<String>> {
  if entries.iter().any(|entry| entry.starts_with("ref:")) {
    let repo = repo.context("expected git references require a task repository")?;
    let fetch = charliebot_core::git::output_async(repo, &["fetch", "origin"]).await?;
    if !fetch.status.success() {
      bail!("git fetch failed: {}", String::from_utf8_lossy(&fetch.stderr));
    }
  }
  let mut missing = Vec::new();
  for entry in entries {
    if let Some(reference) = entry.strip_prefix("ref:") {
      let repo = repo.expect("reference repository was checked");
      let output =
        charliebot_core::git::output_async(repo, &["ls-remote", "--exit-code", "--refs", "origin", reference]).await?;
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
  let other_run_ids = run_ids.iter().filter(|run_id| run_id.as_str() != primary_run_id);
  for run_id in other_run_ids {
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
  let conclusion = crate::review::read_run_conclusion(&run_dir)?;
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
    assert!(validate("## Goal\nexample", None, None).is_err());
    assert!(validate("## Expected Outputs\n", None, None).is_err());
    assert!(validate("## Expected Outputs\n- (none)\n- x", None, None).is_err());
    assert!(validate("## Expected Outputs\n- ref:refs/heads/invalid name", None, None).is_err());
    assert!(parse("## Expected Outputs\n- ref:refs/heads/invalid name").is_err());
    assert_eq!(
      parse("## Expected Outputs\n- ref:refs/heads/main").unwrap(),
      Some(vec!["ref:refs/heads/main".to_string()])
    );
    assert!(validate("## Expected Outputs\n- ref:refs/tags/v1", None, None).is_err());
    assert!(validate("## Expected Outputs\n- (none)\n## Expected Outputs\n- x", None, None).is_err());
    assert_eq!(parse("## Expected Outputs\n- (none)\n").unwrap(), Some(vec![]));
    assert_eq!(parse("old task").unwrap(), None);
  }

  #[test]
  fn remote_paths_are_refused_with_the_acceptable_forms() {
    let error = validate("## Expected Outputs\n- examplehost:~/scripts/out.txt", None, None).unwrap_err().to_string();
    assert!(error.contains("expected output 'examplehost:~/scripts/out.txt' is a remote path"), "{error}");
    for form in [
      "put repository changes in Acceptance Tests, not in Expected Outputs",
      "write a report in the run directory as a relative path such as artifacts/report.md",
      "write any other local file as an absolute path",
      "for a remote artifact, write its local result-report path",
    ] {
      assert!(error.contains(form), "missing {form}: {error}");
    }
    assert!(parse("## Expected Outputs\n- examplehost:scripts/out.txt").is_err());
    assert_eq!(
      parse("## Expected Outputs\n- /tmp/examplehost:scripts/out.txt").unwrap(),
      Some(vec!["/tmp/examplehost:scripts/out.txt".to_string()])
    );
  }

  #[test]
  fn first_segments_skip_leading_current_directory_spelling() {
    assert_eq!(first_segment("artifacts/report.md"), "artifacts");
    assert_eq!(first_segment("./artifacts/report.md"), "artifacts");
    assert_eq!(first_segment("././rust/src/lib.rs"), "rust");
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

  #[test]
  #[ignore = "integration"]
  fn repository_root_entries_are_refused_from_the_base_tree() {
    fn git(dir: &Path, args: &[&str]) {
      let output = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
      assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    }
    fn spec(output: &str) -> String {
      format!("## Expected Outputs\n- {output}")
    }

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(repo.join("rust/src")).unwrap();
    std::fs::write(repo.join("rust/src/lib.rs"), "pub fn library() {}\n").unwrap();
    std::fs::write(repo.join("top.txt"), "root file\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "base"]);
    let repo = repo.to_str().unwrap();

    let error = validate(&spec("rust/src/lib.rs"), Some(repo), Some("main")).unwrap_err().to_string();
    assert!(error.contains("names repository content under 'rust'"), "{error}");
    assert!(error.contains("put repository changes in Acceptance Tests"), "{error}");
    assert!(validate(&spec("top.txt"), Some(repo), Some("main")).is_err());
    assert!(validate(&spec("./rust/src/lib.rs"), Some(repo), Some("main")).is_err());

    std::fs::create_dir(dir.path().join("repo/uncommitted")).unwrap();
    for accepted in ["artifacts/report.md", "uncommitted/report.md", "/tmp/report.md", "ref:refs/heads/main"] {
      validate(&spec(accepted), Some(repo), Some("main")).unwrap_or_else(|error| panic!("{accepted}: {error}"));
      if accepted != "ref:refs/heads/main" {
        validate(&spec(accepted), None, None).unwrap_or_else(|error| panic!("repo-less {accepted}: {error}"));
      }
    }
    validate("## Expected Outputs\n- (none)", Some(repo), Some("missing")).unwrap();
    let error = validate(&spec("artifacts/report.md"), Some(repo), Some("missing")).unwrap_err().to_string();
    assert!(error.contains("cannot read the root tree"), "{error}");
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
