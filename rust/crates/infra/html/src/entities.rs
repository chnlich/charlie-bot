use std::collections::HashMap;
use std::sync::LazyLock;

static HTML5_ENTITIES: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
  serde_json::from_str(include_str!("html5_entities.json"))
    .expect("generated HTML5 entity table is valid JSON")
});

/// Which HTML context escaped text lands in: element text, or a quoted attribute value.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EscapeContext {
  /// Element text: ampersands and angle brackets escape.
  Text,
  /// A quoted attribute value: both quote characters escape as well.
  QuotedAttribute,
}

/// The escaped text: ampersands and angle brackets, plus both quote characters in a quoted attribute value.
/// `/` is never escaped.
pub fn escape(input: &str, context: EscapeContext) -> String {
  match context {
    EscapeContext::Text => html_escape::encode_text(input).into_owned(),
    EscapeContext::QuotedAttribute => html_escape::encode_quoted_attribute(input).into_owned(),
  }
}

/// The input text with the named and numeric character references in the HTML5 table decoded.
pub fn unescape(input: &str) -> String {
  if !input.contains('&') {
    return input.to_owned();
  }

  let mut output = String::with_capacity(input.len());
  let mut cursor = 0;
  while let Some(relative_amp) = input[cursor..].find('&') {
    let amp = cursor + relative_amp;
    output.push_str(&input[cursor..amp]);
    if let Some((end, replacement)) = parse_charref(input, amp) {
      output.push_str(&replacement);
      cursor = end;
    } else {
      output.push('&');
      cursor = amp + 1;
    }
  }
  output.push_str(&input[cursor..]);
  output
}

pub(crate) fn unescape_attribute(input: &str) -> String {
  let mut output = String::with_capacity(input.len());
  let mut cursor = 0;
  while cursor < input.len() {
    let Some(relative_amp) = input[cursor..].find('&') else {
      output.push_str(&input[cursor..]);
      break;
    };
    let amp = cursor + relative_amp;
    output.push_str(&input[cursor..amp]);
    let Some((end, reference)) = attribute_reference(input, amp) else {
      output.push('&');
      cursor = amp + 1;
      continue;
    };

    if reference.starts_with("&#")
      || (!reference.ends_with('=') && HTML5_ENTITIES.contains_key(&reference[1..]))
    {
      output.push_str(&unescape(&reference));
    } else {
      output.push_str(&reference);
    }
    cursor = end;
  }
  output
}

fn parse_charref(input: &str, amp: usize) -> Option<(usize, String)> {
  let after_amp = amp + 1;
  let tail = &input[after_amp..];
  if tail.starts_with('#') {
    if let Some((end, number, radix)) = numeric_reference(input, amp) {
      return Some((end, numeric_replacement(&number, radix)));
    }
    return None;
  }

  let mut end = after_amp;
  let mut count = 0;
  for (offset, ch) in input[after_amp..].char_indices() {
    if is_unescape_name_boundary(ch) || count == 32 {
      break;
    }
    count += 1;
    end = after_amp + offset + ch.len_utf8();
  }
  if count == 0 {
    return None;
  }
  if input[end..].starts_with(';') {
    end += 1;
  }
  let name = &input[after_amp..end];
  if let Some(value) = HTML5_ENTITIES.get(name) {
    return Some((end, value.clone()));
  }
  let without_semicolon = name.strip_suffix(';').unwrap_or(name);
  let boundaries = (2..without_semicolon.len()).rev();
  for boundary in boundaries {
    if !without_semicolon.is_char_boundary(boundary) {
      continue;
    }
    if let Some(value) = HTML5_ENTITIES.get(&without_semicolon[..boundary]) {
      let suffix_start = after_amp + boundary;
      let mut replacement = value.clone();
      replacement.push_str(&input[suffix_start..end]);
      return Some((end, replacement));
    }
  }
  let mut unchanged = String::with_capacity(name.len() + 1);
  unchanged.push('&');
  unchanged.push_str(name);
  Some((end, unchanged))
}

/// The digits of a numeric character reference whose `&#` ends at `after_hash`.
/// Returns the first digit's index, the index after the last digit, and the radix.
/// An `x` or `X` at `after_hash` selects hex digits, and the reference carries at least one.
/// A reference without a digit yields `None`.
fn numeric_digits(input: &str, after_hash: usize) -> Option<(usize, usize, u32)> {
  let bytes = input.as_bytes();
  let hex = matches!(bytes.get(after_hash), Some(b'x' | b'X'));
  let is_digit: fn(u8) -> bool =
    if hex { |byte| byte.is_ascii_hexdigit() } else { |byte| byte.is_ascii_digit() };
  let start = if hex { after_hash + 1 } else { after_hash };
  let mut end = start;
  while end < bytes.len() && is_digit(bytes[end]) {
    end += 1;
  }
  (end > start).then_some((start, end, if hex { 16 } else { 10 }))
}

fn numeric_reference(input: &str, amp: usize) -> Option<(usize, String, u32)> {
  let (digits_start, digits_end, radix) = numeric_digits(input, amp + 2)?;
  let end =
    if input.as_bytes().get(digits_end) == Some(&b';') { digits_end + 1 } else { digits_end };
  Some((end, input[digits_start..digits_end].to_owned(), radix))
}

fn numeric_replacement(digits: &str, radix: u32) -> String {
  let significant = digits.trim_start_matches('0');
  if significant.is_empty() {
    return "\u{fffd}".to_owned();
  }
  let maximum_digits = if radix == 10 { 7 } else { 6 };
  if significant.len() > maximum_digits {
    return "\u{fffd}".to_owned();
  }
  let number =
    u32::from_str_radix(significant, radix).expect("validated numeric character reference");
  match number {
    0 => "\u{fffd}".to_owned(),
    0x0d => "\r".to_owned(),
    0x80 => "\u{20ac}".to_owned(),
    0x81 => "\u{81}".to_owned(),
    0x82 => "\u{201a}".to_owned(),
    0x83 => "\u{192}".to_owned(),
    0x84 => "\u{201e}".to_owned(),
    0x85 => "\u{2026}".to_owned(),
    0x86 => "\u{2020}".to_owned(),
    0x87 => "\u{2021}".to_owned(),
    0x88 => "\u{2c6}".to_owned(),
    0x89 => "\u{2030}".to_owned(),
    0x8a => "\u{160}".to_owned(),
    0x8b => "\u{2039}".to_owned(),
    0x8c => "\u{152}".to_owned(),
    0x8d => "\u{8d}".to_owned(),
    0x8e => "\u{17d}".to_owned(),
    0x8f => "\u{8f}".to_owned(),
    0x90 => "\u{90}".to_owned(),
    0x91 => "\u{2018}".to_owned(),
    0x92 => "\u{2019}".to_owned(),
    0x93 => "\u{201c}".to_owned(),
    0x94 => "\u{201d}".to_owned(),
    0x95 => "\u{2022}".to_owned(),
    0x96 => "\u{2013}".to_owned(),
    0x97 => "\u{2014}".to_owned(),
    0x98 => "\u{2dc}".to_owned(),
    0x99 => "\u{2122}".to_owned(),
    0x9a => "\u{161}".to_owned(),
    0x9b => "\u{203a}".to_owned(),
    0x9c => "\u{153}".to_owned(),
    0x9d => "\u{9d}".to_owned(),
    0x9e => "\u{17e}".to_owned(),
    0x9f => "\u{178}".to_owned(),
    0xd800..=0xdfff | 0x110000..=u32::MAX => "\u{fffd}".to_owned(),
    _ if is_invalid_codepoint(number) => String::new(),
    _ => char::from_u32(number).expect("validated Unicode scalar value").to_string(),
  }
}

fn is_invalid_codepoint(number: u32) -> bool {
  (0x1..=0x8).contains(&number)
    || (0xe..=0x1f).contains(&number)
    || number == 0xb
    || number == 0x7f
    || (0x80..=0x9f).contains(&number)
    || (0xfdd0..=0xfdef).contains(&number)
    || (number & 0xffff) >= 0xfffe
}

fn is_unescape_name_boundary(ch: char) -> bool {
  matches!(ch, '\t' | '\n' | '\u{c}' | ' ' | '<' | '&' | '#' | ';')
}

fn attribute_reference(input: &str, amp: usize) -> Option<(usize, String)> {
  let mut end = amp + 1;
  let bytes = input.as_bytes();
  if bytes.get(end) == Some(&b'#') {
    end = numeric_digits(input, end + 1)?.1;
  } else if bytes.get(end).is_some_and(u8::is_ascii_alphabetic) {
    end += 1;
    while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
      end += 1;
    }
  } else {
    return None;
  }
  if matches!(bytes.get(end), Some(b';' | b'=')) {
    end += 1;
  }
  Some((end, input[amp..end].to_owned()))
}

#[cfg(test)]
mod tests {
  use super::{EscapeContext, escape, unescape_attribute};

  #[test]
  fn escape_leaves_slashes_as_html_escape_does() {
    // A diff path is full of slashes, and the escape leaves them as they are in either context.
    assert_eq!(escape("src/app/a.py", EscapeContext::QuotedAttribute), "src/app/a.py");
    assert_eq!(escape("src/app/a.py", EscapeContext::Text), "src/app/a.py");
  }

  #[test]
  fn an_attribute_reference_ends_at_semicolon_or_equals() {
    // A numeric reference decodes past either terminator, while a named one ending in `=` stays whole.
    assert_eq!(unescape_attribute("&#38="), "&=");
    assert_eq!(unescape_attribute("&#38;"), "&");
    assert_eq!(unescape_attribute("&amp="), "&amp=");
  }
}
