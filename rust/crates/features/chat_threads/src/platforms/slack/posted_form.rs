//! Whether a message text that Slack returns is the text of a posted body. Slack rewrites a post in two ways: `&`, `<`
//! and `>` come back as entities, and a link written bare comes back as `<url>` or `<url|label>`. Only these are undone.

use crate::platforms::slack::draft_display::unescape;

/// The schemes Slack puts before a bare address or domain that it links.
const ADDED_SCHEMES: [&str; 3] = ["http://", "https://", "mailto:"];

/// Whether `posted`, as Slack returns it, is `body`, as it was sent to Slack.
pub(crate) fn is_posted_body(posted: &str, body: &str) -> bool {
  let body = unescape(body);
  let mut body = body.as_str();
  let mut posted = posted;
  // Slack escapes every `<` of the text, so each `<` it returns opens a `<...>` token.
  while let Some(open) = posted.find('<') {
    let Some(length) = posted[open..].find('>') else { break };
    let close = open + length;
    let Some(rest) = body.strip_prefix(&unescape(&posted[..open])) else {
      return false;
    };
    let after = &posted[close + 1..];
    let Some(rest) = strip_token(rest, &posted[open..=close], after) else {
      return false;
    };
    body = rest;
    posted = after;
  }
  body == unescape(posted)
}

/// `body` after what `token` stands for at its start: the token itself when the body wrote it, else the bare link that
/// Slack turned into it. `after` is the returned text that follows the token.
fn strip_token<'a>(body: &'a str, token: &str, after: &str) -> Option<&'a str> {
  if let Some(rest) = body.strip_prefix(&unescape(token)) {
    return Some(rest);
  }
  let inner = &token[1..token.len() - 1];
  let (url, label) = match inner.split_once('|') {
    Some((url, label)) => (unescape(url), Some(unescape(label))),
    None => (unescape(inner), None),
  };
  if !ADDED_SCHEMES.iter().any(|scheme| url.starts_with(scheme)) {
    return None;
  }
  // A label that is not the address itself is a link that the body did not write bare.
  if let Some(label) = &label
    && *label != url
    && !ADDED_SCHEMES.iter().any(|scheme| url.strip_prefix(scheme) == Some(label))
  {
    return None;
  }
  // Slack ends a link before punctuation, never inside a word or a path: such a text links another address.
  if after.starts_with(|next: char| next.is_ascii_alphanumeric() || next == '/') {
    return None;
  }
  body.strip_prefix(&url).or_else(|| body.strip_prefix(&label?))
}

#[cfg(test)]
mod tests {
  use super::is_posted_body;

  #[test]
  fn what_slack_returns_for_a_body_is_that_body() {
    for (posted, body) in [
      ("see <https://e.com/a>.", "see https://e.com/a."),
      ("<https://e.com/?a=1&amp;b=2>, then", "https://e.com/?a=1&b=2, then"),
      ("(<https://e.com/a|e.com/a>)", "(https://e.com/a)"),
      ("at <http://e.com|e.com> now", "at e.com now"),
      ("mail <mailto:a@e.com|a@e.com>", "mail a@e.com"),
      ("[docs](<https://e.com/d>)", "[docs](https://e.com/d)"),
      ("a &amp; b &lt;c&gt; &lt;https&gt;", "a & b <c> <https>"),
      (
        "<@U1> see <https://e.com/x?a=1&amp;b=2|the docs>",
        "<@U1> see <https://e.com/x?a=1&b=2|the docs>",
      ),
    ] {
      assert!(is_posted_body(posted, body), "{posted:?} is {body:?}");
    }
  }

  #[test]
  fn a_text_with_another_word_target_or_punctuation_is_not_that_body() {
    for (posted, body) in [
      ("read <https://e.com/a>", "see https://e.com/a"),
      ("see <https://e.com/b>", "see https://e.com/a"),
      ("see <https://e.com/a>/b", "see https://e.com/a/b"),
      ("see <https://other.com|e.com>", "see e.com"),
      ("see <http://e.com|e.com>", "see https://e.com"),
      ("see <https://e.com/a|the docs>", "see https://e.com/a"),
      ("see <https://e.com/a>!", "see https://e.com/a."),
      ("see <https://e.com/a>", "see https://e.com/a."),
      ("a &amp; b", "a and b"),
    ] {
      assert!(!is_posted_body(posted, body), "{posted:?} is not {body:?}");
    }
  }
}
