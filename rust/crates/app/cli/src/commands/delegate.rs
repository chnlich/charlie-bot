//! The task delegation command.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Display;
use std::path::Path;

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::args::{self, with_infer_long_args};
use charliebot_cli_common::client;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_cli_common::files;
use charliebot_cli_common::json_out;
use charliebot_cli_common::resolve;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_store::metadata::{
  REQUESTER_WORDS_HEADING, TaskSpec, TaskType as StoreTaskType, requester_words_heading_line,
};
use charliebot_store::requester_quotes::{
  RequesterKind, parse_requester_quote, quote_in_events, session_chat_events,
};
use charliebot_store::test_conditions;
use charliebot_tasks::delivery_mode;
use charliebot_tasks::expected_outputs_pushable::{self, Unpushable};
use charliebot_tasks::retired_branches;
use charliebot_tasks::routes as task_routes;
use clap::builder::PossibleValuesParser;
use clap::error::ErrorKind;
use clap::{CommandFactory, FromArgMatches, Parser};
use serde_json::{Map, Value, json};

#[path = "delegate_delivery.rs"]
mod delegate_delivery;
#[path = "delegate_origin_check.rs"]
mod delegate_origin_check;

use charliebot_tasks::delegate_sources::{self, SourceCheckError};
use charliebot_tasks::task_spec_headings::{is_heading, is_next_heading};

use crate::commands::delegate_dispatch_read::{self, Dispatch};
use crate::commands::delegate_request::{BoundTaskRequest, DelegateInvocation, SpawnRequest};
use crate::commands::{delegate_page_pictures, delegate_test_conditions};

/// The `--help` epilog. Its Expected Outputs line takes the accepted forms from the validator's constant, so the help
/// and the refusal name the same forms.
fn delegate_epilog() -> String {
  format!(
    r#"Task spec (--task-spec-file), seven sections (and `## Test Conditions` for a script-run, see below):

  ## Goal - the aligned goal verbatim (`Intent First`); optional understanding-page path outside `## Source Files`.
  ## Source Files - absolute paths, or `- (none)`; verify requires a listed path.
  List only active input files outside repo copies; name repo files by relative path, or <branch>:<path> for pushed
  branches (`git show origin/<branch>:<path>`).
  ## Required Behavior - the target outcomes, permission or safety boundaries, and external contracts.
  An implement with --repo whose path sections (Source Files, Required Behavior, Acceptance Tests, Reviewer
  Checklist) name a web change path names its demo: {demo_forms}. A web change path is a `web/` path outside
  `web/tests/`, a web page path, or a path that the protected list marks as a web change; a test file names none.
  ## Expected Outputs - one bullet per output, each one of: {accepted_forms}.
  Relative paths, paths with a space, and notes after a path are refused. Refs take no commit id (`= <sha>`,
  `@<sha>`); `host:path` is refused.
  Refs are checked after fetching origin. A ref whose branch origin lacks is refused at dispatch unless it is an
  implement task's landing target or the --force-push-branch branch.
  ## Acceptance Tests - the observable results that show each target outcome holds.
  ## Reviewer Checklist - concrete checks beyond "tests passed".
  ## Out of Scope - things the worker must not change.
  ## Delivery - optional; implement with --repo. `- branch`: review publishes the task branch; the
  base follows specified repository landing steps or stays unchanged.
  With `github.direct_land_repos` set, only a repository whose origin it lists takes a direct landing. For any
  other, dispatch adds `## Delivery` `- branch` to a spec without it and refuses `- land`, --bound-task rounds too.

  The task carries base and worker rules.

  --repo and --base-branch: pass both for repo tasks; omit both for repo-less tasks. verify forbids
  both. An implement naming a path in `paths.workspace_dirs` needs both. The base branch is also
  the review landing target, unless `## Delivery` `- branch` (see above) publishes the task branch.
  A base branch that `github.retired_branches` lists for the repository is refused, --bound-task rounds too; the
  refusal names the replacement.
  A base branch that the work run could not start from or land on is refused, and no task is created.
  --keep-worktree: required for ordinary dispatch (repo-less and verify too), refused with --bound-task. 1 keeps the
  worktree as WorkDir for long-running processes; branch released at task end; 0 cleans up.
  --request-id: replay id; the same id, spec and backend return the open child. Default: derived from the request
  content. A finished child, or a reused id with another spec or backend, answers 409 and starts nothing: pass a new
  id. The `cron:` prefix belongs to scheduled rounds and is refused.

Bound task (--bound-task <name>):

  Starts a round of a scheduled prompt task that this session binds. The server builds the worker
  from the task file: its prompt, repo, base branch, and backend.
  --note adds a session note under the prompt; the task must name a repo.
  The prompt or the note declares `## Expected Outputs`, or the server answers 400.
  Refused with --bound-task:
  - --task-spec-file, --keep-worktree, --task-type, --repo, --base-branch, --backend, --needs-images, --request-id
  The server answers 409 while a round of the task is in flight or the host awaits login approval.

Force push (--force-push-branch <branch>):

  Lets each work run of this task force-push the one named branch to origin under a lease: a force push is accepted
  only while the branch still holds the tip it held when that run started, so a moved branch refuses the push and the
  remote keeps its commits. Any other branch, a delete of the named branch, and a push to another remote stay refused.
  The grant lifts the push check only; the approval that a push itself needs stays as Action Boundaries in
  prompts/master.md sets it.
  Dispatch refuses spec text with a `git push origin <source>:<branch>` that neither this flag nor the landing covers.
  Takes a task with a repo and a push step (implement or quick-edit), ordinary or with --bound-task. Refused for a
  script-run or verify task, and for a task with no repo, where the grant would have no effect.
  With `github.direct_land_repos` set, no grant covers the default branch (as origin names it) of a repository the
  field does not list: dispatch refuses it, and so does the push of a grant stored earlier. Publish the change on a
  task branch there. Every other branch can be granted.

Task types (--task-type):

  implement (default): worker commits; after a clean verdict the review run delivers it with `charliebot land`,
    onto the base branch or, under `## Delivery` `- branch`, as the published task branch.
    A spec asking the work run to land or merge a pull request is refused: merge it with a quick-edit task through
    `charliebot land queue pr-merge`.
  quick-edit: worker commits; no reviewer and no landing follow; for trivial repo ops (cherry-picks, branch pushes, single-line or doc-only edits).
  script-run: the worktree (repo-less: the Run directory) is a sandbox to run scripts, submit jobs, or query state; the worker must not modify tracked files or commit; no reviewer, no merge.
  verify: a repo-less read-only plan verifier; no worktree, reviewer, or merge.
  When the disk is short, a repo-less script-run task still starts; every other worker run waits for free space.

Requester Words:

  Before alignment, a spec for a task that gathers or interprets a request carries it: a first read,
  a diagnosis, an explanation of a mechanism or cause, an understanding page, or a design or plan draft.
  It quotes the words that asked the question and each earlier user decision the task rests on, each
  verbatim with its session id and event kind (user, agent, scheduled or thread). charliebot delegate
  checks each quote against its session's events of that kind; the worker gets the user-decisions
  rule; a spec without it is accepted. A verify spec names the sessions whose user replies extend the
  yardstick (kind user); verify reads only those replies. Once aligned, `## Goal` carries the aligned
  goal instead.
  - 「<verbatim>」 (session <36-char session id>, <user|agent|scheduled|thread>)

{test_conditions}

{dispatch_read}

Backend selection (--backend):

  Pass --backend only when the user or the line's goal names a backend. Omitted, the router that
  backends.routing configures chooses the backend of implement, quick-edit, script-run, and verify;
  when routing is unset or the router gives no answer, each task type runs on its backends.calls key.
  An unset key runs on the session backend; a pool key takes the next member not cooling, and
  verify skips the session backend. An explicit --backend replaces that routing for every task type,
  verify included. A pool id runs the work on the member the pool selects.
  A worker out of quota continues on the pool's next member in the same worktree.
  A single-model backend runs every work Run on that model.
  The delegate command refuses a delegation whose backend has no selectable member.
  The refusal names each member and its recovery time.
  A work Run that uses the last login of its single-model backend fails.
  Its failure report names the model and its recovery time.
"#,
    accepted_forms = charliebot_tasks::expected_outputs::ACCEPTED_FORMS,
    test_conditions = delegate_test_conditions::HELP_TEXT,
    dispatch_read = delegate_dispatch_read::HELP_TEXT,
    demo_forms = charliebot_tasks::web_demo_spec::DEMO_FORMS
  )
}

const LONG_OPTIONS: [&str; 12] = [
  "session",
  "repo",
  "task-spec-file",
  "base-branch",
  "backend",
  "needs-images",
  "keep-worktree",
  "request-id",
  "task-type",
  "bound-task",
  "note",
  "force-push-branch",
];

const TASK_SPEC_REQUIRED_HEADINGS: [&str; 6] = [
  "Goal",
  "Source Files",
  "Required Behavior",
  "Acceptance Tests",
  "Reviewer Checklist",
  "Out of Scope",
];

#[derive(Parser)]
#[command(name = "delegate", about = "Delegate a task to a CharlieBot worker agent", after_help = delegate_epilog())]
struct DelegateCli {
  #[arg(
    long,
    help = "Session ID (optional; taken from the CHARLIEBOT_SESSION_ID the server writes into the master environment)"
  )]
  session: Option<String>,
  #[arg(long, help = "Git repo path (rules in the epilog)", conflicts_with = task_routes::DELEGATE_BOUND_TASK_FIELD)]
  repo: Option<String>,
  #[arg(
    long,
    required_unless_present = task_routes::DELEGATE_BOUND_TASK_FIELD,
    conflicts_with = task_routes::DELEGATE_BOUND_TASK_FIELD,
    help = "Markdown task spec (format in the epilog)"
  )]
  task_spec_file: Option<String>,
  #[arg(
    long,
    help = "Worktree base; review landing target, unless the delivery is a branch (epilog)",
    conflicts_with = task_routes::DELEGATE_BOUND_TASK_FIELD
  )]
  base_branch: Option<String>,
  #[arg(
    long,
    help = "Backend option id from $CHARLIEBOT_HOME/config.yaml (rules in the epilog)",
    conflicts_with = task_routes::DELEGATE_BOUND_TASK_FIELD
  )]
  backend: Option<String>,
  #[arg(
    long,
    help = "Set when the task must look at screenshots or pictures; a verify brief that names a local HTML page holding \
            `<img` or `data:image` gets it without the flag.",
    conflicts_with = task_routes::DELEGATE_BOUND_TASK_FIELD
  )]
  needs_images: bool,
  #[arg(
    long,
    required_unless_present = task_routes::DELEGATE_BOUND_TASK_FIELD,
    conflicts_with = task_routes::DELEGATE_BOUND_TASK_FIELD,
    value_parser = clap::value_parser!(i32).range(0..=1),
    help = "0 or 1 (rule in the epilog)"
  )]
  keep_worktree: Option<i32>,
  #[arg(
    long,
    help = "Replay id (v2 task-tree sessions; rule in the epilog)",
    conflicts_with = task_routes::DELEGATE_BOUND_TASK_FIELD
  )]
  request_id: Option<String>,
  // The store owns the task-type names. Cold read is the artifacts feature's child, so the command names these four.
  #[arg(
    long,
    value_parser = PossibleValuesParser::new([
      StoreTaskType::Implement.as_str(),
      StoreTaskType::QuickEdit.as_str(),
      StoreTaskType::ScriptRun.as_str(),
      StoreTaskType::Verify.as_str(),
    ]),
    help = "Task profile (rules in the epilog); omitted, implement",
    conflicts_with = task_routes::DELEGATE_BOUND_TASK_FIELD
  )]
  task_type: Option<String>,
  #[arg(long, help = "Start a round of the named scheduled prompt task")]
  bound_task: Option<String>,
  #[arg(
    long,
    requires = task_routes::DELEGATE_BOUND_TASK_FIELD,
    help = "Add a session note; the task must have a repo"
  )]
  note: Option<String>,
  #[arg(
    long,
    value_name = "BRANCH",
    help = "Let each work run force-push BRANCH under a lease on its start tip; lifts the push check for it only. \
            Refused for the default branch of a repository outside github.direct_land_repos, when set"
  )]
  force_push_branch: Option<String>,
}

pub fn main(args: &[OsString], lazy_host: &LazyHost) -> Result<(), CliExit> {
  let mut command = with_infer_long_args(DelegateCli::command());
  let (known_args, unknown_args) = partition_arguments(args);
  let argv = std::iter::once(OsString::from("charliebot delegate")).chain(known_args);
  let matches = match command.clone().try_get_matches_from(argv) {
    Ok(matches) => matches,
    Err(error) => error.exit(),
  };
  let cli =
    DelegateCli::from_arg_matches(&matches).expect("try_get_matches_from validated the arguments");

  if unknown_args.iter().any(|argument| argument.starts_with("--reviewer-")) {
    parser_error(
      &mut command,
      ErrorKind::UnknownArgument,
      "the reviewer context file option was removed: put reviewer instructions under the task spec's ## Reviewer Checklist",
    );
  }
  if !unknown_args.is_empty() {
    parser_error(
      &mut command,
      ErrorKind::UnknownArgument,
      format!("unrecognized arguments: {}", unknown_args.join(" ")),
    );
  }

  let session_id = resolve::resolve_from_env(cli.session.as_deref())?;
  if let Some(bound_task) = cli.bound_task.as_deref() {
    let request = BoundTaskRequest {
      session_id: &session_id,
      description: cli.note.as_deref().unwrap_or_default(),
      bound_task,
      force_push_branch: cli.force_push_branch.as_deref(),
    };
    let result: Value = client::post_typed(task_routes::DELEGATE_PATH, &request, None, &[])?;
    return print_spawned(&result);
  }

  let task_type = cli.task_type.as_deref().unwrap_or(StoreTaskType::Implement.as_str());
  let task_type_kind =
    StoreTaskType::from_name(task_type).expect("clap restricts task_type to the store's names");
  if let Err(message) =
    validate_repo_and_branch(task_type, cli.repo.as_deref(), cli.base_branch.as_deref())
  {
    parser_error(&mut command, ErrorKind::ValueValidation, message);
  }
  if task_type != StoreTaskType::Verify.as_str()
    && let Some(repo) = &cli.repo
  {
    args::validate_repo_path(&mut command, repo);
  }

  let task_spec_file =
    cli.task_spec_file.as_deref().expect("clap requires --task-spec-file without --bound-task");
  let home = charliebot_home_or_exit()?;
  check_task_spec_file_path(Path::new(task_spec_file), &home)?;
  let mut task_spec = files::read_required_text_file("--task-spec-file", task_spec_file)?;
  validate_task_spec_markdown(&task_spec, task_type)?;
  let profile = profile_config(&home)?;
  retired_branches::check_blocking(
    &profile.github.retired_branches,
    cli.repo.as_deref(),
    cli.base_branch.as_deref(),
  )
  .map_err(|error| CliExit::error(error.to_string()))?
  .map_err(CliExit::usage)?;
  // The server applies the same rule. Applying it here makes every check below, and the replay readback, read the spec
  // that the server stores.
  let withheld = delegate_delivery::apply_direct_landing(
    &profile,
    &mut task_spec,
    task_type_kind,
    cli.repo.as_deref(),
  )?;
  delegate_delivery::check_force_push_grant(
    &profile,
    cli.repo.as_deref(),
    cli.force_push_branch.as_deref(),
  )?;
  let expected_outputs = charliebot_tasks::expected_outputs::validate_for_task(
    &task_spec,
    cli.repo.as_deref(),
    task_type_kind,
    Path::new(&profile.paths.worktree_dir),
    &[home.as_path()],
  )
  .map_err(|error| CliExit::usage(error.to_string()))?;
  delivery_mode::validate(
    &task_spec,
    task_type_kind,
    cli.repo.as_deref(),
    cli.base_branch.as_deref(),
  )
  .map_err(CliExit::usage)?;
  check_pushable(&TaskSpec {
    goal: task_spec.clone(),
    repo_path: cli.repo.clone(),
    base_branch: cli.base_branch.clone(),
    task_type: Some(task_type_kind),
    force_push_branch: cli.force_push_branch.clone(),
    ..TaskSpec::default()
  })?;
  delegate_sources::check_source_files(
    &task_spec,
    cli.repo.as_deref().map(Path::new),
    &[home.as_path()],
  )
  .map_err(source_check_exit)?;
  if cli.repo.is_none() && task_type_kind == StoreTaskType::Implement {
    delegate_sources::check_repo_less_implement(&task_spec, &profile.paths.workspace_dirs)
      .map_err(source_check_exit)?;
  }
  if cli.repo.is_some() {
    delegate_origin_check::check_task_spec(&task_spec, &home)?;
  }
  validate_requester_words(&task_spec, &home)?;
  delegate_test_conditions::check_section(
    &task_spec,
    task_type_kind,
    cli.repo.as_deref().map(Path::new),
    &home,
  )?;
  let pictured_page = if task_type_kind == StoreTaskType::Verify && !cli.needs_images {
    delegate_page_pictures::page_with_pictures(&task_spec, &home)
  } else {
    None
  };
  if let Some(page) = &pictured_page {
    eprintln!("{page} holds pictures: dispatching with --needs-images");
  }
  let needs_images = cli.needs_images || pictured_page.is_some();
  delegate_dispatch_read::check(
    lazy_host,
    &Dispatch {
      home: &home,
      session_id: &session_id,
      task_type: task_type_kind,
      task_spec_file,
      task_spec: &task_spec,
      backend: cli.backend.as_deref(),
      needs_images,
      request_id: cli.request_id.as_deref(),
    },
  )?;

  let keep_worktree =
    cli.keep_worktree.expect("clap requires --keep-worktree without --bound-task") == 1;
  let request = SpawnRequest {
    session_id: &session_id,
    description: &task_spec,
    keep_worktree,
    needs_images,
    task_type,
    invocation: DelegateInvocation {
      task_type,
      repo_path: cli.repo.as_deref(),
      base_branch: cli.base_branch.as_deref(),
      task_spec_file,
      reviewer_context_file: None,
      keep_worktree,
      backend: cli.backend.as_deref(),
    },
    base_branch: cli.base_branch.as_deref(),
    backend: cli.backend.as_deref(),
    repo_path: cli.repo.as_deref(),
    request_id: cli.request_id.as_deref(),
    force_push_branch: cli.force_push_branch.as_deref(),
  };

  let readback_session = session_id.clone();
  let readback_description = task_spec.clone();
  let readback_task_type = task_type.to_string();
  let readback_request_id = cli.request_id.clone();
  let readback = move || {
    Ok(charliebot_store::task_child::find_local_task_child(
      &home,
      &readback_session,
      &readback_description,
      Some(&readback_task_type),
      readback_request_id.as_deref(),
    ))
  };
  let result: Value =
    client::post_typed(task_routes::DELEGATE_PATH, &request, Some(Box::new(readback)), &[])
      .map_err(|exit| match &pictured_page {
        Some(page) => delegate_page_pictures::name_pictured_page(exit, page),
        None => exit,
      })?;
  if expected_outputs.is_empty() {
    eprintln!("expected outputs: (none)");
  } else {
    eprintln!("expected outputs: {expected_outputs:?}");
  }
  if task_type_kind == StoreTaskType::Implement
    && cli.repo.is_some()
    && let Some(base) = cli.base_branch.as_deref()
  {
    eprintln!(
      "{}",
      delegate_delivery::delivery_line(&profile, &task_spec, base, withheld.as_deref())
    );
  }
  print_spawned(&result)
}

/// Refuse a branch that the spec has the worker publish and the task cannot, before the request is sent.
fn check_pushable(spec: &TaskSpec) -> Result<(), CliExit> {
  expected_outputs_pushable::check_blocking(spec).map_err(|error| match error {
    Unpushable::Refused(message) => CliExit::usage(message),
    Unpushable::Failed(message) => CliExit::error(message),
  })
}

/// The exit a source check's failure gets: a refusal is a usage error, and a check that cannot read a path or repository
/// is a failure.
fn source_check_exit(error: SourceCheckError) -> CliExit {
  match error {
    SourceCheckError::Refused(message) => CliExit::usage(message),
    SourceCheckError::Failed(message) => CliExit::error(message),
  }
}

/// The profile's config, whose `paths` the dispatch checks read: the workspace dirs and the worktree dir.
fn profile_config(home: &Path) -> Result<CharlieBotConfig, CliExit> {
  let registry = charliebot_wiring::hooks().map_err(|error| CliExit::error(error.to_string()))?;
  registry.load_config(home).map_err(|error| CliExit::error(error.to_string()))
}

fn required_non_empty_id<'a>(result: &'a Value, field: &str) -> Result<&'a str, CliExit> {
  result
    .get(field)
    .and_then(Value::as_str)
    .filter(|id| !id.is_empty())
    .ok_or_else(|| CliExit::error(format!("the delegate response carries no {field}")))
}

/// Report a started worker: its session and run ids, after validating both are non-empty strings.
fn print_spawned(result: &Value) -> Result<(), CliExit> {
  let session_id = required_non_empty_id(result, "session_id")?;
  let run_id = required_non_empty_id(result, event_types::RUN_ID)?;
  eprintln!(
    "Worker spawned in the background; the completion summary arrives as an async wake-up."
  );
  let mut output = Map::new();
  output.insert("session_id".to_string(), json!(session_id));
  output.insert(event_types::RUN_ID.to_string(), json!(run_id));
  json_out::print_result(&Value::Object(output));
  Ok(())
}

fn partition_arguments(args: &[OsString]) -> (Vec<OsString>, Vec<String>) {
  let mut known = Vec::new();
  let mut unknown = Vec::new();
  let mut index = 0;
  let mut options_ended = false;
  while index < args.len() {
    let argument = args[index].to_string_lossy();
    if options_ended {
      unknown.push(argument.into_owned());
      index += 1;
      continue;
    }
    if argument == "--" {
      options_ended = true;
      index += 1;
      continue;
    }
    if argument == "-h" || argument == "--help" {
      known.push(args[index].clone());
      index += 1;
      continue;
    }
    if is_known_long_option(&argument) {
      let takes_value = !"--needs-images".starts_with(argument.as_ref());
      known.push(args[index].clone());
      index += 1;
      if takes_value && !argument.contains('=') && index < args.len() {
        known.push(args[index].clone());
        index += 1;
      }
      continue;
    }
    unknown.push(argument.into_owned());
    index += 1;
  }
  (known, unknown)
}

fn is_known_long_option(argument: &str) -> bool {
  let Some(argument) = argument.strip_prefix("--") else {
    return false;
  };
  let option = argument.split_once('=').map_or(argument, |(option, _)| option);
  LONG_OPTIONS.iter().filter(|known| known.starts_with(option)).count() == 1
}

fn parser_error(command: &mut clap::Command, kind: ErrorKind, message: impl Display) -> ! {
  command.error(kind, message).exit()
}

fn validate_repo_and_branch(
  task_type: &str,
  repo: Option<&str>,
  base_branch: Option<&str>,
) -> Result<(), String> {
  if task_type == StoreTaskType::Verify.as_str() {
    if repo.is_some() {
      return Err("--repo is forbidden when --task-type verify".to_string());
    }
    if base_branch.is_some() {
      return Err("--base-branch is forbidden when --task-type verify".to_string());
    }
  } else if repo.is_some() != base_branch.is_some() {
    return Err(format!(
      "--repo and --base-branch are given together for a repo task or omitted together for a repo-less one; exactly one was given for --task-type {}",
      task_type
    ));
  }
  Ok(())
}

fn validate_task_spec_markdown(content: &str, task_type: &str) -> Result<(), CliExit> {
  let lines: Vec<&str> = content.lines().collect();
  let missing_headings: Vec<&str> = TASK_SPEC_REQUIRED_HEADINGS
    .iter()
    .copied()
    .filter(|heading| !lines.iter().any(|line| is_heading(line, heading)))
    .collect();
  if !missing_headings.is_empty() {
    return Err(CliExit::usage(format!(
      "task spec missing required headings: {}",
      missing_headings.iter().map(|heading| format!("## {heading}")).collect::<Vec<_>>().join(", ")
    )));
  }

  let source_start = lines
    .iter()
    .position(|line| is_heading(line, "Source Files"))
    .expect("the required Source Files heading was found");
  let mut saw_source_entry = false;
  let source_entries =
    lines.iter().skip(source_start + 1).take_while(|line| !is_next_heading(line));
  for line in source_entries {
    let stripped = line.trim();
    if !stripped.starts_with("- ") {
      continue;
    }
    saw_source_entry = true;
    if stripped == test_conditions::NONE_LINE {
      if task_type == StoreTaskType::Verify.as_str() {
        return Err(CliExit::usage(
          "task spec Source Files section must name the lineage's first version for --task-type verify; - (none) is refused",
        ));
      }
      continue;
    }
    if stripped.starts_with("- /") {
      let source_path = stripped[2..].trim();
      if !Path::new(source_path).exists() {
        return Err(CliExit::usage(format!("task spec source file not found: {source_path}")));
      }
      continue;
    }
    return Err(CliExit::usage(format!(
      "task spec source file entries must be absolute paths or - (none): {stripped}"
    )));
  }
  if !saw_source_entry {
    return Err(CliExit::usage(
      "task spec Source Files section must list source files or - (none)",
    ));
  }
  lint_task_spec_code(content)?;
  Ok(())
}

fn check_task_spec_file_path(path: &Path, home: &Path) -> Result<(), CliExit> {
  if charliebot_core::paths::tmpfs_outside(path, &[home]) {
    return Err(CliExit::usage(format!(
      "--task-spec-file {} is under a tmpfs root outside the profile home; write the spec inside the session \
       directory or the profile home",
      path.display()
    )));
  }
  Ok(())
}

/// Refuse a spec whose fenced code blocks or inline code spans do not balance. An unclosed fence swallows the rest of
/// the document for the worker that reads it, and an unmatched backtick run breaks the span it opened. The check reads
/// the markdown the way the spec's reader does: a fence is a line of at least three backticks or tildes under four
/// spaces of indent, a closing fence repeats the marker at least as long with nothing after it, an inline span opens
/// and closes on a backtick run of the same length, and a blank line or a fence ends a paragraph's spans.
fn lint_task_spec_code(content: &str) -> Result<(), CliExit> {
  let mut fence: Option<(char, usize, usize)> = None;
  let mut span: Option<(usize, usize)> = None;
  for (index, line) in content.lines().enumerate() {
    let line_no = index + 1;
    if let Some((_, opened)) = span
      && is_next_heading(&line)
    {
      return Err(code_span_error(opened));
    }
    if let Some((marker, len, indent)) = fence_run(line) {
      match fence {
        None => {
          if let Some((_, opened)) = span {
            return Err(code_span_error(opened));
          }
          fence = Some((marker, len, line_no));
        }
        Some((open_marker, open_len, _))
          if marker == open_marker && len >= open_len && line[indent + len..].trim().is_empty() =>
        {
          fence = None;
        }
        _ => {}
      }
      continue;
    }
    if fence.is_some() {
      continue;
    }
    if line.trim().is_empty() {
      if let Some((_, opened)) = span {
        return Err(code_span_error(opened));
      }
      continue;
    }
    if span.is_none() && (line.starts_with("    ") || line.starts_with('\t')) {
      continue;
    }
    let mut chars = line.chars().peekable();
    while let Some(character) = chars.next() {
      match character {
        '\\' if span.is_none() => {
          chars.next();
        }
        '`' => {
          let mut len = 1;
          while chars.peek() == Some(&'`') {
            chars.next();
            len += 1;
          }
          match span {
            None => span = Some((len, line_no)),
            Some((open, _)) if open == len => span = None,
            _ => {}
          }
        }
        _ => {}
      }
    }
  }
  if let Some((_, _, opened)) = fence {
    return Err(CliExit::usage(format!(
      "task spec code fence opened at line {opened} is never closed"
    )));
  }
  if let Some((_, opened)) = span {
    return Err(code_span_error(opened));
  }
  Ok(())
}

/// The fence a line opens or closes: its marker character, run length and indent, when the line is a fence line.
fn fence_run(line: &str) -> Option<(char, usize, usize)> {
  let indent = line.len() - line.trim_start_matches(' ').len();
  if indent > 3 || line.as_bytes().get(indent) == Some(&b'\t') {
    return None;
  }
  let rest = &line[indent..];
  let marker = rest.chars().next()?;
  if marker != '`' && marker != '~' {
    return None;
  }
  let len = rest.chars().take_while(|&character| character == marker).count();
  if marker == '`' && rest[len..].contains('`') {
    return None;
  }
  (len >= 3).then_some((marker, len, indent))
}

fn code_span_error(opened: usize) -> CliExit {
  CliExit::usage(format!("task spec inline code span opened at line {opened} is never closed"))
}

/// One `- 「quote」 (session <id>, <kind>)` line of the Requester Words section.
struct RequesterQuote<'a> {
  quote: &'a str,
  session_id: &'a str,
  kind: RequesterKind,
}

/// Check every quote of a `## Requester Words` section against the events of its named kind in its named session.
/// A spec without the section is accepted. One refusal lists every quote that fails.
fn validate_requester_words(task_spec: &str, home: &Path) -> Result<(), CliExit> {
  let lines: Vec<&str> = task_spec.lines().collect();
  let Some(start) = requester_words_heading_line(task_spec) else {
    return Ok(());
  };
  let mut quotes = Vec::new();
  let requester_lines =
    lines.iter().skip(start + 1).take_while(|line| !is_next_heading(line)).map(|line| line.trim());
  for line in requester_lines {
    if line.is_empty() {
      continue;
    }
    let Some((quote, session_id, kind)) = line.strip_prefix("- ").and_then(parse_requester_quote)
    else {
      return Err(CliExit::usage(format!(
        "## {REQUESTER_WORDS_HEADING} line must read `- 「quote」 (session <id>, <kind>)`: {line}"
      )));
    };
    let Some(kind) = RequesterKind::parse(kind) else {
      return Err(CliExit::usage(format!(
        "## {REQUESTER_WORDS_HEADING} kind must be user, agent, scheduled or thread: {line}"
      )));
    };
    if quote.is_empty() {
      return Err(CliExit::usage(format!("## {REQUESTER_WORDS_HEADING} quote is empty: {line}")));
    }
    quotes.push(RequesterQuote { quote, session_id, kind });
  }
  if quotes.is_empty() {
    return Err(CliExit::usage(format!("## {REQUESTER_WORDS_HEADING} section lists no quote")));
  }

  let mut logs: BTreeMap<&str, Option<Vec<Value>>> = BTreeMap::new();
  for quote in &quotes {
    if !logs.contains_key(quote.session_id) {
      let events = session_chat_events(home, quote.session_id)
        .map_err(|error| CliExit::error(format!("{error:#}")))?;
      logs.insert(quote.session_id, events);
    }
  }
  let mut failures = Vec::new();
  for quote in &quotes {
    let reason = match &logs[quote.session_id] {
      None => "the session has no chat log".to_string(),
      Some(events) if quote_in_events(events, quote.kind, quote.quote) => {
        continue;
      }
      Some(_) => format!("no {} event of the session contains it", quote.kind.name()),
    };
    failures.push(format!(
      "- 「{}」 (session {}, {}): {reason}",
      quote.quote,
      quote.session_id,
      quote.kind.name()
    ));
  }
  if failures.is_empty() {
    return Ok(());
  }
  Err(CliExit::usage(format!(
    "## {REQUESTER_WORDS_HEADING} quotes not found in their named sessions:\n{}",
    failures.join("\n")
  )))
}

#[cfg(test)]
#[path = "delegate_code_tests.rs"]
mod code_tests;

#[cfg(test)]
mod tests {
  use charliebot_core::config;
  use charliebot_store::layout;

  use super::*;

  fn help_text() -> String {
    with_infer_long_args(DelegateCli::command()).render_help().to_string()
  }

  #[test]
  fn test_main_help_lists_verify_profile() {
    let help = help_text();
    assert!(help.contains(StoreTaskType::Verify.as_str()));
    assert!(help.contains("read-only plan verifier"));
  }

  #[test]
  fn test_main_help_names_every_delegation_fact() {
    let help = help_text();
    assert!(help.contains("Delegate a task to a CharlieBot worker agent"));
    for name in [
      "--session",
      "--repo",
      "--task-spec-file",
      "--base-branch",
      "--backend",
      "--keep-worktree",
      "--request-id",
      "--task-type",
      "--bound-task",
      "--note",
      "--force-push-branch",
    ] {
      assert!(help.contains(name), "{name} is missing from help");
    }
    assert!(!help.contains("--context-work"), "--context-work is still named in help");
    assert!(help.contains("Requester Words"), "Requester Words is missing from help");
    assert!(
      help.contains("`host:path` is refused"),
      "the remote-output refusal is missing from help"
    );
    assert!(
      help.contains(charliebot_tasks::expected_outputs::ACCEPTED_FORMS),
      "the accepted forms are missing from help"
    );
    for choice in [
      StoreTaskType::Implement,
      StoreTaskType::QuickEdit,
      StoreTaskType::ScriptRun,
      StoreTaskType::Verify,
    ] {
      assert!(help.contains(choice.as_str()), "{} is missing from help", choice.as_str());
    }
    for section in [
      "## Goal",
      "## Source Files",
      "## Required Behavior",
      "## Expected Outputs",
      "## Acceptance Tests",
      "## Reviewer Checklist",
      "## Out of Scope",
      "## Delivery",
    ] {
      assert!(help.contains(section), "{section} is missing from help");
    }
  }

  #[test]
  fn a_task_spec_file_outside_the_profile_home_on_tmpfs_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let outside = tempfile::Builder::new().prefix("task-spec-").tempdir().unwrap();
    assert!(
      charliebot_core::paths::tmpfs_outside(outside.path(), &[]),
      "TMPDIR must resolve under a tmpfs root"
    );
    let inside_path = home.path().join("sessions/s1/task.md");
    let outside_path = outside.path().join("task.md");

    check_task_spec_file_path(&inside_path, home.path()).unwrap();
    let error = check_task_spec_file_path(&outside_path, home.path()).unwrap_err();

    assert_eq!(error.code, 2);
    assert!(error.body["error"].as_str().unwrap().contains("tmpfs root outside the profile home"));
  }

  #[test]
  fn the_context_work_flag_is_unknown() {
    let args = ["--context-work", "0"].map(OsString::from);
    let (known, unknown) = partition_arguments(&args);
    assert!(known.is_empty(), "{known:?}");
    assert_eq!(unknown, ["--context-work", "0"]);
  }

  /// A home whose session `session_id` has a live chat log holding `bytes`.
  fn home_with_chat_log(session_id: &str, bytes: &[u8]) -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("a temp home");
    let session_dir = config::sessions_dir_in(home.path()).join(session_id);
    std::fs::create_dir_all(layout::data_dir(&session_dir)).expect("the data directory is created");
    std::fs::write(layout::chat_events_path(&session_dir), bytes).expect("the chat log is written");
    home
  }

  fn requester_spec(session_id: &str) -> String {
    format!("## Requester Words\n\n- 「quote」 (session {session_id}, user)\n\n## Next\n")
  }

  #[test]
  fn a_requester_check_over_a_line_that_is_not_utf8_names_the_file_and_line() {
    let session_id = "11111111-2222-4333-8444-555555555555";
    let home = home_with_chat_log(session_id, b"{\"type\": \"user\"}\n\xff\xfe\n");
    let error = validate_requester_words(&requester_spec(session_id), home.path())
      .expect_err("the bad line fails the check");
    let text = error.body.to_string();
    assert!(
      text.contains("chat_events.jsonl: line 2"),
      "the error names the file and line: {text}"
    );
  }

  #[test]
  fn a_requester_check_over_a_half_json_line_names_the_file_and_line() {
    let session_id = "11111111-2222-4333-8444-555555555555";
    let home = home_with_chat_log(session_id, b"{\"type\": \"user\"}\n{\"type\": \"us\n");
    let error = validate_requester_words(&requester_spec(session_id), home.path())
      .expect_err("the half line fails the check");
    let text = error.body.to_string();
    assert!(
      text.contains("chat_events.jsonl: line 2: not a JSON event"),
      "the error names the file and line: {text}"
    );
  }

  #[test]
  fn a_requester_check_over_a_json_line_that_is_not_an_object_names_the_file_and_line() {
    let session_id = "11111111-2222-4333-8444-555555555555";
    let home = home_with_chat_log(session_id, b"{\"type\": \"user\"}\n[1, 2]\n");
    let error = validate_requester_words(&requester_spec(session_id), home.path())
      .expect_err("the non-object line fails the check");
    let text = error.body.to_string();
    assert!(
      text.contains("chat_events.jsonl: line 2: not a JSON object"),
      "the error names the file and line: {text}"
    );
  }

  #[test]
  fn a_requester_check_skips_a_blank_line_and_finds_the_quote_after_it() {
    let session_id = "11111111-2222-4333-8444-555555555555";
    let home =
      home_with_chat_log(session_id, b"  \n{\"type\": \"user\", \"content\": \"quote\"}\n");

    validate_requester_words(&requester_spec(session_id), home.path())
      .expect("the blank line is skipped");
  }

  #[test]
  fn requester_line_splits_at_the_last_session_tag() {
    let session = "11111111-2222-4333-8444-555555555555";
    assert_eq!(
      parse_requester_quote(&format!("「a」b」 (session {session}, user)")),
      Some(("a」b", session, "user"))
    );
    assert_eq!(parse_requester_quote("「a」 (session 11111111)"), None);
  }

  #[test]
  fn test_main_repo_task_types_take_repo_and_base_branch_together() {
    let task_types = [StoreTaskType::Implement, StoreTaskType::QuickEdit, StoreTaskType::ScriptRun]
      .map(StoreTaskType::as_str);
    for task_type in task_types {
      for (repo, base_branch) in [(Some("/repo"), None), (None, Some("main"))] {
        let error = validate_repo_and_branch(task_type, repo, base_branch).unwrap_err();
        assert!(error.contains("given together"), "{error}");
        assert!(error.contains(task_type), "{error}");
      }
    }
  }

  const SOURCE_FILES_SPEC: &str = "## Goal\n\nCheck the plan.\n\n## Source Files\n\n## Required Behavior\n\n## Acceptance Tests\n\n## Reviewer Checklist\n\n## Out of Scope\n";

  #[test]
  fn verify_refuses_an_empty_source_files_section() {
    let error =
      validate_task_spec_markdown(SOURCE_FILES_SPEC, StoreTaskType::Verify.as_str()).unwrap_err();
    assert!(error.body["error"].as_str().unwrap().contains("Source Files"), "{error:?}");
  }

  #[test]
  fn verify_refuses_a_none_only_source_files_section() {
    let spec = SOURCE_FILES_SPEC.replace("## Source Files\n", "## Source Files\n\n- (none)\n");
    let error = validate_task_spec_markdown(&spec, StoreTaskType::Verify.as_str()).unwrap_err();
    assert!(error.body["error"].as_str().unwrap().contains("- (none) is refused"), "{error:?}");
  }

  #[test]
  fn verify_refuses_a_missing_source_files_heading() {
    let spec = SOURCE_FILES_SPEC.replace("## Source Files\n", "");
    let error = validate_task_spec_markdown(&spec, StoreTaskType::Verify.as_str()).unwrap_err();
    assert!(
      error.body["error"].as_str().unwrap().contains("missing required headings"),
      "{error:?}"
    );
  }

  #[test]
  fn a_non_verify_spec_keeps_accepting_none_only_sources() {
    let spec = SOURCE_FILES_SPEC.replace("## Source Files\n", "## Source Files\n\n- (none)\n");
    validate_task_spec_markdown(&spec, StoreTaskType::Implement.as_str())
      .expect("- (none) stays legal off verify");
  }

  fn coded_spec(body: &str) -> String {
    SOURCE_FILES_SPEC
      .replace("## Source Files\n", "## Source Files\n\n- (none)\n")
      .replace("## Goal\n\nCheck the plan.\n", &format!("## Goal\n\nCheck the plan.\n\n{body}\n"))
  }

  #[test]
  fn balanced_code_blocks_and_spans_pass() {
    let spec = coded_spec(
      "Run `cargo test` and `` `literal` `` spans.\n\n```rust\nfn main() { `not a span` }\n```\n\n~~~text\ntildues ~ inside\n~~~",
    );
    validate_task_spec_markdown(&spec, StoreTaskType::Implement.as_str())
      .expect("balanced markdown passes");
  }

  #[test]
  fn an_unclosed_fence_is_refused() {
    let spec = coded_spec("Before.\n\n```\nfn main() {}\n## still inside the fence");
    let error = validate_task_spec_markdown(&spec, StoreTaskType::Implement.as_str()).unwrap_err();
    assert!(
      error.body["error"].as_str().unwrap().contains("code fence opened at line"),
      "{error:?}"
    );
  }

  #[test]
  fn an_unclosed_inline_span_is_refused() {
    let spec = coded_spec("Use `cargo test now.\n\n## Next");
    let error = validate_task_spec_markdown(&spec, StoreTaskType::Implement.as_str()).unwrap_err();
    assert!(
      error.body["error"].as_str().unwrap().contains("inline code span opened at line"),
      "{error:?}"
    );
  }

  #[test]
  fn an_inline_span_does_not_close_in_the_next_section() {
    let spec = coded_spec("Use `cargo test\n## Another section\n`.");
    let error = validate_task_spec_markdown(&spec, StoreTaskType::Implement.as_str()).unwrap_err();
    assert!(
      error.body["error"].as_str().unwrap().contains("inline code span opened at line"),
      "{error:?}"
    );
  }

  #[test]
  fn a_mismatched_backtick_run_is_refused() {
    let spec = coded_spec("Open `` and close ` — the runs differ.");
    let error = validate_task_spec_markdown(&spec, StoreTaskType::Implement.as_str()).unwrap_err();
    assert!(error.body["error"].as_str().unwrap().contains("inline code span"), "{error:?}");
  }

  #[test]
  fn backticks_inside_a_fence_do_not_count() {
    let spec = coded_spec("```\n`unclosed` and ``` inside\n```\nAfter `ok`.");
    validate_task_spec_markdown(&spec, StoreTaskType::Implement.as_str())
      .expect("fence content is literal");
  }

  #[test]
  fn a_backtick_in_backtick_fence_info_does_not_hide_an_unmatched_span() {
    let spec = coded_spec("```x` is not a fence.\n\nAn unmatched ` span follows.");
    let error = validate_task_spec_markdown(&spec, StoreTaskType::Implement.as_str()).unwrap_err();
    assert!(error.body["error"].as_str().unwrap().contains("inline code span"), "{error:?}");
  }

  #[test]
  #[ignore = "integration"]
  fn source_files_reject_local_repository_copies_only() {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
      let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
      assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    }
    fn spec(source: &Path) -> String {
      SOURCE_FILES_SPEC
        .replace("## Source Files\n", &format!("## Source Files\n- {}\n", source.display()))
    }

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.test"]);
    fs::create_dir(repo.join("src")).unwrap();
    fs::write(repo.join("src/code.rs"), "code").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "initial"]);
    let clone = tmp.path().join("clone");
    git(tmp.path(), &["clone", "-q", repo.to_str().unwrap(), clone.to_str().unwrap()]);
    git(&repo, &["remote", "add", "origin", "git@example.test:owner/repo.git"]);
    git(&clone, &["remote", "set-url", "origin", "https://example.test/owner/repo"]);
    let worktree = tmp.path().join("worktree");
    git(&repo, &["worktree", "add", "-q", "--detach", worktree.to_str().unwrap()]);
    let link = tmp.path().join("linked-clone");
    symlink(&clone, &link).unwrap();
    let worktree_link = tmp.path().join("linked-worktree");
    symlink(&worktree, &worktree_link).unwrap();

    for (path, copy) in [
      (&repo, &repo),
      (&worktree, &worktree),
      (&clone, &clone),
      (&link, &clone),
      (&worktree_link, &worktree),
    ] {
      let source = path.join("src/code.rs");
      let task = spec(&source);
      validate_task_spec_markdown(&task, StoreTaskType::Implement.as_str()).unwrap();
      let message = delegate_sources::check_source_files(&task, Some(&repo), &[tmp.path()])
        .unwrap_err()
        .to_string();
      assert!(message.contains(copy.to_str().unwrap()), "{message}");
      assert!(message.contains("src/code.rs"), "{message}");
    }
    let host_file = tmp.path().join("LESSONS.md");
    fs::write(&host_file, "reference").unwrap();
    delegate_sources::check_source_files(&spec(&host_file), Some(&repo), &[tmp.path()]).unwrap();
    let body_path =
      SOURCE_FILES_SPEC.replace("## Source Files\n", "## Source Files\n- (none)\n").replace(
        "## Required Behavior\n",
        &format!("## Required Behavior\n- {}\n", clone.join("src/code.rs").display()),
      );
    delegate_sources::check_source_files(&body_path, Some(&repo), &[tmp.path()]).unwrap();
    validate_task_spec_markdown(
      &spec(&clone.join("src/code.rs")),
      StoreTaskType::Implement.as_str(),
    )
    .unwrap();
    git(&clone, &["remote", "remove", "origin"]);
    delegate_sources::check_source_files(
      &spec(&clone.join("src/code.rs")),
      Some(&repo),
      &[tmp.path()],
    )
    .unwrap();
  }

  #[test]
  fn print_spawned_rejects_null_missing_or_empty_ids() {
    for bad in [
      json!({"session_id": "w1", "run_id": null}),
      json!({"session_id": "w1"}),
      json!({"session_id": "w1", "run_id": ""}),
      json!({"session_id": null, "run_id": "r1"}),
      json!({"run_id": "r1"}),
      json!({"session_id": "", "run_id": "r1"}),
    ] {
      let error = print_spawned(&bad).unwrap_err();
      assert_eq!(error.code, 1, "{bad}");
    }
  }
}
