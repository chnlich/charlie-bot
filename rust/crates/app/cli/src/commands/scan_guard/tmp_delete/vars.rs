//! The variables that a shell text sets to fixed values, so that the guard reads `$NAME` as the path it stands for.

use std::collections::{HashMap, HashSet};

use charliebot_core::paths::HOME_ENV;

use super::super::command::{self as words, assignment};
use crate::commands::shell_lexer::SUBSTITUTION;

/// The most values one word can expand to. A word with more names no known path.
const MAX_VALUES: usize = 64;

/// The variables of one shell scope. A `for` variable has one value per item of its list.
#[derive(Clone, Default)]
pub(super) struct Vars {
  values: HashMap<String, Vec<String>>,
  exported: HashSet<String>,
}

impl Vars {
  pub(super) fn inherit(&mut self, name: &str, value: &str) {
    if !self.values.contains_key(name) {
      self.values.insert(name.to_string(), vec![value.to_string()]);
      self.exported.insert(name.to_string());
    }
  }

  /// Adds the values of `other`.
  pub(super) fn merge(&mut self, other: &Vars) {
    self.values.extend(other.values.clone());
  }

  /// The variables a child process inherits.
  pub(super) fn exported(&self) -> Vars {
    let mut child = self.clone();
    child.values.retain(|name, _| self.exported.contains(name));
    child
  }

  /// Sets each `NAME=VALUE` that a child process is started with.
  pub(super) fn set_env(&mut self, env: &[(String, String)], home: &str) {
    for (name, value) in env {
      self.set(name, value, home);
      self.exported.insert(name.clone());
    }
  }

  /// Reads what one command changes: assignments without a command, `export` and its kin, `for`, `read` and `unset`.
  pub(super) fn apply(
    &mut self,
    env: &[(String, String)],
    argv: &[String],
    quoted: &[bool],
    home: &str,
  ) {
    let Some(first) = argv.first().map(String::as_str) else {
      for (name, value) in env {
        self.set(name, value, home);
      }
      return;
    };
    match first {
      "export" | "declare" | "typeset" | "local" | "readonly" => {
        for (name, value) in words::export_assignments(argv) {
          self.set(&name, &value, home);
        }
        if first == "export" {
          for arg in &argv[1..] {
            let name = assignment(arg).map_or_else(|| arg.clone(), |(name, _)| name);
            self.exported.insert(name);
          }
        }
      }
      "for" => {
        let Some(name) = argv.get(1) else {
          return;
        };
        let mut items = Vec::new();
        if argv.get(2).is_some_and(|word| word == "in") {
          for (item, quoted) in argv.iter().zip(quoted).skip(3) {
            items.extend(self.expand(item, *quoted, home));
          }
        }
        items.truncate(MAX_VALUES);
        self.put(name, items);
      }
      "read" | "unset" => {
        for name in &argv[1..] {
          self.values.remove(name);
        }
      }
      _ => {}
    }
  }

  fn set(&mut self, name: &str, value: &str, home: &str) {
    let values = self.expand(value, true, home);
    self.put(name, values);
  }

  fn put(&mut self, name: &str, values: Vec<String>) {
    if values.is_empty() {
      self.values.remove(name);
    } else {
      self.values.insert(name.to_string(), values);
    }
  }

  /// The values `word` can stand for, or none when it holds a variable or substitution that the text does not fix. An
  /// unquoted word that held a variable splits at whitespace, as the shell splits it.
  pub(super) fn expand(&self, word: &str, quoted: bool, home: &str) -> Vec<String> {
    if word.contains(SUBSTITUTION) {
      return Vec::new();
    }
    if !word.contains('$') {
      return vec![word.to_string()];
    }
    let mut found = vec![String::new()];
    let mut rest = word;
    while let Some(at) = rest.find('$') {
      let Some((name, length)) = reference(&rest[at + 1..]) else {
        return Vec::new();
      };
      let values = match self.values.get(name) {
        Some(values) => values.clone(),
        None if name == HOME_ENV => vec![home.to_string()],
        None => return Vec::new(),
      };
      if found.len() * values.len() > MAX_VALUES {
        return Vec::new();
      }
      let head = &rest[..at];
      found = found
        .iter()
        .flat_map(|start| values.iter().map(move |value| format!("{start}{head}{value}")))
        .collect();
      rest = &rest[at + 1 + length..];
    }
    let found = found.into_iter().map(|start| format!("{start}{rest}"));
    if quoted {
      found.collect()
    } else {
      found
        .flat_map(|value| value.split_whitespace().map(String::from).collect::<Vec<_>>())
        .collect()
    }
  }
}

/// The variable named after a `$`, and the length of the reference: `NAME`, `{NAME}`, or `{NAME…}` with a `:?`, `?`,
/// `:-` or `-` suffix, which gives the value of a set variable. Other forms change the value, so they name none.
fn reference(text: &str) -> Option<(&str, usize)> {
  let name_length =
    |text: &str| text.find(|c: char| c != '_' && !c.is_ascii_alphanumeric()).unwrap_or(text.len());
  let Some(braced) = text.strip_prefix('{') else {
    let length = name_length(text);
    return (length > 0).then(|| (&text[..length], length));
  };
  let length = name_length(braced);
  let close = braced.find('}')?;
  let suffix = braced.get(length..close)?;
  let keeps = suffix.is_empty() || [":?", "?", ":-", "-"].iter().any(|op| suffix.starts_with(op));
  (length > 0 && keeps).then(|| (&braced[..length], close + 2))
}
