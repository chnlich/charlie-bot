//! The fixed sentences a reply can carry without a model's words, each in the language of the message it answers, and
//! the one place that marks a reply as an AI reply and recognises the marks. The automatic reply's own post opens with
//! the line [`marked`] writes; an agent session's reply opens with `[AI auto reply]`.

use charliebot_core::event_types::AI_AUTO_REPLY_PREFIX;

use super::burst::WAIT_SECS;

/// The opening of the line [`marked`] writes and [`is_ai_reply`] recognises: the bracketed line starts with it.
const MARK: &str = "[AI auto reply:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
  Chinese,
  English,
}

/// The language of a message: Chinese when it has Han characters and no kana or Hangul, English otherwise.
pub fn language_of(text: &str) -> Language {
  let mut han = false;
  for c in text.chars() {
    if is_kana_or_hangul(c) {
      return Language::English;
    }
    han |= is_han(c);
  }
  if han { Language::Chinese } else { Language::English }
}

/// The sentence that hands a message to the operator.
pub fn hand_over(language: Language, operator: &str) -> String {
  match language {
    Language::Chinese => format!("这件事需要 {operator} 处理，我已经转给 {operator} 了。"),
    Language::English => format!("This needs {operator}. I have passed it on."),
  }
}

/// The sentence that hands the rest of a message to the operator, after an answer to one part of it.
pub fn rest_over(language: Language, operator: &str) -> String {
  match language {
    Language::Chinese => format!("其余的需要 {operator} 处理，我已经转给 {operator} 了。"),
    Language::English => format!("The rest needs {operator}. I have passed it on."),
  }
}

/// What a failed read of a job left unread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unread {
  Log,
  StatusAndLog,
}

/// The sentence that says what of job `id` was not read.
pub fn job_unread(language: Language, id: &str, unread: Unread) -> String {
  match (language, unread) {
    (Language::Chinese, Unread::Log) => format!("任务 {id} 的日志这次没有读到。"),
    (Language::Chinese, Unread::StatusAndLog) => format!("任务 {id} 的状态和日志这次没有读到。"),
    (Language::English, Unread::Log) => format!("I could not read the log of job {id} this time."),
    (Language::English, Unread::StatusAndLog) => {
      format!("I could not read the status or the log of job {id} this time.")
    }
  }
}

/// The sentence that says the answer is being looked up and will follow in the same place.
pub fn checking(language: Language) -> &'static str {
  match language {
    Language::Chinese => "我在查，查到了会在这里回复。",
    Language::English => "I am looking into it and will post the answer here.",
  }
}

/// A reply as it is posted: an opening line in English, wholly inside square brackets, that says the operator has not
/// responded for the wait; an empty line; then the text, in the language of the message it answers.
pub fn marked(text: &str, operator: &str) -> String {
  let minutes = WAIT_SECS / 60;
  format!("{MARK} {operator} has not responded for over {minutes} minutes]\n\n{text}")
}

/// Whether a post is an AI reply, by its opening mark: the line [`marked`] writes, or the `[AI auto reply]` prefix
/// that an agent session's own reply and the posts of earlier builds carry.
pub fn is_ai_reply(text: &str) -> bool {
  is_agent_reply(text) || text.starts_with(MARK)
}

/// Whether a post is an agent session's own reply, by the `[AI auto reply]` prefix. The automatic reply's posts open
/// with the line [`marked`] writes, so they are not.
pub fn is_agent_reply(text: &str) -> bool {
  text.starts_with(AI_AUTO_REPLY_PREFIX)
}

fn is_han(c: char) -> bool {
  ('\u{3400}'..='\u{4DBF}').contains(&c) || ('\u{4E00}'..='\u{9FFF}').contains(&c)
}

fn is_kana_or_hangul(c: char) -> bool {
  ('\u{3040}'..='\u{30FF}').contains(&c) || ('\u{AC00}'..='\u{D7AF}').contains(&c)
}

#[cfg(test)]
mod tests {
  use super::{
    Language, Unread, checking, hand_over, is_ai_reply, job_unread, language_of, marked, rest_over,
  };

  #[test]
  fn a_message_is_chinese_only_with_han_and_no_kana_or_hangul() {
    assert_eq!(language_of("这个数据在哪里？"), Language::Chinese);
    assert_eq!(language_of("Where is the data?"), Language::English);
    assert_eq!(language_of("これは何ですか"), Language::English);
    assert_eq!(language_of("데이터 어디 있어요"), Language::English);
    assert_eq!(language_of("数据 release notes"), Language::Chinese);
  }

  #[test]
  fn each_fixed_sentence_is_written_in_the_language_it_answers() {
    assert_eq!(
      hand_over(Language::Chinese, "Op Test"),
      "这件事需要 Op Test 处理，我已经转给 Op Test 了。"
    );
    assert_eq!(hand_over(Language::English, "Op Test"), "This needs Op Test. I have passed it on.");
    assert_eq!(
      rest_over(Language::Chinese, "Op Test"),
      "其余的需要 Op Test 处理，我已经转给 Op Test 了。"
    );
    assert_eq!(job_unread(Language::Chinese, "17", Unread::Log), "任务 17 的日志这次没有读到。");
    assert_eq!(
      job_unread(Language::Chinese, "17", Unread::StatusAndLog),
      "任务 17 的状态和日志这次没有读到。"
    );
    assert_eq!(
      job_unread(Language::English, "17", Unread::Log),
      "I could not read the log of job 17 this time."
    );
    assert_eq!(
      job_unread(Language::English, "17", Unread::StatusAndLog),
      "I could not read the status or the log of job 17 this time."
    );
    assert_eq!(checking(Language::Chinese), "我在查，查到了会在这里回复。");
    assert_eq!(checking(Language::English), "I am looking into it and will post the answer here.");
  }

  #[test]
  fn is_ai_reply_recognises_the_marked_line_and_the_agent_prefix() {
    assert!(is_ai_reply(&marked("hi", "Op Test")));
    assert!(is_ai_reply("[AI auto reply: Op Test has not responded for over 30 minutes]\n\nhi"));
    assert!(is_ai_reply("[AI auto reply] text"));
    assert!(!is_ai_reply("hi [AI auto reply]"));
    assert!(!is_ai_reply("[AI auto replying]"));
    assert!(!is_ai_reply("a normal message"));
  }
}
