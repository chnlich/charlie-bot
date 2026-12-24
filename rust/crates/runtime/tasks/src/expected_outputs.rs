//! Parsing and checking the outputs declared by a task spec.

use std::path::Path;

use anyhow::{Context, anyhow, bail};
use glob::Pattern;

use crate::expected_outputs_roots::refuse_tmpfs_entries;
use charliebot_store::Store;
use charliebot_store::StoreResult;
use charliebot_store::metadata::{SessionMetadata, TaskSpec, TaskType};
use charliebot_store::run_records::{RunKind, RunRecord};

use crate::completion_evidence::{CompletionEvidence, RUN_REF_PREFIX, SequenceCloseOutcome};
use crate::delivery_mode::{self, Delivery};
use crate::expected_outputs_worktree::refuse_worktree_path;

/// The forms one `## Expected Outputs` line may take. Dispatch refusals and `charliebot delegate --help` state these
/// forms from this constant, so the forms are named in one place.
pub const ACCEPTED_FORMS: &str = concat!(
  "absolute path or non-recursive glob of files outside the worktree directory, no space; ",
  "ref:refs/heads/<branch> on origin, no space; or only - (none)"
);

/// The heading of the section.
pub const HEADING: &str = "## Expected Outputs";
/// The line that declares no output.
const NONE_LINE: &str = "- (none)";
/// The section of a spec that declares no output.
pub const NONE_SECTION: &str = concat!("## Expected Outputs\n", "- (none)");

/// The turn-end check that hands a worker's missing outputs back in its own turn. The turn-end hook list names it.
pub const TURN_END_CHECK: &str = "expected-outputs";

fn section_format() -> String {
  format!(
    "task spec requires ## Expected Outputs with one '- ' line per output, each one of: {ACCEPTED_FORMS}"
  )
}

/// Refuse one line. `reason` names the rule the line breaks, and the line is named so its author finds it.
fn refused_line(text: &str, reason: &str) -> anyhow::Error {
  anyhow!(
    "expected output '{text}' is not an accepted form: {reason}; each line must be one of: {ACCEPTED_FORMS}"
  )
}

/// A line that names a commit id. A state that holds only after landing is checked by Acceptance Tests, not here.
fn commit_id_refused(item: &str) -> anyhow::Error {
  anyhow!(
    "expected output '{item}' is not an accepted form: it names a commit id or '='; a state that holds only after \
     landing belongs in Acceptance Tests; each line must be one of: {ACCEPTED_FORMS}"
  )
}

fn has_commit_id_suffix(reference: &str) -> bool {
  reference.rsplit_once('@').is_some_and(|(_, suffix)| {
    (7..=64).contains(&suffix.len()) && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
  })
}

/// Parse the declared outputs. A missing section is returned separately for tasks already in flight. Dispatch and the
/// close both read each item through the same parser.
pub fn parse(spec: &str) -> anyhow::Result<Option<Vec<String>>> {
  if spec.lines().filter(|line| line.trim_end() == HEADING).count() > 1 {
    bail!(section_format());
  }
  let mut lines = spec.lines();
  if !lines.any(|line| line.trim_end() == HEADING) {
    return Ok(None);
  }
  let mut entries = Vec::new();
  let section = lines.take_while(|line| !line.starts_with("## "));
  for line in section {
    let line = line.trim();
    if line.is_empty() {
      continue;
    }
    let Some(entry) = line.strip_prefix("- ").map(str::trim).filter(|entry| !entry.is_empty())
    else {
      bail!(refused_line(line, "each line is a '- ' bullet that holds one entry"));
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

/// `spec` with `output` declared: a missing section is appended, `- (none)` is replaced, and a spec that already
/// declares `output` is returned unchanged. The caller validates the result.
pub fn with_output(spec: &str, output: &str) -> anyhow::Result<String> {
  let Some(outputs) = parse(spec)? else {
    return Ok(format!("{spec}\n\n{HEADING}\n- {output}\n"));
  };
  if outputs.iter().any(|declared| declared == output) {
    return Ok(spec.to_string());
  }
  let mut lines = spec.lines().map(str::to_string).collect::<Vec<_>>();
  let heading =
    lines.iter().position(|line| line.trim_end() == HEADING).expect("parsed section exists");
  let end = lines
    .iter()
    .enumerate()
    .skip(heading + 1)
    .find_map(|(index, line)| line.starts_with("## ").then_some(index))
    .unwrap_or(lines.len());
  if outputs.is_empty() {
    let none = lines[heading + 1..end]
      .iter()
      .position(|line| line.trim() == NONE_LINE)
      .map(|index| heading + 1 + index)
      .expect("the empty output declaration is - (none)");
    lines[none] = format!("- {output}");
  } else {
    lines.insert(end, format!("- {output}"));
  }
  let mut joined = lines.join("\n");
  if spec.ends_with('\n') {
    joined.push('\n');
  }
  Ok(joined)
}

/// Parse one bullet into an absolute path or glob, a git reference, or `(none)`. The bullet is the whole entry: a
/// space, a `$`, a `host:` prefix, a recursive glob, or a relative form is refused, so the close matches exactly what
/// the author wrote.
fn parse_item(item: &str) -> anyhow::Result<String> {
  if item == "(none)" {
    return Ok(item.to_string());
  }
  if let Some(reference) = item.strip_prefix("ref:") {
    if reference.chars().any(char::is_whitespace) {
      bail!(refused_line(item, "it has a space, so a note or prose follows the reference"));
    }
    // The close checks a ref's existence on origin and never compares its commit, so a commit id is refused.
    if reference.contains('=') || has_commit_id_suffix(reference) {
      bail!(commit_id_refused(item));
    }
    if !reference.starts_with("refs/") || !charliebot_core::git::ref_name_is_valid(reference)? {
      bail!(refused_line(item, "a git reference is ref:refs/heads/<branch> on origin"));
    }
    if !reference.starts_with(charliebot_core::git::HEADS_REF_PREFIX) {
      bail!(refused_line(
        item,
        "only refs/heads/ names a branch that a landing can publish; write ref:refs/heads/<branch>"
      ));
    }
    return Ok(item.to_string());
  }
  if item.chars().any(|character| matches!(character, '（' | '）')) {
    bail!(refused_line(
      item,
      "it contains a full-width parenthesis; write only the plain path without inline parenthetical notes"
    ));
  }
  if item.chars().any(char::is_whitespace) {
    bail!(refused_line(item, "it has a space, so it holds a note, prose, or a path with a space"));
  }
  if item.contains('$') {
    bail!(refused_line(item, "it has an unexpanded $VAR; write the expanded absolute path"));
  }
  if let Some(host) = remote_host_prefix(item) {
    bail!(
      "expected output '{item}' is a remote path ({host}:...); declare the local path that the result is fetched to, \
       which the worker fetches before the run ends; each line must be one of: {ACCEPTED_FORMS}"
    );
  }
  if item.contains("**") {
    bail!(refused_line(
      item,
      "** recursive globs are not accepted; use explicit file paths or single-segment * globs"
    ));
  }
  if !Path::new(item).is_absolute() {
    bail!(refused_line(item, "it is not an absolute path"));
  }
  Pattern::new(item).with_context(|| format!("invalid expected output glob {item}"))?;
  Ok(item.to_string())
}

/// Require a valid declaration when admitting a new task.
pub fn validate(spec: &str, repo: Option<&str>) -> anyhow::Result<()> {
  validate_with_allowed(spec, repo, &[])
}

/// Require a valid declaration. A tmpfs output is admitted only inside `allowed` or the configured repository.
pub fn validate_with_allowed(
  spec: &str,
  repo: Option<&str>,
  allowed: &[&Path],
) -> anyhow::Result<()> {
  let entries = parse(spec)?.with_context(section_format)?;
  validate_entries(&entries, repo, allowed)
}

fn validate_entries(
  entries: &[String],
  repo: Option<&str>,
  allowed: &[&Path],
) -> anyhow::Result<()> {
  refuse_tmpfs_entries(entries, repo, allowed)?;
  for entry in entries {
    refuse_directory(entry)?;
  }
  if repo.is_none() && entries.iter().any(|entry| entry.starts_with("ref:")) {
    bail!("expected git references require --repo");
  }
  Ok(())
}

/// Require a valid declaration when a task of `task_type` is admitted. The dispatch paths call this. It applies the
/// task type's own rule on top of `validate`: a verify run is read-only, so it writes no file or ref and declares
/// `- (none)`. It also refuses a file path under `worktree_dir`, because the worktree is removed when its run ends,
/// and a path under a tmpfs root outside `allowed` or the configured repository, because the output would not survive
/// the run.
pub fn validate_for_task(
  spec: &str,
  repo: Option<&str>,
  task_type: TaskType,
  worktree_dir: &Path,
  allowed: &[&Path],
) -> anyhow::Result<Vec<String>> {
  let entries = parse(spec)?.with_context(section_format)?;
  validate_entries(&entries, repo, allowed)?;
  for entry in entries.iter().filter(|entry| !entry.starts_with("ref:")) {
    refuse_worktree_path(entry, worktree_dir)?;
  }
  if task_type == TaskType::Verify
    && let Some(entry) = entries.first()
  {
    bail!(read_only_refusal(entry));
  }
  Ok(entries)
}

fn read_only_refusal(entry: &str) -> anyhow::Error {
  anyhow!(
    "expected output '{entry}' is refused for --task-type verify: a verify run is read-only and writes no file or ref; \
     declare `- (none)`, and its report is its conclusion"
  )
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

/// Refuse a bullet that names a directory: one that ends in `/`, or an absolute path that is a directory now.
fn refuse_directory(entry: &str) -> anyhow::Result<()> {
  let names_directory = entry.ends_with('/')
    || (Path::new(entry).is_absolute() && classify(Path::new(entry)) == Match::Directory);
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
  bytes
    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    .then_some(host)
}

#[cfg(test)]
#[path = "expected_outputs_tests.rs"]
mod regression_tests;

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
  pub fn line(&self) -> String {
    match self {
      Unmet::Absent(entry) => format!("missing expected output: {entry}"),
      Unmet::DirectoriesOnly(entry) => {
        format!("expected output {entry}: matches only directories; Expected Outputs takes files")
      }
    }
  }
}

/// Check each output against the filesystem and, for references, the fetched task repository. The close runs after the
/// run's exit is recorded, so every file the run wrote is on disk. An absolute entry that names an existing file passes
/// as written, even when its name holds glob characters; any other entry is matched as a glob.
pub async fn missing(entries: &[String], repo: Option<&Path>) -> anyhow::Result<Vec<Unmet>> {
  if entries.iter().any(|entry| entry.starts_with("ref:")) {
    let repo = repo.context("expected git references require a task repository")?;
    let fetch =
      charliebot_core::git::output_async(repo, &["fetch", charliebot_core::git::REMOTE_NAME])
        .await?;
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
        _ => {
          bail!("git ls-remote failed for {reference}: {}", String::from_utf8_lossy(&output.stderr))
        }
      }
    } else if !Path::new(entry).is_file() {
      let mut found = false;
      let mut directory_matched = false;
      let mut other_matched = false;
      for result in glob::glob(entry)? {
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
            format!(
              "run {run_id}: task spec has no ## Expected Outputs section; treated as no declared outputs"
            ),
            false,
          );
        }
        for unmet in check.unmet {
          add_line(format!("run {run_id}: {}", unmet.line()), true);
        }
      }
      Err(error) => {
        add_line(format!("checking expected outputs failed for run {run_id}: {error:#}"), true)
      }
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
        summary: format!(
          "{blocker}\n\ncharliebot session conclusion --session {} --run {}",
          meta.id, run.id
        ),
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

/// The outputs of run `run` that the close does not find, checked the way the close checks them.
pub async fn unmet_for_run(
  store: &Store,
  meta: &SessionMetadata,
  run: &RunRecord,
) -> anyhow::Result<Vec<Unmet>> {
  Ok(check_expected_outputs(store, meta, run).await?.unmet)
}

/// The turn-end block that hands the missing outputs of a run back to it: each missing line, then the accepted forms.
pub fn handback_reason(unmet: &[Unmet]) -> String {
  let lines = unmet.iter().map(Unmet::line).collect::<Vec<_>>();
  format!(
    "{}\nWrite each missing output before this turn ends; each Expected Outputs line must be one of: {ACCEPTED_FORMS}",
    lines.join("\n")
  )
}

/// Inspect the outputs the run's declaring spec names and the run's own conclusion.
pub async fn assess(
  store: &Store,
  meta: &SessionMetadata,
  run: &RunRecord,
) -> anyhow::Result<Assessment> {
  let run_dir = store.run_dir(&meta.id, &run.id);
  let checked = check_expected_outputs(store, meta, run).await;
  let conclusion = charliebot_store::run_conclusion::read_run_conclusion(&run_dir)?;
  let mut notes = Vec::new();
  let mut blockers = match checked {
    Ok(check) => {
      if check.declaration_missing {
        notes.push(
          "task spec has no ## Expected Outputs section; treated as no declared outputs"
            .to_string(),
        );
      }
      let lines = check.unmet.iter().map(Unmet::line).collect::<Vec<_>>();
      if !lines.is_empty() {
        let handbacks = crate::turn_handbacks::handbacks(store, &meta.id, &run.id, TURN_END_CHECK)?;
        notes.push(format!("expected output handbacks in run {}: {handbacks}", run.id));
      }
      lines
    }
    Err(error) => vec![format!("checking expected outputs failed: {error:#}")],
  };
  if run.kind == RunKind::Review && delivery_mode::of_task(meta.task.as_ref()) == Delivery::Branch {
    // The delegator reads this report, not the completion evidence, so the report states what the delivery left.
    let base =
      meta.task.as_ref().and_then(|task| task.base_branch.as_deref()).unwrap_or("the base branch");
    let (approved, reason) = crate::branch_delivery::review_approval(store, meta, run).await?;
    notes.push(match approved {
      Some(_) if reason.is_empty() => format!(
        "approved, not landed: the task spec declares branch delivery, so the reviewed task branch is published on \
         origin and {base} did not move"
      ),
      Some(_) => format!("approved for branch delivery: {reason}"),
      None => format!("not approved: {reason}"),
    });
  }
  let paragraph = match conclusion.as_deref().map(str::trim).filter(|text| !text.is_empty()) {
    Some(text) => first_paragraph(text).chars().take(600).collect::<String>(),
    None => {
      blockers.push("run conclusion is empty".to_string());
      "Run conclusion is empty.".to_string()
    }
  };
  let mut summary =
    format!("{paragraph}\n\ncharliebot session conclusion --session {} --run {}", meta.id, run.id);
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
  let work_run_id = run
    .review_of_run_id
    .as_deref()
    .with_context(|| format!("review run {} names no work run", run.id))?;
  store.read_run_sync(session_id, work_run_id)?.with_context(|| {
    format!("review run {} reviews run {work_run_id}, which is not a run of this task", run.id)
  })
}

/// The `## Expected Outputs` entries of the spec `run` answers to: the text of its pinned `task_spec_ref` file — a
/// JSON `TaskSpec`'s `goal` when the file is one — or the session task's goal when the run pins none, parsed the way
/// the close parses it. `None` when that spec has no section. The close and the review-run write boundary read the
/// same declaration through this, and a tmpfs output outside `allowed` or the session task's repository is refused.
pub fn declared_entries(
  run: &RunRecord,
  session_task: Option<&TaskSpec>,
  allowed: &[&Path],
) -> anyhow::Result<Option<Vec<String>>> {
  let spec = match &run.task_spec_ref {
    Some(path) => {
      let text =
        std::fs::read_to_string(path).with_context(|| format!("reading task spec {path}"))?;
      check_pinned_hash(run, path, &text)?;
      if text.trim_start().starts_with('{') {
        serde_json::from_str::<TaskSpec>(&text)
          .with_context(|| format!("parsing task spec {path}"))?
          .goal
      } else {
        text
      }
    }
    None => session_task.map(|task| task.goal.clone()).unwrap_or_default(),
  };
  let Some(entries) = parse(&spec)? else {
    return Ok(None);
  };
  refuse_tmpfs_entries(&entries, session_task.and_then(|task| task.repo_path.as_deref()), allowed)?;
  Ok(Some(entries))
}

/// Fails when the pinned spec file no longer holds the text the run recorded at creation. The close and the review-run
/// write boundary read the declaration from that file, so an edited copy would change what the run must deliver.
fn check_pinned_hash(run: &RunRecord, path: &str, text: &str) -> anyhow::Result<()> {
  let Some(recorded) = &run.task_spec_hash else {
    return Ok(());
  };
  let actual = charliebot_core::text_repr::sha256_hex(text);
  if &actual != recorded {
    bail!(
      "task spec {path} does not match the hash run {} recorded ({recorded}): the pinned spec was edited after the run \
       was created, so its declared outputs cannot be trusted",
      run.id
    );
  }
  Ok(())
}

/// Whether normalized absolute `path` is one of `entries`: the whole path equals an entry or matches it as a glob.
/// `ref:` entries name git references, not paths, and never match. The review-run write boundary reads a declared
/// output through this, the same entries the close checks.
pub fn declares_path(entries: &[String], path: &str) -> bool {
  entries.iter().any(|entry| {
    !entry.starts_with("ref:") && Pattern::new(entry).is_ok_and(|pattern| pattern.matches(path))
  })
}

async fn check_expected_outputs(
  store: &Store,
  meta: &SessionMetadata,
  run: &RunRecord,
) -> anyhow::Result<OutputCheck> {
  let declaring = declaring_run(store, &meta.id, run)?;
  let session_dir = store.session_dir(&meta.id);
  let allowed = [session_dir.as_path(), store.config().charliebot_home.as_path()];
  let parsed = declared_entries(&declaring, meta.task.as_ref(), &allowed)?;
  let declaration_missing = parsed.is_none();
  let entries = parsed.unwrap_or_default();
  let repo = declaring.repo_path.as_deref().map(Path::new);
  Ok(OutputCheck { unmet: missing(&entries, repo).await?, declaration_missing })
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
    // A colon after the first word is prose, not a `host:` prefix.
    for prose in ["The landed commit is complete.", "Note: the file is done."] {
      let error =
        validate(&format!("## Expected Outputs\n- {prose}"), None).unwrap_err().to_string();
      assert!(
        error.contains(&format!("expected output '{prose}' is not an accepted form")),
        "{error}"
      );
      assert!(error.contains(ACCEPTED_FORMS), "{error}");
    }
  }

  #[test]
  fn trailing_note_is_refused_at_dispatch_with_its_line_named() {
    for line in [
      "/synthetic/out/report.md (changed in place)",
      "/synthetic/out/report.md (first line: X). Extra sentence.",
      "/synthetic/out/report.md. Extra sentence.",
    ] {
      let error =
        validate(&format!("## Expected Outputs\n- {line}"), None).unwrap_err().to_string();
      assert!(
        error.contains(&format!("expected output '{line}' is not an accepted form")),
        "{error}"
      );
      assert!(error.contains(ACCEPTED_FORMS), "{error}");
    }
  }

  #[tokio::test]
  async fn full_width_parentheses_are_refused_and_bare_files_are_found() {
    let root = tempfile::tempdir().unwrap();
    let output_dir = root.path().join("artifacts");
    std::fs::create_dir(&output_dir).unwrap();
    let output = output_dir.join("out.md");
    std::fs::write(&output, "evidence").unwrap();
    let output = output.to_str().unwrap().to_string();
    let pattern = format!("{}/*.md", glob::Pattern::escape(output_dir.to_str().unwrap()));
    let validate_in_root = |spec: &str| {
      validate_for_task(
        spec,
        None,
        TaskType::Implement,
        Path::new("/synthetic/worktrees"),
        &[root.path()],
      )
    };

    for item in [
      format!("{output}（中文说明）"),
      format!("{pattern}（输出文件）"),
      "artifacts/out.md（说明）".to_string(),
      format!("{output}（"),
      format!("{output}）"),
    ] {
      let error =
        validate_in_root(&format!("## Expected Outputs\n- {item}")).unwrap_err().to_string();
      assert!(error.contains("full-width parenthesis"), "{error}");
      assert!(error.contains("plain path without inline parenthetical notes"), "{error}");
    }

    for entry in [output, pattern] {
      let spec = format!("## Expected Outputs\n- {entry}");
      let entries = validate_in_root(&spec).unwrap();
      assert!(missing(&entries, None).await.unwrap().is_empty());
    }
  }

  #[test]
  fn unexpanded_variable_is_refused_at_dispatch_with_its_line_named() {
    for entry in ["$HOME/scripts/out.txt", "/synthetic/$RUN_ID/out.txt"] {
      let error =
        validate(&format!("## Expected Outputs\n- {entry}"), None).unwrap_err().to_string();
      assert!(
        error.contains(&format!("expected output '{entry}' is not an accepted form")),
        "{error}"
      );
      assert!(error.contains("unexpanded $VAR"), "{error}");
    }
  }

  #[test]
  fn relative_and_home_relative_entries_are_refused_at_dispatch_with_their_line_named() {
    for entry in ["artifacts/report.md", "~/scripts/probe/out.txt", "rust/src/lib.rs"] {
      let error =
        validate(&format!("## Expected Outputs\n- {entry}"), None).unwrap_err().to_string();
      assert!(
        error.contains(&format!(
          "expected output '{entry}' is not an accepted form: it is not an absolute path"
        )),
        "{error}"
      );
    }
  }

  #[test]
  fn a_line_with_a_space_is_refused_even_when_it_looks_like_a_path() {
    for entry in [
      "/synthetic/report with spaces.md",
      "/synthetic/report (draft).md",
      "ref:refs/heads/main (commit).",
    ] {
      let error = validate(&format!("## Expected Outputs\n- {entry}"), Some("/synthetic/repo"))
        .unwrap_err()
        .to_string();
      assert!(
        error
          .contains(&format!("expected output '{entry}' is not an accepted form: it has a space")),
        "{error}"
      );
    }
  }

  #[test]
  fn paths_globs_refs_and_none_are_accepted() {
    validate("## Expected Outputs\n- /synthetic/report.md", None).unwrap();
    validate("## Expected Outputs\n- /synthetic/loops/*/iter_*.md", None).unwrap();
    validate("## Expected Outputs\n- ref:refs/heads/main", Some("/synthetic/repo")).unwrap();
    validate("## Expected Outputs\n- ref:refs/heads/feature@team", Some("/synthetic/repo"))
      .unwrap();
    validate("## Expected Outputs\n- (none)", None).unwrap();
    assert_eq!(
      parse("## Expected Outputs\n- /synthetic/r.md\n").unwrap(),
      Some(vec!["/synthetic/r.md".to_string()])
    );
  }

  #[test]
  fn remote_paths_are_refused_with_the_accepted_forms() {
    let error = validate("## Expected Outputs\n- examplehost:~/scripts/out.txt", None)
      .unwrap_err()
      .to_string();
    assert!(
      error.contains("expected output 'examplehost:~/scripts/out.txt' is a remote path"),
      "{error}"
    );
    assert!(error.contains(ACCEPTED_FORMS), "{error}");
    assert!(parse("## Expected Outputs\n- examplehost:scripts/out.txt").is_err());
    assert_eq!(
      parse("## Expected Outputs\n- /synthetic/examplehost:scripts/out.txt").unwrap(),
      Some(vec!["/synthetic/examplehost:scripts/out.txt".to_string()])
    );
  }

  /// INC-073 (B3): the spec line named an output that existed and carried a note with no closing period. The parser
  /// kept the note as part of the path, so the close reported the existing output missing. The note line is refused at
  /// dispatch; the bare line names the same file and the close finds it.
  #[tokio::test]
  async fn replay_inc_073_note_after_an_existing_output_is_refused_at_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let output = root.path().join("artifacts/revise_v2_notes.md");
    std::fs::create_dir_all(output.parent().unwrap()).unwrap();
    std::fs::write(&output, "F1 -> v2 section 2\n").unwrap();
    let output = output.to_str().unwrap();
    let noted = format!(
      "## Expected Outputs\n- {output} (finding id -> v2 location, one line each, plus the artifact check result)"
    );
    let validate_in_root = |spec: &str| {
      validate_for_task(
        spec,
        None,
        TaskType::Implement,
        Path::new("/synthetic/worktrees"),
        &[root.path()],
      )
    };
    let error = validate_in_root(&noted).unwrap_err().to_string();
    assert!(error.contains("is not an accepted form"), "{error}");
    let bare = format!("## Expected Outputs\n- {output}");
    validate_in_root(&bare).unwrap();
    let entries = parse(&bare).unwrap().unwrap();
    assert!(missing(&entries, None).await.unwrap().is_empty());
  }

  #[test]
  fn commit_id_after_a_target_is_refused() {
    for line in [
      "origin/improve/CHN-860 = 2ff0d04",
      "/synthetic/out.md = 2ff0d04",
      "ref:refs/heads/x@2ff0d04",
    ] {
      let error =
        validate(&format!("## Expected Outputs\n- {line}"), Some("/synthetic/repo")).unwrap_err();
      assert!(error.to_string().contains("is not an accepted form"), "{line}: {error}");
    }
  }

  #[test]
  fn replay_23611_home_path_is_refused_and_an_absolute_probe_path_is_accepted() {
    let error = validate("## Expected Outputs\n- ~/scripts/probe/out.txt", Some("/synthetic/repo"))
      .unwrap_err();
    assert!(
      error
        .to_string()
        .contains("expected output '~/scripts/probe/out.txt' is not an accepted form"),
      "{error}"
    );
    validate("## Expected Outputs\n- /synthetic/probe/out.txt", Some("/synthetic/repo")).unwrap();
  }

  /// A read-only verify declared a file output that its prompt forbids it to write, so the close found the
  /// file missing. Dispatch refuses a file or ref for verify; its report is its conclusion, declared as `- (none)`.
  #[test]
  fn verify_file_or_ref_output_is_refused_at_dispatch_and_none_is_accepted() {
    let file = "## Expected Outputs\n- /synthetic/verify/finding.md";
    let worktrees = Path::new("/synthetic/worktrees");
    let error =
      validate_for_task(file, None, TaskType::Verify, worktrees, &[]).unwrap_err().to_string();
    assert!(
      error.contains(
        "expected output '/synthetic/verify/finding.md' is refused for --task-type verify"
      ),
      "{error}"
    );
    assert!(
      validate_for_task(
        "## Expected Outputs\n- ref:refs/heads/main",
        Some("/synthetic/repo"),
        TaskType::Verify,
        worktrees,
        &[]
      )
      .is_err()
    );
    validate_for_task("## Expected Outputs\n- (none)", None, TaskType::Verify, worktrees, &[])
      .unwrap();
    validate_for_task(file, None, TaskType::Implement, worktrees, &[]).unwrap();
  }

  #[test]
  fn replay_24378_implement_absolute_output_outside_the_worktree_is_accepted() {
    validate(
      "## Expected Outputs\n- /synthetic/outside-worktree/report.md",
      Some("/synthetic/repo"),
    )
    .unwrap();
  }

  #[test]
  fn an_output_inside_the_task_worktree_is_refused_at_dispatch_and_a_run_path_passes() {
    let root = tempfile::tempdir().unwrap();
    let worktrees = root.path().join("worktrees");
    let inside = worktrees.join("charliebot-task-one/report.md");
    let run_dir = root.path().join("sessions/s1/data/runs/r1/report.md");
    let spec = |path: &Path| format!("## Expected Outputs\n- {}", path.display());
    let error =
      validate_for_task(&spec(&inside), None, TaskType::Implement, &worktrees, &[root.path()])
        .unwrap_err()
        .to_string();
    assert!(error.contains("is inside the task worktree directory"), "{error}");
    assert!(
      error.contains("declare a path under the session directory or the run directory"),
      "{error}"
    );
    validate_for_task(&spec(&run_dir), None, TaskType::Implement, &worktrees, &[root.path()])
      .unwrap();
  }

  /// Only branches can be landed, so every other valid Git namespace is refused at dispatch.
  #[test]
  fn non_branch_refs_are_refused_at_dispatch_and_a_branch_ref_passes() {
    for line in [
      "ref:refs/remotes/origin/main",
      "ref:refs/tags/v1",
      "ref:refs/notes/commits",
      "ref:refs/pull/123/head",
      "ref:refs/land-queue/turn",
    ] {
      let error = validate(&format!("## Expected Outputs\n- {line}"), Some("/synthetic/repo"))
        .unwrap_err()
        .to_string();
      assert!(
        error.contains(&format!("expected output '{line}' is not an accepted form")),
        "{error}"
      );
      assert!(error.contains("only refs/heads/ names a branch"), "{error}");
      assert!(error.contains(ACCEPTED_FORMS), "{error}");
    }
    validate("## Expected Outputs\n- ref:refs/heads/main", Some("/synthetic/repo")).unwrap();
    validate("## Expected Outputs\n- ref:refs/heads/feature@team", Some("/synthetic/repo"))
      .unwrap();
  }

  #[test]
  fn replay_24243_prose_sentence_is_refused() {
    let error = validate("## Expected Outputs\n- The landed commit was merged.", None).unwrap_err();
    assert!(error.to_string().contains("is not an accepted form"), "{error}");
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
    let entries = vec![
      format!("{root}/artifacts/*.txt"),
      absent.clone(),
      directory_glob.clone(),
      directory.clone(),
    ];
    assert_eq!(
      missing(&entries, None).await.unwrap(),
      [
        Unmet::Absent(absent),
        Unmet::DirectoriesOnly(directory_glob),
        Unmet::DirectoriesOnly(directory)
      ]
    );
  }

  #[test]
  fn directory_bullets_are_refused_at_dispatch_and_their_glob_passes() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("rule415_count");
    std::fs::create_dir(&dir).unwrap();
    let dir = dir.to_str().unwrap();
    let validate_in_root = |spec: &str| {
      validate_for_task(
        spec,
        None,
        TaskType::Implement,
        Path::new("/synthetic/worktrees"),
        &[root.path()],
      )
    };
    for bullet in [dir.to_string(), format!("{dir}/")] {
      let error =
        validate_in_root(&format!("## Expected Outputs\n- {bullet}")).unwrap_err().to_string();
      assert!(error.contains(&format!("expected output '{bullet}' names a directory")), "{error}");
      assert!(
        error.contains(&format!(
          "Expected Outputs takes files: list a file or a glob such as '{dir}/*'"
        )),
        "{error}"
      );
    }
    validate_in_root(&format!("## Expected Outputs\n- {dir}/*")).unwrap();
  }

  /// An output whose literal path holds glob characters passes when the file exists. Matching it as a glob would miss
  /// it, so the close checks the path as written first.
  #[tokio::test]
  async fn the_close_finds_an_existing_absolute_output() {
    let root = tempfile::tempdir().unwrap();
    let run_dir = root.path().join("run-[wild]*?");
    std::fs::create_dir(&run_dir).unwrap();
    std::fs::write(run_dir.join("result.txt"), "evidence").unwrap();
    let present = run_dir.join("result.txt").to_str().unwrap().to_string();
    let absent = format!("{}/absent.txt", run_dir.to_str().unwrap());
    assert_eq!(missing(&[present, absent.clone()], None).await.unwrap(), [Unmet::Absent(absent)]);
  }

  /// A result that a remote host makes exists only there until the worker fetches it. The close reads this
  /// host's paths, so the declared output is met only by the local copy at the declared path.
  #[tokio::test]
  async fn a_remote_result_is_met_only_by_its_local_copy() {
    let root = tempfile::tempdir().unwrap();
    let local = root.path().join("scripts/run/result.md");
    let entries = [local.to_str().unwrap().to_string()];
    assert_eq!(missing(&entries, None).await.unwrap(), [Unmet::Absent(entries[0].clone())]);
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    std::fs::write(&local, "fetched result").unwrap();
    assert!(missing(&entries, None).await.unwrap().is_empty());
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn references_are_checked_after_fetching_the_remote() {
    fn git(dir: &Path, args: &[&str]) {
      let output =
        std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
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
      &[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "--allow-empty",
        "-m",
        "base",
      ],
    );
    git(&repo, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(&repo, &["push", "origin", "HEAD:refs/heads/main"]);
    let output = vec!["ref:refs/heads/main".to_string(), "ref:refs/tags/release".to_string()];
    assert_eq!(missing(&output, Some(&repo)).await.unwrap(), [Unmet::Absent(output[1].clone())]);
    git(&repo, &["tag", "release"]);
    git(&repo, &["push", "origin", "refs/tags/release"]);
    git(&repo, &["tag", "-d", "release"]);
    assert!(missing(&output, Some(&repo)).await.unwrap().is_empty());
  }

  #[test]
  fn conclusion_paragraph_stops_on_crlf_and_whitespace_only_lines() {
    assert_eq!(
      first_paragraph("First line\r\ncontinued\r\n  \r\nSecond paragraph."),
      "First line\ncontinued"
    );
  }

  #[test]
  fn declared_entries_reads_the_pinned_spec_file_then_the_session_task() {
    fn run(task_spec_ref: Option<&str>) -> RunRecord {
      serde_json::from_value(serde_json::json!({
        "id": "run", "session_id": "session", "kind": "work", "task_spec_ref": task_spec_ref,
      }))
      .unwrap()
    }
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("spec.md");
    std::fs::write(
      &spec,
      "## Goal\nx\n\n## Expected Outputs\n- /synthetic/out/report.md\n- ref:refs/heads/main\n",
    )
    .unwrap();
    assert_eq!(
      declared_entries(&run(Some(spec.to_str().unwrap())), None, &[]).unwrap(),
      Some(vec!["/synthetic/out/report.md".to_string(), "ref:refs/heads/main".to_string()])
    );

    let json_spec = dir.path().join("spec.json");
    std::fs::write(
      &json_spec,
      r###"{"goal": "## Expected Outputs\n- /synthetic/out/glob-*.txt"}"###,
    )
    .unwrap();
    assert_eq!(
      declared_entries(&run(Some(json_spec.to_str().unwrap())), None, &[]).unwrap(),
      Some(vec!["/synthetic/out/glob-*.txt".to_string()])
    );

    let session_task = TaskSpec {
      goal: "## Expected Outputs\n- /synthetic/out/session.md".to_string(),
      ..Default::default()
    };
    assert_eq!(
      declared_entries(&run(None), Some(&session_task), &[]).unwrap(),
      Some(vec!["/synthetic/out/session.md".to_string()])
    );
    assert_eq!(declared_entries(&run(None), None, &[]).unwrap(), None);
  }

  #[test]
  fn declared_entries_refuses_a_pinned_spec_edited_after_its_run_was_created() {
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("spec.md");
    let pinned = "## Goal\nx\n\n## Expected Outputs\n- /synthetic/out/report.md\n";
    std::fs::write(&spec, pinned).unwrap();
    let run = |hash: &str| -> RunRecord {
      serde_json::from_value(serde_json::json!({
        "id": "run", "session_id": "session", "kind": "work",
        "task_spec_ref": spec.to_str().unwrap(), "task_spec_hash": hash,
      }))
      .unwrap()
    };
    let recorded = charliebot_core::text_repr::sha256_hex(pinned);
    assert!(declared_entries(&run(&recorded), None, &[]).unwrap().is_some());
    std::fs::write(&spec, "## Goal\nx\n\n## Expected Outputs\n- /synthetic/out/elsewhere.md\n")
      .unwrap();
    let error =
      declared_entries(&run(&recorded), None, &[]).expect_err("an edited pinned spec fails");
    assert!(error.to_string().contains("does not match the hash"), "{error}");
  }
}
