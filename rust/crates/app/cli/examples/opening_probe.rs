//! The acceptance probe of the opening check, for `dev/opening-coldread/run.sh`. It runs the check's own functions and
//! the probe backend path, and prints one JSON line per run. It ships with no command.
//!
//! check <page> <session_dir> <label>   one opening check of a page; prints each step's output, each call's seconds,
//!                                      the answering member and each failed member's error, the judge input, each
//!                                      judge vote's reads and accepted reply, and each candidate's votes and majority
//! code <page> <session_dir>            the code's findings and judge candidates of a page's opening, no model call
//! hits <page>                          every whole-word hit of a listed agent-work term outside quotes, no model call
//! logread <session_dir> <segments>     times the log read over the quoted segments (one per line of the file)
//! raw <prompt_file>                    one light probe of a prompt file, through the probe backend
//! reply <text_file> <turn_file> <message_file|-> <goal_file|->
//!                                      the reply check's production input (reply_probe_input, READER VOCABULARY, TURN
//!                                      RECORD, and the USER MESSAGE and SESSION GOAL blocks when their files are given)
//! now <text_file>                      the Now check's production input (text_probe_input)
//! ask <item_json> <linked_page|->      the ask check's production input (ask_probe_input, ACTION BOUNDARIES)
//! settle <items_json> <turn_file>      the settle check's production input (settle_probe_input)
//! turn <session_dir>                   the turn record of a session's live log, the events after its last master_done,
//!                                      as turn_text writes it (received_at is not read from the store)
//! threadturn <events_file>              the turn record the thread reply's read receives: the events of the file, the
//!                                      ones after its last master_done, as thread_reply_turn_text writes them
//! threadreply <text_file> <turn_file>   the thread reply check's production read (thread_reply_probe_input and the
//!                                      row's questions) through read_probe on the cold-read call class; prints the
//!                                      answer, the backend, the failed attempts, the parsed findings, or the error
//! spec <spec_file>                     the dispatch read of a script-run spec: the section's form and sources, then the
//!                                      read for uncovered conditions and pictures the worker must inspect
//!                                      without --needs-images. Creates no task and records no round
//! pictures <spec_file>                 the dispatch read of any other task type's spec: the picture question alone
//! remaining <list_json> <waiting_json> <turn_file>
//!                                      the Remaining check's production input (remaining_probe_input)
//! segments <page>                      the quoted segments of a page's opening, one per line
//! segment <text>...                    the pinned segmenter's segments of each text, joined by ` | `
//! judge <page> <candidates_file>       the judge call alone on a page's opening, over the candidates of a file (one per
//!                                      line), with the production judge input; prints the answer and the failed terms
//!
//! Each row mode prints one JSON line: the answer, the backend, the failed attempts, and the verdict that the check's
//! production parse reads from the answer (`null` when the row has no parse).
//!
//! The host is composed from CHARLIEBOT_HOME and CHARLIEBOT_REPO_ROOT, as the CLI composes it.

use std::path::{Path, PathBuf};
use std::time::Instant;

use charliebot_agents::cli_host::CliHost;
use charliebot_core::config::CallClass;
use charliebot_store::metadata::TaskType;
use charliebot_tasks::cold_read::{self, ReplyTurn, VisibleText};
use charliebot_tasks::task_conditions_check::Questions;
use charliebot_tasks::{
  cold_read_answer, cold_read_boundaries, cold_read_coined, cold_read_opening,
  cold_read_opening_terms, cold_read_probe, cold_read_segment, cold_read_shorthand,
  reader_vocabulary,
};
use serde_json::{Value, json};
use tokio::runtime::Builder;

fn main() -> anyhow::Result<()> {
  let args: Vec<String> = std::env::args().collect();
  match args.get(1).map(String::as_str) {
    Some("check") if args.len() == 5 => check(&args[2], &args[3], &args[4]),
    Some("code") if args.len() == 4 => code(&args[2], &args[3]),
    Some("hits") if args.len() == 3 => hits(&args[2]),
    Some("logread") if args.len() == 4 => logread(&args[2], &args[3]),
    Some("raw") if args.len() == 3 => raw(&args[2]),
    Some("reply") if args.len() == 6 => reply(&args[2], &args[3], &args[4], &args[5]),
    Some("now") if args.len() == 3 => now(&args[2]),
    Some("ask") if args.len() == 4 => ask(&args[2], &args[3]),
    Some("settle") if args.len() == 4 => settle(&args[2], &args[3]),
    Some("turn") if args.len() == 3 => turn(&args[2]),
    Some("threadturn") if args.len() == 3 => thread_turn(&args[2]),
    Some("threadreply") if args.len() == 4 => thread_reply(&args[2], &args[3]),
    Some("spec") if args.len() == 3 => spec(&args[2]),
    Some("pictures") if args.len() == 3 => {
      read(&charliebot_cli::host::compose()?, &args[2], Questions::Pictures)
    }
    Some("remaining") if args.len() == 5 => remaining(&args[2], &args[3], &args[4]),
    Some("segments") if args.len() == 3 => segments(&args[2]),
    Some("segment") if args.len() >= 3 => segment(&args[2..]),
    Some("judge") if args.len() == 4 => judge(&args[2], &args[3]),
    _ => anyhow::bail!(
      "usage: opening_probe check <page> <session_dir> <label> | code <page> <session_dir> | hits <page> | \
       logread <session_dir> <segments> | raw <prompt_file> | reply <text_file> <turn_file> <message_file|-> \
       <goal_file|-> | now <text_file> | \
       ask <item_json> <linked_page|-> | settle <items_json> <turn_file> | turn <session_dir> | \
       threadturn <events_file> | threadreply <text_file> <turn_file> | spec <spec_file> | pictures <spec_file> | remaining <list_json> \
       <waiting_json> <turn_file> | segments <page> | segment <text>... | judge <page> <candidates_file>"
    ),
  }
}

fn judge(page: &str, candidates_file: &str) -> anyhow::Result<()> {
  let host = charliebot_cli::host::compose()?;
  let page_text = std::fs::read_to_string(page)?;
  let file_name = Path::new(page).file_name().and_then(|name| name.to_str()).unwrap_or_default();
  let opening = cold_read_opening::page_opening(&page_text, file_name)?;
  let visible = cold_read::visible_text(opening)?;
  let vocabulary = reader_vocabulary::load(
    &host.repo_root,
    host.cfg.ui.user_name.as_deref(),
    &host.cfg.ui.known_terms,
  )?;
  let candidates: Vec<String> = std::fs::read_to_string(candidates_file)?
    .lines()
    .filter(|line| !line.is_empty())
    .map(str::to_string)
    .collect();
  let (system, questions) = cold_read::row(cold_read::OPENING)
    .expect("the opening row is registered")
    .prompt_pair(&host.repo_root)?;
  let prompt =
    cold_read_opening::judge_input(&visible, &vocabulary.opening_block, &candidates, &questions);
  let runtime = Builder::new_current_thread().enable_all().build()?;
  let started = Instant::now();
  let probe =
    runtime.block_on(cold_read::run_probe(&host, CallClass::ColdRead, &prompt, &system))?;
  let secs = started.elapsed().as_secs_f64();
  let verdict = probe
    .answer
    .as_deref()
    .map(|answer| cold_read_opening_terms::failed_terms(answer, &candidates));
  let (failed, error) = match verdict {
    Some(Ok(failed)) => (Some(failed), None),
    Some(Err(error)) => (None, Some(format!("{error:#}"))),
    None => (None, None),
  };
  println!(
    "{}",
    json!({
      "secs": secs,
      "backend": probe.backend_id,
      "answer": probe.answer,
      "failed": failed,
      "error": error,
      "attempts": probe.attempts,
    })
  );
  Ok(())
}

fn check(page: &str, session_dir: &str, label: &str) -> anyhow::Result<()> {
  let host = charliebot_cli::host::compose()?;
  let page_text = std::fs::read_to_string(page)?;
  let file_name = Path::new(page).file_name().and_then(|name| name.to_str()).unwrap_or_default();
  let started = Instant::now();
  let outcome = cold_read_opening::page_opening(&page_text, file_name)
    .and_then(|opening| cold_read_opening::trace_opening(&host, opening, Path::new(session_dir)));
  let secs = started.elapsed().as_secs_f64();
  let line = match outcome {
    Ok(trace) => json!({
      "label": label,
      "secs": secs,
      "failed": trace.failed,
      "findings": trace.findings,
      "candidates": trace.candidates,
      "judge_input": trace.judge_input,
      "judge_reads": trace.judge_reads,
      "judge_replies": trace.judge_replies,
      "judge_votes": trace.judge_votes.iter().map(|vote| json!({
        "term": vote.term,
        "votes": vote.verdicts.iter().map(|verdict| verdict.word()).collect::<Vec<_>>(),
        "majority": vote.majority.word(),
      })).collect::<Vec<_>>(),
      "calls": trace.calls.iter().map(|call| json!({
        "name": call.name, "secs": call.secs, "backend": call.backend,
        "failed_members": call.attempts.len(), "attempts": call.attempts,
      })).collect::<Vec<_>>(),
      "error": null,
    }),
    Err(error) => json!({"label": label, "secs": secs, "error": format!("{error:#}")}),
  };
  println!("{line}");
  Ok(())
}

fn code(page: &str, session_dir: &str) -> anyhow::Result<()> {
  let host = charliebot_cli::host::compose()?;
  let page_text = std::fs::read_to_string(page)?;
  let file_name = Path::new(page).file_name().and_then(|name| name.to_str()).unwrap_or_default();
  let opening = cold_read_opening::page_opening(&page_text, file_name)?;
  let VisibleText { text: visible, code_spans } = cold_read::visible_page(opening)?;
  let vocabulary = reader_vocabulary::load(
    &host.repo_root,
    host.cfg.ui.user_name.as_deref(),
    &host.cfg.ui.known_terms,
  )?;
  let mut session_dirs = vec![PathBuf::from(session_dir)];
  session_dirs
    .extend(cold_read_opening_terms::linked_session_dirs(opening, &host.cfg.sessions_dir())?);
  let segments = cold_read_opening_terms::quoted_segments(&visible)?;
  let user_texts = cold_read_opening_terms::user_texts(&session_dirs, &segments, || Ok(()))?;
  let marked = cold_read_coined::marked_terms(opening)?;
  let fork_labels = cold_read_opening_terms::fork_labels(opening)?;
  let selection = cold_read_opening_terms::select(
    &visible,
    &code_spans,
    &vocabulary,
    &marked,
    &user_texts,
    &fork_labels,
  )?;
  let findings: Vec<&str> = selection.findings.iter().map(|term| term.text.as_str()).collect();
  println!("{}", json!({"findings": findings, "candidates": selection.candidate_texts()}));
  Ok(())
}

fn hits(page: &str) -> anyhow::Result<()> {
  let host = charliebot_cli::host::compose()?;
  let page_text = std::fs::read_to_string(page)?;
  let file_name = Path::new(page).file_name().and_then(|name| name.to_str()).unwrap_or_default();
  let visible = cold_read::visible_text(cold_read_opening::page_opening(&page_text, file_name)?)?;
  let vocabulary = reader_vocabulary::load(
    &host.repo_root,
    host.cfg.ui.user_name.as_deref(),
    &host.cfg.ui.known_terms,
  )?;
  for hit in cold_read_opening_terms::agent_work_hits(&visible, &vocabulary)? {
    println!("{}", json!({"term": hit.term, "text": hit.text, "start": hit.start}));
  }
  Ok(())
}

fn logread(session_dir: &str, segments_file: &str) -> anyhow::Result<()> {
  let segments: Vec<String> = std::fs::read_to_string(segments_file)?
    .lines()
    .filter(|line| !line.is_empty())
    .map(str::to_string)
    .collect();
  let started = Instant::now();
  let user_texts =
    cold_read_opening_terms::user_texts(&[PathBuf::from(session_dir)], &segments, || Ok(()))?;
  let secs = started.elapsed().as_secs_f64();
  println!("{}", json!({"segments": segments.len(), "user_texts": user_texts.len(), "secs": secs}));
  Ok(())
}

fn raw(prompt_file: &str) -> anyhow::Result<()> {
  let host = charliebot_cli::host::compose()?;
  let prompt = std::fs::read_to_string(prompt_file)?;
  let system = "You are a careful reader. Answer from the prompt alone.";
  let runtime = Builder::new_current_thread().enable_all().build()?;
  let probe = runtime.block_on(cold_read::run_probe(&host, CallClass::Probe, &prompt, system))?;
  println!(
    "{}",
    json!({"answer": probe.answer, "backend": probe.backend_id, "attempts": probe.attempts})
  );
  Ok(())
}

fn read_json(path: &str) -> anyhow::Result<Value> {
  Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?)
}

/// One light probe of a row's production input, printed as one JSON line with the row's verdict: the production parse
/// of the answer, or `null` for a row whose answer has none.
fn row_probe(
  host: &CliHost,
  call_class: CallClass,
  row: &str,
  prompt: &str,
  system: &str,
  verdict: impl Fn(&str) -> Value,
) -> anyhow::Result<()> {
  let runtime = Builder::new_current_thread().enable_all().build()?;
  let started = Instant::now();
  let probe = runtime.block_on(cold_read::run_probe(host, call_class, prompt, system))?;
  let secs = started.elapsed().as_secs_f64();
  let verdict = probe.answer.as_deref().map(&verdict);
  // The prompt's size and both ends let a run show whether the input it was given carried the text it should have.
  let head: String = prompt.chars().take(60).collect();
  let tail: String =
    prompt.chars().rev().take(60).collect::<Vec<char>>().into_iter().rev().collect();
  println!(
    "{}",
    json!({"row": row, "secs": secs, "answer": probe.answer, "verdict": verdict, "backend": probe.backend_id, "attempts": probe.attempts,
           "prompt_bytes": prompt.len(), "prompt_head": head, "prompt_tail": tail})
  );
  Ok(())
}

/// The reply check's input and verdict: its READER VOCABULARY, TURN RECORD, USER MESSAGE and SESSION GOAL blocks, and the
/// findings of its questions. A `-` for the message or the Goal file leaves that block out, as a turn without one does.
fn reply(
  text_file: &str,
  turn_file: &str,
  message_file: &str,
  goal_file: &str,
) -> anyhow::Result<()> {
  let host = charliebot_cli::host::compose()?;
  let row = cold_read::row(cold_read::REPLY).expect("the reply row is registered");
  let (system, questions) = row.prompt_pair(&host.repo_root)?;
  let text = std::fs::read_to_string(text_file)?;
  let turn_text = std::fs::read_to_string(turn_file)?;
  let user_message = optional_file(message_file)?;
  let goal = optional_file(goal_file)?;
  let asks_answer = user_message.is_some() || goal.is_some();
  let has_goal = goal.is_some();
  let (answer_question, undo_question, ownwork_question) =
    cold_read::load_reply_tail_questions(&host.repo_root)?;
  let questions = cold_read::reply_probe_questions(
    &questions,
    &answer_question,
    &undo_question,
    &ownwork_question,
    asks_answer,
    has_goal,
  );
  let numbers = cold_read::reply_probe_numbers(asks_answer, has_goal);
  let vocabulary = reader_vocabulary::load(
    &host.repo_root,
    host.cfg.ui.user_name.as_deref(),
    &host.cfg.ui.known_terms,
  )?;
  let rule = cold_read_shorthand::text_rule(&host, &text)?;
  let boundaries = cold_read_boundaries::action_boundaries_block(&host.repo_root)?;
  let turn = ReplyTurn {
    turn_text: &turn_text,
    recent_replies: &[],
    current_now: None,
    user_message: user_message.as_deref(),
    goal: goal.as_deref(),
    unread_sources: &[],
  };
  let prompt =
    cold_read::reply_probe_input(&text, &vocabulary.block, &rule, &boundaries, turn, &questions)?;
  row_probe(&host, CallClass::ColdRead, cold_read::REPLY, &prompt, &system, |answer| {
    parse_verdict(
      cold_read_answer::parse_numbered_readings(answer, &numbers)
        .and_then(|readings| cold_read_answer::findings_of(&readings, answer)),
    )
  })
}

/// The text of the file that `path` names, or `None` for `-`.
fn optional_file(path: &str) -> anyhow::Result<Option<String>> {
  if path == "-" { Ok(None) } else { Ok(Some(std::fs::read_to_string(path)?)) }
}

/// The Now check's input and verdict: the Now text alone, and the readings of its questions.
fn now(text_file: &str) -> anyhow::Result<()> {
  let host = charliebot_cli::host::compose()?;
  let row = cold_read::row(cold_read::NOW).expect("the Now row is registered");
  let (system, questions) = row.prompt_pair(&host.repo_root)?;
  let text = std::fs::read_to_string(text_file)?;
  let rule = cold_read_shorthand::text_rule(&host, &text)?;
  let vocabulary = reader_vocabulary::probe_block(&host.repo_root, &host.cfg.ui)?;
  let prompt = cold_read::text_probe_input(&text, &vocabulary, &rule, &questions)?;
  row_probe(&host, CallClass::Probe, cold_read::NOW, &prompt, &system, |answer| {
    parse_verdict(cold_read_answer::parse_questions(answer, cold_read::NOW_QUESTION_COUNT))
  })
}

/// The ask check's input and verdict: the item, its linked page when one is given, the ACTION BOUNDARIES block, and the
/// `KIND:` line that the check requires.
fn ask(item_file: &str, linked_page: &str) -> anyhow::Result<()> {
  let host = charliebot_cli::host::compose()?;
  let row = cold_read::row(cold_read::ASK).expect("the ask row is registered");
  let (system, questions) = row.prompt_pair(&host.repo_root)?;
  let item = read_json(item_file)?;
  let linked = if linked_page == "-" { None } else { Some(std::fs::read_to_string(linked_page)?) };
  let boundaries = cold_read_boundaries::action_boundaries_block(&host.repo_root)?;
  let rule = cold_read_shorthand::item_rule(&host, &item)?;
  let vocabulary = reader_vocabulary::probe_block(&host.repo_root, &host.cfg.ui)?;
  let prompt = cold_read::ask_probe_input(
    &item,
    linked.as_deref(),
    &vocabulary,
    &rule,
    &boundaries,
    &questions,
  )?;
  row_probe(&host, CallClass::ColdRead, cold_read::ASK, &prompt, &system, |answer| {
    json!(
      answer.lines().map(str::trim).filter(|line| line.starts_with("KIND:")).collect::<Vec<_>>()
    )
  })
}

/// The settle check's input and verdict: the kept items as JSON and the turn's record, and the decision word of each
/// numbered item.
fn settle(items_file: &str, turn_file: &str) -> anyhow::Result<()> {
  let host = charliebot_cli::host::compose()?;
  let row = cold_read::row(cold_read::SETTLE).expect("the settle row is registered");
  let (system, questions) = row.prompt_pair(&host.repo_root)?;
  let items = read_json(items_file)?;
  let turn = std::fs::read_to_string(turn_file)?;
  let prompt = cold_read::settle_probe_input(&items, &turn, &questions);
  row_probe(&host, CallClass::ColdRead, cold_read::SETTLE, &prompt, &system, |answer| {
    let words: Vec<String> = answer
      .lines()
      .filter_map(|line| {
        let rest = line.trim().trim_start_matches(|c: char| c.is_ascii_digit());
        let word = rest
          .trim_start_matches(['.', ')', ':'])
          .trim_start()
          .split(|c: char| !c.is_alphabetic())
          .next()?;
        let lower = word.to_ascii_lowercase();
        matches!(lower.as_str(), "settled" | "changed" | "open").then_some(lower)
      })
      .collect();
    json!(words)
  })
}

/// The turn record of a session's live log: the events after its last `master_done`, through `turn_text`.
fn turn(session_dir: &str) -> anyhow::Result<()> {
  let log =
    std::fs::read_to_string(charliebot_store::layout::chat_events_path(Path::new(session_dir)))?;
  let events: Vec<Value> = log
    .lines()
    .filter(|line| !line.trim().is_empty())
    .map(serde_json::from_str)
    .collect::<Result<_, _>>()?;
  let start = events
    .iter()
    .rposition(|event| event["type"] == charliebot_core::event_types::MASTER_DONE)
    .map_or(0, |index| index + 1);
  print!("{}", charliebot_tasks::session_turn::turn_text(&events[start..]));
  Ok(())
}

/// The turn record the thread reply's cold read receives: the events of `events_file`, the ones after its last
/// `master_done`, through `thread_reply_turn_text`.
fn thread_turn(events_file: &str) -> anyhow::Result<()> {
  let log = std::fs::read_to_string(events_file)?;
  let events: Vec<Value> = log
    .lines()
    .filter(|line| !line.trim().is_empty())
    .map(serde_json::from_str)
    .collect::<Result<_, _>>()?;
  let start = events
    .iter()
    .rposition(|event| event["type"] == charliebot_core::event_types::MASTER_DONE)
    .map_or(0, |index| index + 1);
  print!("{}", charliebot_tasks::session_turn::thread_reply_turn_text(&events[start..]));
  Ok(())
}

/// The thread reply check's read: the reply text and the turn record the check rendered, through `read_probe` on the
/// cold-read call class with the row's questions as its parse. Prints the answer, the backend, the failed attempts and
/// the parsed findings, or the error that ended the read.
fn thread_reply(text_file: &str, turn_file: &str) -> anyhow::Result<()> {
  let host = charliebot_cli::host::compose()?;
  let row = cold_read::row(cold_read::THREAD_REPLY).expect("the thread reply row is registered");
  let (system, questions) = row.prompt_pair(&host.repo_root)?;
  let text = std::fs::read_to_string(text_file)?;
  let turn_text = std::fs::read_to_string(turn_file)?;
  let prompt = cold_read::thread_reply_probe_input(&text, &turn_text, &questions);
  let started = Instant::now();
  let read = cold_read_probe::read_probe(&host, CallClass::ColdRead, &prompt, &system, |answer| {
    cold_read_answer::parse_questions(answer, 2).map(|_| ())
  });
  let secs = started.elapsed().as_secs_f64();
  let line = match read {
    Ok(probe) => json!({
      "secs": secs,
      "answer": probe.answer,
      "backend": probe.backend_id,
      "attempts": probe.attempts,
      "verdict": probe
        .answer
        .as_deref()
        .map(|answer| parse_verdict(cold_read_answer::parse_questions(answer, 2))),
    }),
    Err(error) => json!({"secs": secs, "error": format!("{error:#}")}),
  };
  println!("{line}");
  Ok(())
}

/// Check the section and its sources, then read for uncovered conditions and pictures the worker must inspect.
/// This simulates dispatch without `--needs-images` and records no round.
fn spec(spec_file: &str) -> anyhow::Result<()> {
  let host = charliebot_cli::host::compose()?;
  let task_spec = std::fs::read_to_string(spec_file)?;
  let section = charliebot_cli::commands::delegate_test_conditions::check_section(
    &task_spec,
    TaskType::ScriptRun,
    Some(host.repo_root.path()),
    &host.cfg.charliebot_home,
  );
  if let Err(refusal) = section {
    println!("{}", json!({"code": refusal.code, "refused": refusal.body}));
    return Ok(());
  }
  read(&host, spec_file, Questions::ConditionsAndPictures { flag_pictures: true })
}

/// One dispatch read of a spec file, timed.
fn read(host: &CliHost, spec_file: &str, asked: Questions) -> anyhow::Result<()> {
  let task_spec = std::fs::read_to_string(spec_file)?;
  let started = Instant::now();
  match charliebot_tasks::task_conditions_check::read_spec(host, &task_spec, asked) {
    Ok(reading) => println!(
      "{}",
      json!({
        "secs": started.elapsed().as_secs_f64(),
        "backend": reading.backend,
        "answer": reading.answer,
        "findings": reading.findings,
      })
    ),
    Err(reason) => {
      println!("{}", json!({"secs": started.elapsed().as_secs_f64(), "error": reason}))
    }
  }
  Ok(())
}

/// The Remaining check's input and verdict: the list, the Waiting on you items and the turn's record, and the first word
/// of the answer, which is yes or no.
fn remaining(list_file: &str, waiting_file: &str, turn_file: &str) -> anyhow::Result<()> {
  let host = charliebot_cli::host::compose()?;
  let row = cold_read::row(cold_read::REMAINING).expect("the remaining row is registered");
  let (system, questions) = row.prompt_pair(&host.repo_root)?;
  let list = read_json(list_file)?;
  let waiting = read_json(waiting_file)?;
  let turn = std::fs::read_to_string(turn_file)?;
  let prompt = cold_read::remaining_probe_input(&list, None, &waiting, &turn, &questions, None);
  row_probe(&host, CallClass::Probe, cold_read::REMAINING, &prompt, &system, |answer| {
    json!(
      answer
        .split(|c: char| !c.is_alphabetic())
        .find(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
    )
  })
}

/// The verdict of a production parse: its readings, or the parse's error.
fn parse_verdict(parsed: anyhow::Result<Vec<Vec<String>>>) -> Value {
  match parsed {
    Ok(questions) => json!(questions),
    Err(error) => json!({"error": format!("{error:#}")}),
  }
}

/// The segments of each text, joined by ` | `, so a term's whole-segment hits can be read off.
fn segment(texts: &[String]) -> anyhow::Result<()> {
  for text in texts {
    println!("{}", cold_read_segment::segments(text).join(" | "));
  }
  Ok(())
}

fn segments(page: &str) -> anyhow::Result<()> {
  let page_text = std::fs::read_to_string(page)?;
  let file_name = Path::new(page).file_name().and_then(|name| name.to_str()).unwrap_or_default();
  let visible = cold_read::visible_text(cold_read_opening::page_opening(&page_text, file_name)?)?;
  for segment in cold_read_opening_terms::quoted_segments(&visible)? {
    println!("{segment}");
  }
  Ok(())
}
