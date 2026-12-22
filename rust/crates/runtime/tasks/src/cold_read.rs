//! The cold-read run's shared contract: the prompt texts, the probe input, and the report body.
//!
//! `prompts/cold_read.md` is the only home of the cold-reader instructions and questions. The artifact check
//! and the cold-read child session both build from here, so the foreground output and the completion report carry the
//! same lines.

use charliebot_core::RepoRoot;
use charliebot_core::event_types;
use charliebot_core::text_repr;
use charliebot_html::{BLOCK_TAGS, EventKind, folds_at_open, parse_with};
use serde_json::Value;

use crate::cold_read_format::ITEM_JSON;
use crate::cold_read_lines::join_lines;
use crate::cold_read_links::Links;
pub use crate::cold_read_probe::{COLD_READ_TOTAL_TIMEOUT, LightProbe, PROBE_TIMEOUT, run_probe, run_probe_within};
use crate::cold_read_reread;
use crate::cold_read_trim::sanitize_page_source;
use crate::spawner_prompt;
use crate::waiting_block;

/// The cold-reader template under `prompts/`.
pub const PROMPT_FILENAME: &str = "cold_read.md";

/// The path of the cold-read prompt document under the checkout.
fn prompt_path() -> String {
  format!("prompts/{PROMPT_FILENAME}")
}

const SYSTEM_SECTION: &str = "system_prompt";
const QUESTIONS_SECTION: &str = "questions";
const ASK_SYSTEM_SECTION: &str = "ask_system_prompt";
const ASK_QUESTIONS_SECTION: &str = "ask_questions";
const ASK_OPTIONAL_SYSTEM_SECTION: &str = "ask_optional_system_prompt";
const ASK_OPTIONAL_QUESTIONS_SECTION: &str = "ask_optional";
/// The reply prompt pair under `prompts/cold_read.md`; a draft's cold read reads its system prompt and questions too.
pub const REPLY_SYSTEM_SECTION: &str = "reply_system_prompt";
pub const REPLY_QUESTIONS_SECTION: &str = "reply_questions";
/// The thread-reply prompt pair under `prompts/cold_read.md`.
pub const THREAD_REPLY_SYSTEM_SECTION: &str = "thread_reply_system_prompt";
pub const THREAD_REPLY_QUESTIONS_SECTION: &str = "thread_reply_questions";
/// The Now-status prompt pair under `prompts/cold_read.md`.
pub const NOW_SYSTEM_SECTION: &str = "now_system_prompt";
pub const NOW_QUESTIONS_SECTION: &str = "now_questions";
/// The settle prompt pair under `prompts/cold_read.md`.
pub const SETTLE_SYSTEM_SECTION: &str = "settle_system_prompt";
pub const SETTLE_QUESTIONS_SECTION: &str = "settle_questions";
/// The Remaining prompt pair under `prompts/cold_read.md`.
pub const REMAINING_SYSTEM_SECTION: &str = "remaining_system_prompt";
pub const REMAINING_QUESTIONS_SECTION: &str = "remaining_questions";
/// The task-conditions prompt pair under `prompts/cold_read.md`.
pub const TASK_CONDITIONS_SYSTEM_SECTION: &str = "task_conditions_system_prompt";
pub const TASK_CONDITIONS_QUESTIONS_SECTION: &str = "task_conditions_questions";
/// The opening check's judge prompt pair under `prompts/cold_read.md`: the registry row's pair.
const OPENING_SYSTEM_SECTION: &str = "opening_judge_system_prompt";
const OPENING_QUESTIONS_SECTION: &str = "opening_judge_questions";
/// The question counts of the Now-status and web-reply prompt pairs.
pub const NOW_QUESTION_COUNT: usize = 4;
/// The most questions the web-reply prompt numbers. Its eleventh question is asked only when the turn has a user message
/// or a Goal to answer, so a probe of a turn with neither reads ten and the twelfth.
pub const REPLY_QUESTION_COUNT: usize = 12;
/// The number of the web-reply question that asks whether the reply answers the user message or the Goal.
pub const REPLY_ANSWER_QUESTION_NUMBER: usize = 11;
/// The number of the web-reply question that asks whether the reply offers an undo or invites an objection; every
/// reply is asked it.
pub const REPLY_UNDO_QUESTION_NUMBER: usize = 12;

/// The name of each registered cold read. A `cold_read_check` event carries its check's name.
pub const PAGE: &str = "page";
pub const REPLY: &str = "reply";
/// A thread reply's cold read against the current turn record.
pub const THREAD_REPLY: &str = event_types::THREAD_REPLY_CHECK;
pub const ASK: &str = "ask";
pub const ASK_OPTIONAL: &str = "ask_optional";
/// Advisory: the answers of `settle` and `remaining` are recorded as the probe returns them, outside the reread path.
pub const SETTLE: &str = "settle";
/// Advisory, as `settle` is.
pub const REMAINING: &str = "remaining";
/// The cold read of a draft card before it registers: it reads the reply questions that `cold_read_draft` names.
pub const DRAFT: &str = "draft";
pub const NOW: &str = "now";
pub const OPENING: &str = "opening";
/// The read of a task spec before it dispatches: the test conditions that the spec states outside its
/// `## Test Conditions` section.
pub const TASK_CONDITIONS: &str = "task_conditions";

/// What a caller does with a cold read's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusalRule {
  /// The answer is recorded for the page gate, which holds a share once a single read lists a code.
  RecordForGate,
  /// Findings hold the first and the second submission. The third submission posts with its findings recorded, and the
  /// round limit lives in the web reply's `reply_rounds` and in a draft card's `draft_rounds`.
  HoldOnFindings,
  /// The answer is recorded and the command refuses to store until the record exists.
  RequireRecord,
  /// The answer is recorded for each kept item and the store is refused until a record follows the turn's last input.
  RequireRecordSinceInput,
  /// Findings refuse the command; nothing is recorded.
  RefuseOnFindings,
  /// The ownership findings hold the submitted list for two reads per list content. The third submission of that
  /// content stores it with the findings of its reads recorded.
  HoldPerListRound,
}

/// One row of the cold-read registry: the check's name, its prompt pair under `prompts/cold_read.md`, and what a
/// caller does with its answer.
pub struct ColdReadRow {
  pub name: &'static str,
  pub system_section: &'static str,
  pub questions_section: &'static str,
  pub refusal: RefusalRule,
}

/// The registry: every command-side cold read that has its own prompt sections, one row each. The draft card's read
/// reads the reply questions, so it is named by `DRAFT` and has no row here.
pub const REGISTRY: [ColdReadRow; 10] = [
  ColdReadRow {
    name: PAGE,
    system_section: SYSTEM_SECTION,
    questions_section: QUESTIONS_SECTION,
    refusal: RefusalRule::RecordForGate,
  },
  ColdReadRow {
    name: REPLY,
    system_section: REPLY_SYSTEM_SECTION,
    questions_section: REPLY_QUESTIONS_SECTION,
    refusal: RefusalRule::HoldOnFindings,
  },
  ColdReadRow {
    name: THREAD_REPLY,
    system_section: THREAD_REPLY_SYSTEM_SECTION,
    questions_section: THREAD_REPLY_QUESTIONS_SECTION,
    refusal: RefusalRule::HoldOnFindings,
  },
  ColdReadRow {
    name: ASK,
    system_section: ASK_SYSTEM_SECTION,
    questions_section: ASK_QUESTIONS_SECTION,
    refusal: RefusalRule::RequireRecord,
  },
  ColdReadRow {
    name: ASK_OPTIONAL,
    system_section: ASK_OPTIONAL_SYSTEM_SECTION,
    questions_section: ASK_OPTIONAL_QUESTIONS_SECTION,
    refusal: RefusalRule::RefuseOnFindings,
  },
  ColdReadRow {
    name: SETTLE,
    system_section: SETTLE_SYSTEM_SECTION,
    questions_section: SETTLE_QUESTIONS_SECTION,
    refusal: RefusalRule::RequireRecordSinceInput,
  },
  ColdReadRow {
    name: REMAINING,
    system_section: REMAINING_SYSTEM_SECTION,
    questions_section: REMAINING_QUESTIONS_SECTION,
    refusal: RefusalRule::HoldPerListRound,
  },
  ColdReadRow {
    name: NOW,
    system_section: NOW_SYSTEM_SECTION,
    questions_section: NOW_QUESTIONS_SECTION,
    refusal: RefusalRule::RefuseOnFindings,
  },
  ColdReadRow {
    name: OPENING,
    system_section: OPENING_SYSTEM_SECTION,
    questions_section: OPENING_QUESTIONS_SECTION,
    refusal: RefusalRule::RefuseOnFindings,
  },
  ColdReadRow {
    name: TASK_CONDITIONS,
    system_section: TASK_CONDITIONS_SYSTEM_SECTION,
    questions_section: TASK_CONDITIONS_QUESTIONS_SECTION,
    refusal: RefusalRule::HoldOnFindings,
  },
];

/// The registry row named `name`, or `None` for a name no row carries.
pub fn row(name: &str) -> Option<&'static ColdReadRow> {
  REGISTRY.iter().find(|row| row.name == name)
}

impl ColdReadRow {
  /// The system prompt and questions of this row, read fresh from `prompts/cold_read.md`.
  pub fn prompt_pair(&self, repo: &RepoRoot) -> anyhow::Result<(String, String)> {
    load_prompt_pair(repo, self.system_section, self.questions_section)
  }
}

/// The names a `cold_read_check` event may carry: the registry's recorded rows, then the draft card's.
pub const RECORDED_NAMES: &[&str] = &[PAGE, REPLY, THREAD_REPLY, ASK, SETTLE, REMAINING, DRAFT, NOW, TASK_CONDITIONS];
/// The event field that hashes a cold-read reply's text.
pub const REPLY_SHA256_FIELD: &str = "reply_sha256";
/// The placeholder in the questions that the trigger message replaces.
pub const TRIGGER_PLACEHOLDER: &str = "<trigger message verbatim>";

/// The run-directory file one cold-read run writes at launch: the page path, the page's sha256, and the error its
/// failure judgment recorded. The completion report reads each attempt back from it.
pub const EVIDENCE_FILENAME: &str = "cold_read.json";

/// The outcome the report states: the model that answered, the model whose answer could not be recorded with the
/// record's error, or the trailer for every model failing.
pub enum ColdReadOutcome<'a> {
  Answered { backend_id: &'a str, answer: &'a str },
  Unrecorded { backend_id: &'a str, error: &'a str },
  AllFailed,
}

/// The SHA-256 digest of the page bytes a cold read read, as lowercase hexadecimal (`hashlib.sha256(...).hexdigest()`).
pub fn page_sha256(page_bytes: &[u8]) -> String {
  text_repr::sha256_bytes_hex(page_bytes)
}

/// The system prompt and questions named by one pair of sections, read fresh from `prompts/cold_read.md`. Trailing
/// newlines stay out of both, so the probe input is byte-identical to the file's section text.
pub fn load_prompt_pair(
  repo: &RepoRoot,
  system_section: &str,
  questions_section: &str,
) -> anyhow::Result<(String, String)> {
  let sections =
    spawner_prompt::load_marker_sections(repo, &prompt_path(), &[system_section, questions_section], "cold-read")?;
  Ok((
    sections[system_section].trim_end_matches('\n').to_string(),
    sections[questions_section].trim_end_matches('\n').to_string(),
  ))
}

/// The system prompt and questions for the artifact-page check, read fresh from `prompts/cold_read.md`.
pub fn load_texts(repo: &RepoRoot) -> anyhow::Result<(String, String)> {
  let row = row(PAGE).expect("the page row is registered");
  load_prompt_pair(repo, row.system_section, row.questions_section)
}

/// The block a probe adds after the full source: the text the reader sees at page open, folded blocks closed.
pub const VISIBLE_TEXT_HEADER: &str = "VISIBLE TEXT";

/// The non-block elements that also end a line of visible text: a line break, and the page head.
const LINE_END_TAGS: &[&str] = &["br", "head"];

/// Whether a visible-text line ends at this element. Each block element and each line-end element begins and ends its
/// own line, so text joined across inline elements stays on one line.
fn ends_line(tag: &str) -> bool {
  BLOCK_TAGS.contains(&tag) || LINE_END_TAGS.contains(&tag)
}

/// Ends the visible text's current line, unless it is already at a line start.
fn end_line(text: &mut String) {
  if !text.is_empty() && !text.ends_with('\n') {
    text.push('\n');
  }
}

/// The visible text of a page, and the byte range of each code element's text in it.
pub struct VisibleText {
  pub text: String,
  /// The byte range of each `code` element that shows text, in order: `text[start..end]` is that element's text.
  pub code_spans: Vec<(usize, usize)>,
}

/// The text a page shows at open: every visible element's text, one line per block element and per source line break.
/// The body of a folded `details` block is left out, while its `summary` stays. `style` and `script` text is not text
/// the reader sees.
pub fn visible_text(page_text: &str) -> anyhow::Result<String> {
  Ok(visible_page(page_text)?.text)
}

/// The visible text of a page with the range of each code element in it (see `visible_text`).
pub fn visible_page(page_text: &str) -> anyhow::Result<VisibleText> {
  struct Frame {
    tag: String,
    /// Whether text directly inside this element is visible.
    content_visible: bool,
    /// Whether a `summary` directly inside this element is visible, when the element is a `details`.
    summary_visible: bool,
    /// Where the text of this element starts in the raw text, when it is a visible `code` element.
    code_start: Option<usize>,
  }
  let mut frames =
    vec![Frame { tag: "#root".to_owned(), content_visible: true, summary_visible: true, code_start: None }];
  let mut text = String::new();
  // Each code element's range in the raw text, before the lines are joined.
  let mut code_raw = Vec::new();
  parse_with(page_text, true, |event| match event.kind {
    EventKind::StartTag | EventKind::StartEndTag => {
      let arguments = event.args.as_array().expect("a start-tag event has arguments");
      let tag = arguments[0].as_str().expect("a start-tag event has a tag").to_owned();
      let attribute_names = arguments[1]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|attribute| attribute.as_array().and_then(|pair| pair.first()).and_then(Value::as_str));
      let parent = frames.last().expect("the root frame stays on the stack");
      let parent_content = parent.content_visible;
      let (content_visible, summary_visible) = match tag.as_str() {
        "details" => {
          let folded = folds_at_open(&tag, attribute_names);
          (parent_content && !folded, parent_content)
        }
        "summary" => {
          let visible = if parent.tag == "details" { parent.summary_visible } else { parent_content };
          (visible, visible)
        }
        "style" | "script" => (false, false),
        _ => (parent_content, parent_content),
      };
      let block = ends_line(&tag);
      if block {
        end_line(&mut text);
      }
      if event.kind == EventKind::StartTag {
        let code_start = (tag == "code" && content_visible).then_some(text.len());
        frames.push(Frame { tag, content_visible, summary_visible, code_start });
      } else if block {
        end_line(&mut text);
      }
    }
    EventKind::EndTag => {
      let tag = event.args[0].as_str().expect("an end-tag event has a tag");
      if let Some(position) = (1..frames.len()).rev().find(|&position| frames[position].tag == tag) {
        for frame in frames.drain(position..) {
          code_raw.extend(frame.code_start.map(|start| (start, text.len())));
        }
      }
      if ends_line(tag) {
        end_line(&mut text);
      }
    }
    EventKind::Data => {
      if frames.last().expect("the root frame stays on the stack").content_visible
        && let Value::String(chunk) = &event.args[0]
      {
        text.push_str(chunk);
      }
    }
    EventKind::EntityReference
    | EventKind::CharacterReference
    | EventKind::Comment
    | EventKind::Declaration
    | EventKind::ProcessingInstruction
    | EventKind::UnknownDeclaration => {}
  })
  .map_err(|error| anyhow::anyhow!("{}: {}", error.exception, error.message))?;
  // The parser ends no element at the end of the source, so a `code` element still open there ends there.
  for frame in frames.drain(1..) {
    code_raw.extend(frame.code_start.map(|start| (start, text.len())));
  }
  let (text, code_spans) = join_lines(&text, &code_raw);
  Ok(VisibleText { text, code_spans })
}

/// The cold-read run's whole input: the page source as `sanitize_page_source` prepares it, the VISIBLE TEXT block of
/// the page as it opens, the READER VOCABULARY block (`reader_vocabulary`), the SHORTHAND RULE block
/// (`cold_read_shorthand`), then the questions with the trigger filled in. The visible text is read from the prepared
/// source, so a page-wide attribute value never reaches the HTML parser, and the preparation leaves the visible text
/// unchanged.
pub fn probe_input(
  page_text: &str,
  vocabulary: &str,
  rule: &str,
  questions: &str,
  trigger: &str,
) -> anyhow::Result<String> {
  let source = sanitize_page_source(page_text);
  Ok(format!(
    "{source}\n\n{VISIBLE_TEXT_HEADER}\n{}\n\n{vocabulary}\n\n{rule}\n\n{}",
    visible_text(&source)?,
    questions.replace(TRIGGER_PLACEHOLDER, trigger)
  ))
}

/// The ask probe's whole input: the item JSON with its link addresses hidden (`cold_read_links`), the LINK TARGETS block
/// when it has a link, the host-served page text as `sanitize_page_source` prepares it and its
/// VISIBLE TEXT block when there is a page, the READER VOCABULARY block (`reader_vocabulary`), the SHORTHAND RULE block
/// (`cold_read_shorthand`), the ACTION BOUNDARIES block (`cold_read_boundaries`), then the questions (`ask_probe_input`),
/// joined by blank lines.
pub fn ask_probe_input(
  item: &Value,
  linked_page: Option<&str>,
  vocabulary: &str,
  rule: &str,
  boundaries: &str,
  questions: &str,
) -> anyhow::Result<String> {
  let mut links = Links::default();
  let mut pieces = vec![text_repr::json_dumps(&links.hide_item(item)?, &ITEM_JSON)];
  pieces.extend(links.block());
  if let Some(page) = linked_page {
    let source = sanitize_page_source(page);
    pieces.push(source.to_string());
    pieces.push(format!("{VISIBLE_TEXT_HEADER}\n{}", visible_text(&source)?));
  }
  pieces.push(vocabulary.to_string());
  pieces.push(rule.to_string());
  pieces.push(boundaries.to_string());
  pieces.push(questions.to_string());
  Ok(pieces.join("\n\n"))
}

/// The whole input for a cold read of plain text: the text with its link addresses hidden (`cold_read_links`), the LINK
/// TARGETS block when it has a link, the READER VOCABULARY block (`reader_vocabulary`), the SHORTHAND
/// RULE block (`cold_read_shorthand`), then the questions. The Now line reads through it.
pub fn text_probe_input(text: &str, vocabulary: &str, rule: &str, questions: &str) -> anyhow::Result<String> {
  let mut links = Links::default();
  let mut blocks = vec![links.hide(text)?];
  blocks.extend(links.block());
  blocks.extend([vocabulary, rule, questions].map(str::to_string));
  Ok(blocks.join("\n\n"))
}

/// The header of the TURN RECORD block of a web reply's probe input: the turn's events, one line each.
pub const TURN_RECORD_HEADER: &str = "TURN RECORD";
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

/// The whole input for a cold read of a draft card: the draft text, the READER VOCABULARY block, the SHORTHAND RULE
/// block, then the questions.
pub fn draft_probe_input(text: &str, vocabulary_block: &str, rule: &str, questions: &str) -> String {
  format!("{text}\n\n{vocabulary_block}\n\n{rule}\n\n{questions}")
}

/// The whole input for a cold read of a thread reply: the reply text, the current turn record, then the questions.
pub fn thread_reply_probe_input(text: &str, turn_text: &str, questions: &str) -> String {
  format!("{text}\n\n{TURN_RECORD_HEADER}\n{turn_text}\n\n{questions}")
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
    let lines: Vec<String> =
      turn.recent_replies.iter().enumerate().map(|(index, reply)| format!("{}. {reply}", index + 1)).collect();
    blocks.push(format!("{RECENT_WEB_REPLIES_HEADER}\n{}", lines.join("\n")));
  }
  blocks.extend(turn.current_now.map(|now| format!("{CURRENT_NOW_HEADER}\n{now}")));
  blocks.extend(turn.user_message.map(|message| format!("{USER_MESSAGE_HEADER}\n{message}")));
  blocks.extend(turn.goal.map(|goal| format!("{SESSION_GOAL_HEADER}\n{goal}")));
  if !turn.unread_sources.is_empty() {
    let lines: Vec<String> = turn.unread_sources.iter().map(|source| format!("- {source}")).collect();
    blocks.push(format!("{UNREAD_SOURCES_HEADER}\n{}", lines.join("\n")));
  }
  blocks.push(questions.to_string());
  Ok(blocks.join("\n\n"))
}

/// The numbers of the questions a reply probe asks, in order: questions (1) to (10), question (11) when `asks_answer`
/// holds, then question (12).
pub fn reply_probe_numbers(asks_answer: bool) -> Vec<usize> {
  let answer = asks_answer.then_some(REPLY_ANSWER_QUESTION_NUMBER);
  (1..REPLY_ANSWER_QUESTION_NUMBER).chain(answer).chain([REPLY_UNDO_QUESTION_NUMBER]).collect()
}

/// The questions of a reply probe: the numbered questions of the reply prompt, then the answer question (question 11)
/// when `asks_answer` holds, then the undo question (question 12).
pub fn reply_probe_questions(questions: &str, answer_question: &str, undo_question: &str, asks_answer: bool) -> String {
  let answer = if asks_answer { format!("\n{answer_question}") } else { String::new() };
  format!("{questions}{answer}\n{undo_question}")
}

/// The answer question (11) and the undo question (12) of the web-reply prompt, read fresh from `prompts/cold_read.md`.
pub fn load_reply_tail_questions(repo: &RepoRoot) -> anyhow::Result<(String, String)> {
  let sections = spawner_prompt::load_marker_sections(
    repo,
    &prompt_path(),
    &[REPLY_ANSWER_QUESTION_SECTION, REPLY_UNDO_QUESTION_SECTION],
    "cold-read",
  )?;
  Ok((
    sections[REPLY_ANSWER_QUESTION_SECTION].trim_end_matches('\n').to_string(),
    sections[REPLY_UNDO_QUESTION_SECTION].trim_end_matches('\n').to_string(),
  ))
}

/// The settle probe's whole input: the kept items as JSON, then the turn's record, then the questions
/// (`settle_probe_input`), joined by blank lines.
pub fn settle_probe_input(items: &Value, turn_text: &str, questions: &str) -> String {
  format!("{}\n\n{turn_text}\n\n{questions}", text_repr::json_dumps(items, &ITEM_JSON))
}

/// The Remaining probe's whole input: the prospective list as JSON, the previous list when this set replaced it, the
/// Waiting on you items, then the turn's record, then the questions (`remaining_probe_input`), joined by blank lines.
pub fn remaining_probe_input(
  remaining: &Value,
  previous: Option<&Value>,
  waiting: &Value,
  turn_text: &str,
  questions: &str,
) -> String {
  format!("{}\n\n{turn_text}\n\n{questions}", remaining_lists(remaining, previous, waiting))
}

/// The Remaining lists one probe input reads: the prospective list as JSON, the last item's line (`none` for an empty
/// list), the previous list when this set replaced it, then the Waiting on you block (`waiting_block::render`).
fn remaining_lists(remaining: &Value, previous: Option<&Value>, waiting: &Value) -> String {
  let last = match remaining.as_array().and_then(|items| items.last()) {
    Some(item) => text_repr::json_dumps(item, &ITEM_JSON),
    None => "none".to_string(),
  };
  let previous = match previous {
    Some(previous) => format!("\nPrevious remaining: {}", text_repr::json_dumps(previous, &ITEM_JSON)),
    None => String::new(),
  };
  let list = text_repr::json_dumps(remaining, &ITEM_JSON);
  format!("{list}\nLast remaining item: {last}{previous}\n{}", waiting_block::render(waiting))
}

/// The settle probe's whole input with the Remaining cold read appended, so the turn's one settle probe also asks
/// the Remaining question. `settle_probe_input` alone stays the input while `remaining` needs no read.
pub fn settle_probe_input_with_remaining(
  items: &Value,
  turn_text: &str,
  remaining: &Value,
  previous: Option<&Value>,
  waiting: &Value,
  questions: &str,
  remaining_questions: &str,
) -> String {
  format!(
    "{}\n\n{}\n\n{remaining_questions}",
    settle_probe_input(items, turn_text, questions),
    remaining_lists(remaining, previous, waiting)
  )
}

/// The cold-read report body: the page and its sha256, one `attempt` line per failed run in order, then the answering
/// backend, the re-read count lines (`cold_read_reread::judge`) and its verbatim answer; or the answering backend and
/// the record's error verbatim; or the all-failed trailer.
pub fn format_report(
  page_path: &str,
  page_sha256: &str,
  attempts: &[(String, String)],
  outcome: ColdReadOutcome,
) -> String {
  let mut lines = vec![format!("cold read of {page_path}"), format!("page sha256 {page_sha256}")];
  for (backend, error) in attempts {
    lines.push(format!("attempt {backend} failed: {error}"));
  }
  match outcome {
    ColdReadOutcome::AllFailed => lines.push(format!("every model failed ({} tried)", attempts.len())),
    ColdReadOutcome::Answered { backend_id, answer } => {
      lines.push(format!("backend {backend_id}"));
      lines.extend(cold_read_reread::judge(answer).lines());
      lines.push(answer.to_string());
    }
    ColdReadOutcome::Unrecorded { backend_id, error } => {
      lines.push(format!("backend {backend_id}"));
      lines.push(format!("the answer was not recorded: {error}"));
    }
  }
  lines.join("\n")
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use super::*;

  fn repo_root_at(path: &Path) -> RepoRoot {
    RepoRoot::new(Some(path.as_os_str().to_os_string())).expect("repo root is valid")
  }

  const FOLDED_PAGE: &str = r#"<html><body>
<p>Visible opening.</p>
<details class="details-layer"><summary>Fold title</summary><p>Folded body.</p></details>
<details open><summary>Open title</summary><p>Open body.</p></details>
</body></html>"#;

  #[test]
  fn visible_text_keeps_a_closed_folds_summary_and_drops_its_body() {
    let text = visible_text(FOLDED_PAGE).unwrap();
    assert!(text.contains("Fold title"), "{text}");
    assert!(!text.contains("Folded body."), "{text}");
  }

  #[test]
  fn visible_text_puts_each_block_element_on_its_own_line() {
    let page = "<ul><li>「keep」: keep the file.</li><li>「delete」: delete the file.</li></ul>\
                <div><p>Inline <b>text</b> stays.</p></div>\
                <p>Before <dialog>Shown</dialog> <hgroup>Heading</hgroup> after</p>";
    assert_eq!(
      visible_text(page).unwrap(),
      "「keep」: keep the file.\n「delete」: delete the file.\nInline text stays.\nBefore\nShown\nHeading\nafter"
    );
  }

  #[test]
  fn visible_text_keeps_an_open_folds_body() {
    let text = visible_text(FOLDED_PAGE).unwrap();
    assert!(text.contains("Open title"), "{text}");
    assert!(text.contains("Open body."), "{text}");
  }

  #[test]
  fn visible_text_drops_a_nested_folds_body() {
    let page =
      "<details><summary>Outer</summary><details><summary>Inner</summary><p>Inner body.</p></details></details>";
    let text = visible_text(page).unwrap();
    assert!(text.contains("Outer"), "{text}");
    assert!(!text.contains("Inner"), "{text}");
  }

  #[test]
  fn visible_page_gives_each_visible_code_element_its_range_and_skips_a_hidden_one() {
    // A folded body's code is hidden, so it has no range. A `code` element still open at the end of the page ends there.
    let page = "<p>在<code>/srv/x</code>。</p><details><summary>S</summary><code>folded</code></details>\
                <p>a <code>b/c/d</code> e <code>open";
    let visible = visible_page(page).unwrap();
    let texts: Vec<&str> = visible.code_spans.iter().map(|&(start, end)| &visible.text[start..end]).collect();
    assert_eq!(texts, ["/srv/x", "b/c/d", "open"], "{:?}", visible.text);
  }

  #[test]
  fn probe_input_keeps_a_page_source_without_style_script_or_svg_before_the_visible_text_block() {
    let input = probe_input(FOLDED_PAGE, "VOCAB", "rule", "questions", "the trigger").unwrap();
    let (source, rest) = input.split_once(VISIBLE_TEXT_HEADER).expect("the probe carries the visible text block");
    assert_eq!(source, format!("{FOLDED_PAGE}\n\n"));
    assert!(source.contains("Folded body."), "the folded body stays in the source for the other questions");
    assert!(rest.contains("Fold title"), "{rest}");
    assert!(!rest.contains("Folded body."), "{rest}");
  }

  /// A page whose head holds a style and a script, and whose figure holds an svg with a rectangle and a labelled text.
  const STYLED_PAGE: &str = r#"<html><head><style>p{color:red}</style><script>var x=1;</script></head>
<body><svg viewBox="0 0 10 10"><rect width="5" height="5"/><text x="1" y="9">Chart label</text></svg>
<details open class="details-layer"><summary>Open title</summary><p>Open body.</p></details></body></html>"#;

  #[test]
  fn probe_input_strips_style_script_and_svg_geometry_and_keeps_the_labels_and_tags() {
    let input = probe_input(STYLED_PAGE, "VOCAB", "rule", "questions", "the trigger").unwrap();
    let (source, rest) = input.split_once(VISIBLE_TEXT_HEADER).expect("the probe carries the visible text block");
    assert!(source.contains("<style>[12 B omitted]</style>"), "{source}");
    assert!(source.contains("<script>[8 B omitted]</script>"), "{source}");
    assert!(!source.contains("color:red") && !source.contains("var x=1"), "{source}");
    assert!(!source.contains("<rect"), "{source}");
    assert!(source.contains(r#"<text x="1" y="9">Chart label</text>"#), "{source}");
    assert!(source.contains(r#"<details open class="details-layer">"#), "{source}");
    assert!(rest.contains("Chart label") && rest.contains("Open body."), "{rest}");
    assert!(!rest.contains("omitted"), "the placeholders stay out of the visible text: {rest}");
  }

  #[test]
  fn the_prepared_source_has_the_same_visible_text_as_the_page() {
    let prepared = sanitize_page_source(STYLED_PAGE);
    assert_eq!(visible_text(&prepared).unwrap(), visible_text(STYLED_PAGE).unwrap());
  }

  #[test]
  fn ask_probe_input_strips_the_linked_pages_style_and_svg_geometry() {
    let item = serde_json::json!({"text": "Choose."});
    let input = ask_probe_input(&item, Some(STYLED_PAGE), "VOCAB", "rule", "boundaries", "questions").unwrap();
    let (source, rest) = input.split_once(VISIBLE_TEXT_HEADER).expect("the ask probe carries the visible text block");
    assert!(source.contains("<style>[12 B omitted]</style>"), "{source}");
    assert!(!source.contains("color:red") && !source.contains("<rect"), "{source}");
    assert!(rest.contains("Chart label"), "{rest}");
    assert!(!rest.contains("omitted"), "{rest}");
  }

  #[test]
  fn ask_probe_input_carries_the_linked_pages_visible_text_block_and_the_questions() {
    let item = serde_json::json!({"text": "Choose."});
    let input = ask_probe_input(&item, Some(FOLDED_PAGE), "VOCAB", "rule", "boundaries", "questions").unwrap();
    let (source, rest) = input.split_once(VISIBLE_TEXT_HEADER).expect("the ask probe carries the visible text block");
    assert!(source.contains("Folded body."), "{source}");
    assert!(!rest.contains("Folded body."), "{rest}");
    let without_page = ask_probe_input(&item, None, "VOCAB", "rule", "boundaries", "questions").unwrap();
    assert!(!without_page.contains(VISIBLE_TEXT_HEADER), "{without_page}");
    assert!(without_page.ends_with("\n\nquestions"), "{without_page}");
  }

  /// A self-contained page whose one image is a base64 PNG payload of `payload_bytes` characters.
  fn page_with_inline_png(payload_bytes: usize) -> String {
    format!(
      concat!(
        r#"<html><body><p>Before the chart.</p>"#,
        r#"<img alt="The monitor line chart" src="data:image/png;base64,{}">"#,
        r#"<p>After the chart.</p></body></html>"#
      ),
      "A".repeat(payload_bytes)
    )
  }

  const INLINE_PNG_PLACEHOLDER: &str = "data:image/png;base64,[64.0 KB omitted]";

  #[test]
  fn probe_input_omits_an_inline_image_and_keeps_the_alt_text() {
    let page = page_with_inline_png(64 * 1024);
    let input = probe_input(&page, "VOCAB", "rule", "questions", "the trigger").unwrap();
    assert!(input.len() < 50 * 1024, "the probe input is {} bytes", input.len());
    assert!(input.contains("The monitor line chart"), "the alt text stays in the source");
    assert!(input.contains(INLINE_PNG_PLACEHOLDER), "the placeholder states the media type and the omitted size");
    assert!(!input.contains("AAAA"), "no payload byte reaches the prompt");
    assert!(input.contains("Before the chart.") && input.contains("After the chart."), "{input}");
  }

  #[test]
  fn ask_probe_input_omits_an_inline_image_in_the_linked_page() {
    let page = page_with_inline_png(64 * 1024);
    let item = serde_json::json!({"text": "Choose."});
    let input = ask_probe_input(&item, Some(&page), "VOCAB", "rule", "boundaries", "questions").unwrap();
    assert!(input.len() < 50 * 1024, "the ask probe input is {} bytes", input.len());
    assert!(input.contains("The monitor line chart"), "{input}");
    assert!(input.contains(INLINE_PNG_PLACEHOLDER), "{input}");
  }

  #[test]
  fn every_data_uri_position_is_replaced_and_the_rest_stays_byte_for_byte() {
    let page = concat!(
      r#"<a href="data:text/plain;charset=utf-8,hello%20world">link</a>"#,
      r#"<img srcset="data:image/png;base64,AAAA 1x, pic.png 2x" alt="chart">"#,
      r#"<div style="background: url(data:image/svg+xml;charset=utf-8,%3Csvg%3E)">x</div>"#,
      r#"<img src="data:image/jpeg;base64,BBBB" alt="kept alt">"#,
    );
    let expected = concat!(
      r#"<a href="data:text/plain;charset=utf-8,[13 B omitted]">link</a>"#,
      r#"<img srcset="data:image/png;base64,[4 B omitted] 1x, pic.png 2x" alt="chart">"#,
      r#"<div style="background: url(data:image/svg+xml;charset=utf-8,[9 B omitted])">x</div>"#,
      r#"<img src="data:image/jpeg;base64,[4 B omitted]" alt="kept alt">"#,
    );
    let input = probe_input(page, "VOCAB", "rule", "questions", "the trigger").unwrap();
    let (source, _) = input.split_once(VISIBLE_TEXT_HEADER).expect("the probe carries the visible text block");
    assert_eq!(source, format!("{expected}\n\n"));
  }

  #[test]
  fn a_page_without_a_data_uri_yields_the_same_probe_input() {
    let input = probe_input(FOLDED_PAGE, "VOCAB", "rule", "questions", "the trigger").unwrap();
    assert_eq!(
      input,
      format!(
        "{FOLDED_PAGE}\n\n{VISIBLE_TEXT_HEADER}\n{}\n\nVOCAB\n\nrule\n\nquestions",
        visible_text(FOLDED_PAGE).unwrap()
      )
    );
  }

  #[test]
  fn prompt_pair_loader_reads_the_requested_section_names() {
    let repo = tempfile::tempdir().unwrap();
    let prompt_dir = repo.path().join("prompts");
    std::fs::create_dir_all(&prompt_dir).unwrap();
    std::fs::write(
      prompt_dir.join(PROMPT_FILENAME),
      "<!-- section: now_system_prompt -->\nNow system\n<!-- section: now_questions -->\nNow question\n",
    )
    .unwrap();

    assert_eq!(
      load_prompt_pair(&repo_root_at(repo.path()), NOW_SYSTEM_SECTION, NOW_QUESTIONS_SECTION).unwrap(),
      ("Now system".to_string(), "Now question".to_string())
    );
  }

  /// The registry's rows in order, each with the refusal rule the plan fixes for it.
  #[test]
  fn the_registry_names_every_check_with_its_refusal_rule() {
    let expected = [
      (PAGE, RefusalRule::RecordForGate),
      (REPLY, RefusalRule::HoldOnFindings),
      (THREAD_REPLY, RefusalRule::HoldOnFindings),
      (ASK, RefusalRule::RequireRecord),
      (ASK_OPTIONAL, RefusalRule::RefuseOnFindings),
      (SETTLE, RefusalRule::RequireRecordSinceInput),
      (REMAINING, RefusalRule::HoldPerListRound),
      (NOW, RefusalRule::RefuseOnFindings),
      (OPENING, RefusalRule::RefuseOnFindings),
      (TASK_CONDITIONS, RefusalRule::HoldOnFindings),
    ];
    assert_eq!(REGISTRY.len(), expected.len());
    let expected_and_registered = expected.into_iter().zip(REGISTRY.iter());
    for ((name, refusal), registered) in expected_and_registered {
      let found = row(name).expect("each registered name resolves to its row");
      assert_eq!((found.name, found.refusal), (registered.name, registered.refusal));
      assert_eq!((registered.name, registered.refusal), (name, refusal));
    }
    assert!(row("unknown-check").is_none());
    assert_eq!(RECORDED_NAMES, [PAGE, REPLY, THREAD_REPLY, ASK, SETTLE, REMAINING, DRAFT, NOW, TASK_CONDITIONS]);
  }

  /// Every registry row's prompt pair resolves from the sections it names, and no row shares a section with another.
  #[test]
  fn every_registry_row_reads_its_own_prompt_pair() {
    let repo = tempfile::tempdir().unwrap();
    let prompt_dir = repo.path().join("prompts");
    std::fs::create_dir_all(&prompt_dir).unwrap();
    let sections = REGISTRY
      .iter()
      .flat_map(|row| {
        [
          format!("<!-- section: {} -->\n{} system", row.system_section, row.name),
          format!("<!-- section: {} -->\n{} questions", row.questions_section, row.name),
        ]
      })
      .collect::<Vec<_>>()
      .join("\n");
    std::fs::write(prompt_dir.join(PROMPT_FILENAME), sections).unwrap();

    let mut used = std::collections::HashSet::new();
    for registered in &REGISTRY {
      let (system, questions) = registered.prompt_pair(&repo_root_at(repo.path())).unwrap();
      assert_eq!(system, format!("{} system", registered.name));
      assert_eq!(questions, format!("{} questions", registered.name));
      assert!(used.insert(registered.system_section), "{} shares a section", registered.name);
      assert!(used.insert(registered.questions_section), "{} shares a section", registered.name);
    }
  }

  /// The parsed reply prompt numbers exactly `REPLY_QUESTION_COUNT` questions in order.
  #[test]
  fn the_reply_questions_number_exactly_the_reply_question_count() {
    let repo = repo_root_at(Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("repo root"));
    let (_, questions) = row(REPLY).expect("the reply row is registered").prompt_pair(&repo).unwrap();
    let (answer_question, undo_question) = load_reply_tail_questions(&repo).unwrap();
    let numbers = format!("{questions}\n{answer_question}\n{undo_question}")
      .lines()
      .filter_map(|line| line.strip_prefix('(')?.split_once(") ")?.0.parse::<usize>().ok())
      .collect::<Vec<_>>();
    assert_eq!(numbers, (1..=REPLY_QUESTION_COUNT).collect::<Vec<_>>());
  }

  /// The Now prompt numbers exactly `NOW_QUESTION_COUNT` questions, the same as the reply prompt does.
  #[test]
  fn the_now_questions_number_exactly_the_now_question_count() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("repo root");
    let (_, questions) = row(NOW).expect("the Now row is registered").prompt_pair(&repo_root_at(repo)).unwrap();
    for number in 1..=NOW_QUESTION_COUNT {
      assert!(questions.contains(&format!("({number})")), "the Now questions lack ({number})");
    }
    assert!(!questions.contains(&format!("({})", NOW_QUESTION_COUNT + 1)));
  }

  #[test]
  fn the_reply_probe_input_is_the_text_the_blocks_the_turn_record_the_message_the_goal_then_the_questions() {
    let turn = ReplyTurn {
      turn_text: "[t] agent: done",
      recent_replies: &[],
      current_now: None,
      user_message: Some("Why is A slow?"),
      goal: Some("Make A fast"),
      unread_sources: &[],
    };
    let input =
      reply_probe_input("reply text", "READER VOCABULARY", "SHORTHAND RULE", "ACTION BOUNDARIES", turn, "questions")
        .unwrap();
    assert_eq!(
      input,
      "reply text\n\nREADER VOCABULARY\n\nSHORTHAND RULE\n\nACTION BOUNDARIES\n\nTURN RECORD\n[t] agent: done\n\nUSER MESSAGE\nWhy is A slow?\n\nSESSION GOAL\nMake A fast\n\nquestions"
    );
  }

  #[test]
  fn the_thread_reply_probe_input_is_the_reply_then_turn_record_then_questions() {
    assert_eq!(
      thread_reply_probe_input("reply", "[time] agent: result", "questions"),
      "reply\n\nTURN RECORD\n[time] agent: result\n\nquestions"
    );
  }

  /// The recent replies (numbered, oldest first) and the Now sit right after the turn record, and each is omitted when empty.
  #[test]
  fn the_recent_replies_and_the_current_now_follow_the_turn_record_and_are_omitted_when_empty() {
    let replies = vec!["first reply".to_string(), "second reply".to_string()];
    let turn = ReplyTurn {
      turn_text: "turn",
      recent_replies: &replies,
      current_now: Some("Waiting on the build."),
      user_message: Some("Why?"),
      goal: None,
      unread_sources: &[],
    };
    let input = reply_probe_input("reply text", "VOCAB", "RULE", "BOUNDARIES", turn, "questions").unwrap();
    assert_eq!(
      input,
      "reply text\n\nVOCAB\n\nRULE\n\nBOUNDARIES\n\nTURN RECORD\nturn\n\nRECENT WEB REPLIES\n1. first reply\n2. second reply\n\nCURRENT NOW\nWaiting on the build.\n\nUSER MESSAGE\nWhy?\n\nquestions"
    );
    let bare_turn = ReplyTurn {
      turn_text: "turn",
      recent_replies: &[],
      current_now: None,
      user_message: None,
      goal: None,
      unread_sources: &[],
    };
    let bare = reply_probe_input("reply text", "VOCAB", "RULE", "BOUNDARIES", bare_turn, "questions").unwrap();
    assert!(!bare.contains(RECENT_WEB_REPLIES_HEADER) && !bare.contains(CURRENT_NOW_HEADER), "{bare}");
  }

  #[test]
  fn the_reply_probe_leaves_question_eleven_out_when_the_turn_has_no_message_and_the_session_no_goal() {
    let turn = ReplyTurn {
      turn_text: "turn",
      recent_replies: &[],
      current_now: None,
      user_message: None,
      goal: None,
      unread_sources: &[],
    };
    let questions =
      reply_probe_questions("(1) first\n(10) last", "(11) What does the result answer?", "(12) Undo?", false);
    let input =
      reply_probe_input("reply text", "READER VOCABULARY", "SHORTHAND RULE", "BOUNDARIES", turn, &questions).unwrap();
    assert!(input.ends_with("\n\n(1) first\n(10) last\n(12) Undo?"), "{input}");
    assert!(!input.contains("(11)") && !input.contains(USER_MESSAGE_HEADER) && !input.contains(SESSION_GOAL_HEADER));
    assert_eq!(reply_probe_numbers(false), [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12]);

    let with_goal =
      reply_probe_questions("(1) first\n(10) last", "(11) What does the result answer?", "(12) Undo?", true);
    assert!(with_goal.ends_with("\n(11) What does the result answer?\n(12) Undo?"), "{with_goal}");
    assert_eq!(reply_probe_numbers(true), (1..=REPLY_QUESTION_COUNT).collect::<Vec<_>>());
  }

  #[test]
  fn the_settle_probe_input_is_the_items_then_the_turn_record_then_the_questions() {
    let items = serde_json::json!([{"text": "Decide", "context": "The line waits."}]);
    let input = settle_probe_input(&items, "[2026-01-01T00:00:00] agent: done", "questions");
    assert!(input.starts_with("[\n  {"), "{input}");
    assert!(input.contains("\"text\": \"Decide\""), "{input}");
    assert!(input.ends_with("\n\n[2026-01-01T00:00:00] agent: done\n\nquestions"), "{input}");
  }

  #[test]
  fn the_remaining_probe_input_is_the_lists_then_the_waiting_items_then_the_turn_record_then_the_questions() {
    let input = remaining_probe_input(
      &serde_json::json!(["Revised milestone"]),
      Some(&serde_json::json!(["Milestone"])),
      &serde_json::json!([{"text": "Decide", "context": "The line waits."}]),
      "[2026-01-01T00:00:00] agent: done",
      "questions",
    );
    assert!(input.starts_with("[\n  \"Revised milestone\"\n]"), "{input}");
    assert!(input.contains("\nPrevious remaining: [\n  \"Milestone\"\n]\nWaiting on you: [\n  {"), "{input}");
    assert!(input.ends_with("\n\n[2026-01-01T00:00:00] agent: done\n\nquestions"), "{input}");
  }

  #[test]
  fn the_remaining_probe_input_carries_no_previous_line_and_an_empty_waiting_block_when_none_is_listed() {
    let input =
      remaining_probe_input(&serde_json::json!(["Milestone"]), None, &serde_json::json!([]), "turn", "questions");
    assert!(input.starts_with("[\n  \"Milestone\"\n]\nLast remaining item: \"Milestone\"\n"), "{input}");
    assert!(input.contains("\nWaiting on you: []\n\nturn\n\nquestions"), "{input}");
    let empty = remaining_probe_input(&serde_json::json!([]), None, &serde_json::json!([]), "turn", "questions");
    assert!(empty.starts_with("[]\nLast remaining item: none\n"), "{empty}");
  }

  #[test]
  fn the_settle_probe_input_with_remaining_appends_the_lists_and_the_remaining_questions() {
    let items = serde_json::json!([{"text": "Decide", "context": "The line waits."}]);
    let input = settle_probe_input_with_remaining(
      &items,
      "[2026-01-01T00:00:00] agent: done",
      &serde_json::json!(["Milestone"]),
      Some(&serde_json::json!([])),
      &serde_json::json!([]),
      "settle questions",
      "remaining questions",
    );
    assert!(input.starts_with("[\n  {"), "{input}");
    assert!(input.contains("Previous remaining: []"), "{input}");
    let (_, tail) = input.split_once("settle questions").expect("the settle questions come first");
    assert!(tail.contains("\n\n[\n  \"Milestone\"\n]"), "{tail}");
    assert!(tail.contains("Previous remaining: []\nWaiting on you: []"), "{tail}");
    assert!(tail.ends_with("remaining questions"), "{tail}");
    let without = settle_probe_input(&items, "turn", "questions");
    assert!(!without.contains("Milestone"), "the settle probe input stays unchanged without remaining: {without}");
  }
}
