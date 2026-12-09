//! Parsing and checking the outputs declared by a task spec.

use std::path::Path;

use anyhow::{Context, anyhow, bail};

use charliebot_store::Store;
use charliebot_store::StoreResult;
use charliebot_store::metadata::{SessionMetadata, TaskSpec, TaskType};
use charliebot_store::run_records::{RunKind, RunRecord};

use crate::completion_evidence::{CompletionEvidence, RUN_REF_PREFIX, SequenceCloseOutcome};
use crate::delivery_mode::{self, Delivery};

/// The forms one `## Expected Outputs` line may take. Dispatch refusals and `charliebot delegate --help` state these
/// forms from this constant, so the forms are named in one place.
pub const ACCEPTED_FORMS: &str = concat!(
  "an absolute path/glob or repo-less Run-relative path/glob that matches files, not directories ",
  "(annotations allowed); ref:refs/<full ref> (annotation allowed); or only - (none)"
);

fn section_format() -> String {
  format!("task spec requires ## Expected Outputs with one '- ' line per output, each one of: {ACCEPTED_FORMS}")
}

fn refused_line(text: &str) -> anyhow::Error {
  anyhow!("expected output '{text}' is not an accepted form; each line must be one of: {ACCEPTED_FORMS}")
}

/// A line that names a commit id. A state that holds only after landing is checked by Acceptance Tests, not here.
fn commit_id_refused(item: &str) -> anyhow::Error {
  anyhow!(
    "expected output '{item}' is not an accepted form: it names a commit id or '='; a state that holds only after \
     landing belongs in Acceptance Tests; each line must be one of: {ACCEPTED_FORMS}"
  )
}

fn has_commit_id_suffix(reference: &str) -> bool {
  reference
    .rsplit_once('@')
    .is_some_and(|(_, suffix)| (7..=64).contains(&suffix.len()) && suffix.bytes().all(|byte| byte.is_ascii_hexdigit()))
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

/// Parse one item into a local path/glob, a full git ref, or `(none)`. Trailing annotations are not part of the target
/// the close matches.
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
      if sentence && (candidate.starts_with("ref:") || Path::new(candidate).is_absolute() || candidate.contains('/')) {
        target = candidate;
        break;
      }
    }
  }
  if target == "(none)" {
    return Ok(target.to_string());
  }
  // A commit id written after a target (`= <sha>`, `@<sha>`) is refused: the close checks a ref's existence on origin
  // and never compares its commit, and a path is matched as written.
  if let Some(reference) = target.strip_prefix("ref:") {
    if reference.contains('=') || has_commit_id_suffix(reference) {
      bail!(commit_id_refused(item));
    }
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
    if target.contains('=') {
      bail!(commit_id_refused(item));
    }
    if !Path::new(target).is_absolute() && target.starts_with('~') {
      bail!(refused_line(item));
    }
    if target.chars().any(char::is_whitespace) && !target.contains('/') {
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

/// Require a valid declaration when admitting a new task. Relative paths resolve under the run directory at close, so
/// only tasks whose working directory is that run directory can declare them.
pub fn validate(spec: &str, task_type: TaskType, repo: Option<&str>) -> anyhow::Result<()> {
  let entries = parse(spec)?.with_context(section_format)?;
  for entry in &entries {
    refuse_directory(entry)?;
  }
  if repo.is_none() && entries.iter().any(|entry| entry.starts_with("ref:")) {
    bail!("expected git references require --repo");
  }
  let run_directory_is_working_directory = match task_type {
    TaskType::Implement | TaskType::QuickEdit | TaskType::ScriptRun | TaskType::Verify | TaskType::ColdRead => {
      repo.is_none()
    }
  };
  if !run_directory_is_working_directory
    && let Some(entry) = entries.iter().find(|entry| !entry.starts_with("ref:") && !Path::new(entry).is_absolute())
  {
    bail!(
      "expected output '{entry}' is relative to the run directory, but a {} task with --repo runs from a separate \
       work location and cannot reach that run-directory target by this relative path; close checks the server-side \
       run directory. Use an absolute path visible to the close checker, put repository changes in Acceptance Tests, \
       put reports in the final response and declare '- (none)', or declare a branch as ref:refs/<name>",
      task_type.as_str()
    );
  }
  Ok(())
}

/// What a path that a bullet names or matches counts as. Only a regular file is an output. A directory is named but is
/// not one. Dispatch and the close both classify paths through `classify`, so this rule has one owner.
#[derive(PartialEq, Eq)]
enum Match {
  Output,
  Directory,
  Other,
}

fn classify(path: &Path) -> Match {
  if path.is_file() {
    Match::Output
  } else if path.is_dir() {
    Match::Directory
  } else {
    Match::Other
  }
}

/// Refuse a bullet that names a directory: one that ends in `/`, or an absolute path that is a directory now. A
/// repo-less relative path resolves under the run directory, which does not exist at dispatch, so only its trailing
/// `/` is checked.
fn refuse_directory(entry: &str) -> anyhow::Result<()> {
  let names_directory =
    entry.ends_with('/') || (Path::new(entry).is_absolute() && classify(Path::new(entry)) == Match::Directory);
  if names_directory {
    let dir = entry.trim_end_matches('/');
    bail!(
      "expected output '{entry}' names a directory; Expected Outputs takes files: list a file or a glob such as \
       '{dir}/*'"
    );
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

/// An Expected Outputs bullet that the close does not find.
#[derive(Debug, PartialEq, Eq)]
pub enum Unmet {
  /// No match of the bullet exists.
  Absent(String),
  /// Every match of the bullet is a directory, which is not an output.
  DirectoriesOnly(String),
}

impl Unmet {
  /// The line that reports this bullet, without a run prefix.
  fn line(&self) -> String {
    match self {
      Unmet::Absent(entry) => format!("missing expected output: {entry}"),
      Unmet::DirectoriesOnly(entry) => {
        format!("expected output {entry}: matches only directories; Expected Outputs takes files")
      }
    }
  }
}

/// Check each output against the run directory and, for references, the fetched task repository.
pub async fn missing(entries: &[String], run_dir: &Path, repo: Option<&Path>) -> anyhow::Result<Vec<Unmet>> {
  if entries.iter().any(|entry| entry.starts_with("ref:")) {
    let repo = repo.context("expected git references require a task repository")?;
    let fetch = charliebot_core::git::output_async(repo, &["fetch", charliebot_core::git::REMOTE_NAME]).await?;
    if !fetch.status.success() {
      bail!("git fetch failed: {}", String::from_utf8_lossy(&fetch.stderr));
    }
  }
  let mut unmet = Vec::new();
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
        Some(2) => unmet.push(Unmet::Absent(entry.clone())),
        Some(0) => unmet.push(Unmet::Absent(entry.clone())),
        _ => bail!("git ls-remote failed for {reference}: {}", String::from_utf8_lossy(&output.stderr)),
      }
    } else {
      let pattern = if Path::new(entry).is_absolute() {
        entry.clone()
      } else {
        format!("{}/{}", glob::Pattern::escape(run_dir.to_str().context("run path is not UTF-8")?), entry)
      };
      let mut found = false;
      let mut directory_matched = false;
      let mut other_matched = false;
      for result in glob::glob(&pattern)? {
        match classify(&result?) {
          Match::Output => {
            found = true;
            break;
          }
          Match::Directory => directory_matched = true,
          Match::Other => other_matched = true,
        }
      }
      if !found && directory_matched && !other_matched {
        unmet.push(Unmet::DirectoriesOnly(entry.clone()));
      } else if !found {
        unmet.push(Unmet::Absent(entry.clone()));
      }
    }
  }
  Ok(unmet)
}

/// The automatic delivery summary and any reason the delivery cannot be completed.
pub struct Assessment {
  pub summary: String,
  pub blockers: Vec<String>,
}

struct OutputCheck {
  unmet: Vec<Unmet>,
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
        for unmet in check.unmet {
          add_line(format!("run {run_id}: {}", unmet.line()), true);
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
      check.unmet.iter().map(Unmet::line).collect::<Vec<_>>()
    }
    Err(error) => vec![format!("checking expected outputs failed: {error:#}")],
  };
  if run.kind == RunKind::Review && delivery_mode::of_task(meta.task.as_ref()) == Delivery::Branch {
    // The delegator reads this report, not the completion evidence, so the report states what the delivery left.
    notes.push(format!(
      "approved, not landed: the task spec declares branch delivery, so the reviewed task branch is published on \
       origin and {} did not move",
      meta.task.as_ref().and_then(|task| task.base_branch.as_deref()).unwrap_or("the base branch")
    ));
  }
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
  let run_dir = store.run_dir(&meta.id, &declaring.id);
  Ok(OutputCheck { unmet: missing(&entries, &run_dir, repo).await?, declaration_missing })
}

#[cfg(test)]
mod tests {
  use super::*;

  fn validate_implement(spec: &str, repo: Option<&str>) -> anyhow::Result<()> {
    validate(spec, TaskType::Implement, repo)
  }

  #[test]
  fn declaration_is_required_and_none_cannot_hide_outputs() {
    assert!(validate_implement("## Goal\nexample", None).is_err());
    assert!(validate_implement("## Expected Outputs\n", None).is_err());
    assert!(validate_implement("## Expected Outputs\n- (none)\n- x", None).is_err());
    assert!(validate_implement("## Expected Outputs\n- ref:refs/heads/invalid name", None).is_err());
    assert!(parse("## Expected Outputs\n- ref:refs/heads/invalid name").is_err());
    assert_eq!(
      parse("## Expected Outputs\n- ref:refs/heads/main").unwrap(),
      Some(vec!["ref:refs/heads/main".to_string()])
    );
    assert!(validate_implement("## Expected Outputs\n- ref:refs/tags/v1", None).is_err());
    assert!(validate_implement("## Expected Outputs\n- (none)\n## Expected Outputs\n- x", None).is_err());
    assert_eq!(parse("## Expected Outputs\n- (none)\n").unwrap(), Some(vec![]));
    assert_eq!(parse("old task").unwrap(), None);
  }

  #[test]
  fn prose_line_is_refused_at_dispatch_with_its_text_named() {
    let error =
      validate_implement("## Expected Outputs\n- The landed commit is complete.", None).unwrap_err().to_string();
    assert!(error.contains("expected output 'The landed commit is complete.' is not an accepted form"), "{error}");
    assert!(error.contains(ACCEPTED_FORMS), "{error}");
  }

  #[test]
  fn relative_paths_without_a_separator_are_refused_as_prose_or_uncheckable_names() {
    for entry in ["The report is complete.", "report with spaces.md"] {
      let error = validate_implement(&format!("## Expected Outputs\n- {entry}"), None).unwrap_err().to_string();
      assert!(error.contains(&format!("expected output '{entry}' is not an accepted form")), "{error}");
      assert!(error.contains(ACCEPTED_FORMS), "{error}");
    }
  }

  #[test]
  fn paths_globs_refs_and_none_are_accepted() {
    validate_implement("## Expected Outputs\n- /tmp/report.md", None).unwrap();
    validate_implement("## Expected Outputs\n- /tmp/report with spaces.md", None).unwrap();
    validate_implement("## Expected Outputs\n- /tmp/report (draft).md", None).unwrap();
    validate_implement("## Expected Outputs\n- /tmp/loops/*/iter_*.md", None).unwrap();
    validate_implement("## Expected Outputs\n- artifacts/report with spaces.md", None).unwrap();
    validate_implement("## Expected Outputs\n- ref:refs/heads/main", Some("/synthetic/repo")).unwrap();
    validate_implement("## Expected Outputs\n- ref:refs/heads/main", Some("/synthetic/repo")).unwrap();
    validate_implement("## Expected Outputs\n- ref:refs/heads/feature@team", Some("/synthetic/repo")).unwrap();
    validate_implement("## Expected Outputs\n- ref:refs/heads/main (commit). Extra sentence.", Some("/synthetic/repo"))
      .unwrap();
    validate_implement("## Expected Outputs\n- (none)", None).unwrap();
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

    validate_implement(&spec, None).unwrap();
    let parsed = parse(&spec).unwrap().unwrap();
    assert_eq!(parsed.as_slice(), std::slice::from_ref(&target));
    assert!(missing(&parsed, root.path(), None).await.unwrap().is_empty());

    for annotation in [" Extra sentence.", ". Extra sentence."] {
      let sentence = format!("## Expected Outputs\n- {target}{annotation}\n");
      assert_eq!(parse(&sentence).unwrap(), Some(vec![target.clone()]));
    }

    let relative_path = root.path().join("artifacts/report.md");
    std::fs::create_dir_all(relative_path.parent().unwrap()).unwrap();
    std::fs::write(&relative_path, "X\n").unwrap();
    let relative_spec = "## Expected Outputs\n- artifacts/report.md First line: X.\n";
    validate(relative_spec, TaskType::ScriptRun, None).unwrap();
    let relative_entries = parse(relative_spec).unwrap().unwrap();
    assert_eq!(relative_entries, ["artifacts/report.md"]);
    assert!(missing(&relative_entries, root.path(), None).await.unwrap().is_empty());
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
    let error =
      validate_implement("## Expected Outputs\n- examplehost:~/scripts/out.txt", None).unwrap_err().to_string();
    assert!(error.contains("expected output 'examplehost:~/scripts/out.txt' is a remote path"), "{error}");
    assert!(error.contains(ACCEPTED_FORMS), "{error}");
    assert!(parse("## Expected Outputs\n- examplehost:scripts/out.txt").is_err());
    assert_eq!(
      parse("## Expected Outputs\n- /tmp/examplehost:scripts/out.txt").unwrap(),
      Some(vec!["/tmp/examplehost:scripts/out.txt".to_string()])
    );
  }

  // TaskType is enumerated at metadata.rs:215-239; route rules pair repo_path and base_branch at routes.rs:282-292.
  // The worker cwd is its worktree when present and otherwise its run directory (`execute_worker_run`, in
  // execution/run_turns.rs). For local repo tasks, `build_work_context` (execution/context.rs) prepares the worktree
  // and passes its path into the prompt; the token is in spawner_prompt.rs:353-367 and the rendered path is in
  // prompts/worker.md:32,64. Remote improve-host tasks prepare no local worktree and run through the remote launcher
  // (`build_work_context`; worker.rs:630-637), so their run-dir relative target also differs from the output location
  // (remote scratch is task_base.md:132-143). Repo-less task bodies omit repo bindings (`build_work_context`);
  // cold-read reads the supplied page (`build_work_context`, `build_step_context`). Verify and cold-read are repo-less
  // by routes.rs:282-287. Close matches a
  // relative entry under the run directory (expected_outputs.rs `missing`). A process receives its cwd, not a
  // write-root sandbox (worker.rs:736-740); backend CLI flags disable sandbox or permission prompts
  // (agents/cli_base.rs:18-20, claude_code.rs:95; codex backend.rs:164-174; gemini_cli.rs:38-46; devin_cli.rs:84-90;
  // antigravity_cli.rs:61-65).
  // The local write boundary and verify's read-only rule are prompt text (worker.md:50-95, prompts/verify.md:2,4); they
  // do not prohibit dispatching an output.
  //
  // task type     --repo  execution location and disclosed path          relative output
  // implement     yes     local worktree or remote scratch                refused: close uses run dir
  // implement     no      run dir cwd; task body                           accepted
  // quick-edit    yes     worktree; path passed in prompt                 refused: close uses run dir
  // quick-edit    no      run dir cwd; task body                           accepted
  // script-run    yes     worktree; path passed in prompt                 refused: close uses run dir
  // script-run    no      run dir cwd; task body                           accepted
  // verify        yes     invalid by routes.rs:282-287                    n/a
  // verify        no      run dir cwd; task body; read-only is prompt      accepted
  // cold-read      yes     invalid by routes.rs:282-287                    n/a
  // cold-read      no      run dir cwd; page and questions                  accepted
  //
  // The task type is exhaustive in validate so a new type gets a reviewed row; repo presence determines whether the
  // run directory is its cwd. CLI and service dispatch use this validator (delegate.rs:244, routes.rs:398,575).

  #[test]
  fn replay_23611_home_path_is_refused_and_an_absolute_probe_path_is_accepted() {
    let error =
      validate_implement("## Expected Outputs\n- ~/scripts/probe/out.txt", Some("/synthetic/repo")).unwrap_err();
    assert!(error.to_string().contains("expected output '~/scripts/probe/out.txt' is not an accepted form"), "{error}");
    validate_implement("## Expected Outputs\n- /synthetic/probe/out.txt", Some("/synthetic/repo")).unwrap();
  }

  #[test]
  fn replay_24121_run_relative_script_run_output_is_refused() {
    let error =
      validate("## Expected Outputs\n- artifacts/report.md", TaskType::ScriptRun, Some("/synthetic/repo")).unwrap_err();
    assert!(error.to_string().contains("script-run task with --repo runs from a separate work location"), "{error}");
    assert!(error.to_string().contains("Acceptance Tests"), "{error}");
    assert!(error.to_string().contains("final response"), "{error}");
    assert!(error.to_string().contains("ref:refs/<name>"), "{error}");
  }

  #[test]
  fn replay_24368_verify_file_output_is_accepted_as_an_absolute_path() {
    // verify is repo-less; its read-only rule is prompt text, so no code path refuses a declared file.
    validate("## Expected Outputs\n- /synthetic/verify/finding.md", TaskType::Verify, None).unwrap();
  }

  #[test]
  fn replay_24378_implement_absolute_output_outside_the_worktree_is_accepted() {
    validate_implement("## Expected Outputs\n- /synthetic/outside-worktree/report.md", Some("/synthetic/repo"))
      .unwrap();
  }

  #[test]
  fn replay_24443_implement_run_relative_artifact_is_refused() {
    let error = validate_implement("## Expected Outputs\n- artifacts/report.md", Some("/synthetic/repo")).unwrap_err();
    assert!(error.to_string().contains("implement task with --repo runs from a separate work location"), "{error}");
  }

  #[test]
  fn replay_24548_worktree_relative_directory_is_refused() {
    let error = validate_implement("## Expected Outputs\n- work/report.md", Some("/synthetic/repo")).unwrap_err();
    assert!(error.to_string().contains("implement task with --repo runs from a separate work location"), "{error}");
  }

  #[test]
  fn replay_24243_prose_sentence_is_refused() {
    let error = validate_implement("## Expected Outputs\n- The landed commit was merged.", None).unwrap_err();
    assert!(error.to_string().contains("is not an accepted form"), "{error}");
  }

  #[test]
  fn replay_24423_commit_id_after_a_target_is_refused() {
    for line in ["origin/improve/CHN-860 = 2ff0d04", "/synthetic/out.md = 2ff0d04", "ref:refs/heads/x@2ff0d04"] {
      let error = validate_implement(&format!("## Expected Outputs\n- {line}"), Some("/synthetic/repo")).unwrap_err();
      assert!(error.to_string().contains("is not an accepted form"), "{line}: {error}");
    }
  }

  #[test]
  fn plain_paths_globs_refs_none_and_annotated_paths_still_pass() {
    validate("## Expected Outputs\n- artifacts/report.md", TaskType::ScriptRun, None).unwrap();
    validate_implement("## Expected Outputs\n- /synthetic/out/*.md", None).unwrap();
    validate_implement("## Expected Outputs\n- ref:refs/heads/main", Some("/synthetic/repo")).unwrap();
    validate_implement("## Expected Outputs\n- (none)", None).unwrap();
    assert_eq!(
      parse("## Expected Outputs\n- /synthetic/out.md (first line: a = b). Extra sentence.").unwrap(),
      Some(vec!["/synthetic/out.md".to_string()])
    );
  }

  #[test]
  fn all_task_types_accept_relative_outputs_only_when_repo_less() {
    let spec = "## Expected Outputs\n- artifacts/report.md";
    for task_type in
      [TaskType::Implement, TaskType::QuickEdit, TaskType::ScriptRun, TaskType::Verify, TaskType::ColdRead]
    {
      validate(spec, task_type, None).unwrap();
    }
    for task_type in [TaskType::Implement, TaskType::QuickEdit, TaskType::ScriptRun] {
      let error = validate(spec, task_type, Some("/synthetic/repo")).unwrap_err();
      assert!(error.to_string().contains(&format!("{} task with --repo", task_type.as_str())), "{error}");
    }
  }

  #[test]
  fn conclusion_paragraph_stops_on_crlf_and_whitespace_only_lines() {
    assert_eq!(first_paragraph("First line\r\ncontinued\r\n  \r\nSecond paragraph."), "First line\ncontinued");
  }

  #[tokio::test]
  async fn files_must_match_regular_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("artifacts/nested")).unwrap();
    std::fs::write(dir.path().join("artifacts/gate.txt"), "evidence").unwrap();
    let root = glob::Pattern::escape(dir.path().to_str().unwrap());
    let absent = format!("{root}/artifacts/missing*");
    let directory_glob = format!("{root}/artifacts/nested*");
    let directory = format!("{root}/artifacts/nested");
    let entries = vec![format!("{root}/artifacts/*.txt"), absent.clone(), directory_glob.clone(), directory.clone()];
    assert_eq!(
      missing(&entries, dir.path(), None).await.unwrap(),
      [Unmet::Absent(absent), Unmet::DirectoriesOnly(directory_glob), Unmet::DirectoriesOnly(directory)]
    );
  }

  #[test]
  fn directory_bullets_are_refused_at_dispatch_and_their_glob_passes() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("rule415_count");
    std::fs::create_dir(&dir).unwrap();
    let dir = dir.to_str().unwrap();
    for bullet in [dir.to_string(), format!("{dir}/")] {
      let error = validate_implement(&format!("## Expected Outputs\n- {bullet}"), None).unwrap_err().to_string();
      assert!(error.contains(&format!("expected output '{bullet}' names a directory")), "{error}");
      assert!(
        error.contains(&format!("Expected Outputs takes files: list a file or a glob such as '{dir}/*'")),
        "{error}"
      );
    }
    validate_implement(&format!("## Expected Outputs\n- {dir}/*"), None).unwrap();
    let relative = validate("## Expected Outputs\n- artifacts/", TaskType::ScriptRun, None).unwrap_err().to_string();
    assert!(relative.contains("expected output 'artifacts/' names a directory"), "{relative}");
  }

  #[tokio::test]
  async fn the_close_finds_an_existing_absolute_output() {
    let root = tempfile::tempdir().unwrap();
    let run_dir = root.path().join("run-[wild]*?");
    std::fs::create_dir(&run_dir).unwrap();
    std::fs::write(run_dir.join("result.txt"), "evidence").unwrap();
    let present = format!("{}/result.txt", glob::Pattern::escape(run_dir.to_str().unwrap()));
    let absent = format!("{}/absent.txt", glob::Pattern::escape(run_dir.to_str().unwrap()));
    assert_eq!(missing(&[present, absent.clone()], &run_dir, None).await.unwrap(), [Unmet::Absent(absent)]);
  }

  #[tokio::test]
  async fn repo_less_script_run_relative_output_resolves_under_its_run_directory() {
    let root = tempfile::tempdir().unwrap();
    let run_dir = root.path().join("run");
    std::fs::create_dir_all(run_dir.join("artifacts")).unwrap();
    std::fs::write(run_dir.join("artifacts/report.md"), "report\n").unwrap();
    let spec = "## Expected Outputs\n- artifacts/report.md";

    validate(spec, TaskType::ScriptRun, None).unwrap();
    let entries = parse(spec).unwrap().unwrap();
    assert!(missing(&entries, &run_dir, None).await.unwrap().is_empty());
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
    assert_eq!(missing(&output, dir.path(), Some(&repo)).await.unwrap(), [Unmet::Absent(output[1].clone())]);
    git(&repo, &["tag", "release"]);
    git(&repo, &["push", "origin", "refs/tags/release"]);
    git(&repo, &["tag", "-d", "release"]);
    assert!(missing(&output, dir.path(), Some(&repo)).await.unwrap().is_empty());
  }
}
