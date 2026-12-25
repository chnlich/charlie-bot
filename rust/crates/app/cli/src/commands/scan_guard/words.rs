//! The shell words that the scan-guard rule modules share: a word's bare text, the wrappers that may precede a command's
//! name, and the options and counts that a wrapper may take before its command. This module reads no other scan-guard
//! module, so `shell`, `search_paths` and `scan_guard` can each use it without a module cycle.

use charliebot_core::str_methods;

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
