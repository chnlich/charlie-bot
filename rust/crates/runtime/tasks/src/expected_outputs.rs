//! Parsing and checking the outputs declared by a task spec.

use std::path::Path;

use anyhow::{Context, anyhow, bail};

use charliebot_store::Store;
use charliebot_store::StoreResult;
use charliebot_store::metadata::{SessionMetadata, TaskSpec};
use charliebot_store::run_records::{RunKind, RunRecord};

use crate::completion_evidence::{CompletionEvidence, RUN_REF_PREFIX, SequenceCloseOutcome};

/// The forms one `## Expected Outputs` line may take. Dispatch refusals and `charliebot delegate --help` state these
/// forms from this constant, so the forms are named in one place.
pub const ACCEPTED_FORMS: &str = concat!(
  "an absolute local path or glob, optionally followed by an annotation (a parenthetical then a period, or a sentence ",
  "ending in a period); ref:refs/<full ref>, optionally annotated the same way; or only - (none)"
);

fn section_format() -> String {
  format!("task spec requires ## Expected Outputs with one '- ' line per output, each one of: {ACCEPTED_FORMS}")
}

fn refused_line(text: &str) -> anyhow::Error {
  anyhow!("expected output '{text}' is not an accepted form; each line must be one of: {ACCEPTED_FORMS}")
}

/// Parse the declared outputs. A missing section is returned separately for tasks already in flight. Dispatch and the
/// close both read each item through the same parser.
pub fn parse(spec: &str) -> anyhow::Result<Option<Vec<String>>> {
  if spec.lines().filter(|line| line.trim_end() == "## Expected Outputs").count() > 1 {
    bail!(section_format());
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
      bail!(refused_line(line));
    };
    entries.push(parse_item(entry)?);
  }
  if entries.is_empty() || (entries.len() > 1 && entries.iter().any(|entry| entry == "(none)")) {
    bail!(section_format());
  }
  if entries == ["(none)"] {
    entries.clear();
  }
  Ok(Some(entries))
}

/// Parse one item into an absolute path/glob, a full git ref, or `(none)`. Trailing annotations are not part of the
/// target the close matches.
fn parse_item(item: &str) -> anyhow::Result<String> {
  let item = item.trim();
  let mut target = item;
  if let Some(start) = parenthetical_start(item) {
    target = item[..start].trim_end();
  }
  if target == item {
    let whitespace_starts =
      item.char_indices().filter_map(|(index, character)| character.is_whitespace().then_some(index));
    for index in whitespace_starts {
      let annotation = item[index..].trim_start();
      let mut words = annotation.split_whitespace();
      let first_word = words.next().expect("trimmed item has text after each whitespace boundary");
      let sentence = first_word.chars().next().is_some_and(char::is_alphabetic)
        && first_word.chars().all(|character| character.is_alphabetic() || matches!(character, '\'' | '-'))
        && words.next().is_some()
        && annotation.ends_with('.');
      let candidate = item[..index].trim_end();
      let candidate = candidate.strip_suffix('.').unwrap_or(candidate);
      if sentence && (candidate.starts_with("ref:") || Path::new(candidate).is_absolute()) {
        target = candidate;
        break;
      }
    }
  }
  if target == "(none)" {
    return Ok(target.to_string());
  }
  if let Some(reference) = target.strip_prefix("ref:") {
    if !reference.starts_with("refs/") || !charliebot_core::git::ref_name_is_valid(reference)? {
      bail!(refused_line(item));
    }
  } else {
    if let Some(host) = remote_host_prefix(target) {
      bail!(
        "expected output '{target}' is a remote path ({host}:...); for a remote artifact, write its local \
         result-report path; each line must be one of: {ACCEPTED_FORMS}"
      );
    }
    if !Path::new(target).is_absolute() {
      bail!(refused_line(item));
    }
    glob::Pattern::new(target).with_context(|| format!("invalid expected output glob {target}"))?;
  }
  Ok(target.to_string())
}

/// The byte index of a trailing parenthetical annotation: a balanced `(...)` after a space, followed by a period. A
/// parenthetical with no period after it is part of the path, so a bare path may end in `(v2)`.
fn parenthetical_start(item: &str) -> Option<usize> {
  item.match_indices(" (").find_map(|(start, _)| {
    let open = start + 1;
    let mut depth = 0usize;
    for (offset, character) in item[open..].char_indices() {
      match character {
        '(' => depth += 1,
        ')' => depth -= 1,
        _ => {}
      }
      if depth == 0 {
        let rest = &item[open + offset + 1..];
        return (rest == "." || rest.starts_with(". ")).then_some(start);
      }
    }
    None
  })
}

/// Require a valid declaration when admitting a new task. `parse` refuses each line that is not an accepted form and
/// names it; this adds the rule that a git reference needs the task repository it names.
pub fn validate(spec: &str, repo: Option<&str>) -> anyhow::Result<()> {
  let entries = parse(spec)?.with_context(section_format)?;
  if repo.is_none() && entries.iter().any(|entry| entry.starts_with("ref:")) {
    bail!("expected git references require --repo");
  }
  Ok(())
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

/// Check each output against the filesystem and, for references, the fetched task repository. `parse` admits only
/// absolute local paths and globs as files, so each file entry is matched exactly as written.
pub async fn missing(entries: &[String], repo: Option<&Path>) -> anyhow::Result<Vec<String>> {
  if entries.iter().any(|entry| entry.starts_with("ref:")) {
    let repo = repo.context("expected git references require a task repository")?;
    let fetch = charliebot_core::git::output_async(repo, &["fetch", charliebot_core::git::REMOTE_NAME]).await?;
    if !fetch.status.success() {
      bail!("git fetch failed: {}", String::from_utf8_lossy(&fetch.stderr));
    }
  }
  let mut missing = Vec::new();
  for entry in entries {
    if let Some(reference) = entry.strip_prefix("ref:") {
      let repo = repo.expect("reference repository was checked");
      let output = charliebot_core::git::output_async(
        repo,
        &["ls-remote", "--exit-code", "--refs", charliebot_core::git::REMOTE_NAME, reference],
      )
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
      let mut found = false;
      for result in glob::glob(entry)? {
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

/// Inspect the run the close cites and any other run refs included in an automatic delivery. The cited run is the
/// newest successful run of the delivery, so its conclusion leads.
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
  // The cited review checks the outputs of the work run it reviews (`declaring_run`), so that run is not checked again.
  let run_ids = result_refs
    .iter()
    .filter_map(|reference| reference.strip_prefix(RUN_REF_PREFIX).map(str::to_string))
    .filter(|run_id| run.review_of_run_id.as_deref() != Some(run_id.as_str()))
    .collect::<Vec<_>>();
  let additional = assess_additional_outputs(store, meta, &run_ids, &run.id).await;
  if !additional.summary.is_empty() {
    assessment.summary.push_str(&format!("\n\n{}", additional.summary));
  }
  assessment.blockers.extend(additional.blockers);
  assessment
}

/// Inspect the outputs the run's declaring spec names and the run's own conclusion.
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

/// The run whose pinned spec declares the outputs of `run`. A review run may pin its own review text rather than the
/// task spec, so it declares the outputs of the work run it reviews.
fn declaring_run(store: &Store, session_id: &str, run: &RunRecord) -> anyhow::Result<RunRecord> {
  if run.kind != RunKind::Review {
    return Ok(run.clone());
  }
  let work_run_id =
    run.review_of_run_id.as_deref().with_context(|| format!("review run {} names no work run", run.id))?;
  store
    .read_run_sync(session_id, work_run_id)?
    .with_context(|| format!("review run {} reviews run {work_run_id}, which is not a run of this task", run.id))
}

async fn check_expected_outputs(store: &Store, meta: &SessionMetadata, run: &RunRecord) -> anyhow::Result<OutputCheck> {
  let declaring = declaring_run(store, &meta.id, run)?;
  let spec = match &declaring.task_spec_ref {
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
  let repo = declaring.repo_path.as_deref().map(Path::new);
  Ok(OutputCheck { missing: missing(&entries, repo).await?, declaration_missing })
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
    assert!(parse("## Expected Outputs\n- ref:refs/heads/invalid name").is_err());
    assert_eq!(
      parse("## Expected Outputs\n- ref:refs/heads/main").unwrap(),
      Some(vec!["ref:refs/heads/main".to_string()])
    );
    assert!(validate("## Expected Outputs\n- ref:refs/tags/v1", None).is_err());
    assert!(validate("## Expected Outputs\n- (none)\n## Expected Outputs\n- x", None).is_err());
    assert_eq!(parse("## Expected Outputs\n- (none)\n").unwrap(), Some(vec![]));
    assert_eq!(parse("old task").unwrap(), None);
  }

  #[test]
  fn prose_line_is_refused_at_dispatch_with_its_text_named() {
    let error = validate("## Expected Outputs\n- The landed commit on origin/main.", None).unwrap_err().to_string();
    assert!(error.contains("expected output 'The landed commit on origin/main.' is not an accepted form"), "{error}");
    assert!(error.contains(ACCEPTED_FORMS), "{error}");
  }

  #[test]
  fn relative_paths_and_globs_are_refused_with_the_line_named() {
    for entry in ["artifacts/report.md", "./report.md", "artifacts/*.md"] {
      let error = validate(&format!("## Expected Outputs\n- {entry}"), None).unwrap_err().to_string();
      assert!(error.contains(&format!("expected output '{entry}' is not an accepted form")), "{error}");
      assert!(error.contains(ACCEPTED_FORMS), "{error}");
    }
  }

  #[test]
  fn absolute_paths_globs_refs_and_none_are_accepted() {
    validate("## Expected Outputs\n- /tmp/report.md", None).unwrap();
    validate("## Expected Outputs\n- /tmp/report with spaces.md", None).unwrap();
    validate("## Expected Outputs\n- /tmp/report (draft).md", None).unwrap();
    validate("## Expected Outputs\n- /tmp/loops/*/iter_*.md", None).unwrap();
    validate("## Expected Outputs\n- ref:refs/heads/main", Some("/synthetic/repo")).unwrap();
    validate("## Expected Outputs\n- ref:refs/heads/main (commit). Extra sentence.", Some("/synthetic/repo")).unwrap();
    validate("## Expected Outputs\n- (none)", None).unwrap();
    assert_eq!(
      parse("## Expected Outputs\n- /tmp/loops/*/iter_*.md (iteration reports). Read by the review.\n").unwrap(),
      Some(vec!["/tmp/loops/*/iter_*.md".to_string()])
    );
  }

  #[tokio::test]
  async fn dispatch_and_close_use_the_target_before_its_annotation() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("report.md");
    std::fs::write(&path, "X\n").unwrap();
    let target = glob::Pattern::escape(path.to_str().unwrap());
    let spec = format!("## Expected Outputs\n- {target} (first line: X). Extra sentence.\n");

    validate(&spec, None).unwrap();
    let parsed = parse(&spec).unwrap().unwrap();
    assert_eq!(parsed.as_slice(), std::slice::from_ref(&target));
    assert!(missing(&parsed, None).await.unwrap().is_empty());

    for annotation in [" Extra sentence.", ". Extra sentence."] {
      let sentence = format!("## Expected Outputs\n- {target}{annotation}\n");
      assert_eq!(parse(&sentence).unwrap(), Some(vec![target.clone()]));
    }
  }

  #[test]
  fn annotation_parsing_keeps_bare_paths_whole_and_skips_nested_parentheses() {
    // A parenthetical with no period after it is part of the path: a bare path may end in `(v2)`.
    for bare in ["/tmp/notes (v2)", "/tmp/report.md (first line: X)"] {
      assert_eq!(parse(&format!("## Expected Outputs\n- {bare}")).unwrap(), Some(vec![bare.to_string()]));
    }
    assert_eq!(
      parse("## Expected Outputs\n- /tmp/report (draft).md (first line: X). Extra sentence.").unwrap(),
      Some(vec!["/tmp/report (draft).md".to_string()])
    );
    // The annotation's own parentheses do not end it early.
    assert_eq!(
      parse("## Expected Outputs\n- /tmp/r.md (first line: `# R (v2)`). Tables need no declaration.").unwrap(),
      Some(vec!["/tmp/r.md".to_string()])
    );
  }

  #[test]
  fn remote_paths_are_refused_with_the_accepted_forms() {
    let error = validate("## Expected Outputs\n- examplehost:~/scripts/out.txt", None).unwrap_err().to_string();
    assert!(error.contains("expected output 'examplehost:~/scripts/out.txt' is a remote path"), "{error}");
    assert!(error.contains(ACCEPTED_FORMS), "{error}");
    assert!(parse("## Expected Outputs\n- examplehost:scripts/out.txt").is_err());
    assert_eq!(
      parse("## Expected Outputs\n- /tmp/examplehost:scripts/out.txt").unwrap(),
      Some(vec!["/tmp/examplehost:scripts/out.txt".to_string()])
    );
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
    let root = glob::Pattern::escape(dir.path().to_str().unwrap());
    let entries =
      vec![format!("{root}/artifacts/*.txt"), format!("{root}/artifacts/missing*"), format!("{root}/artifacts")];
    assert_eq!(missing(&entries, None).await.unwrap(), entries[1..]);
  }

  #[tokio::test]
  async fn the_close_finds_an_existing_absolute_output() {
    let root = tempfile::tempdir().unwrap();
    let run_dir = root.path().join("run-[wild]*?");
    std::fs::create_dir(&run_dir).unwrap();
    std::fs::write(run_dir.join("result.txt"), "evidence").unwrap();
    let present = format!("{}/result.txt", glob::Pattern::escape(run_dir.to_str().unwrap()));
    let absent = format!("{}/absent.txt", glob::Pattern::escape(run_dir.to_str().unwrap()));
    assert_eq!(missing(&[present, absent.clone()], None).await.unwrap(), [absent]);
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
    assert_eq!(missing(&output, Some(&repo)).await.unwrap(), output[1..]);
    git(&repo, &["tag", "release"]);
    git(&repo, &["push", "origin", "refs/tags/release"]);
    git(&repo, &["tag", "-d", "release"]);
    assert!(missing(&output, Some(&repo)).await.unwrap().is_empty());
  }
}
