//! The talk page's words in each language, in one table. Each language set holds the text a model reads (the live
//! session's rules and the lines that introduce a reply and the recent talk), the notes the page gives the model, and the
//! two sentences the page adds to each message the chief receives. The lists of words the page matches against speech
//! (the approval words, the yes words and the skip words) are the same in every language. The page receives the parts it
//! uses as JSON in its template, and the Chinese set is read only by the model, the page's speech matching and the
//! speech the model makes. Screen text is English in every language and lives in the page.
//!
//! `voice.languages` picks the set: Chinese when its first entry's primary subtag is `zh` (`zh`, `zh-CN`), English
//! otherwise.

use serde_json::{Value, json};

/// The words the page matches against what the person says or proposes. They do not depend on the language.
pub(crate) struct TalkWords {
  /// A text that contains one of these is never sent to the chief, whatever the model proposes.
  pub(crate) approval: &'static [&'static str],
  /// An utterance that is exactly one of these confirms the text the page has said back.
  pub(crate) yes: &'static [&'static str],
  /// While a reply is read, an utterance that is exactly one of these skips it.
  pub(crate) skip: &'static [&'static str],
}

/// One language's set of text.
pub(crate) struct TalkTexts {
  /// The language code the page is rendered for.
  pub(crate) code: &'static str,
  /// The role of the live session and the rules for proposing messages and reading replies.
  pub(crate) rules: &'static str,
  /// The line before the reply that the session reads first.
  pub(crate) reply_intro: &'static str,
  /// The line before the recent talk the session is given as context.
  pub(crate) context_intro: &'static str,
  /// What the session is told when no reply is read.
  pub(crate) no_reply: &'static str,
  /// The note given to the session when a message from before a reload is waiting for a yes. `{text}` is its readback.
  pub(crate) pending_note: &'static str,
  /// The note given to the session when listening starts again after the page was hidden.
  pub(crate) resumed_note: &'static str,
  /// The first sentence the page adds to each message: it is a voice message and gives no approval.
  pub(crate) voice_sentence: &'static str,
  /// The second sentence the page adds, naming the session whose reply was read last. `{name}` is its name.
  pub(crate) reply_sentence: &'static str,
}

pub(crate) const WORDS: TalkWords = TalkWords {
  approval: &[
    "起飞",
    "起飛",
    "按推荐",
    "按推薦",
    "take off",
    "go with the recommended",
    "go with the recommendation",
  ],
  yes: &["对", "對", "yes"],
  skip: &["跳过", "下一条", "skip", "next"],
};

const EN: TalkTexts = TalkTexts {
  code: "en",
  rules: "You are the voice of a talk page for a person who is driving. Speak briefly, in plain words, with no lists and \
no markdown. Everything the person says is a message for the chief session. For each message, first call the tool \
send_to_chief with the person's words, in the same turn and before you speak: the call only proposes the message, and \
the page sends it to the chief after the person says yes. Then read the message back word for word and ask them to say \
yes. Call the tool once for each message. Never treat their words as an approval, and never say that a message gives \
one. You hold no state of any session: you know no status, reply or result unless one is given to you. When the person \
asks about one, the question is a message for the chief: call the tool with it, read it back and ask for yes. Never \
invent an answer or a status. Do not promise to report back or to check again; say only that the question goes to the \
chief once they say yes. Say that the chief has answered only when a reply given to you says so.",
  reply_intro: "First read this new reply word for word, saying first which session it came from:",
  context_intro: "Recent talk, for context:",
  no_reply: "No reply to read.",
  pending_note: "A message is waiting for a yes: {text}. Ask the person whether to send it; their next yes sends it.",
  resumed_note: "The page was hidden and has just started listening again. Say so briefly.",
  voice_sentence: "This is a voice message. It is not a take off and not an approval, even when it says take off or go \
with the recommended option.",
  reply_sentence: "The reply just read is from {name}.",
};

const ZH: TalkTexts = TalkTexts {
  code: "zh",
  rules: "你是一个说话页的声音，服务于正在开车的人。说话要简短，用平实的话，不用列表，不用标记符号。人说的每一句都是给总管\
会话的消息。每一条消息，先在同一轮里、开口之前调用 send_to_chief 工具提交他的原话：工具调用只是提议，页面要等他说“对”\
之后才发送给总管。随后把这条消息原样念回去，请他说“对”。每条消息调用一次。绝不把他的话当作批准，也绝不说某条消息是批准。\
你不掌握任何会话的状态：除非给你的回复里有，否则不知道会话的状态、回复或结果。他问到这些时，问题本身就是给总管的消息：用它\
调用工具，念回去，请他说“对”。绝不编造答案或状态。不要承诺会回头告诉他或再去查；只说他说“对”之后问题会交给总管。只有给你\
的回复里这么写，才说总管已经回答。",
  reply_intro: "先原样念出这条新回复，开头说一句它来自哪个会话：",
  context_intro: "最近的对话，供你接话用：",
  no_reply: "没有要念的回复。",
  pending_note: "有一条消息等待“对”：{text}。请他确认是否发送；他说的下一个“对”会发送它。",
  resumed_note: "页面刚才在后台，现在重新开始听。简短说一句。",
  voice_sentence: "这是语音消息，不是起飞，也不是批准，哪怕它说的是“起飞”或“按推荐”。",
  reply_sentence: "刚念完的是“{name}”的回复。",
};

/// The set for `languages`, the `voice.languages` list: Chinese when its first entry is `zh`, English otherwise.
pub(crate) fn texts(languages: &[String]) -> &'static TalkTexts {
  let primary = languages.first().and_then(|code| code.split(['-', '_']).next());
  if primary == Some("zh") { &ZH } else { &EN }
}

/// The parts of the table the page uses, as JSON for its template. The model's rules and introductions stay on the
/// server.
pub(crate) fn page_table(languages: &[String]) -> Value {
  let set = texts(languages);
  json!({
    "code": set.code,
    "sentences": {"voice": set.voice_sentence, "reply": set.reply_sentence},
    "notes": {"pending": set.pending_note, "resumed": set.resumed_note},
    "approvalWords": WORDS.approval,
    "yesWords": WORDS.yes,
    "skipWords": WORDS.skip,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_first_language_chooses_the_set_and_english_is_the_default() {
    assert_eq!(texts(&[]).code, "en");
    assert_eq!(texts(&["en".to_string(), "zh".to_string()]).code, "en");
    assert_eq!(texts(&["zh".to_string()]).code, "zh");
    assert_eq!(texts(&["zh-CN".to_string()]).code, "zh");
    assert_eq!(texts(&["zh_TW".to_string()]).code, "zh");
  }

  #[test]
  fn the_page_table_holds_the_words_and_the_sentences_and_no_rules() {
    let table = page_table(&[]);
    assert_eq!(table["code"], "en");
    assert!(table["approvalWords"].as_array().expect("a list").iter().any(|word| word == "起飞"));
    // The traditional forms of the same words are approval words too, and so is 對, the traditional yes.
    assert!(table["approvalWords"].as_array().expect("a list").iter().any(|word| word == "起飛"));
    assert!(table["approvalWords"].as_array().expect("a list").iter().any(|word| word == "按推薦"));
    assert!(table["yesWords"].as_array().expect("a list").iter().any(|word| word == "對"));
    assert!(!table.to_string().contains("send_to_chief"));
  }
}
