//! The text machinery of the embedded-script scan: the mask that blanks strings and comments, the call-site,
//! literal, binding and environment lookups, and the small expression readers `script` composes. Nothing here
//! judges a write; `script` does that from what these readers return.

use std::collections::HashMap;

use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::paths;

use super::super::location::Roots;

/// One call site in code: the dotted callee name, its char offset, the char range of its argument text, and the
/// char index after `)`.
pub(super) struct CallSite {
  pub(super) name: String,
  pub(super) at: usize,
  pub(super) args: (usize, usize),
  pub(super) end: usize,
}

/// `chars[start..end]` collected back to text.
pub(super) fn slice_text(chars: &[char], range: (usize, usize)) -> String {
  chars[range.0..range.1].iter().collect()
}

/// The receiver expression before a bare `.method(` call: `(expr)`, `name`, or `a.b.c` ending just left of `at`.
pub(super) fn receiver_before(code: &[char], masked: &[char], at: usize) -> Option<String> {
  let mut index = at;
  while index > 0 && masked[index - 1].is_whitespace() {
    index -= 1;
  }
  if index == 0 || masked[index - 1] != '.' {
    return None;
  }
  index -= 1;
  while index > 0 && masked[index - 1].is_whitespace() {
    index -= 1;
  }
  if index == 0 {
    return None;
  }
  let end = index;
  match masked[index - 1] {
    ')' | ']' => {
      let close = index - 1;
      let mut depth = 0i32;
      let mut open = close;
      loop {
        match masked[open] {
          '(' | '[' | '{' => depth -= 1,
          ')' | ']' | '}' => depth += 1,
          _ => {}
        }
        if depth == 0 {
          break;
        }
        if open == 0 {
          return None;
        }
        open -= 1;
      }
      Some(code[open..=close].iter().collect())
    }
    c if c == '_' || c == '$' || c.is_ascii_alphanumeric() => {
      let mut start = index - 1;
      while start > 0
        && (masked[start - 1] == '_'
          || masked[start - 1] == '$'
          || masked[start - 1].is_ascii_alphanumeric()
          || masked[start - 1] == '.')
      {
        start -= 1;
      }
      Some(code[start..end].iter().collect())
    }
    _ => None,
  }
}

pub(super) fn split_top(expr: &str, separator: char) -> Option<Vec<&str>> {
  let chars: Vec<char> = expr.chars().collect();
  let masked = mask(&chars);
  let mut parts = Vec::new();
  let mut depth = 0i32;
  let mut start = 0;
  for (index, c) in masked.iter().enumerate() {
    match c {
      '(' | '[' | '{' => depth += 1,
      ')' | ']' | '}' => depth -= 1,
      c if *c == separator && depth == 0 => {
        parts.push(&expr[byte_of(&chars, start)..byte_of(&chars, index)]);
        start = index + 1;
      }
      _ => {}
    }
  }
  if depth != 0 {
    return None;
  }
  parts.push(&expr[byte_of(&chars, start)..]);
  (parts.len() > 1).then_some(parts)
}

/// The byte offset of char index `at` in `chars`' source text — callers pass ASCII-safe fragments, so char and byte
/// offsets coincide for the syntax characters split_top scans; multi-byte text only appears inside masked literals.
fn byte_of(chars: &[char], at: usize) -> usize {
  chars[..at].iter().map(|c| c.len_utf8()).sum()
}

/// The inner text of `wrapper(args)` when `expr` is exactly that call.
pub(super) fn call_inner(expr: &str, wrapper: &str) -> Option<String> {
  let rest = expr.strip_prefix(wrapper)?.trim_start();
  let rest = rest.strip_prefix('(')?;
  let chars: Vec<char> = rest.chars().collect();
  let masked = mask(&chars);
  // The opening `(` is consumed, so the matching `)` is the one that returns the depth to zero.
  let mut depth = 1i32;
  let mut end = None;
  for (index, c) in masked.iter().enumerate() {
    match c {
      '(' | '[' | '{' => depth += 1,
      ')' | ']' | '}' => {
        depth -= 1;
        if depth == 0 {
          end = Some(index);
          break;
        }
      }
      _ => {}
    }
  }
  let end = end?;
  let inner: String = chars[..end].iter().collect();
  let trailing: String = chars[end + 1..].iter().collect();
  (trailing.trim().is_empty() && !inner.trim().is_empty()).then_some(inner)
}

/// `expr` as exactly one `name(args)` call at top level: its callee name and argument text.
pub(super) fn whole_call(expr: &str) -> Option<(String, String)> {
  let chars: Vec<char> = expr.chars().collect();
  let masked = mask(&chars);
  let open = masked.iter().rposition(|c| *c == '(')?;
  let before: String = masked[..open].iter().collect::<String>().trim_end().to_string();
  let name_start = before
    .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '$'))
    .map_or(0, |at| at + 1);
  let name: String = before[name_start..].chars().collect();
  if name.is_empty() || !(name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_'))
  {
    return None;
  }
  // The `(` must belong to `name`, and nothing may follow its `)`.
  let mut depth = 0i32;
  let mut close = None;
  for (index, c) in masked[open..].iter().enumerate() {
    match c {
      '(' | '[' | '{' => depth += 1,
      ')' | ']' | '}' => {
        depth -= 1;
        if depth == 0 {
          close = Some(open + index);
          break;
        }
      }
      _ => {}
    }
  }
  let close = close?;
  let trailing: String = masked[close + 1..].iter().collect();
  if !trailing.trim().is_empty() {
    return None;
  }
  let args: String = chars[open + 1..close].iter().collect();
  Some((name, args))
}

/// Every `name(...)` call in `masked` code (strings and comments already blanked), with balanced arguments.
pub(super) fn calls(masked: &[char]) -> Vec<CallSite> {
  let mut out = Vec::new();
  let mut index = 0;
  while index < masked.len() {
    let c = masked[index];
    let ident_start = c == '_' || c == '$' || c.is_ascii_alphabetic();
    if !ident_start {
      index += 1;
      continue;
    }
    let start = index;
    while index < masked.len()
      && (masked[index] == '_'
        || masked[index] == '$'
        || masked[index].is_ascii_alphanumeric()
        || masked[index] == '.')
    {
      index += 1;
    }
    let name: String =
      masked[start..index].iter().collect::<String>().trim_end_matches('.').to_string();
    while index < masked.len() && masked[index].is_whitespace() {
      index += 1;
    }
    if index >= masked.len() || masked[index] != '(' {
      continue;
    }
    // Balanced arguments: strings and comments are blank in `masked`, so only code parens count.
    let args_start = index + 1;
    let mut depth = 1i32;
    let mut cursor = args_start;
    while cursor < masked.len() && depth > 0 {
      match masked[cursor] {
        '(' | '[' | '{' => depth += 1,
        ')' | ']' | '}' => depth -= 1,
        _ => {}
      }
      cursor += 1;
    }
    if depth != 0 {
      break;
    }
    out.push(CallSite { name, at: start, args: (args_start, cursor - 1), end: cursor });
    // Scan the arguments too: a call nested in them (`json.dump(d, open(p, 'w'))`) is a call site of its own.
    index = args_start;
  }
  out
}

/// `expr`'s top-level comma-separated arguments, each trimmed.
pub(super) fn split_args(args: &str) -> Vec<String> {
  let chars: Vec<char> = args.chars().collect();
  let masked = mask(&chars);
  let mut parts = Vec::new();
  let mut depth = 0i32;
  let mut start = 0;
  for (index, c) in masked.iter().enumerate() {
    match c {
      '(' | '[' | '{' => depth += 1,
      ')' | ']' | '}' => depth -= 1,
      ',' if depth == 0 => {
        parts.push(chars[start..index].iter().collect::<String>().trim().to_string());
        start = index + 1;
      }
      _ => {}
    }
  }
  parts.push(chars[start..].iter().collect::<String>().trim().to_string());
  parts.into_iter().filter(|part| !part.is_empty()).collect()
}

/// A string literal at the start of `expr`: its content, quote character and whether it is dynamic (an f-string or
/// template holding `{`/`${`). Python `r`/`b`/`f`/`u` prefixes and JavaScript backticks are honored.
pub(super) fn literal_full(expr: &str) -> Option<(String, char, bool)> {
  let chars: Vec<char> = expr.chars().collect();
  let mut index = 0;
  let mut saw_f = false;
  while index < chars.len() && matches!(chars[index], 'r' | 'R' | 'b' | 'B' | 'f' | 'F' | 'u' | 'U')
  {
    saw_f |= matches!(chars[index], 'f' | 'F');
    index += 1;
  }
  let quote = *chars.get(index)?;
  if !matches!(quote, '\'' | '"' | '`') {
    return None;
  }
  let mut content = String::new();
  let mut cursor = index + 1;
  let mut dynamic = saw_f;
  while cursor < chars.len() {
    let c = chars[cursor];
    if c == quote {
      return Some((content, quote, dynamic));
    }
    if c == '\\' && cursor + 1 < chars.len() && quote != '`' {
      content.push(chars[cursor + 1]);
      cursor += 2;
      continue;
    }
    if quote == '`' && c == '$' && chars.get(cursor + 1) == Some(&'{') {
      dynamic = true;
    }
    if c == '{' && saw_f {
      dynamic = true;
    }
    content.push(c);
    cursor += 1;
  }
  None
}

/// A plain string literal's content, when `expr` is exactly one.
pub(super) fn literal(expr: &str) -> Option<String> {
  let (content, _quote, dynamic) = literal_full(expr.trim())?;
  if dynamic {
    return None;
  }
  // The literal must be the whole expression.
  let chars: Vec<char> = expr.trim().chars().collect();
  let mut index = 0;
  while index < chars.len() && matches!(chars[index], 'r' | 'R' | 'b' | 'B' | 'f' | 'F' | 'u' | 'U')
  {
    index += 1;
  }
  let quote = chars.get(index)?;
  let mut cursor = index + 1;
  while cursor < chars.len() {
    if chars[cursor] == *quote {
      return (chars[cursor + 1..].iter().collect::<String>().trim().is_empty()).then_some(content);
    }
    if chars[cursor] == '\\' && cursor + 1 < chars.len() && *quote != '`' {
      cursor += 1;
    }
    cursor += 1;
  }
  None
}

/// Every string literal in `code` as (content char range, quote), for backtick scanning.
pub(super) fn literals(code: &[char]) -> Vec<(usize, usize, char)> {
  let mut out = Vec::new();
  let mut index = 0;
  while index < code.len() {
    let c = code[index];
    if matches!(c, '\'' | '"' | '`') {
      let quote = c;
      let start = index + 1;
      index += 1;
      while index < code.len() && code[index] != quote {
        if code[index] == '\\' && index + 1 < code.len() {
          index += 1;
        }
        index += 1;
      }
      out.push((start, index, quote));
      index += 1;
    } else {
      index += 1;
    }
  }
  out
}

/// `code` with every string literal's content and every comment replaced by spaces, one char for one: identifiers,
/// calls and operators keep their offsets while quoted text and comments cannot fake them.
pub(super) fn mask(code: &[char]) -> Vec<char> {
  let mut out = code.to_vec();
  let mut index = 0;
  while index < code.len() {
    match code[index] {
      '\'' | '"' | '`' => {
        let quote = code[index];
        index += 1;
        while index < code.len() && code[index] != quote {
          if code[index] == '\\' && index + 1 < code.len() {
            index += 1;
          }
          if code[index] != '\n' {
            out[index] = ' ';
          }
          index += 1;
        }
        index += 1;
      }
      '#' => {
        while index < code.len() && code[index] != '\n' {
          out[index] = ' ';
          index += 1;
        }
      }
      '/' if code.get(index + 1) == Some(&'/') => {
        while index < code.len() && code[index] != '\n' {
          out[index] = ' ';
          index += 1;
        }
      }
      '/' if code.get(index + 1) == Some(&'*') => {
        out[index] = ' ';
        out[index + 1] = ' ';
        index += 2;
        while index + 1 < code.len() && !(code[index] == '*' && code[index + 1] == '/') {
          if code[index] != '\n' {
            out[index] = ' ';
          }
          index += 1;
        }
        if index + 1 < code.len() {
          out[index] = ' ';
          out[index + 1] = ' ';
          index += 2;
        }
      }
      _ => index += 1,
    }
  }
  out
}

/// The `NAME=VALUE` and `const|let|var NAME = VALUE` bindings of `code`, later assignments winning.
pub(super) fn bindings(code: &[char]) -> HashMap<String, String> {
  let masked = mask(code);
  let mut vars = HashMap::new();
  let mut index = 0;
  while index < masked.len() {
    let c = masked[index];
    let ident_start = c == '_' || c.is_ascii_alphabetic();
    if !ident_start {
      index += 1;
      continue;
    }
    // Not the tail of a dotted name, a label or a keyword argument.
    if index > 0 && matches!(masked[index - 1], '.' | ':') {
      index += 1;
      continue;
    }
    let start = index;
    while index < masked.len()
      && (masked[index] == '_' || masked[index].is_ascii_alphanumeric() || masked[index] == '$')
    {
      index += 1;
    }
    let name: String = masked[start..index].iter().collect();
    let mut cursor = index;
    while cursor < masked.len() && masked[cursor].is_whitespace() {
      cursor += 1;
    }
    let (name, eq) = if matches!(name.as_str(), "const" | "let" | "var") {
      let name_start = cursor;
      while cursor < masked.len()
        && (masked[cursor] == '_'
          || masked[cursor].is_ascii_alphanumeric()
          || masked[cursor] == '$')
      {
        cursor += 1;
      }
      let declared: String = masked[name_start..cursor].iter().collect();
      let mut eq = cursor;
      while eq < masked.len() && masked[eq].is_whitespace() {
        eq += 1;
      }
      (declared, eq)
    } else {
      (name, cursor)
    };
    if masked.get(eq) == Some(&'=')
      && masked.get(eq + 1) != Some(&'=')
      && masked.get(eq + 1) != Some(&'>')
      && let Some(expr) = assignment_expr(code, &masked, eq + 1)
    {
      vars.insert(name, expr);
    }
    index += 1;
  }
  vars
}

/// The expression text of an assignment: from after `=` to the end of its statement (newline or `;` at depth 0),
/// sliced from the original `code` so literals keep their text.
fn assignment_expr(code: &[char], masked: &[char], start: usize) -> Option<String> {
  let mut depth = 0i32;
  let mut end = start;
  while end < masked.len() {
    match masked[end] {
      '(' | '[' | '{' => depth += 1,
      ')' | ']' | '}' => {
        if depth == 0 {
          break;
        }
        depth -= 1;
      }
      '\n' | ';' if depth == 0 => break,
      _ => {}
    }
    end += 1;
  }
  let expr: String = code[start..end].iter().collect::<String>().trim().to_string();
  (!expr.is_empty()).then_some(expr)
}

/// Whether `expr` is a plain identifier (a variable reference).
pub(super) fn is_ident(expr: &str) -> bool {
  let mut chars = expr.chars();
  chars.next().is_some_and(|c| c == '_' || c == '$' || c.is_ascii_alphabetic())
    && chars.all(|c| c == '_' || c == '$' || c.is_ascii_alphanumeric())
    && !expr.contains('.')
}

/// `os.environ['X']`, `os.environ.get('X')`, `os.getenv('X')`, `process.env.X`, `process.env['X']`, `ENV['X']` and
/// `ENV.fetch('X')` resolve to the variable's value; `None` for anything else.
pub(super) fn env_lookup(expr: &str, roots: &Roots) -> Option<String> {
  let name = env_name(expr)?;
  match name {
    paths::HOME_ENV => Some(paths::display(&roots.home)),
    CHARLIEBOT_HOME_ENV => Some(paths::display(&roots.store)),
    _ => std::env::var(name).ok(),
  }
}

/// The variable name an environment-lookup expression reads.
fn env_name(expr: &str) -> Option<&str> {
  let expr = expr.trim();
  for prefix in
    ["os.environ.get(", "os.getenv(", "process.env[", "os.environ[", "ENV.fetch(", "ENV["]
  {
    if let Some(rest) = expr.strip_prefix(prefix) {
      let inner = rest
        .trim_end_matches(')')
        .trim_end_matches(']')
        .trim()
        .trim_matches(|c| c == '\'' || c == '"');
      return (!inner.is_empty() && inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then_some(inner);
    }
  }
  if let Some(name) = expr.strip_prefix("process.env.") {
    let name = name.trim();
    return (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
      .then_some(name);
  }
  None
}

/// `os.path.expanduser` on already-evaluated text: a leading `~` or `~/` becomes the home.
pub(super) fn expanduser_text(text: &str, roots: &Roots) -> String {
  let home = paths::display(&roots.home);
  if text == "~" {
    home
  } else if let Some(rest) = text.strip_prefix("~/") {
    format!("{home}/{rest}")
  } else {
    text.to_string()
  }
}

/// `os.path.expandvars` on already-evaluated text: `$NAME`/`${NAME}` become environment values.
pub(super) fn expandvars_text(text: &str, roots: &Roots) -> String {
  let mut out = String::new();
  let mut rest = text;
  while let Some(at) = rest.find('$') {
    out.push_str(&rest[..at]);
    rest = &rest[at..];
    let (name, len) = if let Some(braced) = rest.strip_prefix("${") {
      match braced.find('}') {
        Some(end) => (&braced[..end], end + 3),
        None => break,
      }
    } else {
      let name_len = rest[1..]
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .map_or(rest.len() - 1, |at| at + 1);
      (&rest[1..1 + name_len], name_len + 1)
    };
    let value = match name {
      paths::HOME_ENV => paths::display(&roots.home),
      CHARLIEBOT_HOME_ENV => paths::display(&roots.store),
      _ => std::env::var(name).unwrap_or_default(),
    };
    out.push_str(&value);
    rest = &rest[len..];
  }
  out.push_str(rest);
  out
}
