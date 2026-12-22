//! The `land queue` verbs: the landing queue on origin (`charliebot_tasks::land_queue`).
//!
//! `list` prints the queue in its order. `run --sha` is the command a landing's wake runs: it waits for the head's
//! checks with no queue entry, then queues the head, takes the turn and writes main. `run --pr-merge` is the one a
//! queued merge runs; both finish the landing or the merge before they exit. `pr-merge` is the gate that queues a
//! merge behind the landing queue: it exits 0 when the caller holds the turn or its merge ran, and 75 (`queued`) when
//! the merge waits and a wake runs it. No kit script calls it. `pr-merge` and `acquire` wait for the head's checks
//! first, with no queue entry, and refuse a head with a failure that main lacks before they queue. A head without
//! `dev/required-checks.txt` is not held by that gate: `pr-merge` merges it with no check wait. `acquire` and
//! `release` are the server-free verbs that a merge calls inside a round and outside one: `acquire` waits for the turn
//! with a heartbeat and a bound, and `release` removes the turn and the entry after the merge. `run`, `run --pr-merge`
//! and `pr-merge` refuses a draft PR before it queues or merges.
//!
//! The two gates differ. `run --sha` takes the review-only gate of `charliebot land` (`landing_caller::refuse_land_caller`,
//! run inside `land::run_queued`): only a review run may land. `run --pr-merge` and `pr-merge` take the merge gate
//! (`landing_caller::refuse_caller`): they refuse an implement task's work run and admit every other run, so a
//! quick-edit task's run or a manager turn merges an already-existing PR through `pr-merge`.

mod head_gate;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use charliebot_cli_common::args::with_infer_long_args;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_cli_common::json_out;
use charliebot_cli_common::resolve;
use charliebot_core::cgroup::SessionCgroupConfig;
use charliebot_core::config;
use charliebot_core::run_token::SESSION_ID_ENV;
use charliebot_tasks::land::{LandState, QueueEnd};
use charliebot_tasks::land_queue::merge::{Acquired, GitHubDraftState, MergeGate};
use charliebot_tasks::land_queue::reexec::ReleaseReplaced;
use charliebot_tasks::land_queue::{self, Cadence, Owner, QueueOrder, Site, WAKE_MAX_WAIT_SECS};
use charliebot_tasks::landing_caller;
use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::json;
use tokio::runtime::{Builder, Runtime};

use super::caller_run_token::caller_run_token;

/// The exit code of a `run --sha` whose head moved on: a newer landing call owns the landing now.
const SUPERSEDED_EXIT: i32 = 9;
/// The exit code of a `pr-merge` that queued, and of an `acquire` that reached its bound without the turn.
const QUEUED_EXIT: i32 = 75;

pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let Some((verb, rest)) = args.split_first() else {
    return Err(CliExit::error(
      "usage: charliebot land queue list | run | pr-merge | acquire | release",
    ));
  };
  match verb.to_str() {
    Some("list") => list(rest),
    Some("run") => run(rest),
    Some("pr-merge") => pr_merge(rest),
    Some("acquire") => acquire(rest),
    Some("release") => release(rest),
    _ => Err(CliExit::error(format!(
      "unknown land queue verb {}: use list, run, pr-merge, acquire or release",
      verb.to_string_lossy()
    ))),
  }
}

fn parse(
  name: &'static str,
  about: &'static str,
  args: &[OsString],
  command: Command,
) -> Result<ArgMatches, CliExit> {
  let command = with_infer_long_args(command.name(name).about(about));
  match command.clone().try_get_matches_from(
    std::iter::once(OsString::from(format!("charliebot land queue {name}")))
      .chain(args.iter().cloned()),
  ) {
    Ok(matches) => Ok(matches),
    Err(error) => error.exit(),
  }
}

fn runtime() -> Result<Runtime, CliExit> {
  Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|error| CliExit::error(format!("tokio runtime failed to start: {error}")))
}

fn working_dir() -> Result<PathBuf, CliExit> {
  std::env::current_dir()
    .map_err(|error| CliExit::error(format!("cannot read the working directory: {error}")))
}

/// The owner a session names: its waiting entries and its wakes. The wakes run in the session cgroup that the profile
/// configures, the one the session's runs use, as the server's landing read places them.
fn owner_of(session_id: String, worktree: &Path) -> Result<Owner, CliExit> {
  let home = charliebot_home_or_exit()?;
  let session_dir = config::sessions_dir_in(&home).join(&session_id);
  let registry =
    charliebot_wiring::hooks().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let profile =
    registry.load_config(&home).map_err(|error| CliExit::error(format!("{error:#}")))?;
  Ok(Owner {
    session_id,
    session_dir,
    worktree: worktree.to_path_buf(),
    program: PathBuf::from("charliebot"),
    session_cgroup: SessionCgroupConfig::from_config(&profile),
  })
}

/// `CHARLIEBOT_SESSION_ID` when the run carries one; an empty value is no session.
fn env_session() -> Option<String> {
  std::env::var(SESSION_ID_ENV).ok().filter(|value| !value.is_empty())
}

/// Refuse a `pr-merge` or `run --pr-merge` call that the calling run may not make (the existing-PR merge gate), before the
/// call reads or writes the queue or a PR. The caller is the run that `CHARLIEBOT_RUN_TOKEN` names; `session` is the
/// session the call acts on, when it names one. `run --sha` takes the review-only gate of `charliebot land` instead,
/// inside `land::run_queued`.
fn refuse_caller(session: Option<&str>) -> Result<(), CliExit> {
  let home = charliebot_home_or_exit()?;
  let token = caller_run_token()?;
  landing_caller::refuse_caller(&home, token.as_deref(), session)
    .map(|_| ())
    .map_err(|error| CliExit::error(format!("{error:#}")))
}

fn pr_arg(matches: &ArgMatches) -> Result<u64, CliExit> {
  matches
    .get_one::<String>("pr")
    .ok_or_else(|| CliExit::error("--pr is required"))?
    .parse()
    .map_err(|error| CliExit::error(format!("--pr takes a PR number: {error}")))
}

fn list(args: &[OsString]) -> Result<(), CliExit> {
  parse(
    "list",
    "Print the landing queue on origin, in order, with the turn holder and each heartbeat's age",
    args,
    Command::new("list"),
  )?;
  let site = Site::new(working_dir()?);
  let view = runtime()?
    .block_on(site.read())
    .map_err(|error| CliExit::error(format!("reading the landing queue failed: {error:#}")))?;
  let now = i64::try_from(
    SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .map_err(|error| CliExit::error(error.to_string()))?
      .as_secs(),
  )
  .map_err(|error| CliExit::error(error.to_string()))?;
  if let Some(turn) = &view.turn {
    println!(
      "turn {}: held by {}, heartbeat {}s old",
      land_queue::TURN_REF,
      turn.holder,
      now - turn.beat_at
    );
  }
  if view.entries.is_empty() && view.turn.is_none() {
    println!("the landing queue is empty");
  }
  let queued_entries = view.entries.iter().enumerate();
  for (position, (name, beat)) in queued_entries {
    let queued_at = if name.is_front() {
      "at front".to_string()
    } else {
      format!("{}s ago", now - i64::try_from(name.order_ms / 1000).unwrap_or(i64::MAX))
    };
    println!(
      "{} {} PR {} owner {} queued {}, heartbeat {}s old",
      position + 1,
      name.refname(),
      name.pr,
      name.owner,
      queued_at,
      now - beat.beat_at
    );
  }
  Ok(())
}

fn run(args: &[OsString]) -> Result<(), CliExit> {
  let command =
    Command::new("run")
      .arg(Arg::new("sha").long("sha").value_name("SHA").conflicts_with("pr-merge").help(
        "Head sha of a landing: waits for the head's checks, queues it, takes the turn, writes main, then reports that commit's CI",
      ))
      .arg(Arg::new("pr-merge").long("pr-merge").value_name("PR").conflicts_with("sha").help(
        "PR of a queued merge: the command takes the turn its entry waits for and runs the merge command under it",
      ))
      .arg(
        Arg::new("repo")
          .long("repo")
          .value_name("OWNER/REPO")
          .requires("pr-merge")
          .help("GitHub repository of the queued PR"),
      )
      .arg(
        Arg::new("merge-cmd")
          .long("merge-cmd")
          .value_name("CMD")
          .requires("pr-merge")
          .help("The shell command that merges under the turn; it carries the facts of the call that queued the merge"),
      );
  let matches = parse(
    "run",
    "Finish a queued landing or merge; the wake that the queue registered runs it",
    args,
    command,
  )?;
  let worktree = working_dir()?;
  let session_id = resolve::resolve_from_env(None)?;
  if let Some(sha) = matches.get_one::<String>("sha") {
    return run_landing(&session_id, sha);
  }
  let pr: u64 = matches
    .get_one::<String>("pr-merge")
    .ok_or_else(|| CliExit::error("land queue run needs --sha or --pr-merge"))?
    .parse()
    .map_err(|error| CliExit::error(format!("--pr-merge takes a PR number: {error}")))?;
  let repo =
    matches.get_one::<String>("repo").ok_or_else(|| CliExit::error("--pr-merge needs --repo"))?;
  let merge_cmd = matches
    .get_one::<String>("merge-cmd")
    .ok_or_else(|| CliExit::error("--pr-merge needs --merge-cmd"))?;
  refuse_caller(Some(&session_id))?;
  let owner = owner_of(session_id, &worktree)?;
  let site = Site::new(worktree);
  let outcome = runtime()?.block_on(land_queue::merge::run_pr_merge_queued(
    &site,
    &owner,
    repo,
    pr,
    merge_cmd,
    GitHubDraftState,
    Cadence::PRODUCTION,
    Duration::from_secs(WAKE_MAX_WAIT_SECS.unsigned_abs()),
  ));
  let code =
    outcome.map_err(|error| queue_error(error, &format!("queued merge of PR {pr} failed")))?;
  if code != 0 {
    std::process::exit(code);
  }
  Ok(())
}

/// The CLI error of a queued command that failed. A queue step that found this process on a replaced release binary
/// re-executes the release that `current` names, with the same arguments: the queue entry keeps its place, and the
/// process keeps its pid under the wake's `timeout`. `exec` returns only when the re-execution fails.
fn queue_error(error: anyhow::Error, what: &str) -> CliExit {
  match error.downcast::<ReleaseReplaced>() {
    Ok(replaced) => {
      let failure = replaced.exec();
      CliExit::error(format!("re-executing {} failed: {failure}", replaced.program.display()))
    }
    Err(error) => CliExit::error(format!("{what}: {error:#}")),
  }
}

fn run_landing(session_id: &str, sha: &str) -> Result<(), CliExit> {
  let home = charliebot_home_or_exit()?;
  let caller = caller_run_token()?;
  let registry =
    charliebot_wiring::hooks().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let outcome = runtime()?.block_on(charliebot_tasks::land::run_queued(
    &registry,
    &home,
    session_id,
    sha,
    caller.as_deref(),
    Cadence::PRODUCTION,
  ));
  let end = outcome.map_err(|error| queue_error(error, "landing queue failed"))?;
  match end {
    QueueEnd::Record(record) => {
      let exit_code = LandState::try_from(record.state.as_str())
        .map_err(|error| CliExit::error(format!("landing record holds an unknown state: {error}")))?
        .exit_code();
      json_out::print_result(
        &serde_json::to_value(&record).map_err(|error| CliExit::error(error.to_string()))?,
      );
      if exit_code != 0 {
        std::process::exit(exit_code);
      }
      Ok(())
    }
    QueueEnd::Superseded => {
      json_out::print_result(&json!({ "state": "superseded", "sha": sha }));
      std::process::exit(SUPERSEDED_EXIT);
    }
  }
}

fn pr_merge(args: &[OsString]) -> Result<(), CliExit> {
  let command = Command::new("pr-merge")
    .arg(Arg::new("pr").long("pr").value_name("PR").required(true).help("The PR to merge"))
    .arg(
      Arg::new("sha")
        .long("sha")
        .value_name("SHA")
        .required(true)
        .help("The PR head the merge reviews; it is the commit the queue entry points at"),
    )
    .arg(
      Arg::new("merge-cmd")
        .long("merge-cmd")
        .value_name("CMD")
        .action(ArgAction::Set)
        .help("The shell command that merges when this call takes the turn or queues the merge"),
    );
  let matches = parse("pr-merge", "Gate a PR merge on the landing queue's turn", args, command)?;
  let pr = pr_arg(&matches)?;
  let head = matches.get_one::<String>("sha").expect("clap requires --sha");
  let merge_cmd = matches.get_one::<String>("merge-cmd").map(String::as_str);
  let session = env_session();
  refuse_caller(session.as_deref())?;
  let turn_env = std::env::var(land_queue::TURN_ENV).ok().filter(|value| !value.is_empty());
  let worktree = working_dir()?;
  let site = Site::new(worktree.clone());
  let owner = session.map(|session| owner_of(session, &worktree)).transpose()?;
  let runtime = runtime()?;
  let repo = runtime
    .block_on(land_queue::origin_repo(&worktree))
    .map_err(|error| CliExit::error(format!("reading the origin repository failed: {error:#}")))?;
  let is_draft =
    runtime.block_on(land_queue::pr_is_draft(&worktree, &repo, pr)).map_err(|error| {
      CliExit::error(format!("reading the draft state of PR {pr} failed: {error:#}"))
    })?;
  // A turn holder waits for no check, and a draft is refused by the merge gate before it queues.
  let order = if turn_env.is_some() || is_draft {
    QueueOrder::Timed(0)
  } else {
    let base = runtime
      .block_on(land_queue::pr_base(&worktree, &repo, pr))
      .map_err(|error| CliExit::error(format!("reading PR {pr} failed: {error:#}")))?;
    head_gate::queue_order(
      &runtime,
      &worktree,
      &repo,
      pr,
      &base,
      head,
      land_queue::ROUND_WAIT_BOUND_SECS,
    )?
  };
  let gate = runtime
    .block_on(land_queue::merge::pr_merge_gate(
      &site,
      owner.as_ref(),
      pr,
      &repo,
      is_draft,
      head,
      merge_cmd,
      turn_env.as_deref(),
      Cadence::PRODUCTION,
      order,
    ))
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  match gate {
    MergeGate::Held => Ok(()),
    MergeGate::Ran(0) => Ok(()),
    MergeGate::Ran(code) => std::process::exit(code),
    MergeGate::Queued => {
      eprintln!(
        "queued: PR {pr} waits in the landing queue; its wake runs the merge when the turn comes"
      );
      std::process::exit(QUEUED_EXIT);
    }
  }
}

fn acquire(args: &[OsString]) -> Result<(), CliExit> {
  let command =
    Command::new("acquire")
      .arg(Arg::new("pr").long("pr").value_name("PR").required(true).help("The PR whose merge waits for the turn"))
      .arg(
        Arg::new("owner").long("owner").value_name("ID").required(true).help(
          "The merge's owner: a round's launch id, or an outside-round call's id; re-entry finds the entry by it",
        ),
      )
      .arg(
        Arg::new("bound")
          .long("bound")
          .value_name("SECONDS")
          .value_parser(clap::value_parser!(u64))
          .help("The longest wait; at the bound the entry is removed and the verb exits 75 (default 780)"),
      );
  let matches = parse(
    "acquire",
    "Wait for the landing queue's turn, keeping this owner's entry alive",
    args,
    command,
  )?;
  let pr = pr_arg(&matches)?;
  let owner = matches.get_one::<String>("owner").expect("clap requires --owner").clone();
  let bound = matches
    .get_one::<u64>("bound")
    .copied()
    .or_else(|| {
      std::env::var("CHARLIEBOT_LAND_QUEUE_BOUND_SECS").ok().and_then(|value| value.parse().ok())
    })
    .unwrap_or(
      u64::try_from(land_queue::ROUND_WAIT_BOUND_SECS)
        .expect("the round wait bound is a positive number of seconds"),
    );
  let worktree = working_dir()?;
  let site = Site::new(worktree.clone());
  let runtime = runtime()?;
  let (repo, head, base) = runtime
    .block_on(async {
      let repo = land_queue::origin_repo(&worktree).await?;
      let head = land_queue::pr_head(&worktree, &repo, pr).await?;
      let base = land_queue::pr_base(&worktree, &repo, pr).await?;
      Ok::<_, anyhow::Error>((repo, head, base))
    })
    .map_err(|error| CliExit::error(format!("reading PR {pr} failed: {error:#}")))?;
  let limit_secs =
    i64::try_from(bound).expect("the wait bound is a number of seconds that fits in i64");
  let order = head_gate::queue_order(&runtime, &worktree, &repo, pr, &base, &head, limit_secs)?;
  let acquired = runtime
    .block_on(land_queue::merge::acquire(
      &site,
      &owner,
      pr,
      &head,
      order,
      Duration::from_secs(bound),
      Cadence::from_env(),
    ))
    .map_err(|error| {
      CliExit::error(format!("waiting for the turn of PR {pr} failed: {error:#}"))
    })?;
  match acquired {
    Acquired::Held => {
      // The merge command's stdout carries its result, so the queue's own report goes to stderr.
      eprintln!("holding the turn for PR {pr} as {owner}");
      Ok(())
    }
    Acquired::BoundReached { last_read_error } => {
      eprintln!(
        "PR {pr}: the turn did not come within {bound}s; the entry was removed and nothing was merged"
      );
      if let Some(error) = last_read_error {
        eprintln!("the last landing-queue read failed: {error}");
      }
      std::process::exit(QUEUED_EXIT);
    }
    Acquired::BoundUnread { last_read_error } => {
      eprintln!(
        "PR {pr}: the turn did not come within {bound}s, and the landing queue could not be read, so this call \
         queued and removed no entry; nothing was merged"
      );
      if let Some(error) = last_read_error {
        eprintln!("the last landing-queue read failed: {error}");
      }
      std::process::exit(QUEUED_EXIT);
    }
  }
}

fn release(args: &[OsString]) -> Result<(), CliExit> {
  let command = Command::new("release")
    .arg(
      Arg::new("pr")
        .long("pr")
        .value_name("PR")
        .required(true)
        .help("The PR whose merge held the turn"),
    )
    .arg(
      Arg::new("owner")
        .long("owner")
        .value_name("ID")
        .required(true)
        .help("The merge's owner, as acquire named it: the entry and the turn carry it as it is"),
    );
  let matches =
    parse("release", "Remove this owner's entry and the turn after the merge", args, command)?;
  let pr = pr_arg(&matches)?;
  let owner = matches.get_one::<String>("owner").expect("clap requires --owner").clone();
  let site = Site::new(working_dir()?);
  runtime()?
    .block_on(land_queue::merge::release(&site, &owner, pr))
    .map_err(|error| CliExit::error(format!("releasing the turn of PR {pr} failed: {error:#}")))?;
  Ok(())
}
