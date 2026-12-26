//! The thread-reply, task-condition and plan-close cold reads registered by `cold_read`, and the input and findings that
//! the web reply and thread reply reads share.

use charliebot_core::event_types;

use crate::cold_read_answer;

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
  /// Findings hold a submitted list. Two held reads since the turn's last input and last status store, of the same
  /// list or of revised ones, are the bound: the third submission stores without a read.
  HoldTwoReads,
}

/// One row of the cold-read registry: the check's name, its prompt pair under `prompts/cold_read.md`, and what a
/// caller does with its answer.
pub struct ColdReadRow {
  pub name: &'static str,
  pub system_section: &'static str,
  pub questions_section: &'static str,
  pub refusal: RefusalRule,
}

pub const TURN_RECORD_HEADER: &str = "TURN RECORD";

/// The prompt pair under `prompts/cold_read.md` that the web reply and thread reply reads share.
pub(crate) const REPLY_SYSTEM_SECTION: &str = "reply_system_prompt";
pub(crate) const REPLY_QUESTIONS_SECTION: &str = "reply_questions";
pub const THREAD_REPLY: &str = event_types::THREAD_REPLY_CHECK;
pub const TASK_CONDITIONS_SYSTEM_SECTION: &str = "task_conditions_system_prompt";
pub const TASK_CONDITIONS_QUESTIONS_SECTION: &str = "task_conditions_questions";
pub const TASK_CONDITIONS: &str = "task_conditions";
/// The picture question of the dispatch read: asked alone, or after the `task_conditions` question.
pub const PICTURE_NEED_QUESTIONS_SECTION: &str = "picture_need_questions";
pub const PLAN_CLOSE_SYSTEM_SECTION: &str = "plan_close_system_prompt";
pub const PLAN_CLOSE_QUESTIONS_SECTION: &str = "plan_close_questions";
pub const PLAN_CLOSE: &str = "plan_close";
pub const REPLY_SHA256_FIELD: &str = "reply_sha256";
/// The digest field a `plan_close` record carries: the SHA-256 of the report file's bytes.
pub const REPORT_SHA256_FIELD: &str = "report_sha256";

pub const THREAD_REPLY_ROW: ColdReadRow = ColdReadRow {
  name: THREAD_REPLY,
  system_section: REPLY_SYSTEM_SECTION,
  questions_section: REPLY_QUESTIONS_SECTION,
  refusal: RefusalRule::HoldOnFindings,
};

pub const TASK_CONDITIONS_ROW: ColdReadRow = ColdReadRow {
  name: TASK_CONDITIONS,
  system_section: TASK_CONDITIONS_SYSTEM_SECTION,
  questions_section: TASK_CONDITIONS_QUESTIONS_SECTION,
  refusal: RefusalRule::HoldOnFindings,
};

pub const PLAN_CLOSE_ROW: ColdReadRow = ColdReadRow {
  name: PLAN_CLOSE,
  system_section: PLAN_CLOSE_SYSTEM_SECTION,
  questions_section: PLAN_CLOSE_QUESTIONS_SECTION,
  refusal: RefusalRule::HoldOnFindings,
};

/// The whole input of a reply's cold read: the reply text, the turn record, then the question.
pub fn reply_probe_input(text: &str, turn_text: &str, questions: &str) -> String {
  format!("{text}\n\n{TURN_RECORD_HEADER}\n{turn_text}\n\n{questions}")
}

/// The findings of a reply read's answer to its one question: the sentences that differ from the turn record. Each
/// holds the reply.
pub fn reply_findings(answer: &str) -> anyhow::Result<Vec<String>> {
  Ok(cold_read_answer::parse_questions(answer, 1)?.concat())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_reply_probe_input_is_the_reply_then_turn_record_then_questions() {
    assert_eq!(
      reply_probe_input("reply", "[time] agent: result", "questions"),
      "reply\n\nTURN RECORD\n[time] agent: result\n\nquestions"
    );
  }
}
