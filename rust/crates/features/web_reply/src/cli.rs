//! The `web` verbs: record a web reply, print the For-you layer, and set, confirm or
//! show the session status.
//!
//! `status set` runs the fork assertions and the page gate on each unread item's linked page, and refuses an unread item whose `text`
//! or `context` reads as optional or as proceeding by default. It then cold-reads a changed Now line and each unread
//! Waiting on you item, then cold-reads the kept items and the Remaining list against the turn's record before it
//! stores anything. The Now read also quotes each report claim in the Now line, and the claim is checked against this
//! session's report sources (`now_claim`). Each probe goes to a selected light backend, and each
//! answer is recorded with one `cold-read-check` event named by its registry row. When a page fails
//! them, an item reads as optional, Now has findings, a report claim has no source, or any item,
//! kept list or Remaining list was read, the status is not stored: the verb exits 3 so the caller
//! revises and runs it again.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;

use charliebot_agents::cli_host::{CliHost, LazyHost};
use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::{CliExit, HELD_EXIT_CODE, charliebot_home_or_exit};
use charliebot_cli_common::files;
use charliebot_cli_common::json_out;
use charliebot_cli_common::resolve::{self, SESSION_HELP};
use charliebot_cli_common::response::field;
use charliebot_compat::file_urls;
use charliebot_core::config::CallClass;
use charliebot_core::event_types;
use charliebot_core::str_methods::splitlines;
use charliebot_core::text_repr;
use charliebot_tasks::cold_read_probe::{block_on, read_probe, read_until_answer};
use charliebot_tasks::session_turn::TURN_TEXT_FIELD;
use charliebot_tasks::{
  cold_read, cold_read_advice, cold_read_boundaries, cold_read_optional, cold_read_shorthand,
  reader_vocabulary, reply_deadline,
};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};

use crate::ask_rounds;
use crate::cli_requests::{ColdReadCheck, SessionOnly, SessionText};
use crate::cold_read_record;
use crate::draft_card_read;
use crate::now_claim;
use crate::now_rounds::{self, NowCheck, NowOutcome};
use crate::opening_gate;
use crate::reach::{self, DIGEST_FIELD};
use crate::remaining_rounds;
use crate::reply_verb::{self, HttpCalls, Outcome};
use crate::route_paths::{
  COLD_READ_CHECK_PATH, DIALOG_PATH, STATUS_CONFIRM_PATH, STATUS_PATH, STATUS_UNREAD_PATH,
};
use crate::status::archived;
use crate::status_holds;
use crate::status_record::{
  GOAL_FIELD, KEEP_IMPROVING, NOW_FIELD, QUOTA_PACED, REMAINING_FIELD, UPDATED_AT_FIELD,
  WAITING_FIELD,
};
use crate::status_set_readback::verify_status_readback;
use crate::taste_delivery;

#[derive(Parser)]
#[command(name = "web", about = "CharlieBot web session verbs")]
struct WebCli {
  #[command(subcommand)]
  command: WebCommand,
}

#[derive(Subcommand)]
enum WebCommand {
  /// Record a web reply for this session
  ///
  /// Wording findings hold at most twice. A hold exits 3 without posting. Revise and resubmit.
  /// The third submission posts with any remaining wording findings.
  /// A reply that answers no user message and only reports progress is stored for the daily digest, without an
  /// unread mark.
  Reply(ReplyArgs),
  /// Print this session's For-you layer as plain text
  Dialog(SessionArgs),
  /// Set or show this session's status
  Status {
    #[command(subcommand)]
    command: StatusCommand,
  },
}

#[derive(Subcommand)]
enum StatusCommand {
  /// Cold read a changed Now line and Waiting on you items, and refuse a Now claim that no child session can report on,
  /// before storing the status
  ///
  /// A held set exits 3 and stores nothing: revise each finding it prints, then submit the file again.
  /// An ownership-held Remaining list stores on its third submission, revised or not.
  /// Now line findings and a linked page's opening findings each hold two submissions. The next one stores and lists
  /// them. A refused Now claim holds at every count, and so does a decision page that does not say how its change works.
  Set(StatusSetArgs),
  /// Confirm that the stored status needs no change
  Confirm,
  /// Print this session's status and the waiting items of its child sessions
  Show(SessionArgs),
}

#[derive(Args)]
struct ReplyArgs {
  /// File holding the reply text, inside this session's own directory; - reads stdin
  #[arg(long)]
  file: String,
  /// Post the reply as written and record REASON; skips the language check
  #[arg(long, value_name = "REASON")]
  keep_language: Option<String>,
  #[arg(long, help = SESSION_HELP)]
  session: Option<String>,
}

#[derive(Args)]
struct SessionArgs {
  /// Session ID to read (optional; without it, the session of CHARLIEBOT_SESSION_ID or of the session directory the
  /// command runs in). A read names any session; the server still checks that the caller may read it.
  #[arg(long)]
  session: Option<String>,
}

#[derive(Args)]
struct StatusSetArgs {
  /// JSON object with any of these keys: goal and now (text); waiting (a list of objects with text, context, link and
  /// kind); remaining (a list of text); keep_improving (boolean, covers descendant managers too); quota_paced (boolean,
  /// the scheduled work of this session and those below it follows the Claude subscription quota).
  /// An omitted key keeps its stored value. goal is one line of at most 200
  /// characters with no Markdown heading. kind is one of takeoff, user_action,
  /// review (the review of a product that affects other people or cannot be undone) or read (a page or document the
  /// session handed the user to read; its link names that page). waiting and remaining replace the
  /// whole list: run `web status show` first and write every item that stays. The file lies inside this session's own
  /// directory; - reads stdin
  #[arg(long)]
  file: String,
  #[arg(long, help = SESSION_HELP)]
  session: Option<String>,
}

/// Parse the web arguments and run one verb. Parser errors print and exit on their own (argparse-compatible: help 0,
/// usage error 2).
pub fn main(args: &[OsString], host: &LazyHost) -> Result<(), CliExit> {
  let cli: WebCli = cli_args::parse("charliebot web", args);
  match cli.command {
    WebCommand::Reply(args) => reply(&args, host),
    WebCommand::Dialog(args) => dialog(&args),
    WebCommand::Status { command } => match command {
      StatusCommand::Set(args) => status_set(&args, host),
      StatusCommand::Confirm => status_confirm(),
      StatusCommand::Show(args) => status_show(&args),
    },
  }
}

/// The `--file` text after the session-file check: `-` reads stdin as before; a path must lie inside the session's
/// own directory and, inside a run, be no older than the run, and the resolved path is the one read.
fn reply_file_text(file: &str, session_id: &str) -> Result<String, CliExit> {
  if file == "-" {
    return files::read_reply_text(file);
  }
  let home = charliebot_home_or_exit()?;
  let resolved =
    charliebot_tasks::session_input::check(file, session_id, &home).map_err(CliExit::error)?;
  files::read_required_text_path("--file", &resolved)
}

fn reply(args: &ReplyArgs, lazy_host: &LazyHost) -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(args.session.as_deref())?;
  let text = reply_file_text(&args.file, &session_id)?;
  let mut digest_read = |input: &str| reach::read_digest(lazy_host, input);
  let keep_language = args.keep_language.as_deref();
  match reply_verb::run(&HttpCalls, &mut digest_read, &session_id, &text, keep_language)? {
    Outcome::Held(findings) => {
      for finding in &findings {
        println!("FAIL: {finding}");
      }
      println!("Wording hold: nothing was posted.");
      if let Some(hint) = cold_read_advice::gloss_hint(&findings) {
        println!("{hint}");
      }
      std::process::exit(HELD_EXIT_CODE);
    }
    Outcome::Posted(readback) => {
      let remaining =
        readback.get("remaining_findings").and_then(Value::as_array).cloned().unwrap_or_default();
      for finding in &remaining {
        println!("FINDING: {}", text_repr::value_str(finding));
      }
      if !remaining.is_empty() {
        println!("Posted with the findings above recorded.");
      }
      print!("{}", json_out::render(&readback, None));
      if readback.get(DIGEST_FIELD).and_then(Value::as_bool) == Some(true) {
        println!("Stored for the daily digest; this turn needs no further reply for it.");
      }
      if let Ok(home) = charliebot_home_or_exit()
        && let Some(hint) = reply_deadline::hint(&home, &session_id, &text)
      {
        let _ = Write::write_fmt(&mut std::io::stderr(), format_args!("{hint}\n"));
      }
      Ok(())
    }
  }
}

fn dialog(args: &SessionArgs) -> Result<(), CliExit> {
  let session_id = resolve::resolve_read_from_env(args.session.as_deref())?;
  let result = client::get(DIALOG_PATH, Some(vec![("session_id".to_string(), session_id)]))?;
  let mut blocks = Vec::new();
  for entry in list(field(&result, "entries")?)? {
    let label = match text_repr::value_str(field(entry, "role")?).as_str() {
      "user" => "You",
      event_types::WEB_REPLY => "Reply",
      event_types::WEB_REPLY_NOTICE => "Notice",
      role => return Err(CliExit::error(format!("unknown dialog role {role}"))),
    };
    blocks.push(format!("{label}: {}", text_repr::value_str(field(entry, "content")?)));
  }
  if !blocks.is_empty() {
    println!("{}", blocks.join("\n\n"));
  }
  Ok(())
}

fn status_set(args: &StatusSetArgs, lazy_host: &LazyHost) -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(args.session.as_deref())?;
  let text = reply_file_text(&args.file, &session_id)?;
  let request = SessionText { session_id: &session_id, text: &text };
  let unread_result: Value = client::post_typed(STATUS_UNREAD_PATH, &request, None, &[])?;
  let unread = list(field(&unread_result, "unread")?)?;
  let settle = unread_result.get("settle").and_then(Value::as_array).cloned().unwrap_or_default();
  let remaining = unread_result.get(REMAINING_FIELD).and_then(Value::as_array).cloned();
  let previous_remaining =
    unread_result.get("previous_remaining").and_then(Value::as_array).cloned();
  let turn_text =
    unread_result.get(TURN_TEXT_FIELD).and_then(Value::as_str).unwrap_or_default().to_string();
  let goal = unread_result.get("goal").and_then(Value::as_str);
  let requested_now = requested_now(&text)?;
  let submitted_pages = waiting_page_links(&text)?;
  // One read serves the Now check and the taste gate; `null` when the set needs neither.
  let current = taste_delivery::stored_status_for_set(
    requested_now.is_some(),
    &submitted_pages,
    taste_delivery::release_start,
    || status_read(&session_id),
  )?;

  let now_to_check = match requested_now {
    Some(now) => should_cold_read_now(&now, &current)?.then_some(now),
    None => None,
  };
  gate_taste_delivery(lazy_host, &session_id, &submitted_pages, &current)?;
  if unread.is_empty() && now_to_check.is_none() && settle.is_empty() && remaining.is_none() {
    let result: Value = client::post_typed(STATUS_PATH, &request, None, &[])?;
    verify_status_readback(&session_id, &result)?;
    print!("{}", json_out::render(&result, None));
    return Ok(());
  }

  let host = lazy_host.get().map_err(CliExit::error_chain)?;
  if !unread.is_empty() {
    gate_fork_assertions(host, unread)?;
    gate_optional_items(host, unread)?;
    opening_gate::gate(host, &session_id, unread, unread_result.get("opening_held_reads"))?;
  }
  let now_check = match now_to_check {
    Some(now) => match now_rounds::check_now(host, &session_id, &now, &unread_result)? {
      NowOutcome::Checked(check) => check,
      NowOutcome::Unanswered(attempts) => {
        for (backend, error) in &attempts {
          eprintln!("attempt {backend} failed: {error}");
        }
        if attempts.is_empty() {
          eprintln!("No light backend was available for the Now line.");
        }
        std::process::exit(1);
      }
    },
    None => NowCheck::default(),
  };
  let mut ask_holds = Vec::new();
  let mut remaining_holds = Vec::new();
  if !unread.is_empty() {
    let (system_prompt, questions) = cold_read::row(cold_read::ASK)
      .expect("the ask row is registered")
      .prompt_pair(&host.repo_root)
      .map_err(CliExit::error_chain)?;
    let boundaries = cold_read_boundaries::action_boundaries_block(&host.repo_root)
      .map_err(CliExit::error_chain)?;
    let vocabulary = reader_vocabulary::load(
      &host.repo_root,
      host.cfg.ui.user_name.as_deref(),
      &host.cfg.ui.known_terms,
    )
    .map_err(CliExit::error_chain)?;
    for item in unread {
      let link = item.get("link").and_then(Value::as_str);
      let linked_page = match file_urls::host_file(link).map_err(CliExit::error)? {
        None => None,
        Some(path) => Some(draft_card_read::with_messages(&files::read_text_mode(&path)?)?),
      };
      let rule = cold_read_shorthand::item_rule(host, item).map_err(CliExit::error_chain)?;
      let probe_prompt = cold_read::ask_probe_input(
        item,
        linked_page.as_deref(),
        &vocabulary.opening_block,
        &rule,
        &boundaries,
        &questions,
      )
      .map_err(CliExit::error_chain)?;
      let codes_capped = unread_result
        .get("codes_capped_links")
        .and_then(Value::as_array)
        .is_some_and(|links| links.contains(item.get("link").unwrap_or(&Value::Null)));
      let probe = read_probe(host, CallClass::ColdRead, &probe_prompt, &system_prompt, |answer| {
        ask_rounds::holds(item, answer, &vocabulary.known_terms, codes_capped)
      })
      .map_err(CliExit::error_chain)?;
      let Some(backend) = probe.backend_id else {
        for (backend, error) in &probe.attempts {
          eprintln!("attempt {backend} failed: {error}");
        }
        if probe.attempts.is_empty() {
          eprintln!("No light backend was available for this item.");
        }
        std::process::exit(1);
      };
      let answer =
        probe.answer.expect("a successful ask probe has the answering backend's response");
      ask_holds.extend(
        ask_rounds::holds(item, &answer, &vocabulary.known_terms, codes_capped)
          .map_err(CliExit::error_chain)?,
      );
      let check = ColdReadCheck {
        session_id: &session_id,
        name: cold_read::ASK,
        text: None,
        item: Some(item),
        backend: &backend,
        findings: None,
        answer: Some(&answer),
      };
      client::post_typed::<_, Value>(COLD_READ_CHECK_PATH, &check, None, &[])?;
      println!(
        "Waiting on you: {}\nBackend: {backend}\n{answer}\n",
        text_repr::value_str(field(item, "text")?)
      );
    }
  }

  if !settle.is_empty() {
    let (system_prompt, questions) = cold_read::row(cold_read::SETTLE)
      .expect("the settle row is registered")
      .prompt_pair(&host.repo_root)
      .map_err(CliExit::error_chain)?;
    let probe_prompt = match &remaining {
      Some(remaining_list) => {
        let (_, remaining_questions) = cold_read::row(cold_read::REMAINING)
          .expect("the remaining row is registered")
          .prompt_pair(&host.repo_root)
          .map_err(CliExit::error_chain)?;
        cold_read::settle_probe_input_with_remaining(
          &Value::Array(settle.clone()),
          &turn_text,
          &json!(remaining_list),
          previous_remaining.as_ref().map(|previous| json!(previous)).as_ref(),
          &remaining_read_waiting(&text, &session_id)?,
          &questions,
          &remaining_questions,
          goal,
        )
      }
      None => cold_read::settle_probe_input(&Value::Array(settle.clone()), &turn_text, &questions),
    };
    // The read that also covers the Remaining list is one call. It contains the settle check, so it runs on that
    // check's class.
    let probe = match &remaining {
      Some(_) => remaining_rounds::read_remaining_probe(
        host,
        CallClass::ColdRead,
        &probe_prompt,
        &system_prompt,
      ),
      None => {
        block_on(cold_read::run_probe(host, CallClass::ColdRead, &probe_prompt, &system_prompt))
      }
    }
    .map_err(CliExit::error_chain)?;
    let Some(backend) = probe.backend_id else {
      for (backend, error) in &probe.attempts {
        eprintln!("attempt {backend} failed: {error}");
      }
      if probe.attempts.is_empty() {
        eprintln!("No light backend was available for the kept items.");
      }
      std::process::exit(1);
    };
    let answer =
      probe.answer.expect("a successful settle probe has the answering backend's response");
    for item in &settle {
      let check = ColdReadCheck {
        session_id: &session_id,
        name: cold_read::SETTLE,
        text: None,
        item: Some(item),
        backend: &backend,
        findings: None,
        answer: Some(&answer),
      };
      client::post_typed::<_, Value>(COLD_READ_CHECK_PATH, &check, None, &[])?;
    }
    if let Some(remaining_list) = &remaining {
      remaining_holds =
        post_remaining_check(&session_id, &backend, &answer, remaining_list, &previous_remaining)?;
    }
    if remaining.is_some() {
      println!("Kept Waiting on you and Remaining:\nBackend: {backend}\n{answer}\n");
    } else {
      println!("Kept Waiting on you:\nBackend: {backend}\n{answer}\n");
    }
  } else if let Some(remaining_list) = &remaining {
    let (system_prompt, questions) = cold_read::row(cold_read::REMAINING)
      .expect("the remaining row is registered")
      .prompt_pair(&host.repo_root)
      .map_err(CliExit::error_chain)?;
    let probe_prompt = cold_read::remaining_probe_input(
      &json!(remaining_list),
      previous_remaining.as_ref().map(|previous| json!(previous)).as_ref(),
      &remaining_read_waiting(&text, &session_id)?,
      &turn_text,
      &questions,
      goal,
    );
    let probe =
      remaining_rounds::read_remaining_probe(host, CallClass::Probe, &probe_prompt, &system_prompt)
        .map_err(CliExit::error_chain)?;
    let Some(backend) = probe.backend_id else {
      for (backend, error) in &probe.attempts {
        eprintln!("attempt {backend} failed: {error}");
      }
      if probe.attempts.is_empty() {
        eprintln!("No light backend was available for the Remaining list.");
      }
      std::process::exit(1);
    };
    let answer =
      probe.answer.expect("a successful remaining probe has the answering backend's response");
    remaining_holds =
      post_remaining_check(&session_id, &backend, &answer, remaining_list, &previous_remaining)?;
    println!("Remaining:\nBackend: {backend}\n{answer}\n");
  }

  // A check holds the set only through a line it prints, so a read that finds nothing cannot hold it.
  let holds = status_holds::hold_lines(&now_check.reading.findings, &ask_holds, &remaining_holds);
  for hold in &holds {
    println!("{hold}");
  }
  for finding in &now_check.listed {
    println!("{}", now_rounds::listed_line(finding));
  }
  let claims_have_source = now_claim::check_claims(&session_id, &now_check.reading.claims)?;
  if status_holds::stores(&holds, claims_have_source) {
    let result: Value = client::post_typed(STATUS_PATH, &request, None, &[])?;
    verify_status_readback(&session_id, &result)?;
    print!("{}", json_out::render(&result, None));
    return Ok(());
  }
  println!("Nothing was stored.");
  if let Some(hint) = status_holds::gloss_hint(&now_check.reading.findings, &ask_holds) {
    println!("{hint}");
  }
  std::process::exit(HELD_EXIT_CODE);
}

/// Records the Remaining cold read through `/api/internal/web/cold-read-check`. The `text` it sends names the lists
/// the probe read, so the stored record shows what the answer judged. Returns the hold lines the server answers with,
/// which are the lines of the findings it recorded.
fn post_remaining_check(
  session_id: &str,
  backend: &str,
  answer: &str,
  remaining: &[Value],
  previous: &Option<Vec<Value>>,
) -> Result<Vec<String>, CliExit> {
  let text = cold_read_record::remaining_read_text(remaining, previous.as_deref());
  let check = ColdReadCheck {
    session_id,
    name: cold_read::REMAINING,
    text: Some(&text),
    item: None,
    backend,
    findings: None,
    answer: Some(answer),
  };
  let mut recorded: Value = client::post_typed(COLD_READ_CHECK_PATH, &check, None, &[])?;
  serde_json::from_value(recorded[remaining_rounds::HOLDS_FIELD].take()).map_err(|error| {
    CliExit::error_chain(anyhow::anyhow!(
      "the server's answer to the Remaining read carries no hold lines: {error}"
    ))
  })
}

/// The taste gate of a status: the submitted `waiting` pages that `waiting_refusal` selects run the pre-delivery gate
/// before the status is stored or any cold read starts. It runs whether or not an item is unread. A refused page stops
/// the command with exit 3, as the fork gate does.
fn gate_taste_delivery(
  lazy_host: &LazyHost,
  session_id: &str,
  submitted: &[PathBuf],
  current: &Value,
) -> Result<(), CliExit> {
  if submitted.is_empty() {
    return Ok(());
  }
  let released = taste_delivery::release_start()?;
  let host = lazy_host.get().map_err(CliExit::error_chain)?;
  if let Some(reason) = taste_delivery::waiting_refusal(
    &host.registry,
    &host.cfg.charliebot_home,
    session_id,
    submitted,
    current,
    released,
  )? {
    println!("{reason}");
    println!("Nothing was stored.");
    std::process::exit(HELD_EXIT_CODE);
  }
  Ok(())
}

fn waiting_page_links(text: &str) -> Result<Vec<PathBuf>, CliExit> {
  let status: Value =
    serde_json::from_str(text).map_err(|error| CliExit::error(error.to_string()))?;
  taste_delivery::waiting_pages(status.get(WAITING_FIELD))
}

/// The gate before the cold reads: every unread item's host-served page runs the fork assertions of its genre, taken
/// from the page's file-name prefix, and the page gate. A failing page stops the command before any item is read.
fn gate_fork_assertions(host: &CliHost, unread: &[Value]) -> Result<(), CliExit> {
  let run = host.registry.fork_assertions_runner().map_err(CliExit::error_chain)?;
  let gate = host.registry.page_gate_runner().map_err(CliExit::error_chain)?;
  for item in unread {
    let Some(path) =
      file_urls::host_file(item.get("link").and_then(Value::as_str)).map_err(CliExit::error)?
    else {
      continue;
    };
    let Some(mut failures) = run(&path, &host.cfg.charliebot_home).map_err(CliExit::error_chain)?
    else {
      continue;
    };
    failures
      .extend(gate(&path, &host.cfg.headless_chrome_bin, false).map_err(CliExit::error_chain)?);
    if failures.is_empty() {
      continue;
    }
    println!("page {} fails its assertions:", path.display());
    for (name, detail) in failures {
      println!("FAIL {name}: {detail}");
    }
    println!("Nothing was stored.");
    std::process::exit(HELD_EXIT_CODE);
  }
  Ok(())
}

/// The gate before the cold reads: each unread item's `text` and `context` must not read as optional or as proceeding
/// by default. A quoted phrase refuses the status before any item is recorded.
fn gate_optional_items(host: &CliHost, unread: &[Value]) -> Result<(), CliExit> {
  let mut findings = Vec::new();
  for item in unread {
    let text = text_repr::value_str(field(item, "text")?);
    let probe = read_until_answer(
      |budget| block_on(cold_read_optional::probe(host, item, budget)),
      cold_read_optional::findings,
    )
    .map_err(CliExit::error_chain)?;
    let Some(answer) = probe.answer else {
      for (backend, error) in &probe.attempts {
        eprintln!("attempt {backend} failed: {error}");
      }
      if probe.attempts.is_empty() {
        eprintln!("No light backend was available for this item.");
      }
      std::process::exit(1);
    };
    for phrase in cold_read_optional::findings(&answer).map_err(CliExit::error_chain)? {
      findings.push(cold_read_optional::finding_line(&text, &phrase));
    }
  }
  if findings.is_empty() {
    return Ok(());
  }
  for finding in &findings {
    println!("{finding}");
  }
  println!("Nothing was stored.");
  std::process::exit(HELD_EXIT_CODE);
}

fn status_confirm() -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(None)?;
  let result: Value =
    client::post_typed(STATUS_CONFIRM_PATH, &SessionOnly { session_id: &session_id }, None, &[])?;
  print!("{}", json_out::render(&result, None));
  Ok(())
}

fn status_show(args: &SessionArgs) -> Result<(), CliExit> {
  let session_id = resolve::resolve_read_from_env(args.session.as_deref())?;
  let result = status_read(&session_id)?;
  println!("{}", render_status(&result)?);
  Ok(())
}

/// The status response the `show` and `set` verbs read.
fn status_read(session_id: &str) -> Result<Value, CliExit> {
  client::get(STATUS_PATH, Some(vec![("session_id".to_string(), session_id.to_string())]))
}

/// The Waiting on you items a Remaining read judges: the set file's `waiting` when the file names one, else the stored
/// status's list.
fn remaining_read_waiting(text: &str, session_id: &str) -> Result<Value, CliExit> {
  let set: Value = serde_json::from_str(text).map_err(|error| CliExit::error(error.to_string()))?;
  let stored = status_read(session_id)?;
  waiting_for_read(&set, field(&stored, event_types::WEB_STATUS)?)
}

/// The waiting items for a Remaining read, given the set file and the stored status (`null` when none is stored). The
/// set file's `waiting` takes precedence when it names a list, as `unread_waiting` applies it. A `null` names no list,
/// so the stored list applies.
fn waiting_for_read(set: &Value, stored: &Value) -> Result<Value, CliExit> {
  if let Some(waiting) = set.get(WAITING_FIELD).filter(|waiting| !waiting.is_null()) {
    return Ok(waiting.clone());
  }
  if stored.is_null() {
    return Ok(json!([]));
  }
  Ok(field(stored, WAITING_FIELD)?.clone())
}

/// The non-empty Now value named by a status file, or no Now check for a missing or empty value.
fn requested_now(text: &str) -> Result<Option<String>, CliExit> {
  let status: Value =
    serde_json::from_str(text).map_err(|error| CliExit::error(error.to_string()))?;
  match status.get(NOW_FIELD) {
    None | Some(Value::Null) => Ok(None),
    Some(Value::String(now)) if now.is_empty() => Ok(None),
    Some(Value::String(now)) => Ok(Some(now.clone())),
    Some(_) => Err(CliExit::error("status JSON now must be a string or null")),
  }
}

/// Whether a non-empty new Now differs from the status returned by `status_read`.
fn should_cold_read_now(now: &str, result: &Value) -> Result<bool, CliExit> {
  let status = field(result, event_types::WEB_STATUS)?;
  let stored_now = if status.is_null() {
    None
  } else {
    match field(status, NOW_FIELD)? {
      Value::Null => None,
      Value::String(value) => Some(value.as_str()),
      _ => {
        return Err(CliExit::error("the status response carries a Now value that is not a string"));
      }
    }
  };
  Ok(stored_now != Some(now))
}

/// The GET result as plain text: the archived line when the session is archived, then the session's Goal, Remaining, Now and Waiting on you, then the derived items the
/// server holds for the session in their own block, then one block per child with waiting items, then the Now of each
/// open child.
pub(crate) fn render_status(result: &Value) -> Result<String, CliExit> {
  let mut lines: Vec<String> = Vec::new();
  // An older server's answer has no such field.
  if let Some(archived) = result.get(archived::ARCHIVED_FIELD) {
    lines.push(archived::line(archived)?);
  }
  let status = field(result, event_types::WEB_STATUS)?;
  if status.is_null() {
    lines.push("No status yet".to_string());
  } else {
    lines.push(format!("Goal: {}", or_not_set(field(status, GOAL_FIELD)?)));
    for mark in [KEEP_IMPROVING, QUOTA_PACED] {
      if status[mark] == true {
        lines.push(format!("{mark}: true"));
      }
    }
    lines.extend(remaining_lines(field(status, REMAINING_FIELD)?)?);
    lines.push(format!(
      "Now: {} (updated {})",
      or_not_set(field(status, NOW_FIELD)?),
      text_repr::value_str(field(status, UPDATED_AT_FIELD)?)
    ));
    let waiting = list(field(status, WAITING_FIELD)?)?;
    if waiting.is_empty() {
      lines.push("Waiting on you: Nothing".to_string());
    } else {
      lines.push("Waiting on you:".to_string());
      for item in waiting {
        lines.extend(item_lines(item)?);
      }
    }
  }
  let derived = list(field(result, "derived_waiting")?)?;
  if !derived.is_empty() {
    lines.push(String::new());
    lines.push("Derived by the server (not stored):".to_string());
    for item in derived {
      lines.extend(derived_item_lines(item)?);
    }
  }
  for row in list(field(result, "descendants")?)? {
    lines.push(String::new());
    lines.push(format!(
      "{} ({})",
      text_repr::value_str(field(row, "name")?),
      short_session_id(row)?
    ));
    for item in list(field(row, WAITING_FIELD)?)? {
      lines.extend(item_lines(item)?);
    }
  }
  let children = list(field(result, "children")?)?;
  if !children.is_empty() {
    lines.push(String::new());
    lines.push("Child sessions' Now:".to_string());
    for row in children {
      lines.push(format!(
        "{} ({}): {} (updated {})",
        text_repr::value_str(field(row, "name")?),
        short_session_id(row)?,
        text_repr::value_str(field(row, NOW_FIELD)?),
        text_repr::value_str(field(row, UPDATED_AT_FIELD)?)
      ));
    }
  }
  Ok(lines.join("\n"))
}

/// The Remaining list in its order, each milestone numbered, or `Remaining: Nothing` when the list is empty.
fn remaining_lines(remaining: &Value) -> Result<Vec<String>, CliExit> {
  let items = list(remaining)?;
  if items.is_empty() {
    return Ok(vec!["Remaining: Nothing".to_string()]);
  }
  let mut lines = vec!["Remaining:".to_string()];
  let numbered_items = items.iter().enumerate();
  for (index, item) in numbered_items {
    lines.push(format!("  {}. {}", index + 1, text_repr::value_str(item)));
  }
  Ok(lines)
}

/// The item line, its `since` and `since_exact` lines, its kind and its context when one is stored, indented below.
fn item_lines(item: &Value) -> Result<Vec<String>, CliExit> {
  let mut lines = vec![
    item_line(item)?,
    format!("  item_id: {}", text_repr::value_str(field(item, "item_id")?)),
    format!("  since: {}", text_repr::value_str(field(item, "since")?)),
    format!(
      "  since_exact: {}",
      text_repr::json_dumps(field(item, "since_exact")?, &text_repr::DEFAULT_JSON)
    ),
  ];
  lines.extend(kind_line(item));
  lines.extend(context_lines(item));
  Ok(lines)
}

/// The item's kind, indented below it. A stored legacy item holds none and prints no line.
fn kind_line(item: &Value) -> Option<String> {
  let kind = item.get("kind").filter(|kind| !kind.is_null())?;
  Some(format!("  kind: {}", text_repr::value_str(kind)))
}

/// A derived item's lines: its text, its start time and its context. The server gives a derived item no `since_exact`.
fn derived_item_lines(item: &Value) -> Result<Vec<String>, CliExit> {
  let mut lines =
    vec![item_line(item)?, format!("  since: {}", text_repr::value_str(field(item, "since")?))];
  lines.extend(context_lines(item));
  Ok(lines)
}

/// The item's context, indented below it: its first line after `context:` and each later line under it.
fn context_lines(item: &Value) -> Vec<String> {
  let Some(context) = item.get("context").filter(|context| !context.is_null()) else {
    return Vec::new();
  };
  let context = text_repr::value_str(context);
  let context_lines = splitlines(&context);
  let Some((first, rest)) = context_lines.split_first() else {
    return Vec::new();
  };
  let mut lines = vec![format!("  context: {first}")];
  lines.extend(rest.iter().map(|line| format!("  {line}")));
  lines
}

/// `- <text>`, with ` (<link>)` appended when the item names a link.
fn item_line(item: &Value) -> Result<String, CliExit> {
  let text = text_repr::value_str(field(item, "text")?);
  let link = field(item, "link")?;
  Ok(if text_repr::is_truthy(link) {
    format!("- {text} ({})", text_repr::value_str(link))
  } else {
    format!("- {text}")
  })
}

fn short_session_id(row: &Value) -> Result<String, CliExit> {
  Ok(text_repr::value_str(field(row, "session_id")?).chars().take(8).collect())
}

fn or_not_set(value: &Value) -> String {
  if text_repr::is_truthy(value) { text_repr::value_str(value) } else { "(not set)".to_string() }
}

fn list(value: &Value) -> Result<&Vec<Value>, CliExit> {
  value.as_array().ok_or_else(|| CliExit::error("the response carries a field that is not a list"))
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeSet;
  use std::fs::{self, OpenOptions};
  use std::path::Path;
  use std::sync::Arc;
  use std::time::{Duration, SystemTime};

  use charliebot_core::RepoRoot;
  use charliebot_services::RuntimeHooks;
  use charliebot_services::taste_hooks::{PageForksSource, TasteHooks};
  use charliebot_store::Store;
  use serde_json::{Value, json};

  use super::{
    render_status, requested_now, should_cold_read_now, waiting_for_read, waiting_page_links,
  };
  use crate::taste_delivery::{check_taste_pages, waiting_refusal};

  /// The gate's stand-in judge. It refuses every page, or with `bare_id_only` only a page whose text holds the bare id
  /// `T2701`: the gloss check of `features/taste` judges the pages of the real gate, and its own rule is tested there.
  struct RefusingTasteHooks {
    bare_id_only: bool,
  }

  impl TasteHooks for RefusingTasteHooks {
    fn check_citations(&self, _html: &str, _home: &Path) -> anyhow::Result<(bool, String)> {
      Ok((true, "no citations".to_owned()))
    }

    fn precedent_ids_in(&self, _text: &str) -> BTreeSet<String> {
      unreachable!("the web reply test stub judges no artifact page's precedent ids")
    }

    fn check_shorthand_texts(&self, _texts: &[&str], _home: &Path) -> anyhow::Result<Vec<String>> {
      Ok(Vec::new())
    }

    fn check_shorthand_page(&self, _page: &Path, _home: &Path) -> anyhow::Result<Option<String>> {
      Ok(None)
    }

    fn library_ids_in(&self, _texts: &[&str], _home: &Path) -> anyhow::Result<BTreeSet<String>> {
      Ok(BTreeSet::new())
    }

    fn spawn_taste_check(
      &self,
      _source: &dyn PageForksSource,
      _repo_root: &RepoRoot,
      _home: &Path,
      _session_id: &str,
      _page: &Path,
    ) -> anyhow::Result<String> {
      anyhow::bail!("the status test starts no taste check")
    }

    fn check_delivery_page(
      &self,
      _source: &dyn PageForksSource,
      _store: Option<&Store>,
      _home: &Path,
      _session_id: &str,
      page: &Path,
    ) -> anyhow::Result<Option<String>> {
      if self.bare_id_only && !fs::read_to_string(page)?.contains("T2701") {
        return Ok(None);
      }
      Ok(Some(format!("unchecked page {}", page.display())))
    }

    fn check_unread_page(
      &self,
      _store: Option<&Store>,
      _home: &Path,
      _session_id: Option<&str>,
      _page: &Path,
    ) -> anyhow::Result<Option<String>> {
      unreachable!("this stub serves no thread reply")
    }

    fn check_delivery_text(
      &self,
      _source: &dyn PageForksSource,
      _store: Option<&Store>,
      _home: &Path,
      _session_id: &str,
      _text: &str,
    ) -> anyhow::Result<Option<String>> {
      anyhow::bail!("the status test checks pages directly")
    }
  }

  fn refusing_registry() -> RuntimeHooks {
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("tests.taste", |registry| {
        registry.register_taste_hooks(Arc::new(RefusingTasteHooks { bare_id_only: false }))
      })
      .unwrap();
    registry
  }

  /// The registry whose stand-in judge refuses only a page that holds the bare id `T2701`.
  fn bare_id_registry() -> RuntimeHooks {
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("tests.taste", |registry| {
        registry.register_taste_hooks(Arc::new(RefusingTasteHooks { bare_id_only: true }))
      })
      .unwrap();
    registry
  }

  /// A GET result for a status that carries `status` and no descendant, child or derived rows.
  fn status_result(status: Value) -> Value {
    json!({"web_status": status, "descendants": [], "children": [], "derived_waiting": []})
  }

  #[test]
  fn a_status_prints_goal_now_and_the_waiting_items_in_order() {
    let result = status_result(json!({
      "goal": "Ship the panel",
      "now": "Reviewing",
      "remaining": [],
      "waiting": [],
      "updated_at": "2026-11-02T03:10:00Z",
    }));

    let text = render_status(&result).expect("the status renders");

    assert_eq!(
      text.lines().collect::<Vec<_>>(),
      vec![
        "Goal: Ship the panel",
        "Remaining: Nothing",
        "Now: Reviewing (updated 2026-11-02T03:10:00Z)",
        "Waiting on you: Nothing"
      ]
    );
  }

  #[test]
  fn a_status_lists_its_remaining_milestones_in_order_between_goal_and_now() {
    let result = status_result(json!({
      "goal": "Ship the panel",
      "now": "Reviewing",
      "remaining": ["Land the list", "Read back the trial"],
      "waiting": [],
      "updated_at": "2026-11-02T03:10:00Z",
    }));

    let text = render_status(&result).expect("the status renders");

    assert_eq!(
      text.lines().take(5).collect::<Vec<_>>(),
      vec![
        "Goal: Ship the panel",
        "Remaining:",
        "  1. Land the list",
        "  2. Read back the trial",
        "Now: Reviewing (updated 2026-11-02T03:10:00Z)",
      ]
    );
  }

  #[test]
  fn a_status_set_cold_reads_only_a_non_empty_changed_now() {
    assert_eq!(requested_now(r#"{"goal":"Ship"}"#).unwrap(), None);
    assert_eq!(requested_now(r#"{"now":""}"#).unwrap(), None);
    assert!(
      !should_cold_read_now("Unchanged", &status_result(json!({"now": "Unchanged"}))).unwrap()
    );
    assert!(should_cold_read_now("Changed", &status_result(json!({"now": "Unchanged"}))).unwrap());
    assert!(should_cold_read_now("First Now", &status_result(Value::Null)).unwrap());
  }

  #[test]
  fn the_remaining_read_takes_the_set_files_waiting_items_else_the_stored_ones_else_none() {
    let stored = json!({"waiting": [{"text": "Stored", "context": "Old context."}]});
    let set = json!({"waiting": [{"text": "Decide", "context": "The line waits.", "link": "x"}]});
    assert_eq!(waiting_for_read(&set, &stored).unwrap(), set["waiting"]);
    assert_eq!(waiting_for_read(&json!({"waiting": []}), &stored).unwrap(), json!([]));
    assert_eq!(waiting_for_read(&json!({"goal": "Ship"}), &stored).unwrap(), stored["waiting"]);
    assert_eq!(waiting_for_read(&json!({"waiting": null}), &stored).unwrap(), stored["waiting"]);
    assert_eq!(waiting_for_read(&json!({"goal": "Ship"}), &Value::Null).unwrap(), json!([]));
  }

  #[test]
  fn status_waiting_links_are_gated_as_a_set_before_the_early_store_case() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("waiting-first.html");
    let second = temp.path().join("waiting-already-read.html");
    let submitted = json!({
      "now": "Unchanged",
      "waiting": [
        {"text": "new item", "link": format!("/absolute_filepath{}", first.display())},
        {"text": "already-read item", "link": format!("/absolute_filepath{}", second.display())}
      ],
      "remaining": []
    })
    .to_string();

    let pages = waiting_page_links(&submitted).unwrap();
    assert_eq!(pages, vec![first, second]);
    let reason = check_taste_pages(&refusing_registry(), temp.path(), "session", &pages)
      .unwrap()
      .expect("a waiting page is refused before status storage");

    assert!(reason.contains("waiting-first.html"));
  }

  #[test]
  fn a_status_set_refuses_only_the_waiting_pages_it_adds_changes_or_writes_after_the_gate() {
    let temp = tempfile::tempdir().unwrap();
    let gate = SystemTime::UNIX_EPOCH + Duration::from_secs(3_600);
    let page = |name: &str, modified: SystemTime| {
      let path = temp.path().join(name);
      fs::write(&path, "<html></html>").unwrap();
      OpenOptions::new().write(true).open(&path).unwrap().set_modified(modified).unwrap();
      format!("/absolute_filepath{}", path.display())
    };
    let old = page("old.html", gate - Duration::from_secs(60));
    let added = page("added.html", gate - Duration::from_secs(60));
    let after = page("after.html", gate + Duration::from_secs(60));
    let stored = status_result(json!({
      "now": "Unchanged",
      "waiting": [
        {"text": "old decision", "context": "Stored wording.", "link": old},
        {"text": "new decision", "link": after}
      ],
      "remaining": []
    }));
    let refused = |current: &Value, waiting: Value| {
      let submitted = json!({"now": "Unchanged", "waiting": waiting}).to_string();
      let pages = waiting_page_links(&submitted).unwrap();
      waiting_refusal(&refusing_registry(), temp.path(), "session", &pages, current, gate)
        .unwrap()
        .is_some()
    };

    assert!(!refused(
      &stored,
      json!([{"text": "old, reworded", "context": "New wording.", "link": old}])
    ));
    assert!(refused(
      &stored,
      json!([{"text": "old decision", "link": old}, {"text": "added", "link": added}])
    ));
    assert!(refused(
      &stored,
      json!([{"text": "old decision", "link": old}, {"text": "new", "link": after}])
    ));
    assert!(refused(
      &stored,
      json!([{"text": "old decision", "link": old}, {"text": "again", "link": old}])
    ));
    assert!(refused(&status_result(Value::Null), json!([{"text": "first set", "link": old}])));
  }

  #[test]
  fn a_waiting_item_linking_a_page_with_a_bare_id_is_refused_and_an_unchanged_old_one_passes() {
    let temp = tempfile::tempdir().unwrap();
    let released = SystemTime::UNIX_EPOCH + Duration::from_secs(3_600);
    let page = |name: &str, modified: SystemTime| {
      let path = temp.path().join(name);
      fs::write(&path, "<p>推翻 T2701 的选择</p>").unwrap();
      OpenOptions::new().write(true).open(&path).unwrap().set_modified(modified).unwrap();
      format!("/absolute_filepath{}", path.display())
    };
    let old = page("old.html", released - Duration::from_secs(60));
    let new = page("new.html", released + Duration::from_secs(60));
    let stored = status_result(json!({
      "waiting": [{"text": "old decision", "link": old}],
      "remaining": []
    }));
    let registry = bare_id_registry();
    let refusal = |current: &Value, waiting: Value| {
      let submitted = json!({"waiting": waiting}).to_string();
      let pages = waiting_page_links(&submitted).unwrap();
      waiting_refusal(&registry, temp.path(), "session", &pages, current, released).unwrap()
    };

    let reason =
      refusal(&status_result(Value::Null), json!([{"text": "new decision", "link": new}]))
        .expect("a new item that links a page with a bare id is refused");
    assert!(reason.contains("new.html"), "{reason}");
    assert_eq!(refusal(&stored, json!([{"text": "old decision", "link": old}])), None);
  }
}

#[cfg(test)]
#[path = "reply_deadline_hint_tests.rs"]
mod reply_deadline_hint_tests;
