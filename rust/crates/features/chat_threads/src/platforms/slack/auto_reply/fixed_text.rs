//! The fixed sentences a reply can carry without a model's words, each in the language of the message it answers, and
//! the one place that marks a reply as an AI reply.

use charliebot_cli_common::draft::AI_AUTO_REPLY_PREFIX;

use super::burst::WAIT_SECS;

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
    Language::Chinese => format!("这件事需要 {operator} 来定，我已经转给 {operator} 了。"),
    Language::English => format!("This needs {operator}. I have passed it on."),
  }
}

/// The sentence that hands the rest of a message to the operator, after an answer to one part of it.
pub fn rest_over(language: Language, operator: &str) -> String {
  match language {
    Language::Chinese => format!("其余的需要 {operator} 来定，我已经转给 {operator} 了。"),
    Language::English => format!("The rest needs {operator}. I have passed it on."),
  }
}

/// The sentence that says the answer is being looked up and will follow in the same place.
pub fn checking(language: Language) -> &'static str {
  match language {
    Language::Chinese => "我在查，查到了会在这里回复。",
    Language::English => "I am looking into it and will post the answer here.",
  }
}

/// A reply as it is posted: an opening line that starts with the AI mark and says why the reply was sent, an empty line,
/// then the text. `language` is that of the message the reply answers.
pub fn marked(text: &str, language: Language, operator: &str) -> String {
  let minutes = WAIT_SECS / 60;
  let why = match language {
    Language::Chinese => format!("这是AI自动回复，因为 {operator} 超过{minutes}分钟没有回应。"),
    Language::English => format!(
      "This is an automatic AI reply, because {operator} has not responded for over {minutes} minutes."
    ),
  };
  format!("{AI_AUTO_REPLY_PREFIX} {why}\n\n{text}")
}

/// Whether a post is an AI reply, by its opening mark.
pub fn is_ai_reply(text: &str) -> bool {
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
  use super::{Language, checking, hand_over, is_ai_reply, language_of, marked};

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
      "这件事需要 Op Test 来定，我已经转给 Op Test 了。"
    );
    assert_eq!(hand_over(Language::English, "Op Test"), "This needs Op Test. I have passed it on.");
    assert_eq!(checking(Language::Chinese), "我在查，查到了会在这里回复。");
    assert_eq!(checking(Language::English), "I am looking into it and will post the answer here.");
    assert!(is_ai_reply(&marked("hi", Language::English, "Op Test")));
    assert!(is_ai_reply(&marked("hi", Language::Chinese, "Op Test")));
    assert!(!is_ai_reply("hi [AI auto reply]"));
  }
}
