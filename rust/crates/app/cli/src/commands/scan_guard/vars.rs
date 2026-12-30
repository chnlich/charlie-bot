//! The variables that a shell text sets to fixed values, so that the guard reads `$NAME` as the path it stands for, and the
//! arguments of its call, which `$1` and `$@` stand for.

use std::collections::{HashMap, HashSet};

use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::paths::HOME_ENV;

use super::command::{self as words, assignment};
use super::params::{ALL_WORDS, Params, set_replaces};
use crate::commands::shell_lexer::SUBSTITUTION;

/// The most values one word can expand to. A word with more names no known path.
const MAX_VALUES: usize = 64;

/// The variables of one shell scope. A `for` variable has one value per item of its list.
#[derive(Clone, Default)]
pub(super) struct Vars {
  values: HashMap<String, Vec<String>>,
  exported: HashSet<String>,
  pub params: Params,
}

impl Vars {
  pub(super) fn inherit(&mut self, name: &str, value: &str) {
    if !self.values.contains_key(name) {
      self.values.insert(name.to_string(), vec![value.to_string()]);
      self.exported.insert(name.to_string());
    }
  }

  /// Whether the scope holds a value for `name`, an unfixed one of `HOME` and `CHARLIEBOT_HOME` included.
  pub(super) fn sets(&self, name: &str) -> bool {
    self.values.contains_key(name)
  }

  /// Gives `name` the values that a caller has already read.
  pub(super) fn define(&mut self, name: &str, values: Vec<String>) {
    self.put(name, values);
  }

  /// Adds the values of `other`.
  pub(super) fn merge(&mut self, other: &Vars) {
    self.values.extend(other.values.clone());
  }

  /// The variables a child process inherits.
  pub(super) fn exported(&self) -> Vars {
    let mut child = self.clone();
    child.values.retain(|name, _| self.exported.contains(name));
    child.params = Params::default();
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
      "shift" => self.params.forget(),
      "set" if set_replaces(&argv[1..]) => self.params.forget(),
      // `NAME+=VALUE` changes the value in a way the guard does not follow, so the old one no longer stands.
      _ => {
        if let Some((name, _)) = first.split_once("+=") {
          self.put(name, Vec::new());
        }
      }
    }
  }

  fn set(&mut self, name: &str, value: &str, home: &str) {
    let values = self.expand(value, true, home);
    self.put(name, values);
  }

  fn put(&mut self, name: &str, values: Vec<String>) {
    // These two have a value before the text sets one, and a child process gets the new one. A value that the text does
    // not fix is kept as no value, so that a later read does not fall back to the old one.
    if [HOME_ENV, CHARLIEBOT_HOME_ENV].contains(&name) {
      self.exported.insert(name.to_string());
      self.values.insert(name.to_string(), values);
      return;
    }
    if values.is_empty() {
      self.values.remove(name);
    } else {
      self.values.insert(name.to_string(), values);
    }
  }

  /// The words that `word` becomes, each with the values it can stand for. `"$@"` becomes one word per argument.
  pub(super) fn fields(&self, word: &str, quoted: bool, home: &str) -> Vec<Vec<String>> {
    let Some(args) = self.params.args().filter(|_| ALL_WORDS.contains(&word)) else {
      return vec![self.expand(word, quoted, home)];
    };
    if !quoted {
      let split = |value: &String| value.split_whitespace().map(String::from).collect::<Vec<_>>();
      return args.iter().map(|values| values.iter().flat_map(split).collect()).collect();
    }
    if !word.contains('*') {
      return args.to_vec();
    }
    let joined: Option<Vec<&str>> = args
      .iter()
      .map(|values| match values.as_slice() {
        [value] => Some(value.as_str()),
        _ => None,
      })
      .collect();
    vec![joined.map(|values| values.join(" ")).into_iter().collect()]
  }

  /// The values of `$name`: a variable, a positional parameter, or `@` or `*` for all of them. `default` is the word
  /// of `${1-word}`, and whether a `:` makes it stand in for an empty argument too.
  fn lookup(&self, name: &str, default: Option<(bool, &str)>, home: &str) -> Vec<String> {
    if matches!(name, "@" | "*") {
      let args = self.params.args().unwrap_or_default();
      return if args.iter().any(Vec::is_empty) { Vec::new() } else { args.concat() };
    }
    if let Ok(number) = name.parse::<usize>() {
      let Some(args) = self.params.args().filter(|_| number > 0) else {
        return Vec::new();
      };
      let values = args.get(number - 1);
      let empty = |values: &Vec<String>| values.len() == 1 && values[0].is_empty();
      return match (values, default) {
        (None, Some((_, word))) => self.expand(word, true, home),
        (Some(values), Some((true, word))) if empty(values) => self.expand(word, true, home),
        (values, _) => values.cloned().unwrap_or_default(),
      };
    }
    match self.values.get(name) {
      Some(values) => values.clone(),
      None if name == HOME_ENV => vec![home.to_string()],
      None => Vec::new(),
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
      let Some((name, length, default)) = reference(&rest[at + 1..]) else {
        return Vec::new();
      };
      let values = self.lookup(name, default, home);
      if values.is_empty() || found.len() * values.len() > MAX_VALUES {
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

/// The name of a reference, its length, and the default word of `${NAME-word}` with whether it had a `:`.
type Reference<'a> = (&'a str, usize, Option<(bool, &'a str)>);

/// The reference after a `$`: `NAME`, `1`, `@`, `*`, `{NAME}`, or `{NAME…}` with a `:?`, `?`, `:-` or `-` suffix, which
/// gives the value of a set variable. Other forms change the value, so they name none.
fn reference(text: &str) -> Option<Reference<'_>> {
  let name_length = |text: &str| {
    if text.starts_with(['@', '*']) {
      return 1;
    }
    text.find(|c: char| c != '_' && !c.is_ascii_alphanumeric()).unwrap_or(text.len())
  };
  let Some(braced) = text.strip_prefix('{') else {
    // `$12` is `$1` and then `2`.
    let digit = text.starts_with(|c: char| c.is_ascii_digit());
    let length = if digit { 1 } else { name_length(text) };
    return (length > 0).then(|| (&text[..length], length, None));
  };
  let length = name_length(braced);
  let mut depth = 0usize;
  let close = braced.char_indices().find_map(|(at, c)| match c {
    '{' => {
      depth += 1;
      None
    }
    '}' if depth == 0 => Some(at),
    '}' => {
      depth -= 1;
      None
    }
    _ => None,
  })?;
  let suffix = braced.get(length..close)?;
  let keeps = suffix.is_empty() || [":?", "?", ":-", "-"].iter().any(|op| suffix.starts_with(op));
  let default = suffix
    .strip_prefix(":-")
    .map(|word| (true, word))
    .or_else(|| suffix.strip_prefix('-').map(|word| (false, word)));
  (length > 0 && keeps).then(|| (&braced[..length], close + 2, default))
}
