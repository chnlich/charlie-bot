use std::sync::LazyLock;

use regex::Regex;

pub const FILE: &str = "skills/writing-style/genres/model-text.md";

pub fn mentions_path(text: &str) -> bool {
  static PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^\w.-])(?:(?:prompts|skills|memory/entries)/|(?:AGENTS|CLAUDE)\.md\b)")
      .expect("valid instruction path pattern")
  });
  PATH.is_match(text)
}
