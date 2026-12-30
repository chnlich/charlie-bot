//! A registered body, which is Slack mrkdwn, as the standard markdown that Slack's `slack_send_message` tool takes, so
//! that readers see the message the operator approved.
//!
//! Converted: `<url|label>` links, `*bold*` and `~strike~`, `>>>` quotes, and code fences (on their own lines, with no
//! language). The blank line that ends a list or a quote is added, because markdown joins the next line onto it. Text
//! that mrkdwn shows literally and markdown would read as markup is escaped. Mentions (`<@U…>`), channel references and
//! bare URLs pass unchanged.

/// The marks around the index of a segment that no line rule may touch.
const OPEN: char = '\u{E000}';
const CLOSE: char = '\u{E001}';

/// `body` in standard markdown.
pub(crate) fn from_mrkdwn(body: &str) -> String {
  let mut kept = Vec::new();
  let skeleton = protect(body, &mut kept);
  let mut text = lines(&skeleton);
  // Newest first: a link's label may hold the placeholder of an older segment.
  for (index, segment) in kept.iter().enumerate().rev() {
    text = text.replace(&format!("{OPEN}{index}{CLOSE}"), segment);
  }
  text
}

fn keep(kept: &mut Vec<String>, out: &mut String, segment: String) {
  out.push_str(&format!("{OPEN}{}{CLOSE}", kept.len()));
  kept.push(segment);
}

fn unescape(code: &str) -> String {
  code.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// `text` with its code, links, references and URLs replaced by placeholders.
fn protect(text: &str, kept: &mut Vec<String>) -> String {
  let mut out = String::new();
  let mut rest = text;
  while let Some(first) = rest.chars().next() {
    if let Some(after) = rest.strip_prefix("```")
      && let Some(end) = after.find("```")
    {
      let code = &after[..end];
      let code = code.strip_prefix('\n').unwrap_or(code);
      let code = unescape(code.strip_suffix('\n').unwrap_or(code));
      if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
      }
      keep(kept, &mut out, format!("```\n{code}\n```"));
      rest = &after[end + 3..];
      if !rest.is_empty() && !rest.starts_with('\n') {
        out.push('\n');
      }
      continue;
    }
    if first == '`'
      && let Some(end) = rest[1..].find(['`', '\n'])
      && end > 0
      && rest[1 + end..].starts_with('`')
    {
      keep(kept, &mut out, unescape(&rest[..end + 2]));
      rest = &rest[end + 2..];
      continue;
    }
    if first == '<'
      && let Some(end) = rest.find(['>', '\n'])
      && rest[end..].starts_with('>')
    {
      let inner = &rest[1..end];
      let is_url =
        ["http://", "https://", "mailto:"].iter().any(|scheme| inner.starts_with(scheme));
      if is_url || inner.starts_with(['@', '#', '!']) {
        let segment = match inner.split_once('|') {
          Some((url, label)) if is_url => {
            let label = inline(&protect(label, kept)).replace('[', "\\[").replace(']', "\\]");
            format!("[{label}]({})", url.replace('(', "%28").replace(')', "%29"))
          }
          _ => rest[..=end].to_string(),
        };
        keep(kept, &mut out, segment);
        rest = &rest[end + 1..];
        continue;
      }
    }
    if rest.starts_with("http://") || rest.starts_with("https://") {
      let run = rest.find(|c: char| c.is_whitespace() || "<>|`".contains(c)).unwrap_or(rest.len());
      let url = rest[..run].trim_end_matches(['*', '_', '~', '.', ',']);
      keep(kept, &mut out, url.to_string());
      rest = &rest[url.len()..];
      continue;
    }
    out.push(first);
    rest = &rest[first.len_utf8()..];
  }
  out
}

#[derive(Clone, Copy, PartialEq)]
enum Block {
  List,
  Quote,
  Other,
}

fn block_of(line: &str) -> Block {
  let line = line.trim_start();
  if line.starts_with('>') || line.starts_with("&gt;") {
    return Block::Quote;
  }
  let number = line.trim_start_matches(|c: char| c.is_ascii_digit());
  let numbered =
    number.len() < line.len() && (number.starts_with(". ") || number.starts_with(") "));
  if numbered || ["- ", "* ", "+ "].iter().any(|marker| line.starts_with(marker)) {
    Block::List
  } else {
    Block::Other
  }
}

/// The line rules over the protected text.
fn lines(text: &str) -> String {
  let mut out: Vec<String> = Vec::new();
  let mut previous = Block::Other;
  let mut previous_blank = true;
  let mut quoting = false;
  for line in text.split('\n') {
    let mut line = line.to_string();
    if quoting {
      line = format!("> {line}");
    } else if let Some(first) =
      line.strip_prefix(">>>").or_else(|| line.strip_prefix("&gt;&gt;&gt;"))
    {
      quoting = true;
      line = format!("> {}", first.trim_start());
    }
    let blank = line.trim().is_empty();
    let block = block_of(&line);
    let continues = previous == Block::List && line.starts_with(char::is_whitespace);
    if !blank && previous != Block::Other && block != previous && !continues {
      out.push(String::new());
      previous_blank = true;
    }
    out.push(line_markup(&line, previous_blank));
    if !continues {
      previous = block;
    }
    previous_blank = blank;
  }
  out.join("\n")
}

/// One line with its markup converted, and what markdown would read as a heading or a rule escaped.
fn line_markup(line: &str, after_blank: bool) -> String {
  let body = line.trim_start();
  let indent = &line[..line.len() - body.len()];
  let trimmed = body.trim_end();
  let rule = ['-', '=', '*', '_'].into_iter().any(|mark| {
    !trimmed.is_empty()
      && trimmed.chars().all(|c| c == mark)
      && (trimmed.len() >= 3 || (!after_blank && matches!(mark, '-' | '=')))
  });
  if rule {
    return format!("{indent}\\{}", inline(body));
  }
  if let Some(rest) = body.strip_prefix("* ") {
    return format!("{indent}* {}", inline(rest));
  }
  let hashes = body.len() - body.trim_start_matches('#').len();
  let heading =
    (1..=6).contains(&hashes) && body[hashes..].chars().next().is_none_or(char::is_whitespace);
  let escape = if heading { "\\" } else { "" };
  format!("{indent}{escape}{}", inline(body))
}

/// The inline markup of one line.
fn inline(line: &str) -> String {
  let chars: Vec<char> = line.chars().collect();
  let single = |at: usize, mark: char| {
    chars[at] == mark
      && (at == 0 || chars[at - 1] != mark)
      && chars.get(at + 1).is_none_or(|next| *next != mark)
  };
  // The marks that mrkdwn reads as a pair: an opener before text and a closer after it, neither inside a word.
  let mut paired = vec![false; chars.len()];
  for mark in ['*', '~'] {
    let mut at = 0;
    while at < chars.len() {
      let opens = single(at, mark)
        && (at == 0 || !chars[at - 1].is_ascii_alphanumeric())
        && chars.get(at + 1).is_some_and(|next| !next.is_whitespace());
      let close = opens
        .then(|| {
          (at + 2..chars.len()).find(|&end| {
            single(end, mark)
              && !chars[end - 1].is_whitespace()
              && chars.get(end + 1).is_none_or(|next| !next.is_ascii_alphanumeric())
          })
        })
        .flatten();
      if let Some(end) = close {
        paired[at] = true;
        paired[end] = true;
        at = end;
      }
      at += 1;
    }
  }
  let mut out = String::new();
  for (at, &c) in chars.iter().enumerate() {
    let next = chars.get(at + 1).copied();
    match c {
      '*' | '~' if paired[at] => out.extend([c, c]),
      '*' | '~' => out.extend(['\\', c]),
      '_' if !single(at, '_') => out.push_str("\\_"),
      '\\' if next.is_some_and(|next| next.is_ascii_punctuation()) => out.push_str("\\\\"),
      '(' if at > 0 && chars[at - 1] == ']' => out.push_str("\\("),
      _ => out.push(c),
    }
  }
  out
}

#[cfg(test)]
mod tests {
  use super::from_mrkdwn;

  #[test]
  fn mrkdwn_markup_becomes_the_markdown_that_reads_the_same() {
    for (mrkdwn, markdown) in [
      ("<https://example.test/a_(b)|the *plan*>", "[the **plan**](https://example.test/a_%28b%29)"),
      ("<@U0SYNTHETIC> *重要*：已完成 ~旧~", "<@U0SYNTHETIC> **重要**：已完成 ~~旧~~"),
      ("- one\n- two\nafter", "- one\n- two\n\nafter"),
      ("> quoted\nmine", "> quoted\n\nmine"),
      (">>> a\nb", "> a\n> b"),
      ("a*b*c ~5 min __init__ *.rs", "a\\*b\\*c \\~5 min \\_\\_init\\_\\_ \\*.rs"),
      ("# 1 item\ntitle\n---", "\\# 1 item\ntitle\n\\---"),
      ("see:```a *b* &lt;c&gt;```end", "see:\n```\na *b* <c>\n```\nend"),
      ("`x*y*` https://example.test/a~b/c*d", "`x*y*` https://example.test/a~b/c*d"),
      ("[x](y)", "[x]\\(y)"),
    ] {
      assert_eq!(from_mrkdwn(mrkdwn), markdown, "{mrkdwn}");
    }
  }
}
