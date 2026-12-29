//! Where a shell expansion starts in a text.

/// The expansions of one word: whether one sits inside double quotes, and `Command::expansion_sites`.
#[derive(Default)]
pub(super) struct Marks {
  pub(super) expanded: bool,
  pub(super) sites: Vec<usize>,
  pub(super) substitutions: Vec<usize>,
}

/// Whether `character` starts a shell expansion before `next`.
pub(super) fn expansion_starts(character: char, next: Option<char>) -> bool {
  match character {
    '`' => true,
    '$' => next.is_some_and(|next| {
      next == '('
        || next == '{'
        || next == '_'
        || next.is_ascii_alphanumeric()
        || matches!(next, '@' | '*' | '#' | '?' | '-' | '$' | '!')
    }),
    _ => false,
  }
}

/// Whether `text` contains an unescaped parameter, command or backtick expansion.
pub(super) fn has_unescaped_expansion(text: &str) -> bool {
  let mut characters = text.chars().peekable();
  while let Some(character) = characters.next() {
    if character == '\\' {
      characters.next();
    } else if expansion_starts(character, characters.peek().copied()) {
      return true;
    }
  }
  false
}
