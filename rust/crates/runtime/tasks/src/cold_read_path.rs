//! The file paths of an opening. A path is an address, not a term: no part of a path is a candidate at its place, so the
//! judge never votes on a directory or file name inside one. A path token starts with `~/`, `./`, `../`, `$NAME/` or
//! `/name/` at a token boundary, meaning that no word character comes before it, and a `/name/` start comes after no
//! letter either, so a slash between two words of prose is no start. A start that opens a code element is a boundary
//! whatever character stands before the element. The token runs over the printable ASCII characters after its start up
//! to a closing or separating mark, whitespace or a character that is not ASCII, and it stops at the edge of a code
//! element. `CI/CD` and `input/output` have no such start, so they stay as they are. The term selection
//! (`cold_read_opening_terms`) blanks the paths before it looks for candidates; the session ids and the commit hashes
//! are found in the text with its paths.

/// The marks that end a path token, besides whitespace and characters that are not ASCII. They are the closing and
/// separating marks of a phrase. Other ASCII marks, such as `:`, `+` and `=`, are file-name characters.
const PATH_END_MARKS: [char; 14] =
  ['"', '\'', '`', '(', ')', '[', ']', '{', '}', '<', '>', ',', ';', '|'];

/// Whether a character may stand in a path token: printable ASCII that does not end the token.
fn is_path_char(c: char) -> bool {
  c.is_ascii_graphic() && !PATH_END_MARKS.contains(&c)
}

/// Whether a character is a word character for the boundary: an ASCII letter or digit, or one of `-_./~$`.
fn is_word_char(c: char) -> bool {
  c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '~' | '$')
}

/// The byte length of the longest prefix of `text` whose characters all satisfy `is_name`.
fn name_len(text: &str, is_name: impl Fn(char) -> bool) -> usize {
  text.find(|c: char| !is_name(c)).unwrap_or(text.len())
}

/// Whether `rest` starts with a path start: `~/`, `./`, `../`, `$NAME/` or `/name/`. A name after `/` is ASCII letters,
/// digits, `_`, `-` and `.`; a name after `$` is ASCII letters, digits and `_`.
fn starts_path(rest: &str) -> bool {
  if ["~/", "./", "../"].iter().any(|start| rest.starts_with(start)) {
    return true;
  }
  if let Some(after) = rest.strip_prefix('$') {
    let name = name_len(after, |c| c.is_ascii_alphanumeric() || c == '_');
    return name > 0 && after[name..].starts_with('/');
  }
  if let Some(after) = rest.strip_prefix('/') {
    let name = name_len(after, |c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    return name > 0 && after[name..].starts_with('/');
  }
  false
}

/// Whether a path may start at byte `start` of `text`: the character before it, if any, is not a word character. A
/// `/name/` start also follows no letter, so the slash of `流程/CI/CD` joins prose words and starts no path.
fn at_boundary(text: &str, start: usize) -> bool {
  let before = text[..start].chars().next_back();
  let joins_prose = text[start..].starts_with('/') && before.is_some_and(char::is_alphanumeric);
  before.is_none_or(|c| !is_word_char(c)) && !joins_prose
}

/// The byte ranges of the path tokens of `text`, in order. `code_spans` are the code elements' ranges in `text`: a
/// path that starts a code element is a path whatever character stands before it. A token ends before the first
/// character that is not a path character, so a closing mark, a space, a full-width mark or a character that is not
/// ASCII ends it, and it also ends at the nearest code element edge after its start.
pub fn path_spans(text: &str, code_spans: &[(usize, usize)]) -> Vec<(usize, usize)> {
  let mut spans = Vec::new();
  let mut position = 0;
  for (start, c) in text.char_indices() {
    if start < position || !matches!(c, '~' | '.' | '$' | '/') {
      continue;
    }
    let starts_code = code_spans.iter().any(|&(code_start, _)| code_start == start);
    if !starts_code && !at_boundary(text, start) {
      continue;
    }
    let token = &text[start..edge(text, code_spans, start)];
    if !starts_path(token) {
      continue;
    }
    let end = start + token.find(|c: char| !is_path_char(c)).unwrap_or(token.len());
    spans.push((start, end));
    position = end;
  }
  spans
}

/// The byte offset of the nearest code element edge after `start`, or the end of `text` when none follows it.
fn edge(text: &str, code_spans: &[(usize, usize)], start: usize) -> usize {
  code_spans
    .iter()
    .flat_map(|&(code_start, code_end)| [code_start, code_end])
    .filter(|&offset| offset > start)
    .min()
    .unwrap_or(text.len())
}

/// The text with each path token blanked to spaces of the same byte length, so each offset still indexes the text.
pub fn blank_paths(text: &str, code_spans: &[(usize, usize)]) -> String {
  let mut blanked = text.to_string();
  for (start, end) in path_spans(text, code_spans) {
    blanked.replace_range(start..end, &" ".repeat(end - start));
  }
  blanked
}
