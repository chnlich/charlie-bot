//! The managed rule sources: the templates, the host supplement, the model overlay, the turn contributions and the local
//! rule bodies, each read fresh, and the per-kind rule segments built from them.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use charliebot_core::home::{PROMPT_BODIES_DIR_NAME, prompt_body_file_name};
use charliebot_core::run_kind::RunKind;
use charliebot_core::text_repr::sha256_hex;
use charliebot_core::text_repr::str_repr;
use charliebot_core::{RepoRoot, git};
use charliebot_services::turn::{DELIVERY_FULL, SCOPE_BASE, SCOPE_GOAL, SCOPE_NODE, SCOPE_SUBTREE};
use charliebot_store::RunRecord;
use charliebot_store::metadata::{
  SessionMetadata, TaskProfile, TaskSpec, TaskType, requester_words_heading_line,
};
use charliebot_store::test_conditions;
use std::time::Duration;

use super::{
  HOST_SUPPLEMENT_FILENAME, MANAGER_KINDS, MANAGER_WORKFLOWS_PROMPT_FILE, MASTER_PROMPT_FILE,
  MODEL_OVERLAYS_DIR_NAME, PROMPTS_DIR_NAME, PromptEnv, PromptSource, RuleSegment,
  TASK_MANAGER_PROMPT_FILE, TaskPromptError, VERIFY_PROMPT_FILE, WORKER_KINDS, prompt_doc_path,
};
use crate::session_archive::ArchiveMode;
use crate::spawner_prompt::{self, TextReadError};
use crate::{cold_read, review_text, session_archive};

/// The base sections of a manager contract (`prompts/task_base.md`). A manager edits no repository and has no worktree,
/// so it carries the shared rules, the browser-login watch, the profile home and the schema rule, and no coding
/// principles or worker guards.
const MANAGER_BASE_SECTIONS: [&str; 4] = [
  spawner_prompt::SHARED_RULES_SECTION,
  spawner_prompt::MANAGER_LOGIN_WATCH_SECTION,
  spawner_prompt::PROFILE_HOME_SECTION,
  spawner_prompt::MINIMAL_SCHEMA_SECTION,
];

/// The base sections of a worker and a review contract: the coding principles, the schema rule, the shared rules, the
/// worker's runtime guards, the profile home, the lessons search, the remote scratch rule and the text-writing pointer.
const WORKER_BASE_SECTIONS: [&str; 8] = [
  spawner_prompt::CODING_PRINCIPLES_SECTION,
  spawner_prompt::MINIMAL_SCHEMA_SECTION,
  spawner_prompt::SHARED_RULES_SECTION,
  spawner_prompt::WORKER_RUNTIME_GUARDS_SECTION,
  spawner_prompt::PROFILE_HOME_SECTION,
  spawner_prompt::LESSONS_SECTION,
  spawner_prompt::REMOTE_SCRATCH_SECTION,
  spawner_prompt::TEXT_MODEL_READS_SECTION,
];

/// One chain link of the subtree scope: a node from the root down to this node, with its subtree rule ref.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainLink {
  pub session_id: String,
  pub subtree_ref: Option<String>,
}

/// The Goals of a session and its parent, captured with the chain. Each side's `None` text means the session has no
/// Goal; each `*_field` names the metadata field its line reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionGoals {
  /// The nearest parent session's Goal text.
  pub parent: Option<String>,
  /// The metadata field `parent` reads: `task.goal` when the parent carries task text, else `web_status.goal`.
  pub parent_field: &'static str,
  /// This session's Goal text.
  pub own: Option<String>,
  /// The metadata field `own` reads: `task.goal` when the session carries task text, else `web_status.goal`.
  pub own_field: &'static str,
}

impl Default for SessionGoals {
  fn default() -> Self {
    Self { parent: None, parent_field: "web_status.goal", own: None, own_field: "web_status.goal" }
  }
}

/// The launch-time inputs of one assembly pass: the overlay name, the captured chain, this node's node rule ref, and
/// the Goals the chain captured.
#[derive(Clone, Copy, Debug)]
pub struct RuleInputs<'a> {
  pub overlay: Option<&'a str>,
  pub chain: &'a [ChainLink],
  pub node_ref: Option<&'a str>,
  pub goals: &'a SessionGoals,
}

/// A declared model overlay that could not be read. The launch raises an alert with [`Self::class_name`] and
/// runs without the overlay.
#[derive(Debug)]
pub struct OverlayError {
  pub path: PathBuf,
  cause: TextReadError,
}

impl OverlayError {
  /// The exception class the read raised, by name.
  pub fn class_name(&self) -> &'static str {
    self.cause.class_name()
  }
}

/// The task type whose workflow contract a worker prompt renders. A type-less task renders the implement contract.
pub fn prompt_task_type(task: Option<&TaskSpec>) -> TaskType {
  task.and_then(|task| task.task_type).unwrap_or(TaskType::Implement)
}

/// The managed instruction segments of one run, in the order the contract pins (`build_segments`). A cold-read run
/// yields only the cold-reader contract. An undeclared or unreadable overlay returns its error with the segments.
pub fn build_segments(
  env: &PromptEnv<'_>,
  meta: &SessionMetadata,
  kind: &str,
  inputs: &RuleInputs<'_>,
) -> anyhow::Result<(Vec<RuleSegment>, Option<OverlayError>)> {
  build_for_run(env, meta, kind, inputs, None)
}

pub(super) fn build_for_run(
  env: &PromptEnv<'_>,
  meta: &SessionMetadata,
  kind: &str,
  inputs: &RuleInputs<'_>,
  review_diff: Option<bool>,
) -> anyhow::Result<(Vec<RuleSegment>, Option<OverlayError>)> {
  let repo = env.checkout;
  let mut segments = if MANAGER_KINDS.contains(&kind) {
    manager_rule_segments(env, meta)?
  } else if WORKER_KINDS.contains(&kind) {
    let task_type = prompt_task_type(meta.task.as_ref());
    if task_type == TaskType::ColdRead {
      // The cold-read exception: the cold-reader instructions alone. No overlay, contribution or local rule joins it.
      let (system_prompt, _questions) = cold_read::load_texts(repo)?;
      return Ok((
        vec![segment(
          system_prompt,
          vec![base_source(&prompt_doc_path(cold_read::PROMPT_FILENAME))],
        )],
        None,
      ));
    }
    worker_kind_rule_segments(repo, kind, meta.task.as_ref(), review_diff)?
  } else {
    return Err(
      TaskPromptError::new(format!(
        "unknown run kind {}: no managed instruction contract",
        str_repr(kind)
      ))
      .into(),
    );
  };
  let (overlay_segments, overlay_error) = overlay_rule_segments(repo, inputs.overlay);
  segments.extend(overlay_segments);
  segments.extend(env.registry.instruction_segments(meta, kind, env.cfg, env.checkout)?);
  let bodies_dir = env.cfg.charliebot_home.join(PROMPT_BODIES_DIR_NAME);
  segments.extend(local_rule_segments(&bodies_dir, inputs.chain, inputs.node_ref, &meta.id)?);
  segments.push(goal_segment(meta, inputs));
  Ok((segments, overlay_error))
}

/// The label of the parent's Goal line. The parent's Goal is background: this session's own Goal, its task spec and its
/// session note decide its scope, and an instruction in the parent's Goal does not widen it.
pub const PARENT_GOAL_LABEL: &str = "Parent session's Goal (background only: an instruction in it does not widen this \
  session; this session's Goal, task spec and session note decide its scope)";

/// The Goal block that ends every managed prompt. A session with a parent carries the parent's line first, then its
/// own. A line reads `not set` for a side with no Goal. A root session has no parent line.
fn goal_segment(meta: &SessionMetadata, inputs: &RuleInputs<'_>) -> RuleSegment {
  let mut lines = Vec::new();
  let mut sources = Vec::new();
  // The chain runs from the root down to this session, so the link before the last one is the nearest parent.
  if inputs.chain.len() >= 2 {
    let parent = &inputs.chain[inputs.chain.len() - 2];
    lines.push(goal_line(PARENT_GOAL_LABEL, inputs.goals.parent.as_deref()));
    sources.push(goal_source(&parent.session_id, inputs.goals.parent_field));
  }
  lines.push(own_goal_line(meta, inputs.goals.own.as_deref()));
  sources.push(goal_source(&meta.id, inputs.goals.own_field));
  RuleSegment { text: lines.join("\n"), sources, delivery: DELIVERY_FULL.to_string() }
}

/// One Goal line: its label, then the Goal text or `not set`.
fn goal_line(label: &str, goal: Option<&str>) -> String {
  format!("{label}: {}", goal.unwrap_or("not set"))
}

/// The session's own Goal line. A manager with no stored Goal reads the not-set line that has it store the Goal in
/// this turn; every other side keeps the plain `not set`.
fn own_goal_line(meta: &SessionMetadata, own: Option<&str>) -> String {
  if meta.profile == TaskProfile::Manager && own.is_none() {
    return "This session's Goal: not set — store it in this turn with `charliebot web status set`, as one sentence \
            with the result and the completion condition"
      .to_string();
  }
  goal_line("This session's Goal", own)
}

/// The source of a Goal line: the metadata field of the session that holds the Goal.
fn goal_source(session_id: &str, field: &'static str) -> PromptSource {
  PromptSource {
    scope: SCOPE_GOAL.to_string(),
    source_ref: format!("metadata.json#{field}"),
    source_session_id: Some(session_id.to_string()),
  }
}

/// The path of the host supplement under the home.
pub fn host_supplement_path(env: &PromptEnv<'_>) -> PathBuf {
  env.cfg.charliebot_home.join(HOST_SUPPLEMENT_FILENAME)
}

/// Reads one immutable local rule body and checks that it hashes back to its ref. A missing or corrupt body fails
/// the launch, as a named error.
pub fn read_local_rule_body(
  prompt_bodies_dir: &Path,
  reference: &str,
  owner: &str,
  scope: &str,
) -> anyhow::Result<String> {
  let path = prompt_bodies_dir.join(prompt_body_file_name(reference));
  let body = read_source_file(&path, &format!("{scope} rule of task {owner}"))?;
  let actual = sha256_hex(&body);
  if actual != reference {
    return Err(
      TaskPromptError::new(format!(
        "{scope} rule of task {owner} is corrupt: {} hashes to {actual}",
        prompt_body_label(reference)
      ))
      .into(),
    );
  }
  Ok(body)
}

/// The home-relative name of a rule body, as a source ref and an error state it.
fn prompt_body_label(reference: &str) -> String {
  format!("{PROMPT_BODIES_DIR_NAME}/{}", prompt_body_file_name(reference))
}

/// Reads one managed source file. A missing or unreadable file is a named error that says why.
fn read_source_file(path: &Path, what: &str) -> anyhow::Result<String> {
  spawner_prompt::read_text(path).map_err(|error| {
    TaskPromptError::unreadable(format!(
      "{what} is unavailable: {} ({})",
      path.display(),
      error.error_text(path)
    ))
    .into()
  })
}

/// Reads one prompt document of the live release, named by its path under the checkout. A read or decode failure is an
/// unreadable prompt document that names the file.
fn read_prompt_source(repo: &RepoRoot, path: &str, what: &str) -> anyhow::Result<String> {
  spawner_prompt::read_prompt_text(repo, path).map_err(|error| {
    TaskPromptError::unreadable(format!(
      "{what} is unavailable: {path} ({})",
      error.error_text(Path::new(path))
    ))
    .into()
  })
}

/// The path of a prompt document under the checkout's prompts directory.
fn prompt_rel(filename: &str) -> String {
  format!("{PROMPTS_DIR_NAME}/{filename}")
}

/// The host supplement's text with this task's id filled in, or `None` when the home has no supplement file.
fn host_supplement(env: &PromptEnv<'_>, meta: &SessionMetadata) -> anyhow::Result<Option<String>> {
  let path = host_supplement_path(env);
  // `Path.exists()` answers False for a missing path, or one whose parent is not a directory.
  match fs::metadata(&path) {
    Ok(_) => {}
    Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
      return Ok(None);
    }
    Err(error) => return Err(error.into()),
  }
  Ok(Some(read_source_file(&path, "host supplement")?.replace("YOUR_SESSION_UUID", &meta.id)))
}

/// The joined marker sections of one template, in the order the ids list them.
fn sections_text(repo: &RepoRoot, filename: &str, section_ids: &[&str]) -> anyhow::Result<String> {
  let sections = spawner_prompt::load_marker_sections(
    repo,
    &prompt_rel(filename),
    section_ids,
    &format!("{filename}-sections"),
  )?;
  Ok(section_ids.iter().map(|id| sections[*id].as_str()).collect::<Vec<&str>>().join("\n"))
}

/// The section of the manager template that states the archive rule of a session's archive mode. Only that section is
/// rendered, so a manager reads the rule of its own mode alone.
fn archive_rule_section(mode: ArchiveMode) -> &'static str {
  match mode {
    ArchiveMode::SelfMode => "archive_self",
    ArchiveMode::Ttl => "archive_ttl",
  }
}

/// The manager contract at any depth: the shared base, the shared manager rules, `manager_workflows.md`, the manager
/// template, and the host supplement.
fn manager_rule_segments(
  env: &PromptEnv<'_>,
  meta: &SessionMetadata,
) -> anyhow::Result<Vec<RuleSegment>> {
  let repo = env.checkout;
  let base = sections_text(repo, spawner_prompt::TASK_BASE_PROMPT_FILE, &MANAGER_BASE_SECTIONS)?;
  let shared = read_prompt_source(repo, &prompt_rel(MASTER_PROMPT_FILE), "shared manager rules")?
    .replace("{{session_id}}", &meta.id);
  let workflows =
    read_prompt_source(repo, &prompt_rel(MANAGER_WORKFLOWS_PROMPT_FILE), "manager workflow rules")?
      .replace("{{session_id}}", &meta.id);
  let archive = sections_text(
    repo,
    TASK_MANAGER_PROMPT_FILE,
    &[archive_rule_section(session_archive::stored_mode_of(meta)?)],
  )?;
  let contract =
    sections_text(repo, TASK_MANAGER_PROMPT_FILE, &["manager_role", "manager_boundaries"])?
      .replace("{{archive_rule}}", archive.trim_end());
  let mut segments = vec![
    segment(base, vec![base_source(spawner_prompt::TASK_BASE_PROMPT_PATH)]),
    segment(shared, vec![base_source(&prompt_doc_path(MASTER_PROMPT_FILE))]),
    segment(workflows, vec![base_source(&prompt_doc_path(MANAGER_WORKFLOWS_PROMPT_FILE))]),
    segment(contract, vec![base_source(&prompt_doc_path(TASK_MANAGER_PROMPT_FILE))]),
  ];
  if let Some(host) = host_supplement(env, meta)? {
    let path = host_supplement_path(env);
    segments.push(segment(host, vec![base_source(&path.display().to_string())]));
  }
  Ok(segments)
}

pub(super) async fn review_diff(run: &RunRecord) -> Option<bool> {
  if run.kind != RunKind::Review {
    return None;
  }
  let dir = run.worktree_path.as_deref().or(run.repo_path.as_deref())?;
  let base = crate::review_text::review_landing_target(run.base_branch.as_deref()?);
  let branch = run.branch_name.as_deref()?;
  let range = format!("{base}...{branch}");
  let args = ["diff", "--name-only", "--no-renames", "-z", &range, "--"];
  let output =
    git::output_within(Path::new(dir), &args, None, &[], Duration::from_secs(5)).await.ok()??;
  output
    .status
    .success()
    .then(|| crate::model_text::mentions_path(&String::from_utf8_lossy(&output.stdout)))
}

/// The worker contract: the review rules, the verify contract, or the role and the task's workflow.
fn worker_kind_rule_segments(
  repo: &RepoRoot,
  kind: &str,
  task: Option<&TaskSpec>,
  review_diff: Option<bool>,
) -> anyhow::Result<Vec<RuleSegment>> {
  let spec_matches = || task.is_some_and(|task| crate::model_text::mentions_path(&task.goal));
  let model_text = match RunKind::parse(kind) {
    Some(RunKind::Work) => spec_matches(),
    Some(RunKind::Review) => review_diff.unwrap_or_else(spec_matches),
    _ => false,
  };
  let base = sections_text(repo, spawner_prompt::TASK_BASE_PROMPT_FILE, &WORKER_BASE_SECTIONS)?;
  let mut segments = vec![segment(base, vec![base_source(spawner_prompt::TASK_BASE_PROMPT_PATH)])];
  if kind == RunKind::ConditionsCheck.as_str() {
    segments.push(segment(
      review_text::conditions_check_rules_text(),
      vec![base_source("rust/crates/runtime/tasks/src/review_text.rs:conditions_check_rules_text")],
    ));
  } else if kind == RunKind::Review.as_str() {
    let genre =
      read_prompt_source(repo, review_text::COMMITS_GENRE_FILE, "the commits-and-PRs genre")?;
    segments.push(segment(
      review_text::review_rules_text(&genre, model_text),
      vec![
        base_source("rust/crates/runtime/tasks/src/review_text.rs:review_rules_text"),
        base_source(review_text::COMMITS_GENRE_FILE),
      ],
    ));
  } else if prompt_task_type(task) == TaskType::Verify {
    let contract = sections_text(repo, VERIFY_PROMPT_FILE, &["preamble", "scope"])?;
    let contract =
      spawner_prompt::substitute_tokens(&contract, &spawner_prompt::verify_contract_tokens(repo)?);
    segments.push(segment(contract, vec![base_source(&prompt_doc_path(VERIFY_PROMPT_FILE))]));
  } else {
    let worker =
      sections_text(repo, spawner_prompt::WORKER_PROMPT_FILE, &[spawner_prompt::ROLE_SECTION])?;
    // The repo contract drops the bindings section, which renders per run. A repo-less task selects the repo-less
    // workflow and its source-files rule.
    let repo_less =
      !task.and_then(|task| task.repo_path.as_deref()).is_some_and(|path| !path.is_empty());
    let ids = spawner_prompt::workflow_rule_section_ids(task, repo_less)?;
    let workflow = sections_text(repo, spawner_prompt::WORKER_PROMPT_FILE, &ids)?;
    segments.push(segment(
      format!("{worker}\n{workflow}"),
      vec![base_source(spawner_prompt::WORKER_PROMPT_PATH)],
    ));
    if let Some(clause) = crate::force_push_grant::prompt_clause(repo, task)? {
      segments.push(segment(clause, vec![base_source(spawner_prompt::WORKER_PROMPT_PATH)]));
    }
    // A spec that carries Requester Words also gives its worker the decisions rule; every other worker's contract
    // stays as it was.
    if task.is_some_and(|task| requester_words_heading_line(&task.goal).is_some()) {
      let decisions = sections_text(
        repo,
        spawner_prompt::WORKER_PROMPT_FILE,
        &[spawner_prompt::USER_DECISIONS_SECTION],
      )?;
      segments.push(segment(decisions, vec![base_source(spawner_prompt::WORKER_PROMPT_PATH)]));
    }
    // A script-run spec that lists a test condition gives its worker the rule that runs and reports the listed
    // conditions; every other worker's contract stays as it was.
    if let Some(task) = task
      && prompt_task_type(Some(task)) == TaskType::ScriptRun
      && test_conditions::lists_conditions(&task.goal).map_err(anyhow::Error::msg)?
    {
      let conditions = sections_text(
        repo,
        spawner_prompt::WORKER_PROMPT_FILE,
        &[spawner_prompt::TEST_CONDITIONS_SECTION],
      )?;
      segments.push(segment(conditions, vec![base_source(spawner_prompt::WORKER_PROMPT_PATH)]));
    }
  }
  if model_text {
    let path = crate::model_text::FILE;
    segments.push(segment(
      read_prompt_source(repo, path, "the model-text genre")?,
      vec![base_source(path)],
    ));
  }
  Ok(segments)
}

/// The overlay's segment, or its read error. An undeclared overlay (`None`) contributes nothing and no error.
fn overlay_rule_segments(
  repo: &RepoRoot,
  overlay: Option<&str>,
) -> (Vec<RuleSegment>, Option<OverlayError>) {
  let Some(name) = overlay else {
    return (Vec::new(), None);
  };
  let rel = prompt_rel(&format!("{MODEL_OVERLAYS_DIR_NAME}/{name}.md"));
  let source_ref = prompt_doc_path(&format!("{MODEL_OVERLAYS_DIR_NAME}/{name}.md"));
  match spawner_prompt::read_prompt_text(repo, &rel) {
    Ok(text) => (vec![segment(text, vec![base_source(&source_ref)])], None),
    Err(cause) => (Vec::new(), Some(OverlayError { path: repo.served_path(&rel), cause })),
  }
}

/// The subtree rules from the root down to this node, then this node's own node rule. A null ref contributes nothing.
fn local_rule_segments(
  bodies_dir: &Path,
  chain: &[ChainLink],
  node_ref: Option<&str>,
  node_id: &str,
) -> anyhow::Result<Vec<RuleSegment>> {
  let mut segments = Vec::new();
  for link in chain {
    let Some(reference) = link.subtree_ref.as_deref() else {
      continue;
    };
    let text = read_local_rule_body(bodies_dir, reference, &link.session_id, SCOPE_SUBTREE)?;
    segments.push(segment(text, vec![local_source(SCOPE_SUBTREE, reference, &link.session_id)]));
  }
  if let Some(reference) = node_ref {
    let text = read_local_rule_body(bodies_dir, reference, node_id, SCOPE_NODE)?;
    segments.push(segment(text, vec![local_source(SCOPE_NODE, reference, node_id)]));
  }
  Ok(segments)
}

fn segment(text: String, sources: Vec<PromptSource>) -> RuleSegment {
  RuleSegment { text, sources, delivery: DELIVERY_FULL.to_string() }
}

fn base_source(source_ref: &str) -> PromptSource {
  PromptSource {
    scope: SCOPE_BASE.to_string(),
    source_ref: source_ref.to_string(),
    source_session_id: None,
  }
}

fn local_source(scope: &str, reference: &str, owner: &str) -> PromptSource {
  PromptSource {
    scope: scope.to_string(),
    source_ref: prompt_body_label(reference),
    source_session_id: Some(owner.to_string()),
  }
}

#[cfg(test)]
mod tests {
  use charliebot_store::metadata::TaskProfile;

  use super::*;

  #[tokio::test]
  async fn model_text_follows_work_specs_and_review_diffs() -> anyhow::Result<()> {
    use crate::model_text::FILE;
    use crate::test_support::recovery_support::synthetic_git;

    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
    let repo = RepoRoot::new(Some(path.into_os_string()))?;
    let rules = |kind, goal: &str, diff| {
      let task = TaskSpec { goal: goal.into(), ..Default::default() };
      worker_kind_rule_segments(&repo, kind, Some(&task), diff).unwrap()
    };
    let injected = |segments: &[RuleSegment]| {
      segments.iter().flat_map(|s| &s.sources).any(|source| source.source_ref == FILE)
    };
    for path in [
      "prompts/example.md",
      "skills/example/SKILL.md",
      "memory/entries/topic/x.md",
      "AGENTS.md",
      "sub/CLAUDE.md",
    ] {
      assert!(injected(&rules("work", path, None)));
    }
    let code = "src/main.rs";
    let prompt = "prompts/example.md";
    assert!(!injected(&rules("work", code, None)));
    let dir = tempfile::tempdir()?;
    let git = |args: &[&str]| synthetic_git(dir.path(), args);
    git(&["init", "-b", "task"])?;
    git(&["config", "user.name", "Test"])?;
    git(&["config", "user.email", "test@example.org"])?;
    git(&["commit", "--allow-empty", "-m", "base"])?;
    git(&["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    let mut run = crate::test_fixtures::run_record("session", "review", RunKind::Review);
    run.worktree_path = Some(dir.path().display().to_string());
    run.branch_name = Some("task".into());
    run.base_branch = Some("main".into());
    let mut reviews = Vec::new();
    for (path, goal, expected) in [(code, prompt, false), (prompt, code, true)] {
      let file = dir.path().join(path);
      fs::create_dir_all(file.parent().unwrap())?;
      fs::write(file, "example")?;
      git(&["add", path])?;
      git(&["commit", "-m", "change"])?;
      let diff = review_diff(&run).await;
      assert_eq!(diff, Some(expected));
      let segments = rules("review", goal, diff);
      assert_eq!(injected(&segments), expected);
      reviews.push(segments[1].text.clone());
    }
    assert_ne!(reviews[0], reviews[1]);
    assert!(injected(&rules("review", prompt, None)));
    Ok(())
  }

  fn link(session_id: &str) -> ChainLink {
    ChainLink { session_id: session_id.to_string(), subtree_ref: None }
  }

  fn session(id: &str) -> SessionMetadata {
    SessionMetadata::new(id, id, TaskProfile::Manager)
  }

  /// The goal block a launch assembles for `meta` over `chain`, with the Goals `parent` and `own` hold.
  fn goal_of(meta: &SessionMetadata, chain: &[ChainLink], goals: &SessionGoals) -> RuleSegment {
    goal_segment(meta, &RuleInputs { overlay: None, chain, node_ref: None, goals })
  }

  fn text_of(meta: &SessionMetadata, chain: &[ChainLink], goals: &SessionGoals) -> String {
    goal_of(meta, chain, goals).text
  }

  fn goals(parent: Option<&str>, own: Option<&str>) -> SessionGoals {
    SessionGoals {
      parent: parent.map(String::from),
      own: own.map(String::from),
      ..SessionGoals::default()
    }
  }

  /// The own Goal line a manager with no stored Goal reads: the not-set state and the `web status set` that stores
  /// the Goal in this turn.
  const GOAL_NOT_SET: &str = "This session's Goal: not set — store it in this turn with `charliebot web status set`, \
                            as one sentence with the result and the completion condition";

  #[test]
  fn a_root_session_carries_its_own_goal_line_only() {
    let root = session("root");
    let chain = [link("root")];

    assert_eq!(
      text_of(&root, &chain, &goals(None, Some("ship it"))),
      "This session's Goal: ship it"
    );
    assert_eq!(text_of(&root, &chain, &goals(None, None)), GOAL_NOT_SET);
  }

  #[test]
  fn a_child_session_carries_the_parent_line_then_its_own_line() {
    let child = session("mid");
    let chain = [link("root"), link("mid")];

    assert_eq!(
      text_of(&child, &chain, &goals(Some("ship it"), Some("the middle"))),
      format!("{PARENT_GOAL_LABEL}: ship it\nThis session's Goal: the middle")
    );
    assert_eq!(
      text_of(&child, &chain, &goals(None, None)),
      format!("{PARENT_GOAL_LABEL}: not set\n{GOAL_NOT_SET}")
    );
  }

  #[test]
  fn a_worker_carries_the_parent_line_then_its_own_line() {
    let worker = SessionMetadata::new("worker", "worker", TaskProfile::Worker);
    let chain = [link("root"), link("mid"), link("worker")];

    assert_eq!(
      text_of(&worker, &chain, &goals(Some("ship it"), Some("the task"))),
      format!("{PARENT_GOAL_LABEL}: ship it\nThis session's Goal: the task")
    );
    assert_eq!(
      text_of(&worker, &chain, &goals(None, None)),
      format!("{PARENT_GOAL_LABEL}: not set\nThis session's Goal: not set")
    );
  }

  #[test]
  fn each_line_names_its_session_and_field_as_the_source() {
    let child = session("mid");
    let chain = [link("root"), link("mid")];
    let goals = SessionGoals {
      parent: Some("ship it".to_string()),
      parent_field: "task.goal",
      own: None,
      own_field: "web_status.goal",
    };

    let segment = goal_of(&child, &chain, &goals);
    let refs: Vec<&str> = segment.sources.iter().map(|source| source.source_ref.as_str()).collect();
    assert_eq!(refs, ["metadata.json#task.goal", "metadata.json#web_status.goal"]);
    let owners: Vec<Option<&str>> =
      segment.sources.iter().map(|source| source.source_session_id.as_deref()).collect();
    assert_eq!(owners, [Some("root"), Some("mid")]);
    assert!(segment.sources.iter().all(|source| source.scope == SCOPE_GOAL));
  }

  #[test]
  fn the_parent_goal_line_frames_the_parent_goal_as_background_only() {
    let worker = SessionMetadata::new("worker", "worker", TaskProfile::Worker);
    let chain = [link("root"), link("mid"), link("worker")];

    let text = text_of(&worker, &chain, &goals(Some("Migrate the override."), Some("the task")));
    let (parent_line, own_line) =
      text.split_once('\n').expect("a child carries the parent line, then its own line");
    assert!(parent_line.contains("background only"), "{parent_line}");
    assert!(parent_line.contains("does not widen this session"), "{parent_line}");
    assert!(parent_line.contains("task spec and session note decide"), "{parent_line}");
    assert!(parent_line.ends_with(": Migrate the override."), "{parent_line}");
    assert_eq!(own_line, "This session's Goal: the task");
  }
}
