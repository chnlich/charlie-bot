//! The `charliebot plan` verbs: present, amend, approve, close, diff, list.
//!
//! Every registering verb resolves the session, posts to `/api/internal/plan/<verb>` with a readback that answers a
//! sent-but-lost call from the session's own plan registry, and adds the verb's next-step reminder. `diff` and `list`
//! read the registry through `GET /api/sessions/<sid>/plans`. `diff` then compares the two version files on disk.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::{CliExit, HELD_EXIT_CODE};
use charliebot_cli_common::json_out;
use charliebot_cli_common::resolve;
use charliebot_cli_common::route;
use charliebot_core::paths;
use charliebot_core::posix_path;
use charliebot_core::str_methods;
use charliebot_tasks::plan_close_gate;
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use serde_json::{Value, json};

use super::plan_close::Gate;
use super::{plan_close, plan_opening};
use crate::api;
use crate::plan_diff;
use crate::plans;
use crate::plans::PlanCloseMode;

/// The next step `present` prints: a new lineage takes an Improve round before its checks.
const PRESENT_REMINDER: &str = "Run one Improve round on this version, then verify and the cold read. \
Each line approves its own plan after verify and the cold read. Contract: the plan-approval skill.";
/// The next step `amend` prints: a later version takes only the checks.
const AMEND_REMINDER: &str = "A verify round and the cold read check this version before approval. \
Contract: the plan-approval skill.";

#[derive(Parser)]
#[command(name = "plan", about = "Plan registry verbs")]
struct PlanCli {
  #[command(subcommand)]
  command: PlanCommand,
}

#[derive(Subcommand)]
enum PlanCommand {
  /// Register a new plan lineage
  Present(PresentArgs),
  /// Append the next version to a plan lineage
  Amend(AmendArgs),
  /// Record the plan's approval
  Approve(ApproveArgs),
  /// Terminate a plan lineage
  ///
  /// `--as completed` on a plan approved on or after 2026-12-24 compares the delivery with the approved plan and
  /// its understanding page: `--report <file>` names the delivery page or a text file inside the session
  /// directory, and the close is required to carry it. The comparison holds the close with its findings on the
  /// first two submissions (exit 3; a read that gives no answer exits 1); the third submission closes the plan
  /// and prints the findings that stay. `--report` is refused with `superseded` and `abandoned`.
  Close(CloseArgs),
  /// Print the local diff of one version against its predecessor
  Diff(DiffArgs),
  /// Print the session's plan registry
  List(ListArgs),
}

/// The code target a registration records.
#[derive(Args)]
struct BaseArgs {
  /// Code repo the plan targets
  #[arg(long)]
  base_repo: Option<String>,
  /// Code branch the plan targets
  #[arg(long)]
  base_branch: Option<String>,
  /// Code sha the plan targets
  #[arg(long)]
  base_sha: Option<String>,
}

#[derive(Args)]
struct PresentArgs {
  /// Session ID (optional). Taken from the CHARLIEBOT_SESSION_ID the server writes.
  #[arg(long)]
  session: Option<String>,
  /// Artifact path relative to the session dir
  #[arg(long)]
  file: String,
  /// Plan title
  #[arg(long)]
  title: String,
  #[command(flatten)]
  base: BaseArgs,
}

#[derive(Args)]
struct AmendArgs {
  /// Session ID (optional). Taken from the CHARLIEBOT_SESSION_ID the server writes.
  #[arg(long)]
  session: Option<String>,
  /// Artifact path relative to the session dir
  #[arg(long)]
  file: String,
  /// One line saying why this version differs from its predecessor. It rides on the version record
  #[arg(long)]
  note: String,
  /// Target plan id (required when ambiguous)
  #[arg(long)]
  plan: Option<i64>,
  /// Revision trigger (default feedback)
  #[arg(long, value_parser = plans::PLAN_AMEND_TRIGGERS, default_value = plans::PLAN_AMEND_TRIGGER_DEFAULT)]
  trigger: String,
  #[command(flatten)]
  base: BaseArgs,
}

#[derive(Args)]
struct ApproveArgs {
  /// Session ID (optional). Taken from the CHARLIEBOT_SESSION_ID the server writes.
  #[arg(long)]
  session: Option<String>,
  /// Target plan id (required when ambiguous)
  #[arg(long)]
  plan: Option<i64>,
}

#[derive(Args)]
struct CloseArgs {
  /// Session ID (optional). Taken from the CHARLIEBOT_SESSION_ID the server writes.
  #[arg(long)]
  session: Option<String>,
  /// Target plan id
  #[arg(long)]
  plan: i64,
  /// How the lineage ends
  #[arg(long = "as")]
  close_as: PlanCloseMode,
  /// The delivery page or a text file with the delivery text, inside the session directory; required for a
  /// covered plan's `completed` close
  #[arg(long)]
  report: Option<String>,
}

#[derive(Args)]
pub struct DiffArgs {
  /// Session ID to read (optional; without it, the session of CHARLIEBOT_SESSION_ID or of the session directory the
  /// command runs in). A read names any session; the server still checks that the caller may read it.
  #[arg(long)]
  pub session: Option<String>,
  /// Target plan id (required when the session holds several)
  #[arg(long)]
  pub plan: Option<i64>,
  /// Version to diff against its predecessor (default: latest)
  #[arg(long)]
  pub v: Option<i64>,
}

#[derive(Args)]
struct ListArgs {
  /// Session ID to read (optional; without it, the session of CHARLIEBOT_SESSION_ID or of the session directory the
  /// command runs in). A read names any session; the server still checks that the caller may read it.
  #[arg(long)]
  session: Option<String>,
}

/// The `charliebot plan` entry point: parse the arguments and run one verb. Parser errors print and exit on their
/// own (argparse-compatible: help 0, usage error 2).
pub fn main(args: &[OsString], host: &LazyHost) -> Result<(), CliExit> {
  let cli: PlanCli = cli_args::parse("charliebot plan", args);
  let (session, verb) = match cli.command {
    PlanCommand::Present(args) => (args.session.clone(), Verb::Present(args)),
    PlanCommand::Amend(args) => (args.session.clone(), Verb::Amend(args)),
    PlanCommand::Approve(args) => (args.session.clone(), Verb::Approve(args)),
    PlanCommand::Close(args) => (args.session.clone(), Verb::Close(args)),
    PlanCommand::Diff(args) => (args.session.clone(), Verb::Diff(args)),
    PlanCommand::List(args) => (args.session.clone(), Verb::List),
  };
  // `list` and `diff` only read the session's plans, so they may name another session; the other verbs write to it.
  let session_id = match &verb {
    Verb::List | Verb::Diff(_) => resolve::resolve_read_from_env(session.as_deref())?,
    _ => resolve::resolve_from_env(session.as_deref())?,
  };
  match verb {
    Verb::List => json_out::print_result(&client::get(
      &route::fill(api::PLANS_PATH, &[session_id.as_str()]),
      None,
    )?),
    Verb::Diff(args) => json_out::print_result(&build_diff(&session_id, &args, host)?),
    Verb::Present(args) => {
      plan_opening::gate(host, &session_id, &args.file)?;
      let (title, file) = (args.title.clone(), args.file.clone());
      register(
        &session_id,
        api::PLAN_PRESENT_PATH,
        Some(PRESENT_REMINDER),
        &PresentRequest {
          session_id: &session_id,
          file: &args.file,
          title: &args.title,
          base: plan_base(&args.base),
        },
        move |plans| readback_present(plans, &title, &file),
      )?;
    }
    Verb::Amend(args) => {
      let (plan, file) = (args.plan, args.file.clone());
      register(
        &session_id,
        api::PLAN_AMEND_PATH,
        Some(AMEND_REMINDER),
        &AmendRequest {
          session_id: &session_id,
          file: &args.file,
          plan_id: args.plan,
          trigger: &args.trigger,
          note: &args.note,
          base: plan_base(&args.base),
        },
        move |plans| readback_amend(plans, plan, &file),
      )?;
    }
    Verb::Approve(args) => {
      let plan = args.plan;
      let request = ApproveRequest { session_id: &session_id, plan_id: args.plan };
      register(&session_id, api::PLAN_APPROVE_PATH, None, &request, move |plans| {
        readback_approve(plans, plan)
      })?;
    }
    Verb::Close(args) => {
      let (plan_id, close_as) = (args.plan, args.close_as);
      let request = CloseRequest {
        session_id: &session_id,
        plan_id: args.plan,
        close_as: args.close_as.as_str(),
        report: args.report.as_deref(),
      };
      let covered = if close_as == PlanCloseMode::Completed {
        covered_plan(&session_id, plan_id)?
      } else {
        None
      };
      let Some(plan) = covered else {
        register(&session_id, api::PLAN_CLOSE_PATH, None, &request, move |plans| {
          readback_close(plans, plan_id, close_as)
        })?;
        return Ok(());
      };
      match plan_close::gate(host, &session_id, &plan, args.report.as_deref())? {
        Gate::Held { findings } => {
          for finding in &findings {
            println!("{finding}");
          }
          return Err(CliExit::contract(
            json!({"error": concat!(
              "the plan stays open: its close read holds it; ",
              "revise the delivery or the plan and run the command again"
            )}),
            HELD_EXIT_CODE,
          ));
        }
        Gate::Unanswered { reason } => {
          return Err(CliExit::error(format!("the plan-close read gave no answer: {reason}")));
        }
        Gate::Proceed { findings } => {
          register(&session_id, api::PLAN_CLOSE_PATH, None, &request, move |plans| {
            readback_close(plans, plan_id, close_as)
          })?;
          if !findings.is_empty() {
            for finding in &findings {
              println!("{finding}");
            }
            println!("Name each finding above in your reply to the user.");
          }
        }
      }
    }
  }
  Ok(())
}

enum Verb {
  Present(PresentArgs),
  Amend(AmendArgs),
  Approve(ApproveArgs),
  Close(CloseArgs),
  Diff(DiffArgs),
  List,
}

/// The base a plan is taken against, sent by the present and amend verbs. Each part is `null` when not named.
#[derive(Serialize)]
struct PlanBase<'a> {
  base_repo: Option<&'a str>,
  base_branch: Option<&'a str>,
  base_sha: Option<&'a str>,
}

fn plan_base(base: &BaseArgs) -> PlanBase<'_> {
  PlanBase {
    base_repo: base.base_repo.as_deref(),
    base_branch: base.base_branch.as_deref(),
    base_sha: base.base_sha.as_deref(),
  }
}

/// `POST` of `present`: a plan file for the session.
#[derive(Serialize)]
struct PresentRequest<'a> {
  session_id: &'a str,
  file: &'a str,
  title: &'a str,
  #[serde(flatten)]
  base: PlanBase<'a>,
}

/// `POST` of `amend`: a revised plan file for an existing plan.
#[derive(Serialize)]
struct AmendRequest<'a> {
  session_id: &'a str,
  file: &'a str,
  plan_id: Option<i64>,
  trigger: &'a str,
  note: &'a str,
  #[serde(flatten)]
  base: PlanBase<'a>,
}

/// `POST` of `approve`.
#[derive(Serialize)]
struct ApproveRequest<'a> {
  session_id: &'a str,
  plan_id: Option<i64>,
}

/// `POST` of `close`.
#[derive(Serialize)]
struct CloseRequest<'a> {
  session_id: &'a str,
  plan_id: i64,
  close_as: &'a str,
  report: Option<&'a str>,
}

/// The post of one registering verb to its `path`, answering a sent-but-lost call from the session's own registry and
/// adding the verb's `reminder` when the server's response carries none.
fn register<Req: Serialize>(
  session_id: &str,
  path: &str,
  reminder: Option<&str>,
  payload: &Req,
  readback: impl FnOnce(&[Value]) -> Option<Value> + 'static,
) -> Result<(), CliExit> {
  let session = session_id.to_string();
  let readback = move || readback_plan(&session, readback);
  let mut result: Value = client::post_typed(path, payload, Some(Box::new(readback)), &[])?;
  if let Some(reminder) = reminder
    && let Value::Object(members) = &mut result
    && !members.contains_key("reminder")
  {
    members.insert("reminder".to_string(), json!(reminder));
  }
  json_out::print_result(&result);
  Ok(())
}

/// The registry listing the readbacks match against. A failed GET keeps its own client error.
fn listing_plans(session_id: &str) -> Result<Option<Vec<Value>>, CliExit> {
  let listing = client::get(&route::fill(api::PLANS_PATH, &[session_id]), None)?;
  Ok(match listing.get("plans") {
    Some(Value::Array(plans)) => Some(plans.clone()),
    None
    | Some(Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Object(_)) => {
      None
    }
  })
}

fn readback_plan(
  session_id: &str,
  readback: impl FnOnce(&[Value]) -> Option<Value>,
) -> Result<Option<Value>, CliExit> {
  let Some(plans) = listing_plans(session_id)? else { return Ok(None) };
  Ok(readback(&plans))
}

/// Path-string equality tolerant of normalization (`./` prefixes, duplicate slashes).
fn same_file(left: Option<&str>, right: Option<&str>) -> bool {
  match (left, right) {
    (Some(left), Some(right)) => posix_path::normpath(left) == posix_path::normpath(right),
    (None, None) | (Some(_), None) | (None, Some(_)) => false,
  }
}

/// The version with the greatest `v`. A plan with no versions is a broken registry.
fn latest_version(plan: &Value) -> &Value {
  plan["versions"]
    .as_array()
    .and_then(|versions| versions.iter().max_by_key(|version| version["v"].as_i64().unwrap_or(0)))
    .expect("a registered plan carries at least one version")
}

/// The response shape present/amend/approve return.
fn readback_verdict(plan: &Value) -> Value {
  json!({ "plan": plan["id"], "v": latest_version(plan)["v"], "state": plan["state"] })
}

fn readback_present(plans: &[Value], title: &str, file: &str) -> Option<Value> {
  plans.iter().find_map(|plan| {
    let found_title = plan.get("title").and_then(Value::as_str);
    let files: Vec<&str> = plan["versions"]
      .as_array()
      .map(|versions| {
        versions.iter().filter_map(|version| version.get("file").and_then(Value::as_str)).collect()
      })
      .unwrap_or_default();
    (found_title == Some(title)
      && files.into_iter().any(|candidate| same_file(Some(candidate), Some(file))))
    .then(|| readback_verdict(plan))
  })
}

fn readback_amend(plans: &[Value], plan_id: Option<i64>, file: &str) -> Option<Value> {
  plans.iter().find_map(|plan| {
    if plan_id.is_some_and(|plan_id| plan.get("id").and_then(Value::as_i64) != Some(plan_id)) {
      return None;
    }
    let latest_file = latest_version(plan).get("file").and_then(Value::as_str);
    same_file(latest_file, Some(file)).then(|| readback_verdict(plan))
  })
}

fn readback_approve(plans: &[Value], plan_id: Option<i64>) -> Option<Value> {
  let candidates: Vec<&Value> = plans
    .iter()
    .filter(|plan| {
      plan.get("takeoff").is_some_and(|takeoff| !takeoff.is_null())
        && plan.get("closed").is_none_or(Value::is_null)
        && plan_id.is_none_or(|plan_id| plan.get("id").and_then(Value::as_i64) == Some(plan_id))
    })
    .collect();
  match candidates.as_slice() {
    [plan] => Some(readback_verdict(plan)),
    [] | [_, _, ..] => None,
  }
}

/// The registry entry of plan `plan_id` when it is a covered open plan, else `None`: the plan-close read runs only
/// for it. A plan the listing does not hold answers `None`, and the close post reports it.
fn covered_plan(session_id: &str, plan_id: i64) -> Result<Option<Value>, CliExit> {
  let Some(plans) = listing_plans(session_id)? else { return Ok(None) };
  Ok(
    plans
      .iter()
      .find(|plan| plan.get("id").and_then(Value::as_i64) == Some(plan_id))
      .filter(|plan| plan_close_gate::covered_open(plan))
      .cloned(),
  )
}

fn readback_close(plans: &[Value], plan_id: i64, close_as: PlanCloseMode) -> Option<Value> {
  plans.iter().find_map(|plan| {
    let closed_as = plan.get("closed").and_then(|closed| closed.get("as")).and_then(Value::as_str);
    (plan.get("id").and_then(Value::as_i64) == Some(plan_id)
      && closed_as == Some(close_as.as_str()))
    .then(|| json!({ "plan": plan["id"], "state": plan["state"] }))
  })
}

/// The registry through the list endpoint, the two version files off disk, the diff local.
fn build_diff(session_id: &str, args: &DiffArgs, lazy_host: &LazyHost) -> Result<Value, CliExit> {
  let listing = client::get(&route::fill(api::PLANS_PATH, &[session_id]), None)?;
  diff_listing(&listing, args, || {
    let host = lazy_host.get().map_err(|error| format!("{error:#}"))?;
    Ok(host.cfg.sessions_dir().join(session_id))
  })
  .map_err(CliExit::error)
}

/// The diff that `charliebot plan diff` prints for `listing`, the body the plan list route returns. The plan and its
/// two versions are resolved from it first. `session_dir` runs only after that, so a plan lookup error is reported
/// before a host configuration error. The two version files are read from the directory it returns and diffed.
pub fn diff_listing(
  listing: &Value,
  args: &DiffArgs,
  session_dir: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<Value, String> {
  let plans: Vec<Value> = match listing.get("plans") {
    Some(Value::Array(plans)) => plans.clone(),
    None
    | Some(Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Object(_)) => {
      Vec::new()
    }
  };
  let (plan, from_version, to_version) = resolve_diff_plan(&plans, args)?;
  let session_dir = session_dir()?;
  let old_html = read_version_file(&session_dir, from_version)?;
  let new_html = read_version_file(&session_dir, to_version)?;
  let text = plan_diff::diff_text(&old_html, &new_html)?;
  Ok(json!({
    "plan": plan["id"],
    "from": from_version["v"],
    "to": to_version["v"],
    "note": to_version.get("note").cloned().unwrap_or(Value::Null),
    "text": text,
  }))
}

/// `resolve_diff_plan`: the (plan, predecessor, target) triple. The message names the problem.
fn resolve_diff_plan<'a>(
  plans: &'a [Value],
  args: &DiffArgs,
) -> Result<(&'a Value, &'a Value, &'a Value), String> {
  let plan = match args.plan {
    Some(plan_id) => plans::require_plan(plans, plan_id)?,
    None => {
      if plans.is_empty() {
        return Err("session has no plans; nothing to diff".to_string());
      }
      if plans.len() > 1 {
        let ids = plans.iter().map(|plan| plan["id"].to_string()).collect::<Vec<_>>().join(", ");
        return Err(format!("diff requires --plan (multiple plans: {ids})"));
      }
      &plans[0]
    }
  };
  let versions =
    plan["versions"].as_array().ok_or_else(|| "the plan's versions are not a list".to_string())?;
  let target = match args.v {
    Some(v) => v,
    None => versions.iter().filter_map(|version| version["v"].as_i64()).max().unwrap_or(0),
  };
  let to_version = versions
    .iter()
    .find(|version| version["v"].as_i64() == Some(target))
    .ok_or_else(|| format!("plan {} has no version {target}", plan["id"]))?;
  if target < 2 {
    return Err(format!("version {target} has no predecessor; diff needs v >= 2"));
  }
  let from_version =
    versions.iter().find(|version| version["v"].as_i64() == Some(target - 1)).ok_or_else(|| {
      format!("predecessor version {} not found in plan {}", target - 1, plan["id"])
    })?;
  Ok((plan, from_version, to_version))
}

/// The version's artifact, a registry path relative to the session dir, read as text.
fn read_version_file(session_dir: &Path, version: &Value) -> Result<String, String> {
  let file = version.get("file").and_then(Value::as_str).unwrap_or_default();
  let path = session_dir.join(file);
  if !path.is_file() {
    return Err(format!("version file not found: {}", paths::display(&path)));
  }
  let text = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
  Ok(str_methods::universal_newlines(&text))
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_cli_common::fields::SESSION_ID;
  use charliebot_store::metadata::BASE_BRANCH_FIELD;
  use serde_json::to_value;

  #[test]
  fn the_present_request_names_the_keys_the_plan_route_reads() {
    let request = PresentRequest {
      session_id: "s",
      file: "plan.html",
      title: "t",
      base: PlanBase { base_repo: None, base_branch: Some("main"), base_sha: None },
    };
    let body = to_value(request).unwrap();
    let keys: Vec<&str> = body.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, [SESSION_ID, "file", "title", "base_repo", BASE_BRANCH_FIELD, "base_sha"]);
  }

  fn plan_doc(id: i64, versions: Value) -> Value {
    json!({ "id": id, "title": "P1", "versions": versions, "takeoff": null, "closed": null, "state": "awaiting approval" })
  }

  #[test]
  fn the_present_readback_matches_the_title_and_a_version_file() {
    let plans = vec![plan_doc(1, json!([{ "v": 1, "file": "./artifacts//plan_01.html" }]))];
    assert_eq!(
      readback_present(&plans, "P1", "artifacts/plan_01.html"),
      Some(json!({ "plan": 1, "v": 1, "state": "awaiting approval" }))
    );
    assert_eq!(readback_present(&plans, "P2", "artifacts/plan_01.html"), None);
  }

  #[test]
  fn the_approve_readback_needs_exactly_one_open_takeoff() {
    let open = plan_doc(1, json!([{ "v": 1, "file": "a.html" }]));
    let approved = json!({ "id": 1, "title": "P1", "versions": [{ "v": 1, "file": "a.html" }],
      "takeoff": { "v": 1 }, "closed": null, "state": "approved" });
    assert_eq!(readback_approve(std::slice::from_ref(&open), None), None);
    assert_eq!(
      readback_approve(std::slice::from_ref(&approved), None),
      Some(json!({ "plan": 1, "v": 1, "state": "approved" }))
    );
    assert_eq!(readback_approve(&[approved.clone(), approved], None), None);
  }

  #[test]
  fn the_diff_resolution_names_a_missing_predecessor() {
    let plans = vec![plan_doc(1, json!([{ "v": 2, "file": "a.html" }]))];
    let args = DiffArgs { session: None, plan: None, v: None };
    assert_eq!(
      resolve_diff_plan(&plans, &args).unwrap_err(),
      "predecessor version 1 not found in plan 1"
    );
  }

  #[test]
  fn the_diff_resolution_requires_a_plan_when_the_session_holds_several() {
    let plans = vec![plan_doc(1, json!([])), plan_doc(2, json!([]))];
    let args = DiffArgs { session: None, plan: None, v: None };
    assert_eq!(
      resolve_diff_plan(&plans, &args).unwrap_err(),
      "diff requires --plan (multiple plans: 1, 2)"
    );
  }

  #[test]
  fn the_diff_resolves_the_plan_before_the_session_dir_is_read() {
    let listing = json!({ "plans": [plan_doc(1, json!([{ "v": 1, "file": "a.html" }]))] });
    let args = DiffArgs { session: None, plan: Some(7), v: None };
    let mut session_dir_reads = 0;
    let error = diff_listing(&listing, &args, || {
      session_dir_reads += 1;
      Err("the host configuration is missing".to_string())
    })
    .unwrap_err();
    assert_eq!(error, "plan 7 not found in session");
    assert_eq!(session_dir_reads, 0);
  }
}
