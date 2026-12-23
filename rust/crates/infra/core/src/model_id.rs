//! The family of a model id: `fable` for `claude-fable-5-1`, and `gpt` for `gpt-5.5`.
//!
//! The usage panel scopes its windows by family, compaction matches a model by family, and the store's compaction
//! note names the family. This module is the one reader of that rule, and of the `claude-` prefix that marks a Claude
//! model id. It also names [`CLAUDE_FAMILIES`] and [`SYNTHETIC_MODEL`].

const CLAUDE_PREFIX: &str = "claude-";

/// The Claude family names: `claude-` followed by one of them is a model id.
pub const CLAUDE_FAMILIES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];

/// The model that Claude Code writes on an assistant message it composes itself, such as an API error notice. No model
/// answered such a message.
pub const SYNTHETIC_MODEL: &str = "<synthetic>";

/// The id after a leading `claude-`, or `None` when `model` is not a Claude model id.
pub fn after_claude_prefix(model: &str) -> Option<&str> {
  model.strip_prefix(CLAUDE_PREFIX)
}

/// Whether `model` is a Claude model id: it starts with `claude-`.
pub fn is_claude(model: &str) -> bool {
  after_claude_prefix(model).is_some()
}

/// The lowercase family of `model`: the segment after a leading `claude-`, else the id's first dash segment.
/// An absent or empty model has no family and returns an empty string.
pub fn family(model: Option<&str>) -> String {
  let Some(model) = model.filter(|model| !model.is_empty()) else {
    return String::new();
  };
  let parts = model.to_lowercase().split('-').map(str::to_string).collect::<Vec<_>>();
  if parts.first().is_some_and(|part| part == "claude") && parts.len() > 1 {
    parts[1].clone()
  } else {
    parts[0].clone()
  }
}
