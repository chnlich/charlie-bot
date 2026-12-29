//! The YAML scalar form that CharlieBot's writers give a block-mapping value. The form follows PyYAML's emitter:
//! plain when the text reads back as the same string, single-quoted when plain would change it, and double-quoted
//! with escapes when the text needs them. `credentials.yaml` writes go through here; the cron task writer emits its
//! own scalars.

use fancy_regex::Regex;
use std::sync::OnceLock;

/// Render one string as a block mapping's value. Plain style applies when the text reads back as a
/// string, single-quoted when plain would change the value, and double-quoted with escapes when the
/// text needs them. `start_column` is the column the value starts at. `fold_indent` folds long
/// values at single spaces once the column passes the 80-column width (the `width=1_000_000` dumps
/// pass `None` and stay on one line).
pub fn dump_scalar(
  value: &str,
  start_column: usize,
  allow_unicode: bool,
  fold_indent: Option<&str>,
) -> String {
  let analysis = analyze_scalar(value, allow_unicode);
  if !analysis.special
    && !analysis.edge_space
    && !analysis.block_indicators
    && !plain_resolves_to_non_string(value)
  {
    return write_folded(value, start_column, fold_indent, false);
  }
  if !analysis.special {
    return format!("'{}'", write_folded(value, start_column + 1, fold_indent, true));
  }
  dump_double_quoted(value, allow_unicode)
}

/// `Emitter.analyze_scalar` for the single-line values CharlieBot writes: the flags that forbid plain
/// style. A line break routes the value to double-quoted escapes; the block-mapping values are one
/// line.
fn analyze_scalar(value: &str, allow_unicode: bool) -> AnalyzedScalar {
  let mut analyzed = AnalyzedScalar::default();
  if value.is_empty() {
    return analyzed;
  }
  analyzed.block_indicators = value.starts_with("---") || value.starts_with("...");
  let chars: Vec<char> = value.chars().collect();
  let whitespace_like =
    |ch: char| matches!(ch, '\0' | ' ' | '\t' | '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}');
  let indexed_chars = chars.iter().enumerate();
  for (index, &ch) in indexed_chars {
    let followed_by_whitespace = index + 1 >= chars.len() || whitespace_like(chars[index + 1]);
    let preceded_by_whitespace = index == 0 || whitespace_like(chars[index - 1]);
    if index == 0 {
      if "#,[]{}&*!|>'\"%@`".contains(ch) {
        analyzed.block_indicators = true;
      }
      if (ch == '?' || ch == ':') && followed_by_whitespace {
        analyzed.block_indicators = true;
      }
      if ch == '-' && followed_by_whitespace {
        analyzed.block_indicators = true;
      }
    } else if (ch == ':' && followed_by_whitespace) || (ch == '#' && preceded_by_whitespace) {
      analyzed.block_indicators = true;
    }
    if ch != '\n' && !('\u{20}'..='\u{7E}').contains(&ch) {
      let unicode = (ch == '\u{85}'
        || ('\u{A0}'..='\u{D7FF}').contains(&ch)
        || ('\u{E000}'..='\u{FFFD}').contains(&ch)
        || ('\u{10000}'..'\u{10FFFF}').contains(&ch))
        && ch != '\u{FEFF}';
      if !unicode || !allow_unicode {
        analyzed.special = true;
      }
    }
    if ch == ' ' && (index == 0 || index == chars.len() - 1) {
      analyzed.edge_space = true;
    }
  }
  analyzed
}

#[derive(Default)]
struct AnalyzedScalar {
  /// The value needs double-quoted escapes (control characters, or non-ASCII with `allow_unicode`
  /// off).
  special: bool,
  /// A space at either end forbids plain style.
  edge_space: bool,
  /// An indicator character forbids plain style.
  block_indicators: bool,
}

/// Whether the plain form would read back as something other than a string: null, bool, int,
/// float, timestamp, merge or value.
fn plain_resolves_to_non_string(value: &str) -> bool {
  const BOOLS: [&str; 18] = [
    "yes", "Yes", "YES", "no", "No", "NO", "true", "True", "TRUE", "false", "False", "FALSE", "on",
    "On", "ON", "off", "Off", "OFF",
  ];
  const NULLS: [&str; 4] = ["~", "null", "Null", "NULL"];
  if value.is_empty() || matches!(value, " " | "<<" | "=") {
    return true;
  }
  if BOOLS.contains(&value) || NULLS.contains(&value) {
    return true;
  }
  static INT: OnceLock<Regex> = OnceLock::new();
  static FLOAT: OnceLock<Regex> = OnceLock::new();
  static TIMESTAMP: OnceLock<Regex> = OnceLock::new();
  let int =
    INT.get_or_init(|| Regex::new(r"^[-+]?0b[0-1_]+$|^[-+]?0[0-7_]+$|^[-+]?(0|[1-9][0-9_]*)$|^[-+]?0x[0-9a-fA-F_]+$|^[-+]?[1-9][0-9_]*(:[0-5]?[0-9])+$|^[-+]?(0|[1-9][0-9_]*)(:[0-5]?[0-9])+$").expect("the int pattern is valid"));
  let float = FLOAT.get_or_init(|| {
    Regex::new(
      r"^[-+]?[0-9][0-9_]*\.[0-9_]*([eE][-+][0-9]+)?$|^\.[0-9][0-9_]*([eE][-+][0-9]+)?$|^[-+]?[0-9][0-9_]*(:[0-5]?[0-9])+\.[0-9_]*$|^[-+]?\.(inf|Inf|INF)$|^\.(nan|NaN|NAN)$",
    )
    .expect("the float pattern is valid")
  });
  let timestamp = TIMESTAMP.get_or_init(|| {
    Regex::new(
      r"^[0-9]{4}-[0-9]{2}-[0-9]{2}$|^[0-9]{4}-[0-9]{1,2}-[0-9]{1,2}([Tt]|[ \t]+)[0-9]{1,2}:[0-9]{2}:[0-9]{2}(\.[0-9]*)?([ \t]*(Z|[-+][0-9]{1,2}(:[0-9]{2})?))?$",
    )
    .expect("the timestamp pattern is valid")
  });
  [int, float, timestamp].iter().any(|pattern| {
    pattern
      .is_match(value)
      .unwrap_or_else(|error| panic!("the resolver patterns never backtrack: {error}"))
  })
}

/// `Emitter.write_plain` and `Emitter.write_single_quoted` write one line. A chunk between spaces
/// keeps its text. A single interior space becomes a line break plus the fold indent once the
/// column passes the emitter's 80-column fold width. `single_quoted` doubles each quote, counts the
/// value's opening quote and skips folding at a leading or trailing space.
fn write_folded(
  value: &str,
  start_column: usize,
  fold_indent: Option<&str>,
  single_quoted: bool,
) -> String {
  const FOLD_WIDTH: usize = 80;
  let emit = |folded: &mut String, column: &mut usize, text: &str, single_quoted: bool| {
    let written = if single_quoted { text.replace('\'', "''") } else { text.to_string() };
    *column += written.chars().count();
    folded.push_str(&written);
  };
  let mut folded = String::new();
  let mut column = start_column + usize::from(single_quoted);
  let chars: Vec<char> = value.chars().collect();
  let mut start = 0;
  let mut spaces = false;
  let mut index = 0;
  while index <= chars.len() {
    let ch = chars.get(index).copied();
    if spaces && (ch.is_none() || ch != Some(' ')) {
      let run_end = index;
      let interior = start != 0 && run_end != chars.len();
      if let Some(indent) =
        fold_indent.filter(|_| run_end - start == 1 && column > FOLD_WIDTH && interior)
      {
        folded.push('\n');
        folded.push_str(indent);
        column = indent.chars().count();
      } else {
        let run: String = chars[start..run_end].iter().collect();
        emit(&mut folded, &mut column, &run, single_quoted);
      }
      start = run_end;
      spaces = false;
    } else if !spaces && (ch.is_none() || ch == Some(' ')) {
      let chunk: String = chars[start..index].iter().collect();
      emit(&mut folded, &mut column, &chunk, single_quoted);
      start = index;
      spaces = ch == Some(' ');
    }
    index += 1;
  }
  folded
}

/// The escape for a character that cannot appear directly in a double-quoted scalar: the ESCAPE_REPLACEMENTS form, or
/// `\xXX`, `\uXXXX` or `\UXXXXXXXX` for a character without one.
pub fn double_quoted_escape(ch: char) -> String {
  match ch {
    '\0' => "\\0".to_string(),
    '\u{7}' => "\\a".to_string(),
    '\u{8}' => "\\b".to_string(),
    '\t' => "\\t".to_string(),
    '\n' => "\\n".to_string(),
    '\u{b}' => "\\v".to_string(),
    '\u{c}' => "\\f".to_string(),
    '\r' => "\\r".to_string(),
    '\u{1b}' => "\\e".to_string(),
    '"' => "\\\"".to_string(),
    '\\' => "\\\\".to_string(),
    '\u{85}' => "\\N".to_string(),
    '\u{a0}' => "\\_".to_string(),
    '\u{2028}' => "\\L".to_string(),
    '\u{2029}' => "\\P".to_string(),
    _ if ch as u32 <= 0xff => format!("\\x{:02X}", ch as u32),
    _ if ch as u32 <= 0xffff => format!("\\u{:04X}", ch as u32),
    _ => format!("\\U{:08X}", ch as u32),
  }
}

/// `Emitter.write_double_quoted`: the ESCAPE_REPLACEMENTS forms, then `\xXX`, `\uXXXX` and
/// `\UXXXXXXXX` for everything the writer does not print literally. Folding is the emitter's
/// escaped-space behavior and stays unimplemented; the values CharlieBot writes are one line.
fn dump_double_quoted(value: &str, allow_unicode: bool) -> String {
  let mut quoted = String::from("\"");
  for ch in value.chars() {
    let literal = ch != '"'
      && ch != '\\'
      && !matches!(ch, '\u{85}' | '\u{2028}' | '\u{2029}' | '\u{FEFF}')
      && (('\u{20}'..='\u{7E}').contains(&ch)
        || (allow_unicode
          && (('\u{A0}'..='\u{D7FF}').contains(&ch) || ('\u{E000}'..='\u{FFFD}').contains(&ch))));
    if literal {
      quoted.push(ch);
      continue;
    }
    quoted.push_str(&double_quoted_escape(ch));
  }
  quoted.push('"');
  quoted
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The block-mapping scalar renderings CharlieBot writes for each value.
  #[test]
  fn the_block_mapping_scalar_dumper_prints_pyyaml_forms() {
    for (value, expected) in [
      ("personal mailbox", "personal mailbox"),
      ("new: text", "'new: text'"),
      ("a #b", "'a #b'"),
      ("-x", "-x"),
      ("- x", "'- x'"),
      (":x", ":x"),
      (": x", "': x'"),
      ("a:b", "a:b"),
      ("[x", "'[x'"),
      ("@x", "'@x'"),
      ("x:", "'x:'"),
      ("x: ", "'x: '"),
      (" lead", "' lead'"),
      ("trail ", "'trail '"),
      ("true", "'true'"),
      ("yes", "'yes'"),
      ("123", "'123'"),
      ("1.5", "'1.5'"),
      ("2024-01-01", "'2024-01-01'"),
      ("null", "'null'"),
      ("~", "'~'"),
      ("", "''"),
      ("0x1f", "'0x1f'"),
      ("010", "'010'"),
      ("1:30", "'1:30'"),
      ("+12", "'+12'"),
      ("1_000", "'1_000'"),
      (".inf", "'.inf'"),
      (".NaN", "'.NaN'"),
      ("off", "'off'"),
      ("On", "'On'"),
      ("y", "y"),
      ("<<", "'<<'"),
      ("=", "'='"),
      ("...", "'...'"),
      ("---", "'---'"),
      ("12:30", "'12:30'"),
      ("0o17", "0o17"),
      ("no", "'no'"),
      ("1e5", "1e5"),
      (".5", "'.5'"),
      ("-3.14e+10", "'-3.14e+10'"),
      ("2024-01-02T03:04:05", "'2024-01-02T03:04:05'"),
      ("1.2.3", "1.2.3"),
      ("a''b", "a''b"),
      ("it's", "it's"),
      ("a  b", "a  b"),
      ("#leading", "'#leading'"),
      ("1//0abc", "1//0abc"),
      ("1//0abc_def-xyz.42", "1//0abc_def-xyz.42"),
      ("5:00:00", "'5:00:00'"),
      ("60:00", "'60:00'"),
      ("0", "'0'"),
      ("-0", "'-0'"),
      ("0b101", "'0b101'"),
      ("9223372036854775808", "'9223372036854775808'"),
    ] {
      assert_eq!(dump_scalar(value, 3, false, None), expected, "for {value:?}");
    }
  }
}
