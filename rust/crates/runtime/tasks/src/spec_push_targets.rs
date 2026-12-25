//! The origin branches that the literal push commands of a task spec write.
//!
//! A command is `git [global options] push [push options] origin <source>:<branch>...`. Prose without that form, a
//! command to another remote, a placeholder destination, a ref outside `refs/heads/` and the `## Out of Scope` section,
//! which forbids what it names, give no branch.

use charliebot_core::git::{GIT_PROGRAM, HEADS_REF_PREFIX, REMOTE_NAME};

const OUT_OF_SCOPE_HEADING: &str = "## Out of Scope";
/// The global git options that take their value as the next word.
const GLOBAL_OPTIONS_WITH_VALUE: [&str; 5] =
  ["-c", "-C", "--git-dir", "--work-tree", "--namespace"];
/// The push options that take their value as the next word.
const PUSH_OPTIONS_WITH_VALUE: [&str; 2] = ["-o", "--push-option"];
/// The quoting and sentence punctuation that may surround a word of a command and is no part of it.
const AROUND_WORD: [char; 25] = [
  '`', '"', '\'', '(', ')', '[', ']', '*', '.', ',', ';', ':', '!', '?', '。', '，', '；', '：',
  '、', '（', '）', '」', '”', '’', '》',
];

/// The punctuation that ends a word with no space after it, as Chinese text writes it.
const FULL_WIDTH_PUNCTUATION: [char; 7] = ['。', '，', '；', '：', '、', '（', '）'];

/// The branches that the push commands of `spec` write, each once, in the order the spec names them.
pub(crate) fn branches(spec: &str) -> Vec<String> {
  let mut found = Vec::new();
  let mut out_of_scope = false;
  for line in spec.replace("\\\n", " ").lines() {
    if line.starts_with("## ") {
      out_of_scope = line.trim_end() == OUT_OF_SCOPE_HEADING;
    }
    if out_of_scope {
      continue;
    }
    for (at, program) in line.match_indices(GIT_PROGRAM) {
      let inside_word = line[..at]
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_alphanumeric() || "-_./".contains(c));
      let rest = &line[at + program.len()..];
      if !inside_word && rest.starts_with(char::is_whitespace) {
        command_branches(&words(rest), &mut found);
      }
    }
  }
  found
}

/// The words of `text`. A `<...>` placeholder stays one word, spaces included.
fn words(text: &str) -> Vec<&str> {
  let mut words = Vec::new();
  let mut start = None;
  let mut placeholder = false;
  let mut quote = None;
  for (at, c) in text.char_indices() {
    match c {
      _ if quote == Some(c) => quote = None,
      '"' | '\''
        if quote.is_none() && !placeholder && (start.is_none() || text[..at].ends_with('=')) =>
      {
        quote = Some(c);
      }
      '<' => placeholder = text[at..].contains('>'),
      '>' => placeholder = false,
      _ => {}
    }
    if c.is_whitespace() && !placeholder && quote.is_none() {
      words.extend(start.take().map(|from| &text[from..at]));
    } else if start.is_none() {
      start = Some(at);
    }
  }
  words.extend(start.map(|from| &text[from..]));
  words
}

/// Add the branches of one command, whose words after `git` are `words`.
fn command_branches(words: &[&str], found: &mut Vec<String>) {
  let mut words = words.iter().copied();
  loop {
    match words.next() {
      Some("push") => break,
      Some(option) if option.starts_with('-') => {
        if GLOBAL_OPTIONS_WITH_VALUE.contains(&option) {
          words.next();
        }
      }
      _ => return,
    }
  }
  loop {
    match words.next() {
      Some(option) if option.starts_with('-') => {
        if PUSH_OPTIONS_WITH_VALUE.contains(&option) {
          words.next();
        }
      }
      Some(remote) if remote.trim_matches(AROUND_WORD) == REMOTE_NAME => break,
      _ => return,
    }
  }
  for word in words {
    if word.starts_with('-') {
      continue;
    }
    let word = word
      .char_indices()
      .find(|(_, c)| FULL_WIDTH_PUNCTUATION.contains(c))
      .map_or(word, |(at, c)| &word[..at + c.len_utf8()]);
    let opened = word.trim_start_matches(AROUND_WORD);
    let refspec = opened.trim_end_matches(AROUND_WORD);
    let Some((source, destination)) = refspec.split_once(':') else {
      return;
    };
    if source.trim_start_matches('+').is_empty() {
      return;
    }
    let branch = destination.strip_prefix(HEADS_REF_PREFIX).unwrap_or(destination);
    let placeholder = branch.contains(['<', '>', '$', '{', '}']);
    let other_namespace =
      destination.starts_with("refs/") && !destination.starts_with(HEADS_REF_PREFIX);
    if !branch.is_empty() && !placeholder && !other_namespace && !found.iter().any(|b| b == branch)
    {
      found.push(branch.to_string());
    }
    // Punctuation after the word ends the command, unless it only closes the word's own quote.
    let closing = &opened[refspec.len()..];
    let quoted = closing.len() == 1 && word.starts_with(closing);
    if !closing.is_empty() && !quoted {
      return;
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn every_command_form_names_its_branches() {
    for (text, expected) in [
      ("git push origin HEAD:refs/heads/refs/topic", &["refs/topic"][..]),
      ("git -C '/work dir' push origin HEAD:topic", &["topic"]),
      ("'git push origin HEAD:topic' then 'stop'", &["topic"]),
      ("Run `git push origin HEAD:topic`.", &["topic"]),
      (
        "- git -c a.insteadOf=git@host: -C /dir push origin abc:refs/heads/topic, then stop.",
        &["topic"],
      ),
      ("```\ngit push --force-with-lease=topic:abc origin +abc:topic\n```", &["topic"]),
      ("git push -u -o ci.skip origin a:one \"b:two\" c:three; d:four", &["one", "two", "three"]),
      ("git push \\\n  origin HEAD:topic", &["topic"]),
      ("先运行 git push origin HEAD:topic。然后停止", &["topic"]),
      ("git push origin <the commit>:topic", &["topic"]),
    ] {
      assert_eq!(branches(text), expected, "{text}");
    }
  }

  #[test]
  fn what_is_no_literal_push_to_an_origin_branch_is_left_alone() {
    for text in [
      "git push origin HEAD:<this run's own branch>",
      "git push origin HEAD:refs/heads/${BRANCH} HEAD:{branch}",
      "git push origin v1:refs/tags/v1 HEAD:refs/notes/review",
      "git push upstream HEAD:topic",
      "git push origin topic",
      "git push origin :topic",
      "Then push the result to origin: topic.",
      "## Out of Scope\n- `git push origin HEAD:topic`",
    ] {
      assert!(branches(text).is_empty(), "{text}: {:?}", branches(text));
    }
  }
}
