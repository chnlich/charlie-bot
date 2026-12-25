//! The text a reply posts: the session's own text with each inline markdown link written in the platform's link
//! form, and the `<...>` tokens a split of that text keeps whole. Only Slack's form converts — `[label](url)` and
//! `[label](<url>)` holding an http(s) address become `<url|label>` — so a Discord or Feishu reply posts byte for
//! byte as written. Code spans, fenced code blocks, Slack's own `<...>` tokens, bare addresses and `[text]` without
//! a URL all post as written.

use std::borrow::Cow;
use std::ops::Range;

use crate::session_line::slack_link_name;

/// The pieces of an over-limit `line`: `limit`-character cuts, or — when `keep_tokens` — cuts that never fall
/// inside a `<...>` token. A token longer than `limit` cuts like any text: no post may exceed the limit.
pub(crate) fn hard_cuts(line: &str, limit: usize, keep_tokens: bool) -> Vec<String> {
  let tokens = if keep_tokens { link_tokens(line) } else { Vec::new() };
  if tokens.is_empty() {
    return char_cuts(line, limit);
  }
  let mut pieces = Vec::new();
  let mut pos = 0;
  for token in tokens {
    if token.start > pos {
      char_cuts_into(&line[pos..token.start], limit, &mut pieces);
    }
    char_cuts_into(&line[token.clone()], limit, &mut pieces);
    pos = token.end;
  }
  if pos < line.len() {
    char_cuts_into(&line[pos..], limit, &mut pieces);
  }
  pieces
}

fn char_cuts(text: &str, limit: usize) -> Vec<String> {
  let mut pieces = Vec::new();
  char_cuts_into(text, limit, &mut pieces);
  pieces
}

fn char_cuts_into(text: &str, limit: usize, pieces: &mut Vec<String>) {
  let characters: Vec<char> = text.chars().collect();
  pieces.extend(characters.chunks(limit).map(|cut| cut.iter().collect::<String>()));
}

/// The `<...>` tokens of `line` — the links and mentions a hard cut of the line keeps whole — as byte ranges,
/// sorted and non-overlapping. A token holds no line break.
fn link_tokens(line: &str) -> Vec<Range<usize>> {
  let bytes = line.as_bytes();
  let mut spans = Vec::new();
  let mut i = 0;
  while i < bytes.len() {
    if bytes[i] == b'<'
      && let Some(end) = token_end(line, i)
    {
      spans.push(i..end);
      i = end;
      continue;
    }
    i += 1;
  }
  spans
}

/// `text` with each well-formed inline markdown link holding an http(s) address written in Slack's `<url|label>`
/// form; links too large for one post keep their source text.
pub(crate) fn slack_form(text: &str, limit: usize) -> Cow<'_, str> {
  let bytes = text.as_bytes();
  let mut out: Option<String> = None;
  let mut plain = 0;
  let mut escape_end = 0;
  let mut i = 0;
  while i < bytes.len() {
    if (i == 0 || bytes[i - 1] == b'\n')
      && let Some(end) = fenced_end(text, i)
    {
      i = end;
      continue;
    }
    match bytes[i] {
      b'\\' => {
        escape_end = (i + 2).min(bytes.len());
        i = escape_end;
      }
      b'`' => i = code_span_end(text, i).unwrap_or_else(|| i + backtick_run(bytes, i)),
      b'<' => i = token_end(text, i).unwrap_or(i + 1),
      // A `[` after an unescaped `!` opens an image, which posts as written; `\!` leaves a plain `!`.
      b'[' if i == 0 || bytes[i - 1] != b'!' || escape_end == i => match markdown_link(text, i) {
        Some(link) if link.convertible(text) => {
          let token = link.slack(text);
          if token.chars().count() > limit {
            i = link.end;
            continue;
          }
          let out = out.get_or_insert_with(|| String::with_capacity(text.len()));
          out.push_str(&text[plain..i]);
          out.push_str(&token);
          plain = link.end;
          i = link.end;
        }
        _ => i += 1,
      },
      _ => i += 1,
    }
  }
  match out {
    Some(mut out) => {
      out.push_str(&text[plain..]);
      Cow::Owned(out)
    }
    None => Cow::Borrowed(text),
  }
}

/// An inline markdown link: the byte ranges of its label and destination, and the offset just past its `)`.
struct MdLink {
  label: Range<usize>,
  url: Range<usize>,
  end: usize,
}

impl MdLink {
  /// Whether the link converts: a non-empty label and an http(s) destination, the only address a Slack link
  /// takes here. A destination holding a backslash — an escape the URL would post literally — stays as written.
  fn convertible(&self, text: &str) -> bool {
    let url = &text[self.url.clone()];
    !self.label.is_empty() && !url.contains('\\') && http_url(url)
  }

  /// The link in Slack's form: `<url|label>`, the URL's `&` escaped and each character that would end the form
  /// percent-encoded, the label escaped as the session line escapes a name.
  fn slack(&self, text: &str) -> String {
    let url = slack_url(&text[self.url.clone()]);
    let label = slack_link_name(&text[self.label.clone()]);
    format!("<{url}|{label}>")
  }
}

/// The inline link that opens at `open` (`text[open] == '['`): `[label](url)` or `[label](<url>)`, a bare
/// destination holding balanced parentheses. A label holds `]` only escaped or balanced and no line break; a
/// title or any other content after the destination leaves no link. None when the text is not well-formed.
fn markdown_link(text: &str, open: usize) -> Option<MdLink> {
  let bytes = text.as_bytes();
  let len = bytes.len();
  let mut j = open + 1;
  let mut depth = 1usize;
  let label_start = j;
  let label_end = loop {
    if j >= len {
      return None;
    }
    match bytes[j] {
      b'\\' => j += 2,
      b'[' => {
        depth += 1;
        j += 1;
      }
      b']' => {
        depth -= 1;
        j += 1;
        if depth == 0 {
          break j - 1;
        }
      }
      b'\n' | b'\r' => return None,
      _ => j += 1,
    }
  };
  // The destination opens at once after the `]`; whitespace before `(` leaves the text as written.
  if j >= len || bytes[j] != b'(' {
    return None;
  }
  j += 1;
  while j < len && matches!(bytes[j], b' ' | b'\t') {
    j += 1;
  }
  let (url, mut k) = if j < len && bytes[j] == b'<' {
    let start = j + 1;
    let mut k = start;
    loop {
      if k >= len {
        return None;
      }
      match bytes[k] {
        b'>' => break,
        b'<' | b'\n' | b'\r' => return None,
        _ => k += 1,
      }
    }
    (start..k, k + 1)
  } else {
    let start = j;
    let mut k = j;
    let mut parens = 0usize;
    loop {
      if k >= len {
        return None;
      }
      match bytes[k] {
        b'\\' => k += 2,
        b'(' => {
          parens += 1;
          k += 1;
        }
        b')' => {
          if parens == 0 {
            break;
          }
          parens -= 1;
          k += 1;
        }
        b' ' | b'\t' | b'\n' | b'\r' => break,
        _ => k += 1,
      }
    }
    (start..k, k)
  };
  // Only whitespace may sit between the destination and the `)`; a title or other content leaves it as written.
  while k < len && bytes[k].is_ascii_whitespace() {
    k += 1;
  }
  if k >= len || bytes[k] != b')' {
    return None;
  }
  Some(MdLink { label: label_start..label_end, url, end: k + 1 })
}

/// Whether `url` is an http(s) address, the only destination a Slack link takes here.
fn http_url(url: &str) -> bool {
  let bytes = url.as_bytes();
  (bytes.len() > 8 && bytes[..8].eq_ignore_ascii_case(b"https://"))
    || (bytes.len() > 7 && bytes[..7].eq_ignore_ascii_case(b"http://"))
}

/// The URL of a Slack `<url|label>` link: `&` escaped and each character that would end the form — `|`, `<`, `>`
/// and whitespace — percent-encoded.
fn slack_url(url: &str) -> String {
  let mut out = String::with_capacity(url.len());
  for ch in url.chars() {
    match ch {
      '&' => out.push_str("&amp;"),
      '|' => out.push_str("%7C"),
      '<' => out.push_str("%3C"),
      '>' => out.push_str("%3E"),
      ' ' => out.push_str("%20"),
      '\t' => out.push_str("%09"),
      ch if ch.is_whitespace() => out.push_str("%20"),
      ch => out.push(ch),
    }
  }
  out
}

/// The end of the code span that opens at `start` (`text[start]` is a backtick): the next run of the same length.
/// None when no run of that length follows — the backticks are then literal text.
fn code_span_end(text: &str, start: usize) -> Option<usize> {
  let bytes = text.as_bytes();
  let run = backtick_run(bytes, start);
  let mut j = start + run;
  while j < bytes.len() {
    if bytes[j] == b'`' {
      let close = backtick_run(bytes, j);
      if close == run {
        return Some(j + close);
      }
      j += close;
    } else {
      j += 1;
    }
  }
  None
}

/// The length of the backtick run at `start`.
fn backtick_run(bytes: &[u8], start: usize) -> usize {
  bytes[start..].iter().take_while(|&&b| b == b'`').count()
}

/// The end of the fenced code block that opens at `start`, a line start: its closing fence line or the end of the
/// text. None when the line does not open a fence — fewer than three backticks or tildes, or a deeper indent.
fn fenced_end(text: &str, start: usize) -> Option<usize> {
  let bytes = text.as_bytes();
  let (indent, j) = indent_of(bytes, start);
  if indent == 4 || j >= bytes.len() || (bytes[j] != b'`' && bytes[j] != b'~') {
    return None;
  }
  let fence = bytes[j];
  let run = bytes[j..].iter().take_while(|&&b| b == fence).count();
  if run < 3 {
    return None;
  }
  let info_start = j + run;
  let line_end =
    bytes[info_start..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |p| info_start + p);
  // A backtick fence's info string holds no backtick; a tilde fence's holds anything.
  if fence == b'`' && bytes[info_start..line_end].contains(&b'`') {
    return None;
  }
  let mut pos = if line_end < bytes.len() { line_end + 1 } else { bytes.len() };
  while pos < bytes.len() {
    if let Some(end) = closing_fence_end(text, pos, fence, run) {
      return Some(end);
    }
    pos = next_line(text, pos);
  }
  Some(bytes.len())
}

/// The end of the closing fence line at `pos`, a line start: up to three spaces, a run of at least `run` of
/// `fence`, then only spaces or tabs to the line's end. None when the line does not close the block.
fn closing_fence_end(text: &str, pos: usize, fence: u8, run: usize) -> Option<usize> {
  let bytes = text.as_bytes();
  let (indent, j) = indent_of(bytes, pos);
  if indent == 4 || j >= bytes.len() || bytes[j] != fence {
    return None;
  }
  let mut k = j;
  while k < bytes.len() && bytes[k] == fence {
    k += 1;
  }
  if k - j < run {
    return None;
  }
  while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
    k += 1;
  }
  if k < bytes.len() && bytes[k] != b'\n' {
    return None;
  }
  Some(if k < bytes.len() { k + 1 } else { k })
}

/// The count of leading spaces at `start`, capped at four, and the offset just past them.
fn indent_of(bytes: &[u8], start: usize) -> (usize, usize) {
  let mut j = start;
  let mut indent = 0;
  while j < bytes.len() && bytes[j] == b' ' && indent < 4 {
    j += 1;
    indent += 1;
  }
  (indent, j)
}

/// The start of the line after the one holding `pos`.
fn next_line(text: &str, pos: usize) -> usize {
  let bytes = text.as_bytes();
  bytes[pos..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |p| pos + p + 1)
}

/// The end of the `<...>` token at `start` of `line` (`line[start] == '<'`): its head runs to `|` or `>` with no
/// whitespace, `<` or line break, and a `|` label runs to `>` with no `<` or line break. None when it is not a
/// token — Slack's links, mentions and broadcasts all fit this shape.
fn token_end(text: &str, start: usize) -> Option<usize> {
  let bytes = text.as_bytes();
  let mut j = start + 1;
  loop {
    if j >= bytes.len() {
      return None;
    }
    match bytes[j] {
      b'|' => return label_end(text, j + 1),
      b'>' => return Some(j + 1),
      b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c | b'<' => return None,
      _ => j += 1,
    }
  }
}

/// The end of a `<url|label>` token's label: the first `>` after `start`, with no `<` or line break inside.
fn label_end(text: &str, start: usize) -> Option<usize> {
  let bytes = text.as_bytes();
  let mut j = start;
  loop {
    if j >= bytes.len() {
      return None;
    }
    match bytes[j] {
      b'>' => return Some(j + 1),
      b'\n' | b'\r' | b'<' => return None,
      _ => j += 1,
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// `text` in Slack's posted form.
  fn slack(text: &str) -> String {
    slack_form(text, usize::MAX).into_owned()
  }

  #[test]
  fn a_markdown_link_posts_in_slacks_form() {
    assert_eq!(
      slack("see [the docs](https://example.com/docs) now"),
      "see <https://example.com/docs|the docs> now"
    );
    assert_eq!(slack("[a](<https://x>)"), "<https://x|a>");
    assert_eq!(slack("[x](HTTPS://Example.com/A)"), "<HTTPS://Example.com/A|x>");
  }

  #[test]
  fn the_label_is_escaped_as_the_session_line_escapes_a_name() {
    assert_eq!(slack("[a & <b> | c](https://x)"), "<https://x|a &amp; &lt;b&gt; ¦ c>");
    assert_eq!(slack("[it's \"fine\"](https://x)"), "<https://x|it's \"fine\">");
  }

  #[test]
  fn the_url_escapes_ampersand_and_percent_encodes_the_form_breakers() {
    assert_eq!(slack("[x](https://e.com/?a=1&b=2)"), "<https://e.com/?a=1&amp;b=2|x>");
    assert_eq!(slack("[x](https://e.com/a|b>c<d)"), "<https://e.com/a%7Cb%3Ec%3Cd|x>");
    assert_eq!(slack("[x](<https://e.com/a b>)"), "<https://e.com/a%20b|x>");
    assert_eq!(slack("[x](https://e.com/a%20b)"), "<https://e.com/a%20b|x>");
  }

  #[test]
  fn a_url_with_balanced_parentheses_keeps_all_of_it() {
    assert_eq!(slack("[x](https://e.com/a(b)c)"), "<https://e.com/a(b)c|x>");
    assert_eq!(slack("[x](https://e.com/a(b(c)d)e)"), "<https://e.com/a(b(c)d)e|x>");
    // An unbalanced `)` ends the destination; the rest is plain text.
    assert_eq!(slack("[x](https://e.com/a)b)"), "<https://e.com/a|x>b)");
  }

  #[test]
  fn two_links_on_one_line_and_a_link_in_a_list_item_convert() {
    assert_eq!(slack("[a](https://a) and [b](https://b)"), "<https://a|a> and <https://b|b>");
    assert_eq!(
      slack("- [docs](https://d)\n- [more](https://m)"),
      "- <https://d|docs>\n- <https://m|more>"
    );
  }

  #[test]
  fn a_label_holds_brackets_only_escaped_or_balanced() {
    assert_eq!(slack("[a\\]b](https://x)"), "<https://x|a\\]b>");
    assert_eq!(slack("[a [b] c](https://x)"), "<https://x|a [b] c>");
    assert_eq!(slack("[a [b](https://y) c](https://x)"), "<https://x|a [b](https://y) c>");
  }

  #[test]
  fn code_and_slacks_own_tokens_post_as_written() {
    assert_eq!(slack("`[a](https://x)`"), "`[a](https://x)`");
    assert_eq!(slack("`` `[a](https://x)` ``"), "`` `[a](https://x)` ``");
    assert_eq!(slack("```\n[a](https://x)\n```"), "```\n[a](https://x)\n```");
    assert_eq!(slack("~~~\n[a](https://x)\n~~~"), "~~~\n[a](https://x)\n~~~");
    assert_eq!(slack("<https://x|a>"), "<https://x|a>");
    assert_eq!(slack("<https://x>"), "<https://x>");
    assert_eq!(slack("<https://x|see [a](https://y)>"), "<https://x|see [a](https://y)>");
    assert_eq!(slack("@here <@U123>"), "@here <@U123>");
  }

  #[test]
  fn text_that_is_not_a_well_formed_link_posts_as_written() {
    for text in [
      "https://example.com",
      "[text]",
      "[text](ftp://x)",
      "[text](/relative/path)",
      "[text](https://x \"a title\")",
      "![alt](https://x/img.png)",
      "[](https://x)",
      "[a](https://x",
      "[a](https://)",
      "[a] (https://x)",
      "[a\nb](https://x)",
      "\\[a](https://x)",
    ] {
      assert_eq!(slack(text), text, "{text:?}");
    }
  }

  #[test]
  fn an_escaped_bang_still_lets_the_link_convert() {
    // The `\!` stays as written; only the link's form changes.
    assert_eq!(slack("\\![a](https://x)"), "\\!<https://x|a>");
    assert_eq!(slack("![a](https://x)"), "![a](https://x)");
  }

  #[test]
  fn a_backslash_before_unicode_preserves_the_following_link() {
    assert_eq!(slack(r"\文 [a](https://x)"), r"\文 <https://x|a>");
  }
}
