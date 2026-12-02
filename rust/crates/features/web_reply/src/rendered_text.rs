//! The text a reader sees in a Markdown source. The citation check compares a quote and a settled text by their
//! match key, so a quote of the rendered text matches the Markdown it came from. Inline markup and whitespace are
//! layout, not content; every other character is content and must match.

/// The key both sides of the citation check compare by: the rendered text with whitespace removed.
pub(crate) fn match_key(text: &str) -> String {
  strip_inline_markup(text).chars().filter(|ch| !ch.is_whitespace()).collect()
}

/// Removes the inline markup class: code-span backticks, emphasis and strong markers, and link or image syntax
/// around its visible text. An underscore inside a word is content (`snake_case`), so only a boundary one goes.
fn strip_inline_markup(text: &str) -> String {
  let chars: Vec<char> = text.chars().collect();
  let mut out = String::with_capacity(text.len());
  let mut index = 0;
  while index < chars.len() {
    let ch = chars[index];
    match ch {
      '`' | '*' => index += 1,
      '_' if !inside_word(&chars, index) => index += 1,
      '!' if chars.get(index + 1) == Some(&'[') && link_form(&chars, index + 1).is_some() => index += 1,
      '[' => match link_form(&chars, index) {
        Some((text_end, after_target)) => {
          out.extend(&chars[index + 1..text_end]);
          index = after_target;
        }
        None => {
          out.push(ch);
          index += 1;
        }
      },
      _ => {
        out.push(ch);
        index += 1;
      }
    }
  }
  out
}

fn inside_word(chars: &[char], index: usize) -> bool {
  index > 0 && chars[index - 1].is_alphanumeric() && chars.get(index + 1).is_some_and(|next| next.is_alphanumeric())
}

/// A link `[text](target)` that opens at `open`: the index of its closing `]` and the index just after its `)`.
fn link_form(chars: &[char], open: usize) -> Option<(usize, usize)> {
  let text_end = open + 1 + chars[open + 1..].iter().position(|ch| *ch == ']')?;
  if chars.get(text_end + 1) != Some(&'(') {
    return None;
  }
  let target_end = text_end + 2 + chars[text_end + 2..].iter().position(|ch| *ch == ')')?;
  Some((text_end, target_end + 1))
}

#[cfg(test)]
mod tests {
  use super::match_key;

  #[test]
  fn strong_and_emphasis_markers_are_layout() {
    let source = match_key("- **Superseded code**: delete it in the same change.");
    assert!(source.contains(&match_key("Superseded code: delete it in the same change.")));
    assert_eq!(match_key("*a* __b__"), "ab");
  }

  #[test]
  fn code_span_backticks_and_link_syntax_keep_their_visible_text() {
    assert!(match_key("Run `cargo test` first.").contains(&match_key("Run cargo test first.")));
    assert!(match_key("See [the plan](artifacts/plan.html) now.").contains(&match_key("See the plan now.")));
    assert!(match_key("![chart](a.png) shows it").contains(&match_key("chart shows it")));
  }

  #[test]
  fn a_word_internal_underscore_and_a_changed_word_are_content() {
    assert_ne!(match_key("snake_case"), match_key("snakecase"));
    assert_ne!(match_key("delete it in the same change."), match_key("delete it in the next change."));
    assert_eq!(match_key("[unclosed text"), "[unclosedtext");
  }
}
