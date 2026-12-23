//! The probe inputs of the cold reads: the reply turn's blocks and tail questions, the draft input, and the settle
//! and Remaining inputs. `cold_read` re-exports them, so callers keep the `cold_read::` paths.

use charliebot_core::RepoRoot;
use charliebot_core::text_repr;
use serde_json::Value;

use crate::cold_read::prompt_path;
use crate::cold_read_checks::TURN_RECORD_HEADER;
use crate::cold_read_format::ITEM_JSON;
use crate::cold_read_links::Links;
use crate::spawner_prompt;
use crate::waiting_block;

/// The header of the USER MESSAGE block: the user message that woke the turn.
pub const USER_MESSAGE_HEADER: &str = "USER MESSAGE";
/// The header of the SESSION GOAL block: the session's own Goal.
pub const SESSION_GOAL_HEADER: &str = "SESSION GOAL";
/// The header of the RECENT WEB REPLIES block: the session's latest web replies, oldest first, each numbered.
pub const RECENT_WEB_REPLIES_HEADER: &str = "RECENT WEB REPLIES";
/// The header of the CURRENT NOW block: the session's stored Now.
pub const CURRENT_NOW_HEADER: &str = "CURRENT NOW";
/// The header of the RELEVANT UNREAD SOURCES block: the sources the turn matches that the session has not read.
pub const UNREAD_SOURCES_HEADER: &str = "RELEVANT UNREAD SOURCES";
/// The section of `prompts/cold_read.md` that holds the answer question of the web-reply prompt.
pub const REPLY_ANSWER_QUESTION_SECTION: &str = "reply_answer_question";
/// The section of `prompts/cold_read.md` that holds the undo question of the web-reply prompt.
pub const REPLY_UNDO_QUESTION_SECTION: &str = "reply_undo_question";
/// The section of `prompts/cold_read.md` that holds the own-work question of the web-reply prompt.
pub const REPLY_OWNWORK_QUESTION_SECTION: &str = "reply_ownwork_question";
/// The number of the web-reply question that asks whether the reply answers the user message or the Goal.
pub const REPLY_ANSWER_QUESTION_NUMBER: usize = 11;
/// The number of the web-reply question that asks whether the reply offers an undo or invites an objection; every
/// reply is asked it.
pub const REPLY_UNDO_QUESTION_NUMBER: usize = 12;
/// The number of the web-reply question that asks whether the reply announces hands-on work the session itself
/// starts; only a session with a Goal is asked it.
pub const REPLY_OWNWORK_QUESTION_NUMBER: usize = 13;

/// The whole input for a cold read of a draft card: the draft text, the READER VOCABULARY block, the SHORTHAND RULE
/// block, then the questions.
pub fn draft_probe_input(
  text: &str,
  vocabulary_block: &str,
  rule: &str,
  questions: &str,
) -> String {
  format!("{text}\n\n{vocabulary_block}\n\n{rule}\n\n{questions}")
}

/// The turn that a web reply's probe reads: the TURN RECORD block, the RECENT WEB REPLIES block when `recent_replies` is
/// non-empty, the CURRENT NOW block when `current_now` is given, the USER MESSAGE and SESSION GOAL blocks when given, and
/// the RELEVANT UNREAD SOURCES block when `unread_sources` is non-empty.
#[derive(Clone, Copy)]
pub struct ReplyTurn<'a> {
  pub turn_text: &'a str,
  pub recent_replies: &'a [String],
  pub current_now: Option<&'a str>,
  pub user_message: Option<&'a str>,
  pub goal: Option<&'a str>,
  pub unread_sources: &'a [String],
}

/// The whole input for a cold read of a web reply: the reply text with its link addresses hidden (`cold_read_links`), the
/// LINK TARGETS block when it has a link, the READER VOCABULARY block, the SHORTHAND RULE block,
/// the ACTION BOUNDARIES block, the TURN RECORD block, the RECENT WEB REPLIES and CURRENT NOW blocks when the turn has
/// them, the USER MESSAGE and SESSION GOAL blocks when given, the RELEVANT UNREAD SOURCES block when the turn has any,
/// then the questions.
pub fn reply_probe_input(
  text: &str,
  vocabulary_block: &str,
  rule: &str,
  boundaries: &str,
  turn: ReplyTurn,
  questions: &str,
) -> anyhow::Result<String> {
  let mut links = Links::default();
  let mut blocks = vec![links.hide(text)?];
  blocks.extend(links.block());
  blocks.extend([
    vocabulary_block.to_string(),
    rule.to_string(),
    boundaries.to_string(),
    format!("{TURN_RECORD_HEADER}\n{}", turn.turn_text),
  ]);
  if !turn.recent_replies.is_empty() {
    let lines: Vec<String> = turn
      .recent_replies
      .iter()
      .enumerate()
      .map(|(index, reply)| format!("{}. {reply}", index + 1))
      .collect();
    blocks.push(format!("{RECENT_WEB_REPLIES_HEADER}\n{}", lines.join("\n")));
  }
  blocks.extend(turn.current_now.map(|now| format!("{CURRENT_NOW_HEADER}\n{now}")));
  blocks.extend(turn.user_message.map(|message| format!("{USER_MESSAGE_HEADER}\n{message}")));
  blocks.extend(turn.goal.map(|goal| format!("{SESSION_GOAL_HEADER}\n{goal}")));
  if !turn.unread_sources.is_empty() {
    let lines: Vec<String> =
      turn.unread_sources.iter().map(|source| format!("- {source}")).collect();
    blocks.push(format!("{UNREAD_SOURCES_HEADER}\n{}", lines.join("\n")));
  }
  blocks.push(questions.to_string());
  Ok(blocks.join("\n\n"))
}

/// The numbers of the questions a reply probe asks, in order: questions (1) to (10), question (11) when `asks_answer`
/// holds, question (12), then question (13) when the session has a Goal (`has_goal`).
pub fn reply_probe_numbers(asks_answer: bool, has_goal: bool) -> Vec<usize> {
  let answer = asks_answer.then_some(REPLY_ANSWER_QUESTION_NUMBER);
  let ownwork = has_goal.then_some(REPLY_OWNWORK_QUESTION_NUMBER);
  (1..REPLY_ANSWER_QUESTION_NUMBER)
    .chain(answer)
    .chain([REPLY_UNDO_QUESTION_NUMBER])
    .chain(ownwork)
    .collect()
}

/// The questions of a reply probe: the numbered questions of the reply prompt, then the answer question (question 11)
/// when `asks_answer` holds, the undo question (question 12), then the own-work question (question 13) when the
/// session has a Goal (`has_goal`).
pub fn reply_probe_questions(
  questions: &str,
  answer_question: &str,
  undo_question: &str,
  ownwork_question: &str,
  asks_answer: bool,
  has_goal: bool,
) -> String {
  let answer = if asks_answer { format!("\n{answer_question}") } else { String::new() };
  let ownwork = if has_goal { format!("\n{ownwork_question}") } else { String::new() };
  format!("{questions}{answer}\n{undo_question}{ownwork}")
}

/// The answer question (11), the undo question (12) and the own-work question (13) of the web-reply prompt, read
/// fresh from `prompts/cold_read.md`.
pub fn load_reply_tail_questions(repo: &RepoRoot) -> anyhow::Result<(String, String, String)> {
  let sections = spawner_prompt::load_marker_sections(
    repo,
    &prompt_path(),
    &[REPLY_ANSWER_QUESTION_SECTION, REPLY_UNDO_QUESTION_SECTION, REPLY_OWNWORK_QUESTION_SECTION],
    "cold-read",
  )?;
  Ok((
    sections[REPLY_ANSWER_QUESTION_SECTION].trim_end_matches('\n').to_string(),
    sections[REPLY_UNDO_QUESTION_SECTION].trim_end_matches('\n').to_string(),
    sections[REPLY_OWNWORK_QUESTION_SECTION].trim_end_matches('\n').to_string(),
  ))
}

/// The settle probe's whole input: the kept items as JSON, then the turn's record, then the questions
/// (`settle_probe_input`), joined by blank lines.
pub fn settle_probe_input(items: &Value, turn_text: &str, questions: &str) -> String {
  format!("{}\n\n{turn_text}\n\n{questions}", text_repr::json_dumps(items, &ITEM_JSON))
}

/// The Remaining probe's whole input: the prospective list as JSON, the previous list when this set replaced it, the
/// Waiting on you items and the SESSION GOAL when the session has one, then the turn's record, then the questions,
/// joined by blank lines.
pub fn remaining_probe_input(
  remaining: &Value,
  previous: Option<&Value>,
  waiting: &Value,
  turn_text: &str,
  questions: &str,
  goal: Option<&str>,
) -> String {
  format!("{}\n\n{turn_text}\n\n{questions}", remaining_lists(remaining, previous, waiting, goal))
}

/// The Remaining lists one probe input reads: the prospective list as JSON, the last item's line (`none` for an empty
/// list), the previous list when this set replaced it, then the Waiting on you block (`waiting_block::render`) and the
/// SESSION GOAL block when the session has a Goal.
fn remaining_lists(
  remaining: &Value,
  previous: Option<&Value>,
  waiting: &Value,
  goal: Option<&str>,
) -> String {
  let last = match remaining.as_array().and_then(|items| items.last()) {
    Some(item) => text_repr::json_dumps(item, &ITEM_JSON),
    None => "none".to_string(),
  };
  let previous = match previous {
    Some(previous) => {
      format!("\nPrevious remaining: {}", text_repr::json_dumps(previous, &ITEM_JSON))
    }
    None => String::new(),
  };
  let list = text_repr::json_dumps(remaining, &ITEM_JSON);
  let goal = goal.map(|goal| format!("\n\n{SESSION_GOAL_HEADER}\n{goal}")).unwrap_or_default();
  format!("{list}\nLast remaining item: {last}{previous}\n{}{goal}", waiting_block::render(waiting))
}

/// The settle probe's whole input with the Remaining cold read appended, so the turn's one settle probe also asks
/// the Remaining question. `settle_probe_input` alone stays the input while `remaining` needs no read.
#[allow(clippy::too_many_arguments)]
pub fn settle_probe_input_with_remaining(
  items: &Value,
  turn_text: &str,
  remaining: &Value,
  previous: Option<&Value>,
  waiting: &Value,
  questions: &str,
  remaining_questions: &str,
  goal: Option<&str>,
) -> String {
  format!(
    "{}\n\n{}\n\n{remaining_questions}",
    settle_probe_input(items, turn_text, questions),
    remaining_lists(remaining, previous, waiting, goal)
  )
}
