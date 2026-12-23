//! The code a shell line runs, without the text it only carries: a command name inside a memo
//! heredoc, a search pattern, a message or a comment runs nothing.

use std::sync::OnceLock;

use regex::Regex;

/// `input` without heredoc bodies, quoted text, comments and descriptor duplications (`2>&1`).
/// A body or quoted text handed to a shell (`bash`, `ssh`, `sh -c`) stays, as does double-quoted
/// text holding a `$(...)` substitution. Dropped quoted text leaves `Q`, so a flag keeps its value.
pub(super) fn executed_code(input: &str) -> String {
  let script = without_data_heredocs(input);
  let script = descriptor_duplication_regex().replace_all(&script, "");
  let mut code = String::new();
  let mut chars = script.chars().peekable();
  let mut previous = '\n';
  while let Some(next) = chars.next() {
    match next {
      '\\' => {
        code.push(next);
        code.extend(chars.next());
      }
      '#' if previous.is_whitespace() => while chars.next_if(|c| *c != '\n').is_some() {},
      '\'' | '"' => {
        let mut body = String::new();
        while let Some(c) = chars.next().filter(|c| *c != next) {
          body.push(c);
          if c == '\\' && next == '"' {
            body.extend(chars.next());
          }
        }
        let segment = code.rsplit(['|', '&', ';', '\n']).next().unwrap_or_default();
        if quoted_script_regex().is_match(segment) || (next == '"' && body.contains("$(")) {
          code.push(' ');
          code.push_str(&body);
          code.push(' ');
        } else {
          code.push('Q');
        }
      }
      _ => code.push(next),
    }
    previous = next;
  }
  code
}

fn without_data_heredocs(input: &str) -> String {
  let mut kept = Vec::new();
  let mut end_tag: Option<&str> = None;
  for line in input.lines() {
    if let Some(tag) = end_tag {
      if line.trim() == tag {
        end_tag = None;
      }
      continue;
    }
    kept.push(line);
    if let Some(found) = heredoc_regex().captures(line) {
      let command = &line[..found.get(0).expect("the whole match exists").start()];
      if !shell_reader_regex().is_match(command) {
        end_tag = found.get(1).map(|tag| tag.as_str());
      }
    }
  }
  kept.join("\n")
}

fn heredoc_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(r#"(?:^|[^<])<<-?\s*['"\\]?([A-Za-z_]\w*)"#)
      .expect("the heredoc expression is valid")
  })
}

fn shell_reader_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(r"(?:^|[\s/;|&(])(?:ssh|sh|bash|zsh)(?:\s|$)")
      .expect("the shell reader expression is valid")
  })
}

fn quoted_script_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX.get_or_init(|| {
    Regex::new(r"\bssh\s|\b(?:ba|z)?sh\s+-\w*c\s").expect("the quoted script expression is valid")
  })
}

fn descriptor_duplication_regex() -> &'static Regex {
  static REGEX: OnceLock<Regex> = OnceLock::new();
  REGEX
    .get_or_init(|| Regex::new(r"\d*>&\d").expect("the descriptor duplication expression is valid"))
}
