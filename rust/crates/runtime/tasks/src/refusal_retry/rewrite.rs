//! The deterministic substitution of the second retry's prompt: English rules match on word boundaries, Chinese
//! rules on substrings, and every rule runs once in table order.

/// The deterministic substitution of the second retry: the English rules match on word boundaries, the Chinese
/// rules on substrings, and every rule runs once in table order.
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
  /// Whether `from` must stand alone: ASCII phrases match on word boundaries, Chinese phrases on substrings.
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

/// Applies one rule to `text`: whole-word matches for ASCII phrases (letters, digits and `_` are word
/// characters), plain substring replacement for the Chinese phrases.
fn substitute(text: &str, rule: &Substitution) -> String {
  if !rule.word {
    return text.replace(rule.from, rule.to);
  }
  let mut out = String::with_capacity(text.len());
  let mut rest = text;
  while let Some(index) = rest.find(rule.from) {
    let before_ok = index == 0 || !is_word_char(rest.as_bytes()[index - 1]);
    let after = index + rule.from.len();
    let after_ok = after == rest.len() || !is_word_char(rest.as_bytes()[after]);
    if before_ok && after_ok {
      out.push_str(&rest[..index]);
      out.push_str(rule.to);
      rest = &rest[after..];
    } else {
      out.push_str(&rest[..=index]);
      rest = &rest[index + 1..];
    }
  }
  out.push_str(rest);
  out
}

fn is_word_char(byte: u8) -> bool {
  byte.is_ascii_alphanumeric() || byte == b'_'
}
