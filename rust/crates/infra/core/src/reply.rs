//! The reply rules the channel crates share: the reply budget, and the counting of Han and Latin text that the reply
//! language checks compare.
//!
//! The rules live here because the crates that apply them — `features/chat_threads` for the chat channels and
//! `features/web_reply` for the web channel — may depend only on infra and runtime, so neither can hold the rule for
//! the other. `prompts/thread_reply_format.md` and `prompts/web_reply.md` state the same budget to the agent.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::regex_classes::{compile_automata_regex, compile_regex};

/// The readback key that flags a reply whose text is over the budget.
pub const OVER_BUDGET_FIELD: &str = "over_budget";

/// The reply budget in characters: `prompts/thread_reply_format.md` puts anything past it on a page.
pub const REPLY_BUDGET_CHARS: usize = 500;

/// Whether a reply of `chars` characters is over the budget.
pub fn is_over_budget(chars: usize) -> bool {
  chars > REPLY_BUDGET_CHARS
}

// The web reply's count: the Han characters and Latin letters of a text, with fenced code, inline code, URLs and
// paths left out. Its verdicts stay in `features/web_reply`; only the count is shared.
static WEB_CODE_FENCE_RE: LazyLock<Regex> =
  LazyLock::new(|| compile_automata_regex(r"(?s)```.*?```"));
static WEB_INLINE_CODE_RE: LazyLock<Regex> = LazyLock::new(|| compile_automata_regex(r"`[^`]*`"));
static WEB_URL_RE: LazyLock<Regex> =
  LazyLock::new(|| compile_automata_regex(r"\(?https?://\S+\)?"));
static WEB_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(^|[^\p{L}\p{N}_])([~/][\p{L}\p{N}_./-]+)")
    .expect("the hard-coded path regex is valid")
});
static WEB_LATIN_RE: LazyLock<Regex> = LazyLock::new(|| compile_automata_regex(r"[A-Za-z]"));

/// The Han characters and Latin letters of `text`, with fenced code, inline code, URLs and paths left out.
pub fn han_and_latin(text: &str) -> (usize, usize) {
  let mut body = text.to_owned();
  for pattern in [&*WEB_CODE_FENCE_RE, &*WEB_INLINE_CODE_RE, &*WEB_URL_RE] {
    body = pattern.replace_all(&body, " ").into_owned();
  }
  body = WEB_PATH_RE
    .replace_all(&body, |captures: &Captures<'_>| {
      format!(
        "{} ",
        captures.get(1).expect("the path regex captures its preceding character").as_str()
      )
    })
    .into_owned();
  (count_matches(&HAN_RE, &body), count_matches(&WEB_LATIN_RE, &body))
}

fn count_matches(pattern: &Regex, text: &str) -> usize {
  pattern.find_iter(text).count()
}

// The thread reply's count: the Han characters and Latin words of a text, with code, quotes, mentions, links, paths,
// emoji codes and bare URLs left out. A Latin word starts with a letter and continues with letters or apostrophes.

/// The whitespace characters `\s` names, as character-class contents for a class that also names other characters:
/// `regex_classes`' rewrite cannot nest its own class inside one. The set is its `WHITESPACE`, without the brackets.
const WHITE_SPACE: &str = "\\x{0009}-\\x{000d}\\x{001c}-\\x{0020}\\x{0085}\\x{00a0}\\x{1680}\\x{2000}-\\x{200a}\\x{2028}\\x{2029}\\x{202f}\\x{205f}\\x{3000}";

static BODY_FENCE_RE: LazyLock<Regex> =
  LazyLock::new(|| compile_automata_regex(r"(?s)```.*?(```|$)"));
static BODY_INLINE_CODE_RE: LazyLock<Regex> =
  LazyLock::new(|| compile_automata_regex(r"`[^`\n]*`"));
static BODY_QUOTE_LINE_RE: LazyLock<Regex> =
  LazyLock::new(|| compile_automata_regex(r"(?m)^\s*(?:&gt;|>).*$"));
static BODY_QUOTED_SPAN_RE: LazyLock<Regex> =
  LazyLock::new(|| compile_automata_regex(r#"[“「『][^”」』\n]*[”」』]|"[^"\n]*""#));
static BODY_MENTION_RE: LazyLock<Regex> = LazyLock::new(|| compile_automata_regex(r"<[@#!][^>]*>"));
static BODY_ANGLE_LINK_RE: LazyLock<Regex> =
  LazyLock::new(|| compile_automata_regex(r"<(?:https?|mailto)[^>|]*(?:\|[^>]*)?>"));
static BODY_LINK_TARGET_RE: LazyLock<Regex> =
  LazyLock::new(|| compile_automata_regex(r"\]\([^)]*\)"));
static BODY_URL_RE: LazyLock<Regex> =
  LazyLock::new(|| compile_automata_regex(&format!(r"https?://[^{WHITE_SPACE}<>）)]+")));
static BODY_EMOJI_RE: LazyLock<Regex> =
  LazyLock::new(|| compile_automata_regex(r":[a-z0-9_+\-]+:"));
static BODY_PATH_RE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
  compile_regex(&format!(r"(?:^|(?<=[{WHITE_SPACE}(（]))[~.]?/?[\w.\-]+(?:/[\w.\-]+)+"))
});
static HAN_RE: LazyLock<Regex> = LazyLock::new(|| compile_automata_regex(r"[㐀-䶿一-鿿]"));
static LATIN_WORD_RE: LazyLock<Regex> =
  LazyLock::new(|| compile_automata_regex(r"[A-Za-z][A-Za-z']+"));

/// The fewest Han characters or Latin words for a message to set a language by itself.
const MIN_MESSAGE_CHARS: usize = 5;
/// The fewest counted units, Han characters plus Latin words, for a reply to show a language.
const MIN_REPLY_CHARS: usize = 8;
/// The largest Han share of a reply's counted characters that still reads as English.
const MAX_REPLY_HAN_SHARE: f64 = 0.05;

/// The languages a reply check tells apart.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum ReplyLanguage {
  /// Chinese.
  Chinese,
  /// English, also the default when nothing sets a language.
  English,
}

impl ReplyLanguage {
  /// The code form a refusal detail carries.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Chinese => "zh",
      Self::English => "en",
    }
  }

  /// The name a person reads in a refusal message.
  pub fn name(self) -> &'static str {
    match self {
      Self::Chinese => "Chinese",
      Self::English => "English",
    }
  }
}

/// What sets a thread's expected reply language.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanguageBasis {
  /// A new person message after the bot's own last post sets it by itself.
  Message,
  /// The thread's messages that are not the bot's own set it together, alerts and other bots included.
  Thread,
  /// The bot's own posts set it, the thread's messages showing none.
  OwnPosts,
  /// Nothing set a language: English is the default.
  Default,
}

impl LanguageBasis {
  /// The code form a refusal detail carries.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Message => "message",
      Self::Thread => "thread",
      Self::OwnPosts => "own_posts",
      Self::Default => "default",
    }
  }
}

/// One message of a thread for the language decision: its text, and whether it is the bot's own post or a person's.
pub struct LanguageMessage<'a> {
  pub text: &'a str,
  /// The bot's own post, by any of its sessions.
  pub own: bool,
  /// A person's post: neither the bot's own nor another bot's.
  pub person: bool,
}

/// A reply held for its language: the language it must post in, what sets that language, and the language it shows.
pub struct LanguageHold {
  /// The language the reply must post in.
  pub expected: ReplyLanguage,
  /// What sets the expected language.
  pub basis: LanguageBasis,
  /// The language the reply text shows.
  pub reply: ReplyLanguage,
}

/// The language the thread expects a reply in, and what sets it — or None when the thread leaves it unclear and the
/// reply posts.
struct Expected {
  language: ReplyLanguage,
  basis: LanguageBasis,
}

/// Whether `reply` must post in the language the thread sets: `Some(hold)` when the reply's language differs from the
/// expected one, `None` when it posts — the thread expects no language, the reply shows none, or they match.
/// `messages` are the thread's messages before the reply, oldest first.
pub fn language_hold(messages: &[LanguageMessage], reply: &str) -> Option<LanguageHold> {
  let expected = expected_language(messages)?;
  let got = reply_language(reply)?;
  (got != expected.language).then_some(LanguageHold {
    expected: expected.language,
    basis: expected.basis,
    reply: got,
  })
}

/// The language the thread expects, and what sets it. New person messages after the bot's own last post decide first:
/// when they set one language between them, that is it, and two languages leave the reply's language open. Otherwise
/// the thread's messages that are not the bot's own decide together, alerts and other bots included; when they show
/// none, the bot's own posts decide; two languages leave it open, and none at all defaults to English.
fn expected_language(messages: &[LanguageMessage]) -> Option<Expected> {
  let last_own = messages.iter().rposition(|message| message.own);
  let mut set = HashSet::new();
  for message in
    messages.iter().skip(last_own.map_or(0, |index| index + 1)).filter(|message| message.person)
  {
    if let Some(language) = message_language(message.text) {
      set.insert(language);
    }
  }
  match set.len() {
    0 => {}
    1 => {
      return Some(Expected {
        language: set.into_iter().next().expect("the set holds one language"),
        basis: LanguageBasis::Message,
      });
    }
    // Two new messages in two languages leave the reply's language open.
    _ => return None,
  }
  for own in [false, true] {
    let mut set = HashSet::new();
    for message in messages.iter().filter(|message| message.own == own) {
      if let Some(language) = trace_language(message.text) {
        set.insert(language);
      }
    }
    match set.len() {
      0 => {}
      1 => {
        return Some(Expected {
          language: set.into_iter().next().expect("the set holds one language"),
          basis: if own { LanguageBasis::OwnPosts } else { LanguageBasis::Thread },
        });
      }
      _ => return None,
    }
  }
  Some(Expected { language: ReplyLanguage::English, basis: LanguageBasis::Default })
}

/// The language a single message sets by itself: Chinese when its Han characters reach half its Latin words, English
/// when it has no Han and enough Latin words, else none.
fn message_language(text: &str) -> Option<ReplyLanguage> {
  let (han, words) = counts(text);
  if han >= MIN_MESSAGE_CHARS && han as f64 >= words as f64 / 2.0 {
    return Some(ReplyLanguage::Chinese);
  }
  if han == 0 && words >= MIN_MESSAGE_CHARS {
    return Some(ReplyLanguage::English);
  }
  None
}

/// The language a message shows for the thread's trace, short ones included: two Han characters make it Chinese, three
/// Latin words and no Han make it English, else none.
fn trace_language(text: &str) -> Option<ReplyLanguage> {
  let (han, words) = counts(text);
  if han >= 2 {
    return Some(ReplyLanguage::Chinese);
  }
  if han == 0 && words >= 3 {
    return Some(ReplyLanguage::English);
  }
  None
}

/// The language a reply shows: English when its Han share of the counted characters is under the maximum, Chinese
/// when its Han characters reach its Latin words, else unclear — and a very short reply shows none.
fn reply_language(text: &str) -> Option<ReplyLanguage> {
  let (han, words) = counts(text);
  let total = han + words;
  if total < MIN_REPLY_CHARS {
    return None;
  }
  if (han as f64) < MAX_REPLY_HAN_SHARE * total as f64 {
    return Some(ReplyLanguage::English);
  }
  if han >= words {
    return Some(ReplyLanguage::Chinese);
  }
  None
}

/// The Han characters and Latin words of `text`: `body` first leaves out code, quotes, mentions, links, paths, emoji
/// codes and bare URLs, which carry no language of their own.
fn counts(text: &str) -> (usize, usize) {
  let body = message_body(text);
  (count_matches(&HAN_RE, &body), count_matches(&LATIN_WORD_RE, &body))
}

/// `text` with each span that carries no language replaced by one space.
fn message_body(text: &str) -> String {
  let mut body = text.to_owned();
  for pattern in [
    &*BODY_FENCE_RE,
    &*BODY_INLINE_CODE_RE,
    &*BODY_QUOTE_LINE_RE,
    &*BODY_QUOTED_SPAN_RE,
    &*BODY_MENTION_RE,
    &*BODY_ANGLE_LINK_RE,
    &*BODY_LINK_TARGET_RE,
    &*BODY_URL_RE,
    &*BODY_EMOJI_RE,
  ] {
    body = pattern.replace_all(&body, " ").into_owned();
  }
  BODY_PATH_RE.replace_all(&body, " ").into_owned()
}

#[cfg(test)]
mod tests {
  use super::*;

  fn person(text: &str) -> LanguageMessage<'_> {
    LanguageMessage { text, own: false, person: true }
  }

  fn other_bot(text: &str) -> LanguageMessage<'_> {
    LanguageMessage { text, own: false, person: false }
  }

  fn own(text: &str) -> LanguageMessage<'_> {
    LanguageMessage { text, own: true, person: false }
  }

  /// The hold `messages` and `reply` produce, as `(expected, basis, reply)` codes.
  fn hold(
    messages: &[LanguageMessage],
    reply: &str,
  ) -> Option<(&'static str, &'static str, &'static str)> {
    language_hold(messages, reply)
      .map(|hold| (hold.expected.as_str(), hold.basis.as_str(), hold.reply.as_str()))
  }

  #[test]
  fn a_new_person_message_sets_the_language_by_itself() {
    let chinese = [person("这个改动解决了线程语言的问题，需要再检查一下")];
    assert_eq!(hold(&chinese, "好的，我来检查这个改动。"), None);
    assert_eq!(
      hold(&chinese, "Sure, let me check that for you right now."),
      Some(("zh", "message", "en"))
    );

    let english = [person("this change fixes the thread language problem, please check")];
    assert_eq!(hold(&english, "Sounds good, checking now."), None);
    assert_eq!(hold(&english, "好的，我来检查这个改动。"), Some(("en", "message", "zh")));
  }

  #[test]
  fn two_new_messages_in_two_languages_leave_the_reply_open() {
    let messages =
      [person("这个改动需要再检查一下"), person("this change needs another look please")];
    assert_eq!(hold(&messages, "好的，我来检查。"), None);
    assert_eq!(hold(&messages, "Sure, checking now."), None);
  }

  #[test]
  fn a_message_without_a_language_falls_to_the_thread() {
    // A bare mention, a link and a number set no language; the thread's English alert decides.
    let messages = [
      other_bot("build 42 failed on main, see https://ci.example.test/run/42 for the log"),
      person("<@U_BOT>"),
      person("see [the run](https://ci.example.test/run/42)"),
    ];
    assert_eq!(hold(&messages, "The fix is on the branch, tests pass."), None);
    assert_eq!(
      hold(&messages, "修复已经推到分支上了，测试都通过了。"),
      Some(("en", "thread", "zh"))
    );
  }

  #[test]
  fn the_thread_decides_over_the_bot_own_posts() {
    // Only the bot's own posts show a language: they decide, and the thread pass shows none first.
    let messages = [own("上次的部署已经完成，服务恢复正常运行了"), person("<@U_BOT> status?")];
    assert_eq!(
      hold(&messages, "All good, the deploy finished cleanly and every check passed."),
      Some(("zh", "own_posts", "en"))
    );
    assert_eq!(hold(&messages, "部署完成了，一切正常。"), None);
  }

  #[test]
  fn nothing_anywhere_defaults_to_english() {
    let messages = [person("<@U_BOT>"), other_bot("ping")];
    assert_eq!(hold(&messages, "Here is the answer you asked for, all checked."), None);
    assert_eq!(hold(&messages, "这是你要的答案，请查收。"), Some(("en", "default", "zh")));
  }

  #[test]
  fn a_mixed_thread_leaves_the_reply_open() {
    // Two alerts in two languages and a bare mention: no new message sets a language, and the thread's trace shows
    // both, so either reply language posts.
    let messages = [
      other_bot("部署完成了，所有检查都通过了"),
      other_bot("the nightly build passed on every shard"),
      person("<@U_BOT>"),
    ];
    assert_eq!(hold(&messages, "Great, all green then."), None);
    assert_eq!(hold(&messages, "太好了，全部通过了。"), None);
  }

  #[test]
  fn a_reply_in_the_wrong_language_is_held_with_its_own_language_named() {
    let messages = [person("this change needs a second look before it lands")];
    assert_eq!(hold(&messages, "好的，我再看一遍这个改动。"), Some(("en", "message", "zh")));
  }

  #[test]
  fn a_very_short_or_language_free_reply_posts() {
    let messages = [person("this change needs a second look before it lands")];
    assert_eq!(hold(&messages, "ok"), None);
    assert_eq!(hold(&messages, ":+1:"), None);
    assert_eq!(hold(&messages, "got it, thanks!"), None);
  }

  #[test]
  fn code_links_paths_mentions_emoji_and_quotes_carry_no_language() {
    // Every span that carries no language is stripped: only the English words count.
    let reply = "See `const x = \"中文\"` and ```rust\n// 中文注释\nfn main() {}\n``` \
      plus https://example.com/中文 and /home/user/中文/file.rs and <@U123> :smile: \
      and \"quoted 中文\" and [label](https://example.com/中文)\n> quoted 中文 line";
    let (han, words) = counts(reply);
    assert_eq!(han, 0, "no Han character survives the stripping");
    assert!(words >= 5, "the English words count: {words}");
  }

  #[test]
  fn a_han_name_does_not_make_a_reply_chinese() {
    // Two Han characters of a name among many English words: too few for the reply to read as Chinese, so it posts.
    let reply = "I checked the 张三 migration and it ran cleanly on every shard.";
    let messages = [person("please check the migration status for me")];
    assert_eq!(hold(&messages, reply), None);
  }

  #[test]
  fn han_and_latin_counts_letters_with_its_own_stripping() {
    // The web check's units: letters, not words, and its own strip set.
    assert_eq!(han_and_latin("你好 world"), (2, 5));
    assert_eq!(han_and_latin("`code` https://a.b/c ~/x/y"), (0, 0));
    // Its inline code pattern spans newlines and its fence needs a closing fence.
    assert_eq!(han_and_latin("`a\nb` tail"), (0, 4));
    assert_eq!(han_and_latin("```unclosed 中文\nmore"), (2, 12));
  }
}
