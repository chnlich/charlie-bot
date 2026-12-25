//! Worker and verify prompt support: the marker-section template reader, token substitution, and the per-task-type
//! workflow section selection.
//!
//! A template splits on its `<!-- section: <id> -->` marker lines. Every call reads the file again, so an edit takes
//! effect on the next launch. A missing file or section fails with the path and the likely cause; there is no
//! embedded-text fallback.

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use charliebot_core::RepoRoot;
use charliebot_core::str_methods::universal_newlines;
use charliebot_core::text_repr::str_repr;
use charliebot_store::metadata::{TaskSpec, TaskType};

use crate::push_guard::task_type_allows_branch_push;
use crate::verify_trailer;

const SECTION_MARKER_PREFIX: &str = "<!-- section: ";
const SECTION_MARKER_SUFFIX: &str = " -->";

/// The worker contract under the checkout's `prompts/`: the file every worker-template reader loads.
pub const WORKER_PROMPT_PATH: &str = "prompts/worker.md";
/// The file name of the worker contract: `WORKER_PROMPT_PATH` is `prompts/` followed by this name.
pub const WORKER_PROMPT_FILE: &str = "worker.md";

/// The canonical plan template under the checkout's `prompts/`: the template the verify contract names, and the
/// template a plan page carries flattened into its own `<style>` block.
pub const PLAN_TEMPLATE_PATH: &str = "prompts/plan_template.html";
/// The file name of the canonical plan template: `PLAN_TEMPLATE_PATH` is `prompts/` followed by this name.
pub const PLAN_TEMPLATE_FILE: &str = "plan_template.html";

/// The base prompt under the checkout's `prompts/`: the shared sections that every managed contract starts from.
pub const TASK_BASE_PROMPT_PATH: &str = "prompts/task_base.md";
/// The file name of the base prompt: `TASK_BASE_PROMPT_PATH` is `prompts/` followed by this name.
pub const TASK_BASE_PROMPT_FILE: &str = "task_base.md";

/// The extraction name a failed worker-template read reports: it names the commit a stale checkout predates. The
/// prompt-body reads of `WORKER_PROMPT_PATH` pass it, so their failure text names one extraction.
pub const WORKER_PROMPT_EXTRACTION: &str = "worker-prompt";

/// The `{{name}}` tokens of one template, each replaced in order (`str.replace`, never `str.format`).
pub type Tokens = Vec<(&'static str, String)>;

/// The section that holds the repo-less source-files rule (`REPO_LESS_SOURCE_FILES_SECTION`).
pub const REPO_LESS_SOURCE_FILES_SECTION: &str = "task_spec_source_files_repo_less";

/// The section that holds the source-files heading and the bullets that repo and repo-less workers share
/// (`TASK_SPEC_SOURCE_FILES_COMMON_SECTION`).
pub const TASK_SPEC_SOURCE_FILES_COMMON_SECTION: &str = "task_spec_source_files_common";

/// The section that holds the repo worker's write-scope bullet (`TASK_SPEC_SOURCE_FILES_SECTION`).
pub const TASK_SPEC_SOURCE_FILES_SECTION: &str = "task_spec_source_files";

/// A failed template or source read. A read raises either an `OSError` or a `UnicodeDecodeError`; the class name and
/// the text this type reports match that error.
#[derive(Debug)]
pub enum TextReadError {
  Io(io::Error),
  Decode(String),
}

impl TextReadError {
  /// The name of the exception class this failure raises.
  pub fn class_name(&self) -> &'static str {
    match self {
      Self::Io(error) => match error.kind() {
        ErrorKind::NotFound => "FileNotFoundError",
        ErrorKind::PermissionDenied => "PermissionError",
        ErrorKind::IsADirectory => "IsADirectoryError",
        ErrorKind::NotADirectory => "NotADirectoryError",
        _ => "OSError",
      },
      Self::Decode(_) => "UnicodeDecodeError",
    }
  }

  /// The text of the exception for a read of `path`.
  pub fn error_text(&self, path: &Path) -> String {
    match self {
      Self::Io(error) => {
        charliebot_core::os_error::errno_text(error, &str_repr(&path.display().to_string()))
          .unwrap_or_else(|| error.to_string())
      }
      Self::Decode(message) => message.clone(),
    }
  }

  /// The error a feature reports for a failed read of `path`: an OS error keeps its own text, and a file that is not
  /// UTF-8 names its path.
  pub fn into_error(self, path: &Path) -> anyhow::Error {
    match self {
      Self::Io(error) => anyhow::Error::new(error),
      Self::Decode(_) => anyhow::anyhow!("{} is not UTF-8", path.display()),
    }
  }
}

/// Reads a UTF-8 text file the way `Path.read_text(encoding="utf-8")` does: universal newlines turn `\r\n` and a lone
/// `\r` into `\n`.
pub fn read_text(path: &Path) -> Result<String, TextReadError> {
  decode_text(fs::read(path).map_err(TextReadError::Io)?)
}

/// Reads a prompt document of the served tree: the file at `RepoRoot::served_path`, decoded as `read_text` decodes a
/// file.
pub fn read_prompt_text(repo: &RepoRoot, path: &str) -> Result<String, TextReadError> {
  decode_text(fs::read(repo.served_path(path)).map_err(TextReadError::Io)?)
}

fn decode_text(bytes: Vec<u8>) -> Result<String, TextReadError> {
  let text = String::from_utf8(bytes)
    .map_err(|error| TextReadError::Decode(error.utf8_error().to_string()))?;
  Ok(universal_newlines(&text))
}

/// A managed instruction source that is unavailable, malformed, or hash-invalid. The message names the source and the
/// reason. It blocks the launch: the queued run and its inputs stay untouched. An unreadable prompt document (one that
/// cannot be read or parsed) is the kind a work or review launch retries (`is_unreadable`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPromptError {
  message: String,
  unreadable: bool,
}

impl TaskPromptError {
  pub fn new(message: impl Into<String>) -> Self {
    Self { message: message.into(), unreadable: false }
  }

  /// A prompt document that cannot be read or parsed.
  pub fn unreadable(message: impl Into<String>) -> Self {
    Self { message: message.into(), unreadable: true }
  }

  pub fn is_unreadable(&self) -> bool {
    self.unreadable
  }
}

impl Display for TaskPromptError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    formatter.write_str(&self.message)
  }
}

impl std::error::Error for TaskPromptError {}

/// The section that states the contract of a task whose record carries no type (`WORKFLOW_NO_REVIEWER_SECTION`).
pub const WORKFLOW_NO_REVIEWER_SECTION: &str = "workflow_no_reviewer";

/// The section that holds the iteration report contract the improve loop renders (`ITERATION_REPORTS_SECTION`).
pub const ITERATION_REPORTS_SECTION: &str = "iteration_reports";

/// The section that holds the improve loop's check of a reported target (`TARGET_CHECK_SECTION`).
pub const TARGET_CHECK_SECTION: &str = "target_check";

/// The section that requires a work run to push its task branch before a task-spec step reads it from origin
/// (`WORKFLOW_ORIGIN_PUSH_SECTION`). The repo workflows of implement and quick-edit render it, and so does the
/// type-less implement that no reviewer follows. A script-run task pushes nothing, and the repo-less workflows have no
/// task branch, so neither renders it.
pub const WORKFLOW_ORIGIN_PUSH_SECTION: &str = "workflow_origin_push";

// The marker-section ids of `prompts/task_base.md` and `prompts/worker.md`. `load_worker_prompt_sections` merges the
// two templates into one section namespace, and `required_worker_sections` lists what that merge must hold, so a
// reader in `prompts` names a section here.

/// The section that states the coding principles a managed contract starts from (`CODING_PRINCIPLES_SECTION`).
pub const CODING_PRINCIPLES_SECTION: &str = "coding_principles";

/// The section that names the profile home (`PROFILE_HOME_SECTION`).
pub const PROFILE_HOME_SECTION: &str = "profile_home";

/// The section that states where a remote host's scratch files go (`REMOTE_SCRATCH_SECTION`).
pub const REMOTE_SCRATCH_SECTION: &str = "remote_scratch";

/// The section that points a writer at the model-text rules (`TEXT_MODEL_READS_SECTION`).
pub const TEXT_MODEL_READS_SECTION: &str = "text_model_reads";

/// The section that states the schema rule every design follows, read by managers and workers
/// (`MINIMAL_SCHEMA_SECTION`).
pub const MINIMAL_SCHEMA_SECTION: &str = "minimal_schema";

/// The section that states the browser-login watch a manager registers while work waits on a login row
/// (`MANAGER_LOGIN_WATCH_SECTION`).
pub const MANAGER_LOGIN_WATCH_SECTION: &str = "manager_login_watch";

/// The section that states the rules a manager and a worker both follow: the waits, the bounded lookups, the local
/// scratch placement and the skills check (`SHARED_RULES_SECTION`).
pub const SHARED_RULES_SECTION: &str = "shared_rules";

/// The section that states a worker's own runtime guards: the blocker report of a wait on a user-only action and the
/// session cgroup of a background job (`WORKER_RUNTIME_GUARDS_SECTION`).
pub const WORKER_RUNTIME_GUARDS_SECTION: &str = "worker_runtime_guards";

/// The section that has a worker search the host's past incidents (`LESSONS_SECTION`). The manager's rule is in
/// `prompts/master.md`.
pub const LESSONS_SECTION: &str = "lessons";

/// The section that names the session (`SESSION_INFO_SECTION`).
pub const SESSION_INFO_SECTION: &str = "session_info";

/// The section that states a worker's role (`ROLE_SECTION`).
pub const ROLE_SECTION: &str = "role";

/// The section that states a dedicated worktree is already created (`INTRO_NEW_SECTION`).
pub const INTRO_NEW_SECTION: &str = "intro_new";

/// The section that states the run continues work in an existing worktree (`INTRO_CONTINUATION_SECTION`).
pub const INTRO_CONTINUATION_SECTION: &str = "intro_continuation";

/// The section that holds the task description (`TASK_SECTION`).
pub const TASK_SECTION: &str = "task";

/// The section that states the worktree persists after the reviewer merges (`WORKTREE_PERSISTENCE_SECTION`).
pub const WORKTREE_PERSISTENCE_SECTION: &str = "worktree_persistence";

/// The section that states the user-decision search and attribution rule (`USER_DECISIONS_SECTION`).
pub const USER_DECISIONS_SECTION: &str = "user_decisions";

/// The section that states how a script-run worker runs and reports the listed test conditions (`TEST_CONDITIONS_SECTION`).
pub const TEST_CONDITIONS_SECTION: &str = "test_conditions";

/// The origin-push section a repo workflow renders for a work run of `task_type`: present only where the push guard
/// admits that run's push (`task_type_allows_branch_push`), so the prompt never asks for a push the guard refuses.
fn origin_push_section(task_type: Option<TaskType>) -> Option<&'static str> {
  task_type_allows_branch_push(task_type).then_some(WORKFLOW_ORIGIN_PUSH_SECTION)
}

/// The persistent workflow sections of a task type, bindings section first (`WORKFLOW_PROMPT_SECTION`). The origin-push
/// section follows the steps where the type may push. Verify and cold-read tasks have no workflow section.
pub fn workflow_prompt_sections(task_type: TaskType) -> Option<Vec<&'static str>> {
  let (lead, closing): (&[&'static str], &'static str) = match task_type {
    TaskType::Implement => (&["worktree_bindings", "workflow_steps"], "workflow_implement"),
    TaskType::QuickEdit => (&["worktree_bindings", "workflow_steps"], "workflow_quick_edit"),
    TaskType::ScriptRun => (&["workflow_script_run_bindings"], "workflow_script_run"),
    TaskType::Verify | TaskType::ColdRead => return None,
  };
  Some(lead.iter().copied().chain(origin_push_section(Some(task_type))).chain([closing]).collect())
}

/// Whether a reviewer run follows a successful work run (`reviewer_run_follows`). A node without a task record is an
/// implement node, and a record whose task type is implement gets a reviewer; every other task takes the
/// non-implement branch. The harness assembly reads the same decision, so a
/// harness cannot promise a reviewer that the after-run branch will not spawn.
pub fn reviewer_run_follows(task: Option<&TaskSpec>) -> bool {
  task.is_none_or(|task| task.task_type == Some(TaskType::Implement))
}

/// The persistent workflow sections of one task, bindings section first. A task record whose type is unset renders
/// the implement workflow; when no reviewer run follows it, the implement STOP line gives way to the type-less
/// contract (`WORKFLOW_NO_REVIEWER_SECTION`).
pub fn task_workflow_sections(task: Option<&TaskSpec>) -> Option<Vec<&'static str>> {
  let task_type = task.and_then(|task| task.task_type).unwrap_or(TaskType::Implement);
  if task_type == TaskType::Implement && !reviewer_run_follows(task) {
    return Some(
      ["worktree_bindings", "workflow_steps"]
        .into_iter()
        .chain(origin_push_section(Some(TaskType::Implement)))
        .chain([WORKFLOW_NO_REVIEWER_SECTION])
        .collect(),
    );
  }
  workflow_prompt_sections(task_type)
}

/// The repo-less workflow sections of a task type (`REPO_LESS_WORKFLOW_SECTION`).
pub fn repo_less_workflow_sections(task_type: TaskType) -> Option<&'static [&'static str]> {
  match task_type {
    TaskType::Implement | TaskType::QuickEdit => Some(&["workflow_repo_less"]),
    TaskType::ScriptRun => Some(&["workflow_script_run"]),
    TaskType::Verify | TaskType::ColdRead => None,
  }
}

/// The persistent workflow rule sections of one work Run (`workflow_rule_section_ids`). The repo case drops the
/// bindings section, which renders per run; a repo-less task with no repo-less workflow falls back to the repo case.
pub fn workflow_rule_section_ids(
  task: Option<&TaskSpec>,
  repo_less: bool,
) -> anyhow::Result<Vec<&'static str>> {
  let task_type = task.and_then(|task| task.task_type).unwrap_or(TaskType::Implement);
  if repo_less && let Some(ids) = repo_less_workflow_sections(task_type) {
    let mut sections = ids.to_vec();
    sections.extend([TASK_SPEC_SOURCE_FILES_COMMON_SECTION, REPO_LESS_SOURCE_FILES_SECTION]);
    return Ok(sections);
  }
  let ids = task_workflow_sections(task)
    .ok_or_else(|| anyhow!("no workflow sections for task type {task_type:?}"))?;
  let mut sections = ids[1..].to_vec();
  sections.extend([TASK_SPEC_SOURCE_FILES_COMMON_SECTION, TASK_SPEC_SOURCE_FILES_SECTION]);
  Ok(sections)
}

/// Every section the worker prompt requires, in the order listed here.
fn required_worker_sections() -> Vec<&'static str> {
  let workflow = [TaskType::Implement, TaskType::QuickEdit, TaskType::ScriptRun]
    .into_iter()
    .filter_map(workflow_prompt_sections)
    .flatten();
  let repo_less = [TaskType::Implement, TaskType::QuickEdit, TaskType::ScriptRun]
    .into_iter()
    .filter_map(repo_less_workflow_sections)
    .flatten()
    .copied();
  let sections = [
    SESSION_INFO_SECTION,
    CODING_PRINCIPLES_SECTION,
    MINIMAL_SCHEMA_SECTION,
    SHARED_RULES_SECTION,
    WORKER_RUNTIME_GUARDS_SECTION,
    REMOTE_SCRATCH_SECTION,
    ROLE_SECTION,
    INTRO_NEW_SECTION,
    INTRO_CONTINUATION_SECTION,
  ]
  .into_iter()
  .chain(workflow)
  .chain(repo_less)
  .chain([
    TASK_SPEC_SOURCE_FILES_COMMON_SECTION,
    REPO_LESS_SOURCE_FILES_SECTION,
    TASK_SPEC_SOURCE_FILES_SECTION,
    WORKFLOW_NO_REVIEWER_SECTION,
    TASK_SECTION,
    ITERATION_REPORTS_SECTION,
    TARGET_CHECK_SECTION,
    WORKTREE_PERSISTENCE_SECTION,
    USER_DECISIONS_SECTION,
    TEST_CONDITIONS_SECTION,
    "memory",
  ]);
  let mut seen = HashSet::new();
  sections.filter(|section| seen.insert(*section)).collect()
}

/// Splits a template into its marker sections and checks each `required` id is present
/// (`load_marker_sections`). `extraction` names the commit the message blames for a stale checkout.
pub fn load_marker_sections(
  repo: &RepoRoot,
  path: &str,
  required: &[&str],
  extraction: &str,
) -> anyhow::Result<HashMap<String, String>> {
  let text = read_prompt_text(repo, path).map_err(|error| match &error {
    TextReadError::Io(io_error) if io_error.kind() == ErrorKind::NotFound => {
      let shown = repo.served_path(path);
      let read_dir = shown.parent().expect("a served file lies in its top-level directory");
      TaskPromptError::unreadable(format!(
        "prompt template not found at {}: the directory it was read from, {}, most likely predates the {extraction} \
         extraction commit",
        shown.display(),
        read_dir.display()
      ))
    }
    _ => TaskPromptError::unreadable(format!("cannot read {path}: {}", error.error_text(Path::new(path)))),
  })?;
  let sections = split_sections(&text);
  let missing: Vec<&str> =
    required.iter().copied().filter(|id| !sections.contains_key(*id)).collect();
  if !missing.is_empty() {
    return Err(
      TaskPromptError::unreadable(format!(
        "{path} is missing required section(s): {} — the prompt document most likely predates the {extraction} \
         extraction commit",
        missing.join(", ")
      ))
      .into(),
    );
  }
  Ok(sections)
}

/// The sections of a template text: each marker line opens a section that runs to the next marker. A later section
/// with the same id replaces an earlier one.
fn split_sections(text: &str) -> HashMap<String, String> {
  let mut sections = HashMap::new();
  let mut current: Option<String> = None;
  let mut lines: Vec<&str> = Vec::new();
  for line in text.split('\n') {
    if line.starts_with(SECTION_MARKER_PREFIX) && line.ends_with(SECTION_MARKER_SUFFIX) {
      if let Some(id) = current.take() {
        sections.insert(id, lines.join("\n"));
      }
      current = Some(marker_id(line).to_string());
      lines.clear();
      continue;
    }
    if current.is_some() {
      lines.push(line);
    }
  }
  if let Some(id) = current {
    sections.insert(id, lines.join("\n"));
  }
  sections
}

/// The id a marker line names. A line too short to hold both markers names the empty id.
fn marker_id(line: &str) -> &str {
  let end = line.len().saturating_sub(SECTION_MARKER_SUFFIX.len()).max(SECTION_MARKER_PREFIX.len());
  &line[SECTION_MARKER_PREFIX.len()..end]
}

/// The worker prompt's sections: `prompts/task_base.md` read first, then `prompts/worker.md`. A section id that both
/// files define is a template error, never a silent override (`load_worker_prompt_sections`).
pub fn load_worker_prompt_sections(repo: &RepoRoot) -> anyhow::Result<HashMap<String, String>> {
  let worker = load_marker_sections(repo, WORKER_PROMPT_PATH, &[], WORKER_PROMPT_EXTRACTION)?;
  let base = load_marker_sections(repo, TASK_BASE_PROMPT_PATH, &[], "task-base-prompt")?;
  let mut duplicate: Vec<&String> = base.keys().filter(|id| worker.contains_key(*id)).collect();
  if !duplicate.is_empty() {
    duplicate.sort();
    let names: Vec<&str> = duplicate.iter().map(|id| id.as_str()).collect();
    return Err(
      TaskPromptError::unreadable(format!(
        "{} and {} both define section(s): {}",
        TASK_BASE_PROMPT_PATH,
        WORKER_PROMPT_PATH,
        names.join(", ")
      ))
      .into(),
    );
  }
  let merged: HashMap<String, String> = base.into_iter().chain(worker).collect();
  let missing: Vec<&str> =
    required_worker_sections().into_iter().filter(|id| !merged.contains_key(*id)).collect();
  if !missing.is_empty() {
    return Err(
      TaskPromptError::unreadable(format!(
        "the worker prompt sections are missing required section(s): {}",
        missing.join(", ")
      ))
      .into(),
    );
  }
  Ok(merged)
}

/// Replaces each token in order (`substitute_tokens`).
pub fn substitute_tokens(template: &str, tokens: &Tokens) -> String {
  tokens.iter().fold(template.to_string(), |text, (token, value)| text.replace(token, value))
}

/// The tokens of `verify.md`: the expected result trailer and the canonical plan template's path (`verify_contract_tokens`).
pub fn verify_contract_tokens(repo: &RepoRoot) -> anyhow::Result<Tokens> {
  let template = resolve_path(&repo.served_path(PLAN_TEMPLATE_PATH))?;
  Ok(vec![
    ("{{result_trailer_expected}}", verify_trailer::verify_result_trailer_expected()),
    ("{{canonical_template_path}}", template.display().to_string()),
  ])
}

/// Canonicalize existing path components, while retaining a missing leaf as an absolute path.
fn resolve_path(path: &Path) -> io::Result<PathBuf> {
  match fs::canonicalize(path) {
    Ok(path) => Ok(path),
    Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
      let Some(name) = path.file_name() else {
        return Err(error);
      };
      let parent =
        path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
      Ok(resolve_path(parent)?.join(name))
    }
    Err(error) => Err(error),
  }
}

/// The tokens of the bindings section: the intro line plus the branch, worktree and repo (`worktree_binding_tokens`).
pub fn worktree_binding_tokens(
  intro_line: &str,
  branch_name: &str,
  base_branch_origin: &str,
  wt_path: &str,
  repo_path: &str,
) -> Tokens {
  vec![
    ("{{intro_line}}", intro_line.to_string()),
    ("{{branch_name}}", branch_name.to_string()),
    ("{{base_branch_origin}}", base_branch_origin.to_string()),
    ("{{wt_path}}", wt_path.to_string()),
    ("{{repo_path}}", repo_path.to_string()),
  ]
}

#[cfg(test)]
mod tests {
  use super::*;

  fn checkout_at(path: &Path) -> RepoRoot {
    RepoRoot::new(Some(path.as_os_str().to_os_string())).expect("repo root is valid")
  }

  #[test]
  fn a_worker_prompt_without_the_origin_push_section_is_refused() {
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("repo root");
    let repo = tempfile::tempdir().expect("temp repo");
    fs::create_dir(repo.path().join("prompts")).expect("prompts dir");
    fs::copy(checkout.join("prompts/task_base.md"), repo.path().join("prompts/task_base.md"))
      .expect("task base");
    let worker = fs::read_to_string(checkout.join(WORKER_PROMPT_PATH)).expect("worker prompt");
    let marker = format!("<!-- section: {WORKFLOW_ORIGIN_PUSH_SECTION} -->");
    let mut kept = String::new();
    let mut skipping = false;
    for line in worker.lines() {
      if line.starts_with("<!-- section:") {
        skipping = line == marker;
      }
      if !skipping {
        kept.push_str(line);
        kept.push('\n');
      }
    }
    assert!(!kept.contains(&marker), "the fixture must drop the section");
    fs::write(repo.path().join(WORKER_PROMPT_PATH), kept)
      .expect("worker prompt without the section");
    let error = load_worker_prompt_sections(&checkout_at(repo.path()))
      .expect_err("a worker prompt lacking the section fails");
    assert!(error.to_string().contains(WORKFLOW_ORIGIN_PUSH_SECTION), "{error}");
  }

  #[test]
  fn missing_worker_prompt_names_the_path_and_the_stale_checkout() {
    let repo = tempfile::tempdir().expect("temp repo");
    let error = load_worker_prompt_sections(&checkout_at(repo.path()))
      .expect_err("a checkout without prompts/worker.md fails");
    let message = error.to_string();
    assert!(message.contains("predates the worker-prompt extraction commit"), "{message}");
    assert!(
      message.contains(&repo.path().join("prompts/worker.md").display().to_string()),
      "{message}"
    );
  }

  #[test]
  #[ignore = "integration"]
  fn missing_plan_template_resolves_to_its_absolute_path() {
    let repo = tempfile::tempdir().expect("temp repo");
    fs::create_dir(repo.path().join("prompts")).expect("prompts dir");
    let tokens = verify_contract_tokens(&checkout_at(repo.path()))
      .expect("a missing template still has a resolved path");
    let actual = tokens
      .iter()
      .find(|(name, _)| *name == "{{canonical_template_path}}")
      .expect("canonical template path token")
      .1
      .as_str();
    assert_eq!(actual, repo.path().join(PLAN_TEMPLATE_PATH).display().to_string());
    assert!(Path::new(actual).is_absolute());
  }
}
