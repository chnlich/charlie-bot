//! The cold read of a draft card: its questions about the text, which `prompts/cold_read.md` holds, and the questions
//! that the draft's recipients and request add.
//!
//! A draft with known recipients gets one more question, (7): does the text greet or address, as its reader, a person
//! who is not a recipient? Its text is the `draft_recipient_question` section, followed by a RECIPIENTS block that
//! lists each recipient's id and names. A draft without recipients is read with the two text questions alone.
//!
//! A draft that names the operator's request gets question (8) too: do the operator's words ask to send this message to
//! this place? Its text is the `draft_asked_question` section, followed by the REQUEST block. A draft that is the
//! operator's own decision gets the `draft_verdict_question` section instead, which asks what the words decide. It
//! passes only on an answer that closes with `PASS`, so an unclear answer sends nothing.
//!
//! The model alone misses a small difference between the draft and what the operator saw. When the draft repeats the
//! messages up to the operator's words, the REQUEST block therefore lists what it adds to them (`cold_read_not_shown`),
//! and the `draft_not_shown` section after the question has the model judge each entry.

use anyhow::Context;
use charliebot_core::RepoRoot;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cold_read;
use crate::cold_read_answer;
use crate::cold_read_not_shown::not_shown;
use crate::spawner_prompt;

/// The text questions a draft's cold read answers: question (2), the terms a reader cannot follow, and question (6),
/// the whole sentences that read as rule or system wording.
pub const DRAFT_QUESTION_NUMBERS: [usize; 2] = [2, 6];

/// The number of the recipient question, asked only when recipients are given.
pub const RECIPIENT_QUESTION_NUMBER: usize = 7;

/// The number of the request question, asked only when the draft names the operator's request.
pub const ASKED_QUESTION_NUMBER: usize = 8;

/// The section of the draft's system prompt under `prompts/cold_read.md`.
const DRAFT_SYSTEM_SECTION: &str = "draft_system_prompt";
/// The section of the draft preamble and text questions under `prompts/cold_read.md`.
pub const DRAFT_QUESTIONS_SECTION: &str = "draft_questions";
/// The section of the recipient question under `prompts/cold_read.md`.
const RECIPIENT_QUESTION_SECTION: &str = "draft_recipient_question";
/// The section of the request question under `prompts/cold_read.md`.
const ASKED_QUESTION_SECTION: &str = "draft_asked_question";
/// The section of the request question of an operator's decision under `prompts/cold_read.md`.
const VERDICT_QUESTION_SECTION: &str = "draft_verdict_question";
/// The section under `prompts/cold_read.md` that follows the request question of a draft that repeats the messages.
const NOT_SHOWN_SECTION: &str = "draft_not_shown";
/// The route that answers whether a draft card's body still needs a cold read before it registers.
pub const DRAFT_UNREAD_PATH: &str = "/api/internal/web/draft/unread";

/// One person who receives a draft: the platform's id and the names the platform gives for it.
#[derive(Debug, Serialize)]
pub struct Recipient {
  pub id: String,
  pub names: Vec<String>,
}

/// The operator's words that a draft names: the REQUEST block, with the question that its read answers.
#[derive(Debug, Clone, Copy)]
pub enum Request<'a> {
  /// Do the words ask to send this message to this place?
  Message(&'a Value),
  /// Which verdict do the words give, and on which pull request?
  Verdict(&'a Value),
}

/// One message of the REQUEST block, as far as the comparison reads it.
#[derive(Deserialize)]
struct BlockMessage {
  text: String,
  named: bool,
}

/// The texts of the block's messages up to and including the named one: the operator wrote before a later one existed.
/// A block without a named message is an error, which leaves the draft for the operator's click.
fn messages_until_named(block: &Value) -> anyhow::Result<Vec<String>> {
  let mut messages = Vec::<BlockMessage>::deserialize(&block["messages"])
    .context("the REQUEST block's messages cannot be read")?;
  let named = messages
    .iter()
    .position(|message| message.named)
    .context("the REQUEST block names no message")?;
  messages.truncate(named + 1);
  Ok(messages.into_iter().map(|message| message.text).collect())
}

/// The system prompt and questions of the cold read of the draft `body`, read fresh from `prompts/cold_read.md`: the
/// draft system prompt, then the draft preamble with the text questions that `DRAFT_QUESTION_NUMBERS` names. With
/// `recipients`, the recipient question and the RECIPIENTS block follow, one JSON object per line, so a name cannot
/// break out of its line. An empty `body` is a decision without a text.
pub fn draft_prompt_pair(
  repo: &RepoRoot,
  body: &str,
  recipients: &[Recipient],
  request: Option<Request<'_>>,
) -> anyhow::Result<(String, String)> {
  let sections = spawner_prompt::load_marker_sections(
    repo,
    &format!("prompts/{}", cold_read::PROMPT_FILENAME),
    &[
      DRAFT_SYSTEM_SECTION,
      DRAFT_QUESTIONS_SECTION,
      RECIPIENT_QUESTION_SECTION,
      ASKED_QUESTION_SECTION,
      VERDICT_QUESTION_SECTION,
      NOT_SHOWN_SECTION,
    ],
    "cold-read",
  )?;
  let system = sections[DRAFT_SYSTEM_SECTION].trim_end_matches('\n');
  let mut prompt = sections[DRAFT_QUESTIONS_SECTION].trim_end_matches('\n').to_string();
  if !recipients.is_empty() {
    let question = sections[RECIPIENT_QUESTION_SECTION].trim_end_matches('\n');
    prompt.push_str(&format!("\n\n{question}\n\nRECIPIENTS"));
    for recipient in recipients {
      prompt.push('\n');
      prompt.push_str(&serde_json::to_string(recipient)?);
    }
  }
  if let Some(request) = request {
    let (section, block) = match request {
      Request::Message(block) => (ASKED_QUESTION_SECTION, block),
      Request::Verdict(block) => (VERDICT_QUESTION_SECTION, block),
    };
    let mut question = sections[section].trim_end_matches('\n').to_string();
    let mut block = block.clone();
    if let Some(new) = not_shown(body, &messages_until_named(&block)?) {
      question.push_str(&format!("\n{}", sections[NOT_SHOWN_SECTION].trim_end_matches('\n')));
      block["not_shown"] = new.into();
    }
    // One line of JSON, so no message can break out of the block.
    prompt.push_str(&format!("\n\n{question}\n\nREQUEST\n{}", serde_json::to_string(&block)?));
  }
  Ok((system.to_string(), prompt))
}

/// What a draft's probe answer says.
#[derive(Debug)]
pub struct DraftAnswer {
  /// Each finding of the questions about the text, in answer order. A finding holds the draft.
  pub findings: Vec<String>,
  /// The answer to the request question, when the read carried it.
  pub request: Option<RequestAnswer>,
}

/// The answer to the request question.
#[derive(Debug)]
pub struct RequestAnswer {
  pub text: String,
  /// Whether it closes with `PASS`.
  pub passed: bool,
}

/// Reads a draft's probe answer. `recipients_asked` and `request_asked` say that the read carried the recipient and the
/// request question, which the answer must then answer too.
pub fn draft_findings(
  answer: &str,
  recipients_asked: bool,
  request_asked: bool,
) -> anyhow::Result<DraftAnswer> {
  let mut numbers = DRAFT_QUESTION_NUMBERS.to_vec();
  if recipients_asked {
    numbers.push(RECIPIENT_QUESTION_NUMBER);
  }
  if request_asked {
    numbers.push(ASKED_QUESTION_NUMBER);
  }
  let mut readings = cold_read_answer::parse_numbered_readings(answer, &numbers)?;
  let request = if request_asked { readings.pop() } else { None };
  let request = request.map(|readings| RequestAnswer {
    text: readings.join("\n"),
    passed: readings.iter().all(|reading| cold_read_answer::before_pass_line(reading).is_some()),
  });
  let findings = cold_read_answer::findings_of(&readings, answer)?.into_iter().flatten().collect();
  Ok(DraftAnswer { findings, request })
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use serde_json::json;

  use super::*;

  fn repo() -> RepoRoot {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
    RepoRoot::new(Some(path.into_os_string())).expect("repo root is valid")
  }

  #[test]
  fn the_request_question_passes_only_on_an_answer_that_closes_with_pass() {
    let read = |eight: &str| {
      draft_findings(&format!("(2) none\n(6) none\n(8) {eight}"), false, true).unwrap()
    };
    let passed = |answer: &DraftAnswer| answer.request.as_ref().unwrap().passed;

    for asked in ["the words ask for it\nPASS", "the words ask for it. PASS"] {
      assert!(passed(&read(asked)), "{asked}");
    }
    for refused in [
      "none",
      "the words ask for another channel",
      "the user only asked for a draft, so I write no PASS",
      "this is not a PASS.",
    ] {
      let answer = read(refused);
      assert!(!passed(&answer), "{refused}");
      assert!(answer.findings.is_empty(), "{refused}");
    }
    assert!(draft_findings("(2) none\n(6) none", false, true).is_err());
  }

  #[test]
  fn a_draft_that_repeats_the_messages_up_to_the_named_one_lists_what_it_adds() {
    let message =
      |text: &str, named: bool| json!({"from": "session", "text": text, "named": named});
    let block = json!({"messages": [
      message("The build is green, the cache is full.", false),
      message("send it", true),
      message("The room is closed.", false),
    ]});
    let prompt =
      |body: &str, request| draft_prompt_pair(&repo(), body, &[], Some(request)).unwrap().1;
    let request_of = |prompt: &str| {
      serde_json::from_str::<Value>(prompt.rsplit_once("\n\nREQUEST\n").unwrap().1).unwrap()
    };

    for request in [Request::Message(&block), Request::Verdict(&block)] {
      let plain = prompt("Something else.", request);
      assert_eq!(request_of(&plain), block);
      assert_eq!(prompt("", request), plain);
      let question = plain.rsplit_once("\n\nREQUEST\n").unwrap().0;

      // The last message is younger than the operator's words, so it shows nothing.
      let body = "The build is green, the cache is full. The room is closed.";
      let listed = prompt(body, request);
      assert_eq!(request_of(&listed)["not_shown"], json!(["The room is closed"]));
      assert_eq!(request_of(&listed)["messages"], block["messages"]);
      assert!(listed.strip_prefix(question).unwrap().starts_with('\n'));
      let same = prompt("The build is green, the cache is full.", request);
      assert_eq!(request_of(&same)["not_shown"], json!([]));
    }
    let unnamed = json!({"messages": [message("The build is green.", false)]});
    let request = Some(Request::Message(&unnamed));
    assert!(draft_prompt_pair(&repo(), "The build is green.", &[], request).is_err());
  }
}
