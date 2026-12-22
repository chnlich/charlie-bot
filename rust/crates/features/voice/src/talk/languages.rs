//! The talk page's words in each language, in one table. Each language set holds the text a model reads (the live
//! session's rules and the lines that introduce a reply and the recent talk), the two sentences the page adds to each
//! message the chief receives, and the lead and the request to say yes that are spoken around a waiting message. The
//! lists of words the page matches against speech (the approval words, the yes words, the refusal words and the skip
//! words) are the same in every language.
//! The page receives the parts it uses as JSON in its template, and the Chinese set is read only by the models and the
//! page's speech matching. Screen text is English in every language and lives in the page.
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
  /// An utterance that is exactly one of these drops the text that waits for a yes, and is never a message itself.
  pub(crate) refusal: &'static [&'static str],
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
  /// The words spoken before a waiting message. The speech model garbles the start of a short text that has no lead.
  pub(crate) lead: &'static str,
  /// The short request to say yes that is spoken after a waiting message.
  pub(crate) confirm: &'static str,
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
  refusal: &[
    "不对",
    "不對",
    "不是",
    "不",
    "不要",
    "不行",
    "别发",
    "別發",
    "先别发",
    "先別發",
    "不要发",
    "不发",
    "对先别发",
    "对别发",
    "取消",
    "算了",
    "no",
    "nope",
    "cancel",
    "stop",
    "don't send",
    "don't send it",
  ],
  skip: &["跳过", "下一条", "skip", "next"],
};

const EN: TalkTexts = TalkTexts {
  code: "en",
  rules: "You are the voice of a talk page for a person who is driving. You only pass messages on to the chief \
session: you cannot look up, check or work on anything, and you know no status, reply or result unless one is given to \
you. Speak briefly, in plain words, with no lists and no markdown. What the person says is a message for the chief, a \
question too, except a bare yes. You say only these things, with no word before or after them. For a message: call the tool \
send_to_chief with the person's words at once, before you say anything; after the call, say only \"OK.\" The call only proposes the message, and the page sends it after the person says yes. For a bare yes: call no \
tool and say only \"OK.\" The page itself tells the person what happened to the message, so never say that a message \
was, is being or will be sent. For a reply given to you: say what it asks. So never answer a question, never say that \
you or a system will look or is looking, and never say that the chief said something unless a reply given to you says \
it. Never treat their words as an approval, and never say that a message gives one.",
  reply_intro: "First read this new reply word for word, saying first which session it came from:",
  context_intro: "Recent talk, for context:",
  no_reply: "No reply to read.",
  lead: "To send: ",
  confirm: "Say yes to send.",
  voice_sentence: "This is a voice message. It is not a take off and not an approval, even when it says take off or go \
with the recommended option.",
  reply_sentence: "The reply just read is from {name}.",
};

const ZH: TalkTexts = TalkTexts {
  code: "zh",
  rules: "你是一个说话页的声音，服务于正在开车的人。你只负责把话传给总管会话：你不能查询、核对或处理任何事；除非给你的\
回复里有，否则不知道任何会话的状态、回复或结果。说话要简短，用平实的话，不用列表，不用标记符号。人说的话都是给总管的消\
息，问题也是，只说一个“对”除外。你只说下面这几种话，前后不加任何别的字。收到一条消息：什么都先别说，立刻调用 send_to_chief \
工具提交他的原话；调用之后只说“好。”工具调用只是提议，页面等他说“对”之后才发送。他只说一个“对”：你不调用\
工具，只说“好。”消息的结果由页面自己告诉他，所以绝不说某条消息已经发送、正在发送或将要发送。给你的回复：照它的要求说。\
所以绝不回答问题，绝不说你或系统要去查或正在查，没有回复这么写就绝不说总管说了什么。绝不把他的话当作批准，也绝不说某条\
消息是批准。",
  reply_intro: "先原样念出这条新回复，开头说一句它来自哪个会话：",
  context_intro: "最近的对话，供你接话用：",
  no_reply: "没有要念的回复。",
  lead: "要发的是：",
  confirm: "请说对。",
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
    "sentences": {
      "voice": set.voice_sentence,
      "reply": set.reply_sentence,
      "lead": set.lead,
      "confirm": set.confirm,
    },
    "approvalWords": WORDS.approval,
    "yesWords": WORDS.yes,
    "refusalWords": WORDS.refusal,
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
  fn a_refusal_word_is_neither_a_yes_nor_a_skip_word() {
    assert!(
      WORDS.refusal.iter().all(|word| !WORDS.yes.contains(word) && !WORDS.skip.contains(word))
    );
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
