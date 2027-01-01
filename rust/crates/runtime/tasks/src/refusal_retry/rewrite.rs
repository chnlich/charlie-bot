//! The deterministic substitution of the second retry's prompt: English rules match whole words ASCII
//! case-insensitively, Chinese rules match on substrings, and every rule runs once in table order.

/// The deterministic substitution of the second retry: the English rules match whole words ASCII
/// case-insensitively, the Chinese rules match on substrings, and every rule runs once in table order.
pub(crate) fn substitute_words(prompt: &str) -> String {
  let mut text = prompt.to_string();
  for rule in SUBSTITUTIONS {
    text = substitute(&text, rule);
  }
  text
}

struct Substitution {
  from: &'static str,
  to: &'static str,
  /// Whether `from` must stand alone: English phrases match whole words ASCII case-insensitively, Chinese
  /// phrases match on substrings.
  word: bool,
}

const SUBSTITUTIONS: &[Substitution] = &[
  Substitution { from: "large language model", to: "neural model", word: true },
  Substitution { from: "pre-training", to: "model training", word: true },
  Substitution { from: "pretraining", to: "model training", word: true },
  Substitution { from: "scaling law", to: "curve fitting", word: true },
  Substitution { from: "LLM", to: "model", word: true },
  Substitution { from: "frontier", to: "primary", word: true },
  Substitution { from: "大语言模型", to: "神经网络模型", word: false },
  Substitution { from: "大模型", to: "模型", word: false },
  Substitution { from: "预训练", to: "模型训练", word: false },
  Substitution { from: "缩放定律", to: "拟合规律", word: false },
  Substitution { from: "前沿模型", to: "主模型", word: false },
];

/// Applies one rule to `text`: whole-word ASCII case-insensitive matches for the English phrases (letters,
/// digits and `_` are word characters), plain substring replacement for the Chinese phrases. The matched text
/// keeps its own case in the output.
fn substitute(text: &str, rule: &Substitution) -> String {
  if !rule.word {
    return text.replace(rule.from, rule.to);
  }
  // The ASCII fold keeps every byte's position, so a match index in `folded` slices `rest` at the same boundary.
  let from = rule.from.to_ascii_lowercase();
  let folded = text.to_ascii_lowercase();
  let mut out = String::with_capacity(text.len());
  let mut rest = text;
  let mut folded_rest = folded.as_str();
  while let Some(index) = folded_rest.find(from.as_str()) {
    let before_ok = index == 0 || !is_word_char(rest.as_bytes()[index - 1]);
    let after = index + from.len();
    let after_ok = after == rest.len() || !is_word_char(rest.as_bytes()[after]);
    if before_ok && after_ok {
      out.push_str(&rest[..index]);
      out.push_str(rule.to);
      rest = &rest[after..];
      folded_rest = &folded_rest[after..];
    } else {
      // A rejected candidate moves past its first character, so every slice stays on a UTF-8 boundary.
      let step = rest[index..].chars().next().map_or(1, char::len_utf8);
      out.push_str(&rest[..index + step]);
      rest = &rest[index + step..];
      folded_rest = &folded_rest[index + step..];
    }
  }
  out.push_str(rest);
  out
}

fn is_word_char(byte: u8) -> bool {
  byte.is_ascii_alphanumeric() || byte == b'_'
}
