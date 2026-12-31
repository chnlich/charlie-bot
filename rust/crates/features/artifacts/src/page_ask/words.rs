//! A run's tool calls in plain words, and the answer's text made safe to show: the note under an answer is built from
//! the calls the run made, never from what the model says it did.

use std::fs::File;
use std::path::Path;
use std::sync::LazyLock;

use charliebot_compat::file_urls;
use charliebot_core::event_types::{
  GLOB_TOOL, GREP_TOOL, READ_TOOL, SHELL_TOOL, TOOL_INPUT_FILE_PATH,
};
use charliebot_core::running_release::BINARY_NAME;
use regex::{Captures, Regex};
use serde_json::Value;

use super::jobs::Lookup;

/// The most characters of one command shown.
const COMMAND_CHARS: usize = 60;

static ISSUE_LITERAL: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r#""([A-Z][A-Z0-9]*-[0-9]+)""#).expect("the issue pattern compiles"));

fn name_of(path: &str) -> &str {
  path.trim_end_matches('/').rsplit('/').next().unwrap_or(path)
}

fn cut(text: String) -> String {
  match text.char_indices().nth(COMMAND_CHARS) {
    Some((end, _)) => format!("{}...", &text[..end]),
    None => text,
  }
}

/// `charliebot git-read <repository> log -- a/b.py` reads as `git log b.py`; a URL as its last segment.
fn command_words(command: &str) -> String {
  // The query is long and quoted: name the issues it asks for.
  if command.contains("charliebot linear read") {
    let mut issues: Vec<&str> = Vec::new();
    for found in ISSUE_LITERAL.captures_iter(command) {
      let issue = found.get(1).map_or("", |issue| issue.as_str());
      if !issues.contains(&issue) {
        issues.push(issue);
      }
    }
    return cut(format!("linear {}", issues.join(", ")).trim_end().to_string());
  }
  let words: Vec<&str> =
    command.split_whitespace().map(|word| word.trim_matches(['\'', '"'])).collect();
  if let [BINARY_NAME, "git-read", repository, subcommand, rest @ ..] = words.as_slice() {
    let subject =
      rest.iter().rev().find(|word| !word.starts_with('-') && word.contains(['/', '.']));
    let subject = subject.map_or_else(|| name_of(repository), |word| name_of(word));
    return cut(format!("git {subcommand} {subject}"));
  }
  let rest = words.strip_prefix(&[BINARY_NAME][..]).unwrap_or(&words[..]);
  let shown: Vec<&str> = rest
    .iter()
    .map(|word| match word.starts_with("https://") {
      true => name_of(word.split('?').next().unwrap_or(word)),
      false => word,
    })
    .collect();
  cut(shown.join(" "))
}

/// The lookup that one tool call makes, or `None` for a read of the page itself.
pub(super) fn lookup(tool: &str, input: &Value, page: &Path) -> Option<Lookup> {
  let field = |name: &str| input[name].as_str().unwrap_or_default();
  let plain = |text: String| Some(Lookup { text, href: None });
  match tool {
    READ_TOOL => {
      let path = field(TOOL_INPUT_FILE_PATH);
      (Path::new(path) != page).then(|| Lookup {
        text: name_of(path).to_string(),
        href: Some(format!("{}{}", file_urls::FILE_SERVER_MOUNT, encode_path(path))),
      })
    }
    GREP_TOOL => plain(cut(format!("search “{}” in {}", field("pattern"), name_of(field("path"))))),
    GLOB_TOOL => plain(cut(format!("list {}", field("pattern")))),
    SHELL_TOOL => plain(command_words(field("command"))),
    other => plain(other.to_string()),
  }
}

/// The step shown while the call runs.
pub(super) fn step(tool: &str, lookup: &Lookup) -> String {
  match tool {
    READ_TOOL => format!("read {}", lookup.text),
    _ => lookup.text.clone(),
  }
}

fn encode_path(path: &str) -> String {
  path
    .replace('%', "%25")
    .replace(' ', "%20")
    .replace('#', "%23")
    .replace('?', "%3F")
    .replace('(', "%28")
    .replace(')', "%29")
}

/// Whether a link stays a link: a web or mail address, or a file-server link to a file or directory that the server can
/// read. A file-server link with a scheme and host is held to the same rule.
fn served(link: &str) -> bool {
  let web = ["http://", "https://", "mailto:"].iter().any(|scheme| link.starts_with(scheme));
  if web && !link.contains(&format!("{}/", file_urls::FILE_SERVER_MOUNT)) {
    return true;
  }
  if !web && !link.starts_with(&format!("{}/", file_urls::FILE_SERVER_MOUNT)) {
    return false;
  }
  let Ok(Some(path)) = file_urls::host_file(Some(link)) else { return false };
  path.is_dir() || (path.is_file() && File::open(path).is_ok())
}

static INLINE_LINK: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r#"!?\[((?:[^\[\]]|\[[^\[\]]*\])*)\]\(\s*<?((?:[^()\s<>]|\([^()\s]*\))*)>?(?:\s+(?:"[^"]*"|'[^']*'|\([^()]*\)))?\s*\)"#)
    .expect("the inline link pattern compiles")
});
static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(?m)^ {0,3}\[[^\]\n]+\]:\s*<?([^\s>]+)>?.*$")
    .expect("the reference pattern compiles")
});
static AUTOLINK: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"<([A-Za-z][A-Za-z0-9+.-]+:[^\s<>]*)>").expect("the autolink pattern compiles")
});

/// The markdown `answer` with each link that the file server does not serve as plain text. The page shows an image as a
/// link (`artifact-comments-ask.js`), so showing the answer fetches nothing.
pub(super) fn safe_links(answer: &str) -> String {
  let inline = INLINE_LINK.replace_all(answer, |found: &Captures<'_>| match served(&found[2]) {
    true => found[0].trim_start_matches('!').to_string(),
    false => found[1].to_string(),
  });
  let references = REFERENCE.replace_all(&inline, |found: &Captures<'_>| {
    if served(&found[1]) { found[0].to_string() } else { String::new() }
  });
  AUTOLINK
    .replace_all(&references, |found: &Captures<'_>| {
      if served(&found[1]) { found[0].to_string() } else { found[1].to_string() }
    })
    .into_owned()
}
