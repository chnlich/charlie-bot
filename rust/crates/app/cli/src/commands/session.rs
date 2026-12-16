//! The `session` verbs: create, tree, retry, archive, acknowledge,
//! cancel, reparent, send, dialog, trigger.
//!
//! `create` builds session metadata only (no first message); with `--parent` it becomes the v2
//! task create whose (parent, request_id) binds one stable node. `archive` and `cancel` keep the
//! sent-but-lost readback: a lost response reads this request's own close fact from the target
//! session's chat events, and a deferred close answers as the server's archive answer does, from the
//! session's metadata. `reparent` reads back its own `task_reparented` fact the same way.
//! `send` relays a message as an `agent_message` event and maps the 422 over-limit refusal to
//! exit 2. `dialog` prints one session's chat messages as plain text, oldest first, for piping
//! into `rg`.

use std::cmp::Reverse;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::commands::session_pending_triggers::{self, PendingTriggersArgs};
use crate::commands::session_readback::{find_local_task_close, find_local_task_reparent};
use crate::commands::session_requests::{
  AcknowledgeRequest, CancelRequest, CreateRequest, GroupRequest, ReparentRequest, RetryRequest, SendRequest,
  SetApproverRequest,
};
use crate::commands::session_task_object::create_task_object;
use crate::commands::session_trigger;
use charliebot_cli_common::args::with_infer_long_args;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_cli_common::fields::LIMIT;
use charliebot_cli_common::files;
use charliebot_cli_common::json_out;
use charliebot_cli_common::resolve;
use charliebot_cli_common::response::field;
use charliebot_cli_common::route;
use charliebot_core::config;
use charliebot_core::event_types;
use charliebot_core::paging;
use charliebot_core::run_token::SESSION_ID_ENV;
use charliebot_core::text_repr::{self, JsonStyle};
use charliebot_session_api::api as session_routes;
use charliebot_store::metadata::{ARCHIVE_OFFSET, TaskProfile, UtcDateTime};
use charliebot_store::{control_events, layout, run_records::RunRecord};
use charliebot_tasks::completion::{FAILURES_FIELD, STOPPED_RUNS_FIELD};
use charliebot_tasks::routes as task_routes;
use clap::builder::PossibleValuesParser;
use clap::{ArgGroup, Args, Command, CommandFactory, FromArgMatches, Parser, Subcommand};
use serde_json::{Map, Value, json};

/// Exit code when the server refuses the send (over-limit message): the usage-error exit code,
/// matching the session trigger's 422 mapping.
const EXIT_SEND_REFUSED: i32 = 2;

/// The events endpoint's clamp; the fewest requests a full dialog history admits.
const DIALOG_PAGE_LIMIT: i64 = 200;

/// The bounds the tree parser and the runs paging share.
const SESSION_PAGE_LIMIT_DEFAULT: i64 = 100;
const SESSION_PAGE_LIMIT_MAX: i64 = 500;

/// The response body style: raw UTF-8, `, ` between items, `: ` after keys, no indent.
const JSON_ENSURE_ASCII_FALSE: JsonStyle =
  JsonStyle { ensure_ascii: false, sort_keys: false, item_separator: ", ", key_separator: ": ", indent: None };

#[derive(Parser)]
#[command(name = "session", about = "CharlieBot session mutations")]
struct SessionCli {
  #[command(subcommand)]
  command: SessionCommand,
}

#[derive(Subcommand)]
enum SessionCommand {
  /// Create a session (metadata only, no first message)
  Create(CreateArgs),
  /// Page the task tree
  Tree(TreeArgs),
  /// Create the retry run of one recorded run
  Retry(RetryArgs),
  /// Archive a task or its subtree
  Archive(ArchiveArgs),
  /// Acknowledge exact task inputs the operator handled out-of-band
  Acknowledge(AcknowledgeArgs),
  /// Cancel a task; stop runs, end delegation, and cancel pending triggers for workers
  ///
  /// A worker's cancel also stops every process left in its session cgroup on this host, and reports the count as
  /// `stopped_processes`. Remote processes are not stopped: cancel reaches only what this host's cgroup holds and what
  /// registered triggers name. A step that could not finish is listed in `failures`, and the command then exits 1; the
  /// close is recorded either way.
  Cancel(CancelArgs),
  /// Move a task under a new parent; an agent moves tasks inside its own subtree only
  ///
  /// The moved task must sit below the caller's task, and the new parent must be the caller's task or below it. A root
  /// session that a cron task binds may also move in. The move keeps each moved session's effective prompt word for word:
  /// a move that would add a subtree rule to it, or drop one it cannot carry, is refused.
  Reparent(ReparentArgs),
  /// Set who approves a task: `user` holds its self-archive until the user opens the session, `parent` closes it at run end
  SetApprover(SetApproverArgs),
  /// Relay a message to another session as an agent_message.
  ///
  /// A message from a manager to an archived manager session below it reopens that session with its conversation, and
  /// the message runs once in it. A session that the user archived stays closed to agents: the user's Unarchive click
  /// reopens it. An ended worker stays ended: dispatch a new task for its work. A message with --no-wake reopens nothing.
  Send(SendArgs),
  /// Print one session's chat messages as plain text, oldest first (for rg)
  Dialog(DialogArgs),
  /// Print a child session's conclusion text
  Conclusion(ConclusionArgs),
  /// Print one session's pending triggers as JSON, earliest deadline first: what a child waits on, and until when
  PendingTriggers(PendingTriggersArgs),
}

#[derive(Args)]
struct CreateArgs {
  /// Session/task name (optional)
  #[arg(long)]
  name: Option<String>,
  /// Backend id (optional)
  #[arg(long)]
  backend: Option<String>,
  /// Group name to assign after creation (optional)
  #[arg(long, conflicts_with = "parent")]
  group: Option<String>,
  /// Parent task id (optional; v2 task create)
  #[arg(long)]
  parent: Option<String>,
  /// Task profile (v2 task create)
  #[arg(long, value_parser = PossibleValuesParser::new(TaskProfile::NAMES))]
  profile: Option<String>,
  /// Path to the task object JSON (v2 task create)
  #[arg(long)]
  task_file: Option<String>,
  /// Request id binding the stable node id (defaults to a fresh UUID)
  #[arg(long)]
  request_id: Option<String>,
  /// Who approves the task (v2 task create; defaults to `user`)
  #[arg(long, value_parser = ["user", "parent"])]
  approver: Option<String>,
}

#[derive(Args)]
struct TreeArgs {
  /// Parent task id (default: the roots)
  #[arg(long)]
  root: Option<String>,
  /// Include archived/collapsed rows
  #[arg(long)]
  include_archived: bool,
  /// Page size, 1..500
  #[arg(long, default_value_t = SESSION_PAGE_LIMIT_DEFAULT)]
  limit: i64,
  /// Next cursor from the previous page
  #[arg(long)]
  cursor: Option<String>,
}

#[derive(Args)]
struct RetryArgs {
  /// Task id
  session_id: String,
  /// The run id being retried
  #[arg(long)]
  run: String,
  /// Request id binding the retry run (defaults to a fresh UUID)
  #[arg(long)]
  request_id: Option<String>,
}

#[derive(Args)]
struct ArchiveArgs {
  /// Task id
  session_id: String,
  /// Confirm the target is outside the caller's subtree; an agent needs it to archive such a task
  #[arg(long)]
  archive_non_child: bool,
  /// Path to the archive request's JSON body (summary, result_refs, run_ids); required to archive the
  /// caller's own task, optional otherwise (the summary then defaults to "archived by <caller task id>")
  #[arg(long)]
  result_file: Option<String>,
  /// Request id binding the archive (defaults to a fresh UUID)
  #[arg(long)]
  request_id: Option<String>,
}

#[derive(Args)]
struct AcknowledgeArgs {
  /// Task id
  session_id: String,
  /// Comma-separated input event ids being resolved (each must currently be pending)
  #[arg(long)]
  input_ids: String,
  /// Optional note recorded with the acknowledgement
  #[arg(long, default_value = "")]
  note: String,
  /// Request id binding the acknowledgement (defaults to a fresh UUID)
  #[arg(long)]
  request_id: Option<String>,
}

#[derive(Args)]
struct CancelArgs {
  /// Task id
  session_id: String,
  /// Cancellation reason
  #[arg(long)]
  reason: String,
  /// Request id binding the cancel (defaults to a fresh UUID)
  #[arg(long)]
  request_id: Option<String>,
}

#[derive(Args)]
struct ReparentArgs {
  /// Task id
  session_id: String,
  /// The new parent task id
  #[arg(long)]
  parent: String,
}

#[derive(Args)]
struct SetApproverArgs {
  /// Task id
  session_id: String,
  /// The approver: `user` or `parent`
  #[arg(value_parser = ["user", "parent"])]
  approver: String,
}

#[derive(Args)]
struct SendArgs {
  /// Target session id
  target: String,
  /// Message text; long content belongs in a file. A message over 4000 weighted characters (CJK characters and
  /// fullwidth characters count 2) exits 2; send a short message with the path of the file.
  #[arg(long, group = "source")]
  message: Option<String>,
  /// Read the message text from this file
  #[arg(long, group = "source")]
  file: Option<String>,
  /// Session ID (optional; taken from the CHARLIEBOT_SESSION_ID the server writes)
  #[arg(long)]
  session: Option<String>,
  /// Queue the message without starting a turn in the target. The target reads it at its next turn from any other
  /// cause, marked with your session and the send time. For a message that only informs; a message the target must
  /// act on goes without this flag. It reopens no archived target: a message without this flag does.
  #[arg(long)]
  no_wake: bool,
}

#[derive(Args)]
struct DialogArgs {
  /// Session ID to read (optional; without it, the session of CHARLIEBOT_SESSION_ID or of the session directory the
  /// command runs in). A read names any session; the server still checks that the caller may read it.
  #[arg(long)]
  session: Option<String>,
  /// Print only the last N complete turns plus the turn in progress
  #[arg(long)]
  turns: Option<i64>,
  /// Print only real user messages and platform summons
  #[arg(long = "from", value_parser = ["user"])]
  from: Option<String>,
}

#[derive(Args)]
struct ConclusionArgs {
  /// Child session id
  #[arg(long)]
  session: String,
  /// Run id (optional; default is the newest ended run with a conclusion)
  #[arg(long)]
  run: Option<String>,
}

/// Parse the session arguments and run one verb. Parser errors print and exit on their own: help
/// exits 0, a usage error exits 2. The `trigger` verb keeps its own parser
/// ([`session_trigger::command`]) and rides the same `session` parse, so its registration logic
/// stays in one place.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let command = send_source_group(with_infer_long_args(SessionCli::command().subcommand(session_trigger::command())));
  let argv = std::iter::once(OsString::from("charliebot session")).chain(args.iter().cloned());
  let matches = match command.try_get_matches_from(argv) {
    Ok(matches) => matches,
    Err(error) => error.exit(),
  };
  if matches.subcommand_name() == Some("trigger") {
    let trigger = matches.subcommand_matches("trigger").expect("the trigger verb matched");
    return session_trigger::run(trigger);
  }
  let cli = SessionCli::from_arg_matches(&matches).expect("try_get_matches_from validated the arguments");
  match cli.command {
    SessionCommand::Create(args) => create(&args),
    SessionCommand::Tree(args) => tree(&args),
    SessionCommand::Retry(args) => retry(&args),
    SessionCommand::Archive(args) => archive(&args),
    SessionCommand::Acknowledge(args) => acknowledge(&args),
    SessionCommand::Cancel(args) => cancel(&args),
    SessionCommand::Reparent(args) => reparent(&args),
    SessionCommand::SetApprover(args) => set_approver(&args),
    SessionCommand::Send(args) => send(&args),
    SessionCommand::Dialog(args) => dialog(&args),
    SessionCommand::Conclusion(args) => conclusion(&args),
    SessionCommand::PendingTriggers(args) => session_pending_triggers::run(&args),
  }
}

/// The `send` source group: `--message` or `--file`, exactly one.
fn send_source_group(command: Command) -> Command {
  let mut command = command;
  if let Some(send) = command.find_subcommand_mut("send") {
    let group = ArgGroup::new("source").required(true).multiple(false).args(["message", "file"]);
    *send = send.clone().group(group);
  }
  command
}

fn parse_json(flag_name: &str, text: &str) -> Result<Value, CliExit> {
  serde_json::from_str(text).map_err(|error| CliExit::error(format!("{flag_name}: {error}")))
}

fn create(args: &CreateArgs) -> Result<(), CliExit> {
  let v2 = args.parent.is_some() || args.profile.is_some() || args.task_file.is_some();
  if args.approver.is_some() && !v2 {
    return Err(CliExit::usage("--approver needs a v2 task create: pass --parent and --profile"));
  }
  let mut request = CreateRequest {
    name: args.name.as_deref(),
    backend: args.backend.as_deref(),
    task: None,
    parent: None,
    profile: None,
    request_id: None,
  };
  if v2 {
    let parent =
      args.parent.as_deref().ok_or_else(|| CliExit::usage("v2 task create requires both --parent and --profile"))?;
    let profile = args
      .profile
      .as_deref()
      .filter(|profile| !profile.is_empty())
      .ok_or_else(|| CliExit::usage("v2 task create requires both --parent and --profile"))?;
    let task_file = match &args.task_file {
      Some(task_file) => {
        let text = files::read_required_text_file("--task-file", task_file)?;
        Some(parse_json("--task-file", &text)?)
      }
      None => None,
    };
    request.task = create_task_object(task_file, args.approver.as_deref())?;
    request.parent = Some(parent);
    request.profile = Some(profile);
    request.request_id = Some(args.request_id.clone().unwrap_or_else(control_events::new_request_id));
  }
  let mut result: Value = client::post_typed(session_routes::SESSIONS_PATH, &request, None, &[])?;
  if let Some(group) = &args.group {
    let id =
      field(&result, "id")?.as_str().ok_or_else(|| CliExit::error("the create response's id is not a string"))?;
    result = client::post_typed(
      &route::fill(session_routes::SESSION_GROUP_PATH, &[id]),
      &GroupRequest { group: group.as_str() },
      None,
      &[],
    )?;
  }
  json_out::print_result(&result);
  Ok(())
}

fn tree(args: &TreeArgs) -> Result<(), CliExit> {
  let mut params = vec![
    (LIMIT.to_string(), args.limit.to_string()),
    (session_routes::SESSION_TREE_INCLUDE_ARCHIVED_QUERY.to_string(), args.include_archived.to_string()),
  ];
  if let Some(root) = &args.root {
    params.push((session_routes::SESSION_TREE_PARENT_ID_QUERY.to_string(), root.clone()));
  }
  if let Some(cursor) = &args.cursor {
    params.push((session_routes::SESSION_TREE_CURSOR_QUERY.to_string(), cursor.clone()));
  }
  let result = client::get(session_routes::SESSION_TREE_PATH, Some(params))?;
  json_out::print_result(&result);
  Ok(())
}

fn retry(args: &RetryArgs) -> Result<(), CliExit> {
  let request = RetryRequest {
    request_id: args.request_id.clone().unwrap_or_else(control_events::new_request_id),
    run_id: &args.run,
  };
  let result: Value = client::post_typed(
    &route::fill(task_routes::SESSION_RETRY_PATH, &[args.session_id.as_str()]),
    &request,
    None,
    &[],
  )?;
  json_out::print_result(&result);
  Ok(())
}

fn archive(args: &ArchiveArgs) -> Result<(), CliExit> {
  let mut body: Map<String, Value> = match &args.result_file {
    Some(result_file) => {
      let text = files::read_required_text_file("--result-file", result_file)?;
      match parse_json("--result-file", &text)? {
        Value::Object(body) => body,
        _ => return Err(CliExit::usage("--result-file must carry the archive request's JSON object")),
      }
    }
    None => Map::new(),
  };
  if args.archive_non_child {
    body.insert(task_routes::ARCHIVE_NON_CHILD_FIELD.to_string(), json!(true));
  }
  let request_id = args
    .request_id
    .clone()
    .or_else(|| {
      body
        .get(event_types::REQUEST_ID)
        .filter(|value| text_repr::is_truthy(value))
        .and_then(Value::as_str)
        .map(str::to_string)
    })
    .unwrap_or_else(control_events::new_request_id);
  body.insert(event_types::REQUEST_ID.to_string(), json!(request_id));

  let home = charliebot_home_or_exit()?;
  let task_id = args.session_id.clone();
  let readback = move || find_local_task_close(&home, &task_id, &request_id);
  let result = client::post(
    &route::fill(task_routes::SESSION_ARCHIVE_PATH, &[args.session_id.as_str()]),
    Value::Object(body),
    Some(Box::new(readback)),
    &[],
  )?;
  json_out::print_result(&result);
  Ok(())
}

fn acknowledge(args: &AcknowledgeArgs) -> Result<(), CliExit> {
  let input_ids: Vec<String> =
    args.input_ids.split(',').map(str::trim).filter(|part| !part.is_empty()).map(str::to_string).collect();
  if input_ids.is_empty() {
    return Err(CliExit::usage("--input-ids must name at least one input event id"));
  }
  let request = AcknowledgeRequest {
    request_id: args.request_id.clone().unwrap_or_else(control_events::new_request_id),
    input_ids,
    note: &args.note,
  };
  let result: Value = client::post_typed(
    &route::fill(task_routes::TASK_INPUTS_ACKNOWLEDGE_PATH, &[args.session_id.as_str()]),
    &request,
    None,
    &[],
  )?;
  json_out::print_result(&result);
  Ok(())
}

fn cancel(args: &CancelArgs) -> Result<(), CliExit> {
  let request_id = args.request_id.clone().unwrap_or_else(control_events::new_request_id);
  let request = CancelRequest { request_id: request_id.clone(), reason: &args.reason };

  let home = charliebot_home_or_exit()?;
  let task_id = args.session_id.clone();
  let readback = move || find_local_task_close(&home, &task_id, &request_id);
  let result: Value = client::post_typed(
    &route::fill(task_routes::SESSION_CANCEL_PATH, &[args.session_id.as_str()]),
    &request,
    Some(Box::new(readback)),
    &[],
  )?;
  json_out::print_result(&result);

  // A readback of a lost response reads the close fact, which carries no failure list, as it carries no stopped runs.
  let failures = result.get(FAILURES_FIELD).and_then(Value::as_array).cloned().unwrap_or_default();
  if !failures.is_empty() {
    for failure in &failures {
      eprintln!("{}", text_repr::value_str(failure));
    }
    std::process::exit(1);
  }

  let stopped_runs = result.get(STOPPED_RUNS_FIELD).and_then(Value::as_array).cloned().unwrap_or_default();
  let unresolved: Vec<&Value> =
    stopped_runs.iter().filter(|item| item.get("outcome").is_none_or(Value::is_null)).collect();
  if unresolved.is_empty() {
    return Ok(());
  }
  let run_ids: Vec<&str> = unresolved
    .iter()
    .map(|item| {
      field(item, event_types::RUN_ID)?.as_str().ok_or_else(|| CliExit::error("a stopped run's run_id is not a string"))
    })
    .collect::<Result<_, _>>()?;
  let mut run_rows: Map<String, Value> = Map::new();
  let mut cursor: Option<String> = None;
  while run_ids.iter().any(|run_id| !run_rows.contains_key(*run_id)) {
    let mut params = vec![(LIMIT.to_string(), SESSION_PAGE_LIMIT_MAX.to_string())];
    if let Some(cursor) = &cursor {
      params.push(("cursor".to_string(), cursor.clone()));
    }
    let page = client::get(&route::fill(session_routes::SESSION_RUNS_PATH, &[args.session_id.as_str()]), Some(params))?;
    let item_rows = field(&page, "items")?.as_array().cloned().unwrap_or_default();
    for row in item_rows {
      let id = field(&row, "id")?.as_str().ok_or_else(|| CliExit::error("a run row's id is not a string"))?;
      if run_ids.contains(&id) {
        run_rows.insert(id.to_string(), row);
      }
    }
    cursor = match field(&page, paging::NEXT_CURSOR)? {
      Value::Null => break,
      value => Some(text_repr::value_str(value)),
    };
  }
  let mut lines = String::new();
  for run_id in &run_ids {
    let row = run_rows.get(*run_id).ok_or_else(|| CliExit::error(format!("the runs listing lacks run {run_id}")))?;
    let pid = text_repr::value_str(field(row, "pid")?);
    lines.push_str(&format!("run {run_id} pid {pid} did not exit\n"));
  }
  eprint!("{lines}");
  std::process::exit(1);
}

fn set_approver(args: &SetApproverArgs) -> Result<(), CliExit> {
  let result: Value = client::patch_typed(
    &route::fill(session_routes::SESSION_PATH, &[args.session_id.as_str()]),
    &SetApproverRequest { approver: &args.approver },
    None,
    &[],
  )?;
  json_out::print_result(&result);
  Ok(())
}

fn reparent(args: &ReparentArgs) -> Result<(), CliExit> {
  let home = charliebot_home_or_exit()?;
  let task_id = args.session_id.clone();
  let parent_id = args.parent.clone();
  let caller_session_id = std::env::var(SESSION_ID_ENV).ok().filter(|value| !value.is_empty());
  let sent_at = UtcDateTime::now();
  let readback = move || find_local_task_reparent(&home, &task_id, &parent_id, caller_session_id.as_deref(), sent_at);
  let result: Value = client::patch_typed(
    &route::fill(session_routes::SESSION_PATH, &[args.session_id.as_str()]),
    &ReparentRequest { parent: &args.parent },
    Some(Box::new(readback)),
    &[],
  )?;
  json_out::print_result(&result);
  Ok(())
}

fn send(args: &SendArgs) -> Result<(), CliExit> {
  // The server takes the sender from the verified caller, so the resolved session is not sent. The resolution still
  // runs, so a mismatched or ambiguous `--session` is refused here as before.
  resolve::resolve_from_env(args.session.as_deref())?;
  let content = match (&args.message, &args.file) {
    (Some(message), _) => message.clone(),
    (None, Some(file)) => files::read_required_text_file("--file", file)?,
    (None, None) => {
      // The clap source group makes one of the two required; the branch mirrors it.
      return Err(CliExit::usage("one of --message or --file is required"));
    }
  };
  let request = SendRequest { target_session_id: &args.target, content: &content, no_wake: args.no_wake };
  let result: Value =
    client::post_typed(task_routes::SESSION_MESSAGE_PATH, &request, None, &[(422, EXIT_SEND_REFUSED)])?;
  json_out::print_result(&result);
  Ok(())
}

fn dialog(args: &DialogArgs) -> Result<(), CliExit> {
  if args.turns.is_some_and(|turns| turns < 1) {
    return Err(CliExit::usage("--turns must be an integer of at least 1"));
  }
  let session_id = resolve::resolve_read_from_env(args.session.as_deref())?;
  // The bootstrap payload is the newest page the chat UI opens with; its oldest_message_ordinal is
  // the cursor backward paging starts from, in the events endpoint's own cursor space.
  let boot = client::get(&route::fill(session_routes::SESSION_BOOTSTRAP_PATH, &[session_id.as_str()]), None)?;
  let mut page_starts = vec![
    field(&boot, session_routes::OLDEST_MESSAGE_ORDINAL_FIELD)?
      .as_i64()
      .ok_or_else(|| CliExit::error(format!("{} must be an integer", session_routes::OLDEST_MESSAGE_ORDINAL_FIELD)))?,
  ];
  let mut pages: Vec<Vec<Value>> = vec![field(&boot, "messages")?.as_array().cloned().unwrap_or_default()];
  let mut cursor = page_starts[0];
  let mut has_more = text_repr::is_truthy(field(&boot, session_routes::HAS_MORE_FIELD)?);
  let mut separators = count_separators(&pages[0]);
  // --turns stops once the fetched pages hold one separator more than the requested turn count —
  // everything after the (N+1)-th last separator is then the last N complete turns plus the turn
  // in progress.
  let turn_budget = args.turns.map(|turns| turns + 1);
  while has_more && turn_budget.is_none_or(|budget| (separators as i64) < budget) {
    let page = client::get(
      &route::fill(session_routes::SESSION_EVENTS_PATH, &[session_id.as_str()]),
      Some(vec![("before".to_string(), cursor.to_string()), (LIMIT.to_string(), DIALOG_PAGE_LIMIT.to_string())]),
    )?;
    let messages = field(&page, "messages")?.as_array().cloned().unwrap_or_default();
    separators += count_separators(&messages);
    pages.push(messages);
    let next_before = field(&page, session_routes::NEXT_BEFORE_FIELD)?
      .as_i64()
      .ok_or_else(|| CliExit::error(format!("{} must be an integer", session_routes::NEXT_BEFORE_FIELD)))?;
    page_starts.push(next_before);
    cursor = next_before;
    has_more = text_repr::is_truthy(field(&page, session_routes::HAS_MORE_FIELD)?);
  }

  let mut cut = 0usize;
  if let Some(turns) = args.turns {
    let ascending: Vec<&Value> = pages.iter().rev().flatten().collect();
    let separator_positions: Vec<usize> = ascending
      .iter()
      .enumerate()
      .filter(|(_, message)| message.get("role").and_then(Value::as_str) == Some(event_types::SEPARATOR_ROLE))
      .map(|(index, _)| index)
      .collect();
    // Fewer than N+1 separators means the whole fetched history is N turns or less: print all of
    // it, cut 0 included.
    if separator_positions.len() > turns as usize {
      cut = separator_positions[separator_positions.len() - turns as usize - 1] + 1;
    }
  }

  let mut printed = 0usize;
  let mut blocks: Vec<String> = Vec::new();
  let mut first: Option<(i64, usize, Value)> = None;
  let newest_pages = page_starts.iter().rev().zip(pages.iter().rev());
  for (page_start, page) in newest_pages {
    let indexed_messages = page.iter().enumerate();
    for (position, message) in indexed_messages {
      if printed < cut {
        printed += 1;
        continue;
      }
      if args.from.as_deref() == Some("user") && !is_user_or_summon(message) {
        continue;
      }
      let Some(block) = format_message_block(message) else { continue };
      // The header's anchor is re-taken while the first block's event index is None.
      if first.as_ref().is_none_or(|(_, _, event_index)| event_index.is_null()) {
        first = Some((*page_start, position, message.get(event_types::EVENT_INDEX).cloned().unwrap_or(Value::Null)));
      }
      blocks.push(block);
      printed += 1;
    }
  }
  if blocks.is_empty() {
    return Ok(());
  }
  if let Some(turns) = args.turns {
    let unit = earlier_unit(&boot)?;
    let (page_start, position, event_index) =
      first.expect("the first printed message is recorded with the first block");
    blocks.insert(
      0,
      format!(
        "last {turns} turns · from event {} · {} earlier {unit}",
        text_repr::value_str(&event_index),
        page_start + position as i64
      ),
    );
  }
  println!("{}", blocks.join("\n\n"));
  Ok(())
}

/// `_earlier_unit`: the bootstrap session's `archive_offset` says which cursor space the pages
/// use; without it the unit is a guess, so the command stops instead of printing one.
fn earlier_unit(boot: &Value) -> Result<&'static str, CliExit> {
  let offset = boot.get("session").and_then(|session| session.get(ARCHIVE_OFFSET)).and_then(Value::as_i64);
  match offset {
    Some(offset) => Ok(if offset > 0 { "events" } else { "messages" }),
    None => Err(CliExit::error(
      "bootstrap payload lacks the session's archive_offset; refusing to guess whether --turns counts messages or events",
    )),
  }
}

fn count_separators(page: &[Value]) -> usize {
  page.iter().filter(|message| message.get("role").and_then(Value::as_str) == Some(event_types::SEPARATOR_ROLE)).count()
}

/// One block per chat message with a body or at least one tool call; `None` when the message has
/// neither (a turn divider prints nothing).
fn format_message_block(message: &Value) -> Option<String> {
  let body = match message.get("content") {
    Some(Value::String(text)) => text.clone(),
    Some(Value::Null) | None => String::new(),
    Some(other) => text_repr::json_dumps(other, &JSON_ENSURE_ASCII_FALSE),
  };
  let tools = message.get("tools").and_then(Value::as_array).cloned().unwrap_or_default();
  if body.is_empty() && tools.is_empty() {
    return None;
  }
  let role = text_repr::value_str(message.get("role").unwrap_or(&Value::Null));
  let timestamp = message
    .get("timestamp")
    .filter(|timestamp| text_repr::is_truthy(timestamp))
    .map(text_repr::value_str)
    .unwrap_or_default();
  let event_index = text_repr::value_str(message.get(event_types::EVENT_INDEX).unwrap_or(&Value::Null));
  let mut lines = vec![format!("## {role} · {timestamp} · event {event_index}")];
  if !body.is_empty() {
    lines.push(body);
  }
  lines.extend(tools.iter().map(|tool| {
    let name = text_repr::value_str(tool.get("name").unwrap_or(&Value::Null));
    format!("$ {name} {}", charliebot_tasks::tool_line::tool_input_first_line(tool))
  }));
  Some(lines.join("\n"))
}

fn is_user_or_summon(message: &Value) -> bool {
  let mut event = message.clone();
  if !event.is_object() {
    return false;
  }
  if event.get("type").is_none()
    && let Some(role) = event.get("role")
  {
    event["type"] = role.clone();
  }
  event_types::is_real_user_message(&event) || event_types::is_platform_summon(&event)
}

fn conclusion(args: &ConclusionArgs) -> Result<(), CliExit> {
  let home = charliebot_home_or_exit()?;
  let text = conclusion_in_home(&home, args)?;
  print_conclusion(&text);
  Ok(())
}

fn conclusion_in_home(home: &Path, args: &ConclusionArgs) -> Result<String, CliExit> {
  let session_dir = config::sessions_dir_in(home).join(&args.session);
  if !session_dir.is_dir() {
    return Err(CliExit::usage(format!("session {} does not exist", args.session)));
  }
  let runs_dir = layout::runs_dir(&session_dir);
  if let Some(run_id) = &args.run {
    let run_dir = runs_dir.join(run_id);
    if !run_dir.is_dir() {
      return Err(CliExit::usage(format!("run {run_id} does not exist in session {}", args.session)));
    }
    if let Some(text) = extract_run_conclusion(&run_dir)? {
      return Ok(text);
    }
    return Err(CliExit::usage(format!("no conclusion found for run {run_id} in session {}", args.session)));
  }

  let entries = match std::fs::read_dir(&runs_dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => {
      return Err(CliExit::usage(format!("no runs found in session {}", args.session)));
    }
    Err(error) => return Err(CliExit::error(format!("reading {}: {error}", runs_dir.display()))),
  };

  let mut ended_runs: Vec<(RunRecord, PathBuf)> = Vec::new();
  for entry in entries {
    let entry = entry.map_err(|error| CliExit::error(format!("reading {}: {error}", runs_dir.display())))?;
    let path = entry.path();
    if !path.is_dir() {
      continue;
    }
    let metadata_path = path.join(charliebot_store::run_records::RUN_METADATA_NAME);
    if let Ok(record) = charliebot_store::run_records::read_run_record_file(&metadata_path)
      && record.ended_at.is_some()
    {
      ended_runs.push((record, path));
    }
  }

  // The store's canonical run order, newest first.
  ended_runs.sort_by_key(|(record, _)| Reverse(charliebot_store::run_records::run_sort_key(record)));

  for (_record, run_dir) in ended_runs {
    if let Some(text) = extract_run_conclusion(&run_dir)? {
      return Ok(text);
    }
  }

  Err(CliExit::usage(format!("no ended run with a conclusion found in session {}", args.session)))
}

fn extract_run_conclusion(run_dir: &Path) -> Result<Option<String>, CliExit> {
  charliebot_tasks::review::read_run_conclusion(run_dir).map_err(|error| CliExit::error(format!("{error:#}")))
}

fn print_conclusion(text: &str) {
  print!("{text}");
  if !text.ends_with('\n') {
    println!();
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::Path;

  use charliebot_tasks::completion::PENDING_UNTIL_USER_VIEW;
  use tempfile::TempDir;

  use super::*;

  const TASK_ID: &str = "4f1c2a0e-7b1d-5c3e-9a2f-1d2e3f4a5b6c";
  const REQUEST_ID: &str = "archive-request-1";

  /// A CHARLIEBOT_HOME whose one session holds the given metadata document and chat events.
  fn home_with_session(metadata: &Value, events: &[Value]) -> TempDir {
    let home = tempfile::tempdir().expect("a temp home");
    let session_dir = config::sessions_dir_in(home.path()).join(TASK_ID);
    fs::create_dir_all(layout::data_dir(&session_dir)).expect("the session's data directory is created");
    fs::write(layout::metadata_path(&session_dir), metadata.to_string()).expect("the metadata is written");
    let lines: Vec<String> = events.iter().map(Value::to_string).collect();
    fs::write(layout::chat_events_path(&session_dir), lines.join("\n") + "\n").expect("the events are written");
    home
  }

  /// A session metadata document whose task record names `approver` and whose last reply is unread.
  fn metadata(approver: &str) -> Value {
    json!({
      "id": TASK_ID,
      "name": "manager",
      "profile": "manager",
      "has_unread": true,
      "task": {"approver": approver},
    })
  }

  fn close_requested() -> Value {
    json!({"type": event_types::TASK_CLOSE_REQUESTED, "id": "close-request-1", "request_id": REQUEST_ID})
  }

  fn home_with_run_log(chat_events: &[Value], run_events: &[Value]) -> TempDir {
    let home = home_with_session(&metadata("user"), chat_events);
    let session_dir = config::sessions_dir_in(home.path()).join(TASK_ID);
    let run_dir = layout::runs_dir(&session_dir).join("run-1");
    fs::create_dir_all(&run_dir).unwrap();
    let lines = run_events.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
    fs::write(run_dir.join(charliebot_store::run_logs::RUN_EVENTS_NAME), lines + "\n").unwrap();
    home
  }

  fn conversation_outputs(home: &Path) -> (Vec<Value>, String) {
    let session_dir = config::sessions_dir_in(home).join(TASK_ID);
    let events = fs::read_to_string(layout::chat_events_path(&session_dir))
      .unwrap()
      .lines()
      .map(|line| serde_json::from_str::<Value>(line).unwrap())
      .collect::<Vec<_>>();
    let mut aggregator =
      charliebot_store::MessageAggregator::new(0, false, charliebot_core::config::BackendsConfig::default());
    let mut messages = Vec::new();
    for event in &events {
      for frame in aggregator.feed(event).unwrap() {
        if frame.get("type").and_then(Value::as_str) == Some("message") {
          messages.push(frame["message"].clone());
        }
      }
    }
    for frame in aggregator.flush_pending() {
      if frame.get("type").and_then(Value::as_str) == Some("message") {
        messages.push(frame["message"].clone());
      }
    }
    let dialog = messages.iter().filter_map(format_message_block).collect::<Vec<_>>().join("\n\n");
    (messages, dialog)
  }

  #[test]
  fn a_lost_archive_of_a_user_approved_task_reads_the_user_view_pending_answer() {
    let home = home_with_session(&metadata("user"), &[close_requested()]);

    let readback = find_local_task_close(home.path(), TASK_ID, REQUEST_ID);

    assert_eq!(readback, Ok(Some(json!({"archived": [], "pending": PENDING_UNTIL_USER_VIEW}))));
  }

  #[test]
  fn a_lost_archive_of_a_parent_approved_task_keeps_pending_run_finish() {
    let home = home_with_session(&metadata("parent"), &[close_requested()]);

    let readback = find_local_task_close(home.path(), TASK_ID, REQUEST_ID);

    assert_eq!(
      readback,
      Ok(Some(json!({"session_id": TASK_ID, "request_id": REQUEST_ID, "status": "pending_run_finish"})))
    );
  }

  #[test]
  fn a_lost_archive_of_a_thread_session_reads_the_user_view_pending_answer() {
    let mut meta = metadata("user");
    meta["slack_origin"] = json!({"team_id": "T1", "channel_id": "C1", "thread_ts": "1700000000.000100"});
    let home = home_with_session(&meta, &[close_requested()]);

    let readback = find_local_task_close(home.path(), TASK_ID, REQUEST_ID);

    assert_eq!(readback, Ok(Some(json!({"archived": [], "pending": PENDING_UNTIL_USER_VIEW}))));
  }

  #[test]
  fn a_closed_fact_outranks_the_deferral_written_before_it() {
    let closed_id = control_events::stable_close_event_id(TASK_ID, REQUEST_ID);
    let closed = json!({"type": event_types::TASK_CLOSED, "id": closed_id});
    let home = home_with_session(&metadata("user"), &[close_requested(), closed]);

    let readback = find_local_task_close(home.path(), TASK_ID, REQUEST_ID);

    assert_eq!(
      readback,
      Ok(Some(json!({"session_id": TASK_ID, "task_state": "completed", "closed_event_id": closed_id})))
    );
  }

  /// Append one raw line to the session's live chat log, as a torn write would leave it.
  fn append_raw_event_line(home: &TempDir, bytes: &[u8]) {
    let events_path = layout::chat_events_path(&config::sessions_dir_in(home.path()).join(TASK_ID));
    let mut file = fs::OpenOptions::new().append(true).open(&events_path).expect("the live log opens");
    std::io::Write::write_all(&mut file, bytes).expect("the raw line is appended");
  }

  #[test]
  fn a_torn_line_stops_the_archive_readback_naming_the_file_and_line() {
    let home = home_with_session(&metadata("user"), &[close_requested()]);
    append_raw_event_line(&home, b"{\"type\": \"task_clo\n");

    let error = find_local_task_close(home.path(), TASK_ID, REQUEST_ID).expect_err("the torn line stops the readback");

    let text = error.body.to_string();
    assert!(text.contains("chat_events.jsonl: line 2"), "the error names the file and line: {text}");
  }

  #[test]
  fn a_line_that_is_not_utf8_stops_the_archive_readback_naming_the_line() {
    let home = home_with_session(&metadata("user"), &[close_requested()]);
    append_raw_event_line(&home, b"\xff\xfe\n");

    let error = find_local_task_close(home.path(), TASK_ID, REQUEST_ID).expect_err("the bad line stops the readback");

    let text = error.body.to_string();
    assert!(text.contains("chat_events.jsonl: line 2"), "the error names the file and line: {text}");
  }

  #[test]
  fn a_line_that_is_not_an_object_stops_the_reparent_readback_naming_the_line() {
    let home = home_with_session(&metadata("user"), &[close_requested()]);
    append_raw_event_line(&home, b"[1, 2]\n");

    let error = find_local_task_reparent(home.path(), TASK_ID, "parent-1", None, UtcDateTime::now())
      .expect_err("the non-object line stops the readback");

    let text = error.body.to_string();
    assert!(text.contains("chat_events.jsonl: line 2 is not a JSON object"), "the error names the line: {text}");
  }

  #[test]
  fn a_closed_fact_before_a_torn_line_answers_without_reading_the_torn_line() {
    let closed_id = control_events::stable_close_event_id(TASK_ID, REQUEST_ID);
    let closed = json!({"type": event_types::TASK_CLOSED, "id": closed_id});
    let home = home_with_session(&metadata("user"), &[closed]);
    append_raw_event_line(&home, b"{\"torn\n");

    let readback = find_local_task_close(home.path(), TASK_ID, REQUEST_ID);

    assert_eq!(
      readback,
      Ok(Some(json!({"session_id": TASK_ID, "task_state": "completed", "closed_event_id": closed_id})))
    );
  }

  #[test]
  fn an_approver_the_metadata_cannot_decode_fails_loud() {
    let home = home_with_session(&metadata("owner"), &[close_requested()]);

    let readback = find_local_task_close(home.path(), TASK_ID, REQUEST_ID);

    assert!(readback.is_err(), "an unknown approver must not pick either answer: {readback:?}");
  }

  #[test]
  fn thinking_token_run_log_lines_do_not_change_web_conversation_or_session_dialog() {
    let chat_events = [
      json!({"type": "user", "id": "user-1", "timestamp": "2026-11-10T12:00:00Z", "content": "Question"}),
      json!({
        "type": "assistant",
        "id": "assistant-1",
        "timestamp": "2026-11-10T12:00:01Z",
        "message": {"content": [{"type": "text", "text": "Answer"}]}
      }),
      json!({"type": "master_done", "id": "done-1", "timestamp": "2026-11-10T12:00:02Z"}),
    ];
    let thinking = json!({"type": "system", "subtype": "thinking_tokens", "estimated_tokens": 1});
    let result = json!({"type": "result", "result": "Answer"});
    let with_thinking = home_with_run_log(&chat_events, &[thinking, result.clone()]);
    let without_thinking = home_with_run_log(&chat_events, &[result]);

    let with_log =
      fs::read(config::sessions_dir_in(with_thinking.path()).join(TASK_ID).join("data/runs/run-1/events.jsonl"))
        .unwrap();
    let without_log =
      fs::read(config::sessions_dir_in(without_thinking.path()).join(TASK_ID).join("data/runs/run-1/events.jsonl"))
        .unwrap();
    assert_ne!(with_log, without_log, "the run-log variants differ");

    let with_outputs = conversation_outputs(with_thinking.path());
    let without_outputs = conversation_outputs(without_thinking.path());
    assert_eq!(with_outputs.0, without_outputs.0, "the web conversation messages are unchanged");
    assert_eq!(with_outputs.1, without_outputs.1, "the session dialog text is unchanged");
  }

  #[test]
  fn session_conclusion_four_fixtures_report_result_assistant_and_none() {
    let home = tempfile::tempdir().expect("a temp home");
    let child_id = "child-session-001";
    let session_dir = config::sessions_dir_in(home.path()).join(child_id);
    fs::create_dir_all(layout::runs_dir(&session_dir)).expect("runs dir");

    // Fixture 1: run with report.md
    let run1 = layout::runs_dir(&session_dir).join("run-1");
    fs::create_dir_all(&run1).unwrap();
    fs::write(
      run1.join(charliebot_store::run_records::RUN_METADATA_NAME),
      json!({ "id": "run-1", "session_id": child_id, "started_at": "2026-11-10T03:00:00Z", "ended_at": "2026-11-10T03:30:00Z" })
        .to_string(),
    )
    .unwrap();
    fs::write(run1.join("report.md"), "# Report 1\nWorker finished.").unwrap();

    let res = conclusion_in_home(
      home.path(),
      &ConclusionArgs { session: child_id.to_string(), run: Some("run-1".to_string()) },
    )
    .unwrap();
    assert_eq!(res, "# Report 1\nWorker finished.");

    // Fixture 2: run with result event only
    let run2 = layout::runs_dir(&session_dir).join("run-2");
    fs::create_dir_all(&run2).unwrap();
    fs::write(
      run2.join(charliebot_store::run_records::RUN_METADATA_NAME),
      json!({ "id": "run-2", "session_id": child_id, "started_at": "2026-11-10T01:00:00Z", "ended_at": "2026-11-10T01:30:00Z" })
        .to_string(),
    )
    .unwrap();
    fs::write(
      run2.join(charliebot_store::run_records::RUN_EVENTS_NAME),
      json!({ "type": "result", "result": "Conclusion from result event" }).to_string() + "\n",
    )
    .unwrap();

    let res = conclusion_in_home(
      home.path(),
      &ConclusionArgs { session: child_id.to_string(), run: Some("run-2".to_string()) },
    )
    .unwrap();
    assert_eq!(res, "Conclusion from result event");

    // Fixture 3: run with assistant text only (codex logs)
    let run3 = layout::runs_dir(&session_dir).join("run-3");
    fs::create_dir_all(&run3).unwrap();
    fs::write(
      run3.join(charliebot_store::run_records::RUN_METADATA_NAME),
      json!({ "id": "run-3", "session_id": child_id, "started_at": "2026-11-10T02:00:00Z", "ended_at": "2026-11-10T02:30:00Z" })
        .to_string(),
    )
    .unwrap();
    fs::write(
      run3.join(charliebot_store::run_records::RUN_EVENTS_NAME),
      json!({
        "type": "assistant",
        "message": {
          "content": [
            {"type": "text", "text": "Assistant summary text from codex"}
          ]
        }
      })
      .to_string()
        + "\n",
    )
    .unwrap();

    let res = conclusion_in_home(
      home.path(),
      &ConclusionArgs { session: child_id.to_string(), run: Some("run-3".to_string()) },
    )
    .unwrap();
    assert_eq!(res, "Assistant summary text from codex");

    // Without --run, the newest ended run by start time with a conclusion is run-1, not run-3, which is
    // the newest by id.
    let newest = conclusion_in_home(home.path(), &ConclusionArgs { session: child_id.to_string(), run: None }).unwrap();
    assert_eq!(newest, "# Report 1\nWorker finished.");

    // Fixture 4: run with none of the three -> exits 2
    let run4 = layout::runs_dir(&session_dir).join("run-4");
    fs::create_dir_all(&run4).unwrap();
    fs::write(
      run4.join(charliebot_store::run_records::RUN_METADATA_NAME),
      json!({ "id": "run-4", "session_id": child_id, "ended_at": "2026-11-10T04:00:00Z" }).to_string(),
    )
    .unwrap();
    fs::write(
      run4.join(charliebot_store::run_records::RUN_EVENTS_NAME),
      json!({ "type": "tool_use", "name": "Bash" }).to_string() + "\n",
    )
    .unwrap();

    let err = conclusion_in_home(
      home.path(),
      &ConclusionArgs { session: child_id.to_string(), run: Some("run-4".to_string()) },
    )
    .unwrap_err();
    assert_eq!(err.code, 2);

    // Empty session with no conclusions -> exits 2
    let empty_session = "empty-session";
    let empty_dir = config::sessions_dir_in(home.path()).join(empty_session);
    fs::create_dir_all(layout::runs_dir(&empty_dir)).unwrap();
    let err2 =
      conclusion_in_home(home.path(), &ConclusionArgs { session: empty_session.to_string(), run: None }).unwrap_err();
    assert_eq!(err2.code, 2);
  }

  #[test]
  fn session_conclusion_reads_a_child_run_without_a_caller_session() {
    let home = tempfile::tempdir().expect("a temp home");
    let child_id = "child-worker-session-id";
    let session_dir = config::sessions_dir_in(home.path()).join(child_id);
    let run_dir = layout::runs_dir(&session_dir).join("run-child");
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(
      run_dir.join(charliebot_store::run_records::RUN_METADATA_NAME),
      json!({ "id": "run-child", "session_id": child_id, "ended_at": "2026-11-10T01:00:00Z" }).to_string(),
    )
    .unwrap();
    fs::write(run_dir.join("report.md"), "Task completed successfully").unwrap();

    let res = conclusion_in_home(home.path(), &ConclusionArgs { session: child_id.to_string(), run: None }).unwrap();
    assert_eq!(res, "Task completed successfully");
  }

  #[test]
  fn is_user_or_summon_matches_real_user_and_platform_summons() {
    // Real user messages
    assert!(is_user_or_summon(&json!({"type": "user", "content": "hello"})));
    assert!(is_user_or_summon(&json!({"role": "user", "content": "hello"})));

    // Tool-result echoes in user role are NOT real user messages
    assert!(!is_user_or_summon(&json!({
      "type": "user",
      "content": [{"type": "tool_result", "tool_use_id": "toolu_1"}]
    })));

    // Assistant and tool messages are NOT user messages
    assert!(!is_user_or_summon(&json!({"type": "assistant", "role": "assistant", "content": "I did it"})));
    assert!(!is_user_or_summon(&json!({"type": "tool", "role": "tool", "content": "output"})));

    // Platform summons
    assert!(is_user_or_summon(&json!({
      "type": "agent_message",
      "content": "summon text",
      "slack": {"event_id": "Ev123"}
    })));
    assert!(is_user_or_summon(&json!({
      "type": "agent_message",
      "content": "discord summon",
      "discord": {"channel_id": "ch1"}
    })));
    assert!(is_user_or_summon(&json!({
      "type": "agent_message",
      "content": "feishu summon",
      "feishu": {"message_id": "om_123"}
    })));

    // Platform nudge is NOT a summon
    assert!(!is_user_or_summon(&json!({
      "type": "agent_message",
      "content": "nudge",
      "slack": {"event_id": "Ev123", "nudge_of": "parent_msg"}
    })));
  }
}
