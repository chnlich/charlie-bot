//! The secret files that the host configuration lists under `paths.secret_files`.
//!
//! The form of a file decides its secrets, tried in this order:
//! - a JSON object or array: each string under a key with a secret ending, at any depth;
//! - a private key (PEM or OpenSSH): each body line;
//! - netrc: each value after `password`;
//! - `KEY=value` lines: each value of a key with a secret ending;
//! - one line of any other text: the line, trimmed.
//!
//! Any other form is a fault. A fault names the file and never quotes it.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::value::RawValue;

use crate::config::source::config_path;
use crate::config::{PATHS_KEY, read_config_mapping};
use crate::paths;

const LIST_KEY: &str = "secret_files";

/// The key-name endings that mark a secret. Descriptions, model names, client ids and folder ids end in none of them.
const SECRET_KEY_ENDINGS: [&str; 4] = ["key", "token", "secret", "password"];

pub(super) fn is_secret_name(key: &str) -> bool {
  let name = key.to_ascii_lowercase();
  SECRET_KEY_ENDINGS.iter().any(|ending| name.ends_with(ending))
}

static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^(?:export\s+)?([A-Za-z_][A-Za-z0-9_.-]*)\s*=(.*)$").expect("a constant pattern")
});
static KEY_BEGIN: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^-----BEGIN (?:[A-Za-z0-9_-]+ )*PRIVATE KEY(?: BLOCK)?-----$")
    .expect("a constant pattern")
});

/// One secret of a listed file.
pub struct FileSecret {
  /// `PATH#ENTRY`, with the path as the configuration writes it.
  pub name: String,
  /// The text that a program takes: the decoded value, or the whole file for a private key.
  pub value: String,
  /// The texts that tool output can show of it.
  pub(super) patterns: Vec<String>,
}

#[derive(Default)]
pub struct Listed {
  pub secrets: Vec<FileSecret>,
  /// Each listed file, `~` expanded.
  pub files: Vec<PathBuf>,
  /// One message for each file, or for the list itself, that cannot be masked.
  pub faults: Vec<String>,
}

/// Read every listed file. One bad file leaves the others loaded.
pub fn load_listed(home: &Path) -> Listed {
  let mut listed = Listed::default();
  let written = match list(home) {
    Ok(written) => written,
    Err(fault) => {
      listed.faults.push(fault);
      return listed;
    }
  };
  for written in written {
    let path = PathBuf::from(paths::expanduser(&written));
    match read(&path) {
      Ok(entries) => listed.secrets.extend(entries.into_iter().map(|entry| FileSecret {
        name: format!("{written}#{}", entry.entry),
        value: entry.value,
        patterns: entry.patterns,
      })),
      Err(reason) => {
        listed
          .faults
          .push(format!("secret mask: {written} {reason}, so its values are not masked"));
      }
    }
    listed.files.push(path);
  }
  listed
}

fn list(home: &Path) -> Result<Vec<String>, String> {
  let path = config_path(home);
  let fault = || {
    format!(
      "secret mask: cannot read {PATHS_KEY}.{LIST_KEY} from {}, so no listed file is masked",
      path.display()
    )
  };
  let mapping = read_config_mapping(&path).map_err(|_| fault())?;
  match mapping.get(PATHS_KEY).and_then(|section| section.get(LIST_KEY)) {
    None => Ok(Vec::new()),
    Some(value) => serde_yaml::from_value(value.clone()).map_err(|_| fault()),
  }
}

struct Entry {
  entry: String,
  value: String,
  patterns: Vec<String>,
}

impl Entry {
  fn new(entry: impl Into<String>, value: &str) -> Self {
    Self { entry: entry.into(), value: value.to_string(), patterns: vec![value.to_string()] }
  }
}

const UNKNOWN_FORM: &str = "has no known secret file form";

fn read(path: &Path) -> Result<Vec<Entry>, &'static str> {
  if !path.is_absolute() {
    return Err("is not an absolute path");
  }
  // A pipe or a device would block the read.
  if !std::fs::metadata(path).map_err(|_| "cannot be read")?.is_file() {
    return Err("is not a regular file");
  }
  let bytes = std::fs::read(path).map_err(|_| "cannot be read")?;
  let text = String::from_utf8(bytes).map_err(|_| UNKNOWN_FORM)?;
  parse(&text).ok_or(UNKNOWN_FORM)
}

fn parse(text: &str) -> Option<Vec<Entry>> {
  let trimmed = text.trim();
  if trimmed.starts_with(['{', '['])
    && let Ok(document) = serde_json::from_str::<&RawValue>(trimmed)
  {
    let mut entries = Vec::new();
    json(document, &mut String::new(), false, &mut entries)?;
    return Some(entries);
  }
  if text.lines().any(|line| KEY_BEGIN.is_match(line.trim())) {
    return Some(vec![private_key(text)]);
  }
  if let Some(entries) = netrc(text).or_else(|| assignments(text)) {
    return Some(entries);
  }
  let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
  match (lines.next(), lines.next()) {
    (None, _) => Some(Vec::new()),
    // A broken one-line JSON document too: the whole line is the safe mask.
    (Some(line), None) => Some(vec![Entry::new("value", line)]),
    _ => None,
  }
}

/// The body lines of a multi-line value, which output can show one at a time.
fn body_lines(value: &str) -> impl Iterator<Item = String> {
  value
    .lines()
    .map(str::trim)
    .filter(|line| !line.starts_with("-----"))
    // A header such as `Proc-Type:` is no key material, and base64 holds no colon.
    .filter(|line| !line.contains(':'))
    .map(str::to_string)
}

fn private_key(text: &str) -> Entry {
  let mut inside = false;
  let mut patterns = Vec::new();
  for line in text.lines().map(str::trim) {
    if KEY_BEGIN.is_match(line) {
      inside = true;
    } else if line.starts_with("-----END ") {
      inside = false;
    } else if inside {
      patterns.extend(body_lines(line));
    }
  }
  Entry { entry: "private-key".to_string(), value: text.to_string(), patterns }
}

fn json(raw: &RawValue, at: &mut String, secret: bool, entries: &mut Vec<Entry>) -> Option<()> {
  let source = raw.get();
  let length = at.len();
  let mut child = |at: &mut String, key: &str, raw: &RawValue, secret: bool| {
    if !at.is_empty() {
      at.push('.');
    }
    at.push_str(key);
    let done = json(raw, at, secret, entries);
    at.truncate(length);
    done
  };
  match source.as_bytes().first()? {
    b'{' => {
      for (key, value) in serde_json::from_str::<BTreeMap<String, &RawValue>>(source).ok()? {
        child(at, &key, value, is_secret_name(&key))?;
      }
    }
    b'[' => {
      for (index, value) in
        serde_json::from_str::<Vec<&RawValue>>(source).ok()?.into_iter().enumerate()
      {
        child(at, &index.to_string(), value, secret)?;
      }
    }
    b'"' if secret => {
      let value: String = serde_json::from_str(source).ok()?;
      let mut entry = Entry::new(at.clone(), &value);
      // The file itself shows the escaped form.
      entry.patterns.push(source[1..source.len() - 1].to_string());
      if value.contains('\n') {
        entry.patterns.extend(body_lines(&value));
      }
      entries.push(entry);
    }
    _ => {}
  }
  Some(())
}

/// The passwords of a netrc text, or `None` when the text is not one.
fn netrc(text: &str) -> Option<Vec<Entry>> {
  let mut tokens = Vec::new();
  let mut in_macro = false;
  for line in text.lines().map(str::trim) {
    if in_macro {
      in_macro = !line.is_empty();
    } else if !line.starts_with('#') {
      for word in line.split_whitespace() {
        if word == "macdef" {
          in_macro = true;
          break;
        }
        tokens.push(word);
      }
    }
  }
  if !matches!(tokens.first(), Some(&("machine" | "default"))) {
    return None;
  }
  let mut entries = Vec::new();
  let mut seen: HashMap<&str, usize> = HashMap::new();
  let mut machine = String::new();
  let mut tokens = tokens.into_iter();
  while let Some(token) = tokens.next() {
    match token {
      "machine" | "default" => {
        let name = if token == "machine" { tokens.next()? } else { token };
        let count = seen.entry(name).or_default();
        *count += 1;
        machine = if *count == 1 { name.to_string() } else { format!("{name}:{count}") };
      }
      "login" | "account" => {
        tokens.next()?;
      }
      "password" => {
        let written = tokens.next()?;
        entries.push(quoted(machine.clone(), written));
      }
      _ => return None,
    }
  }
  Some(entries)
}

/// The `KEY=value` lines of an env file, or `None` when the text is not one.
fn assignments(text: &str) -> Option<Vec<Entry>> {
  let lines: Vec<&str> =
    text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).collect();
  let pairs = lines
    .iter()
    .map(|line| {
      let found = ASSIGNMENT.captures(line)?;
      Some((found.get(1)?.as_str(), found.get(2)?.as_str().trim()))
    })
    .collect::<Option<Vec<_>>>()?;
  // A single line that ends in `=` is base64 padding, not an assignment.
  match pairs.as_slice() {
    [] => return None,
    [(_, value)] if value.trim_matches('=').is_empty() => return None,
    _ => {}
  }
  Some(
    pairs
      .into_iter()
      .filter(|(key, _)| is_secret_name(key))
      .map(|(key, written)| quoted(key.to_string(), written))
      .collect(),
  )
}

/// A value as a shell or netrc reader takes it: without its quotes, and without a comment after it.
fn quoted(entry: String, written: &str) -> Entry {
  for quote in ['"', '\''] {
    if let Some(rest) = written.strip_prefix(quote)
      && let Some(end) = rest.rfind(quote)
    {
      let inner = &rest[..end];
      if quote == '\'' || !inner.contains('\\') {
        return Entry::new(entry, inner);
      }
      let mut value = String::new();
      let mut characters = inner.chars();
      while let Some(character) = characters.next() {
        match character {
          '\\' => value.extend(characters.next()),
          other => value.push(other),
        }
      }
      let mut unescaped = Entry::new(entry, &value);
      unescaped.patterns.push(inner.to_string());
      return unescaped;
    }
  }
  let value = written.split(" #").next().unwrap_or(written).trim_end();
  Entry::new(entry, value)
}

#[cfg(test)]
mod tests;
