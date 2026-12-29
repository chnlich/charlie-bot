//! The shell words that the scan-guard rule modules share: a word's bare text, the wrappers that may precede a command's
//! name, the options and counts that a wrapper may take before its command, and the value of a variable that a text sets
//! once. This module reads no other scan-guard
//! module, so `shell`, `search_paths` and `scan_guard` can each use it without a module cycle.

use charliebot_core::str_methods;
use regex::Regex;

use crate::commands::shell_lexer::{self, SUBSTITUTION, command_start};

/// The shortest literal session-id prefix that identifies one session: every session id is a UUID, whose first eight
/// hex characters are enough to name it.
const SESSION_PREFIX_MIN: usize = 8;

/// A word with its quote characters removed: the text it means as a bare argument.
pub(super) fn strip_quotes(word: &str) -> String {
  word.chars().filter(|character| !matches!(character, '"' | '\'')).collect()
}

/// The wrappers that may precede a command's name. The glob rule and the search-path rule both skip them.
pub(super) const WRAPPERS: &[&str] = &["sudo", "timeout", "nice", "ionice", "time", "env"];

/// An option (`-n`, `--glob`) or a count with an optional unit (`5`, `10s`), which a wrapper may take before its
/// command.
pub(super) fn is_option_or_count(word: &str) -> bool {
  if let Some(name) = word.strip_prefix("--").or_else(|| word.strip_prefix('-')) {
    return !name.is_empty() && name.chars().all(str_methods::is_word_char);
  }
  let digits = word.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(word);
  !digits.is_empty() && digits.chars().all(|character| character.is_ascii_digit())
}

/// Whether a session component's literal prefix names one session: at least [`SESSION_PREFIX_MIN`] characters, all hex
/// digits or hyphens, which is how an agent spells a session id prefix. A prefix that short or shaped differently
/// could match many sessions, so it stays a wildcard.
pub(super) fn names_one_session(component: &str) -> bool {
  let prefix: String =
    component.chars().take_while(|character| !matches!(character, '*' | '?' | '[')).collect();
  prefix.len() >= SESSION_PREFIX_MIN
    && prefix.chars().all(|character| character.is_ascii_hexdigit() || character == '-')
}

/// Whether a session component names its sessions: one id or id prefix, or a brace list of them such as
/// `{0123abcd,4567cdef}*`.
pub(super) fn names_sessions(component: &str) -> bool {
  let Some(list) = component.strip_prefix('{') else {
    return names_one_session(component);
  };
  list.strip_suffix('*').unwrap_or(list).strip_suffix('}').is_some_and(|items| {
    items.split(',').all(|item| {
      let prefix = item.strip_suffix('*').unwrap_or(item);
      names_one_session(prefix)
        && prefix.chars().all(|character| character.is_ascii_hexdigit() || character == '-')
    })
  })
}

/// The name in a word that is exactly `$NAME` or `${NAME}`.
pub(super) fn referenced_name(word: &str) -> Option<&str> {
  let rest = word.strip_prefix('$')?;
  let name = rest.strip_prefix('{').map_or(Some(rest), |braced| braced.strip_suffix('}'))?;
  (!name.is_empty() && name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())).then_some(name)
}

/// The value of `name` when `text` shows it: one `NAME=<literal>` command of its own, at the start of a line or after
/// `;` or `&&`, no other use of the word `NAME` than `$NAME` and `${NAME}`, and no `eval`, `source` or `.`. The literal
/// may start with `$HOME/` or `~/`.
pub(super) fn once_set_value(text: &str, name: &str) -> Option<String> {
  let word = Regex::new(&format!(r"\b{name}\b")).expect("a variable name makes a valid pattern");
  let other_uses = word.find_iter(text).filter(|found| {
    let before = &text[..found.start()];
    !(before.ends_with('$') || before.ends_with("${") && text[found.end()..].starts_with('}'))
  });
  if other_uses.count() != 1 {
    return None;
  }
  let assignment = Regex::new(&format!(
    r#"(?:^|\n|;|&&)[ \t]*{name}=("[^"\n]*"|'[^'\n]*'|[^\s;&|()<>'"]+)[ \t]*(?:$|\n|;|&&)"#
  ))
  .expect("a variable name makes a valid pattern");
  let value = assignment.captures(text)?.get(1)?.as_str();
  if value.starts_with("'~") || value.starts_with("\"~") || value.starts_with("'$HOME/") {
    return None;
  }
  let value = strip_quotes(value);
  let literal = value.strip_prefix("$HOME/").or_else(|| value.strip_prefix("~/")).unwrap_or(&value);
  if literal.contains(['$', '`', '\\', SUBSTITUTION]) {
    return None;
  }
  // The lexer reads no command inside quotes or a heredoc body, so an assignment there is not found.
  let commands = shell_lexer::commands(text).ok()?;
  let runs_other_text = commands.iter().any(|command| {
    command_start(&command.words).is_some_and(|start| {
      command.words[start..]
        .iter()
        .find(|word| !matches!(word.as_str(), "builtin" | "command"))
        .is_some_and(|word| matches!(word.as_str(), "eval" | "source" | "."))
    })
  });
  let prefix = format!("{name}=");
  let set_here = commands.iter().any(|command| {
    command.scope.is_empty()
      && matches!(command.words.as_slice(), [only] if only.starts_with(&prefix))
  });
  (set_here && !runs_other_text).then_some(value)
}
