//! GraphQL lexer for the Linear request guards. It yields the tokens of one request document and decodes string
//! literals the way GraphQL does: escapes, block strings and their indentation.

use charliebot_core::str_methods::universal_newlines;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Token {
  Name(String),
  Var(String),
  Str(String),
  LParen,
  RParen,
  LBrace,
  RBrace,
  LBracket,
  RBracket,
  Colon,
  At,
  Other,
}

pub(super) struct GraphqlCursor<'a> {
  src: &'a str,
  pos: usize,
}

impl<'a> GraphqlCursor<'a> {
  pub(super) fn new(src: &'a str) -> Self {
    Self { src, pos: 0 }
  }

  fn rest(&self) -> &'a str {
    &self.src[self.pos..]
  }

  /// Whether the document has been read to its end: only ignored text (whitespace, commas, `#` comments) remains.
  pub(super) fn at_end(&mut self) -> bool {
    self.skip_ignored();
    self.pos == self.src.len()
  }

  fn skip_ignored(&mut self) {
    loop {
      let bytes = self.src.as_bytes();
      while self.pos < bytes.len() && matches!(bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n' | b',')
      {
        self.pos += 1;
      }
      if self.pos < bytes.len() && bytes[self.pos] == b'#' {
        while self.pos < bytes.len() && !matches!(bytes[self.pos], b'\r' | b'\n') {
          self.pos += 1;
        }
        continue;
      }
      break;
    }
  }

  pub(super) fn peek_is_lparen(&mut self) -> bool {
    self.skip_ignored();
    self.src.as_bytes().get(self.pos) == Some(&b'(')
  }

  pub(super) fn next_token(&mut self) -> Option<Token> {
    self.skip_ignored();
    let byte = *self.src.as_bytes().get(self.pos)?;
    if self.rest().starts_with("\"\"\"") {
      return Some(Token::Str(self.read_block_string()?));
    }
    match byte {
      b'"' => Some(Token::Str(self.read_string()?)),
      b'$' => {
        self.pos += 1;
        let name = self.read_name_str()?;
        Some(Token::Var(name))
      }
      b'(' => {
        self.pos += 1;
        Some(Token::LParen)
      }
      b')' => {
        self.pos += 1;
        Some(Token::RParen)
      }
      b'{' => {
        self.pos += 1;
        Some(Token::LBrace)
      }
      b'}' => {
        self.pos += 1;
        Some(Token::RBrace)
      }
      b'[' => {
        self.pos += 1;
        Some(Token::LBracket)
      }
      b']' => {
        self.pos += 1;
        Some(Token::RBracket)
      }
      b':' => {
        self.pos += 1;
        Some(Token::Colon)
      }
      b'@' => {
        self.pos += 1;
        Some(Token::At)
      }
      b'_' | b'a'..=b'z' | b'A'..=b'Z' => Some(Token::Name(self.read_name_str()?)),
      _ => {
        let ch = self.rest().chars().next()?;
        self.pos += ch.len_utf8();
        Some(Token::Other)
      }
    }
  }

  fn read_name_str(&mut self) -> Option<String> {
    let start = self.pos;
    let bytes = self.src.as_bytes();
    while self.pos < bytes.len()
      && matches!(bytes[self.pos], b'_' | b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9')
    {
      self.pos += 1;
    }
    (self.pos > start).then(|| self.src[start..self.pos].to_string())
  }

  fn read_string(&mut self) -> Option<String> {
    self.pos += 1;
    let mut out = String::new();
    while let Some(ch) = self.rest().chars().next() {
      self.pos += ch.len_utf8();
      match ch {
        '"' => return Some(out),
        '\\' => {
          let escaped = self.rest().chars().next()?;
          self.pos += escaped.len_utf8();
          match escaped {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'b' => out.push('\u{0008}'),
            'f' => out.push('\u{000C}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'u' => out.push(self.read_unicode_escape()?),
            other => out.push(other),
          }
        }
        other => out.push(other),
      }
    }
    None
  }

  fn read_unicode_escape(&mut self) -> Option<char> {
    if self.rest().starts_with('{') {
      self.pos += 1;
      let end = self.rest().find('}')?;
      let code = u32::from_str_radix(&self.rest()[..end], 16).ok()?;
      self.pos += end + 1;
      return char::from_u32(code);
    }
    let hex = self.rest().get(..4)?;
    let code = u16::from_str_radix(hex, 16).ok()?;
    self.pos += 4;
    if (0xD800..=0xDBFF).contains(&code) && self.rest().starts_with("\\u") {
      let saved = self.pos;
      self.pos += 2;
      if let Some(low_hex) = self.rest().get(..4)
        && let Ok(low) = u16::from_str_radix(low_hex, 16)
        && (0xDC00..=0xDFFF).contains(&low)
      {
        self.pos += 4;
        let combined = 0x10000 + (((u32::from(code) - 0xD800) << 10) | (u32::from(low) - 0xDC00));
        return char::from_u32(combined);
      }
      self.pos = saved;
    }
    char::from_u32(u32::from(code))
  }

  fn read_block_string(&mut self) -> Option<String> {
    self.pos += 3;
    let mut raw = String::new();
    while !self.rest().is_empty() {
      if self.rest().starts_with("\\\"\"\"") {
        raw.push_str("\"\"\"");
        self.pos += 4;
        continue;
      }
      if self.rest().starts_with("\"\"\"") {
        self.pos += 3;
        return Some(dedent_block_string(&raw));
      }
      let ch = self.rest().chars().next()?;
      raw.push(ch);
      self.pos += ch.len_utf8();
    }
    None
  }

  pub(super) fn skip_after(&mut self, first: Token) {
    let close = match first {
      Token::LBrace => Token::RBrace,
      Token::LParen => Token::RParen,
      Token::LBracket => Token::RBracket,
      _ => return,
    };
    while let Some(token) = self.next_token() {
      if token == close {
        return;
      }
      self.skip_after(token);
    }
  }
}

/// Whether the server can read `document` only as queries: every top-level definition is a shorthand query, a `query`
/// or a `fragment`, at least one of them is an operation, and every token and bracket closes. `false` on any doubt.
pub(super) fn only_queries(document: &str) -> bool {
  let mut cursor = GraphqlCursor::new(document);
  // The closing token of each open bracket.
  let mut open = Vec::new();
  let mut in_definition = false;
  let mut has_operation = false;
  while !cursor.at_end() {
    // `None` before the end is a string or variable that does not lex.
    let Some(token) = cursor.next_token() else { return false };
    let top = open.is_empty();
    match token {
      Token::Name(name) if top && !in_definition => match name.as_str() {
        "query" => (in_definition, has_operation) = (true, true),
        "fragment" => in_definition = true,
        _ => return false,
      },
      Token::LBrace if top && !in_definition => {
        (in_definition, has_operation) = (true, true);
        open.push(Token::RBrace);
      }
      _ if top && !in_definition => return false,
      Token::LBrace => open.push(Token::RBrace),
      Token::LParen => open.push(Token::RParen),
      Token::LBracket => open.push(Token::RBracket),
      Token::RBrace | Token::RParen | Token::RBracket => {
        if open.pop().as_ref() != Some(&token) {
          return false;
        }
        // A selection set ends its definition.
        in_definition = !(open.is_empty() && token == Token::RBrace);
      }
      // Between a definition's keyword and its selection set: a name, a type condition and directives.
      Token::Name(_) | Token::At => {}
      _ if top => return false,
      _ => {}
    }
  }
  open.is_empty() && !in_definition && has_operation
}

/// Applies the GraphQL block-string indentation stripping algorithm.
fn dedent_block_string(raw: &str) -> String {
  let normalized = universal_newlines(raw);
  let lines: Vec<&str> = normalized.split('\n').collect();
  let mut common_indent: Option<usize> = None;
  let tail_lines = lines.iter().skip(1);
  for line in tail_lines {
    let indent = line.bytes().take_while(|byte| matches!(byte, b' ' | b'\t')).count();
    if indent < line.len() {
      common_indent = Some(common_indent.map_or(indent, |cur| cur.min(indent)));
    }
  }
  let indent = common_indent.unwrap_or(0);
  let mut formatted: Vec<&str> = Vec::with_capacity(lines.len());
  if let Some((first, rest)) = lines.split_first() {
    formatted.push(first);
    for line in rest {
      formatted.push(if line.len() >= indent { &line[indent..] } else { line });
    }
  }
  while formatted.first().is_some_and(|line| line.trim().is_empty()) {
    formatted.remove(0);
  }
  while formatted.last().is_some_and(|line| line.trim().is_empty()) {
    formatted.pop();
  }
  formatted.join("\n")
}
