//! Whether two inline scripts are one script in different spellings: line breaks and spaces, comments, quote marks,
//! trailing commas, the semicolon that ends a block, and the order of an object's keys.
//!
//! This is no JavaScript parser. It reads enough to compare a page's script with a short set-up of a template, and
//! whatever it cannot read is a different script. A match only chooses which text the server sends, the template's.

use std::vec::IntoIter;

/// The bracket depth past which a script is not read, so a page cannot exhaust the stack.
const MAX_DEPTH: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Token {
  Word(String),
  Text(String),
  Mark(char),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Node {
  Leaf(Token),
  /// A bracket pair by its opening bracket, with its contents split at the commas.
  Group(char, Vec<Vec<Node>>),
}

/// A script in the form that all its spellings share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Spelling(Vec<Vec<Node>>);

impl Spelling {
  /// `None` for a script this module cannot read.
  pub(crate) fn of(script: &str) -> Option<Self> {
    let mut tokens = tokens(script)?.into_iter();
    let mut items = items(&mut tokens, None, 0)?;
    items.iter_mut().for_each(trim_semicolons);
    Some(Self(items))
  }
}

/// The comma-separated items up to the `close` bracket, or up to the end for `None`.
fn items(
  tokens: &mut IntoIter<Token>,
  close: Option<char>,
  depth: usize,
) -> Option<Vec<Vec<Node>>> {
  let mut items = vec![Vec::new()];
  loop {
    let Some(token) = tokens.next() else {
      if close.is_some() {
        return None;
      }
      break;
    };
    let node = match token {
      Token::Mark(',') => {
        items.push(Vec::new());
        continue;
      }
      Token::Mark(open @ ('(' | '[' | '{')) => {
        if depth == MAX_DEPTH {
          return None;
        }
        let close = match open {
          '(' => ')',
          '[' => ']',
          _ => '}',
        };
        let mut inner = self::items(tokens, Some(close), depth + 1)?;
        if open == '{' {
          inner.iter_mut().for_each(trim_semicolons);
          sort_object(&mut inner);
        }
        Node::Group(open, inner)
      }
      Token::Mark(mark @ (')' | ']' | '}')) => {
        if close != Some(mark) {
          return None;
        }
        break;
      }
      token => Node::Leaf(token),
    };
    items.last_mut()?.push(node);
  }
  // A trailing comma, or nothing between the brackets.
  if items.last().is_some_and(Vec::is_empty) {
    items.pop();
  }
  Some(items)
}

fn trim_semicolons(item: &mut Vec<Node>) {
  let semicolon = Node::Leaf(Token::Mark(';'));
  while item.last() == Some(&semicolon) {
    item.pop();
  }
  let leading = item.iter().take_while(|node| **node == semicolon).count();
  item.drain(..leading);
}

/// Puts the entries of an object literal in one order, with bare and quoted keys written alike. Braces that hold
/// anything but `key: value` entries stay as they are.
fn sort_object(entries: &mut [Vec<Node>]) {
  let is_entry = |entry: &Vec<Node>| {
    matches!(
      entry.as_slice(),
      [Node::Leaf(Token::Word(_) | Token::Text(_)), Node::Leaf(Token::Mark(':')), ..]
    )
  };
  if !entries.iter().all(is_entry) {
    return;
  }
  for entry in entries.iter_mut() {
    if let Node::Leaf(Token::Text(key)) = &mut entry[0] {
      entry[0] = Node::Leaf(Token::Word(std::mem::take(key)));
    }
  }
  entries.sort();
}

fn tokens(script: &str) -> Option<Vec<Token>> {
  let mut tokens = Vec::new();
  let mut chars = script.chars().peekable();
  let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
  let ends_line = |c: char| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}');
  while let Some(c) = chars.next() {
    match c {
      c if c.is_whitespace() || c == '\u{feff}' => {}
      '/' if chars.peek() == Some(&'/') => while chars.next().is_some_and(|c| !ends_line(c)) {},
      '/' if chars.peek() == Some(&'*') => {
        chars.next();
        let mut previous = ' ';
        loop {
          let next = chars.next()?;
          if previous == '*' && next == '/' {
            break;
          }
          previous = next;
        }
      }
      '\'' | '"' | '`' => {
        let mut text = String::new();
        loop {
          match chars.next()? {
            end if end == c => break,
            // Only the escapes that stand for the character itself; any other changes the text or drops the backslash.
            '\\' => text.push(chars.next().filter(|e| matches!(e, '\\' | '\'' | '"' | '`' | '$'))?),
            '$' if c == '`' && chars.peek() == Some(&'{') => return None,
            line_end if c != '`' && matches!(line_end, '\n' | '\r') => return None,
            other => text.push(other),
          }
        }
        tokens.push(Token::Text(text));
      }
      c if is_word(c) => {
        let mut word = String::from(c);
        while let Some(next) = chars.next_if(|&next| is_word(next)) {
          word.push(next);
        }
        tokens.push(Token::Word(word));
      }
      mark => tokens.push(Token::Mark(mark)),
    }
  }
  Some(tokens)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn spellings_of_one_script_match_and_changed_scripts_do_not() {
    let of = |script: &str| Spelling::of(script).expect("the script reads");
    let setup = of(
      "go('ready', function() { draw(body, {marks: [{left: '\\\\(', shown: false}], strict: false,}); });",
    );
    let same = "// set-up\ngo(\"ready\",function(){\n  draw( body , { 'strict' : false , marks : [ { shown:false,\"left\":\"\\\\(\" } , ] } )\n} /* end */ )";
    assert!(of(same) == setup);
    for other in [
      "go('ready', function() { draw(body, {marks: [{left: '\\(', shown: false}], strict: false}); });",
      "go('ready', function() { draw(body, {marks: [{left: '\\\\(', shown: false}], strict: steal()}); });",
      "go('ready', function() { draw(body, {marks: [{left: '\\\\(', shown: false}], strict: false}); steal(); });",
      "go('ready', function() { draw(body, {marks: [{left: '\\\\(', shown: false}], strict: false}); }); steal()",
      "// set-up\u{2028}steal()\ngo('ready', function() { draw(body, {marks: [{left: '\\\\(', shown: false}], strict: false}); });",
    ] {
      assert!(Spelling::of(other) != Some(setup.clone()), "{other}");
    }
    assert!(Spelling::of(&"(".repeat(100_000)).is_none());
  }
}
