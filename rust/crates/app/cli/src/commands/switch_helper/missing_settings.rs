//! The release report of the settings this host lacks: `missing-settings HOME CLONE OLD TARGET` compares
//! `configs/config.example.yaml` at OLD and at TARGET with HOME's configuration. It prints one line for each key the home
//! does not set and that TARGET's example has and OLD's lacks, or whose example default changed or went away. With no
//! such key it prints one line that says nothing is missing.
//!
//! The lines carry key paths and example text only, never a value of the home's config. The list is a report: the
//! switch logs a failure of this read and goes on.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use anyhow::{Context as _, Result, bail};
use charliebot_cli_common::exit::CliExit;
use charliebot_core::config::source::config_file_name;
use charliebot_core::git::GIT_PROGRAM;
use charliebot_core::repo_root::{CONFIG_EXAMPLE_FILE_NAME, CONFIGS_DIR_NAME};
use regex::Regex;
use serde_json::Value;

use super::common::{exact, failed, read_config};

/// The example config's path in a commit.
fn example_path() -> String {
  format!("{CONFIGS_DIR_NAME}/{CONFIG_EXAMPLE_FILE_NAME}")
}
/// The longest example value, comment or commit subject a line shows, in characters.
const SHORT: usize = 80;

/// `missing-settings HOME CLONE OLD TARGET`: the report. See the module comment.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let [home, clone, old, target] = exact::<4>(args)?;
  for line in report(Path::new(&home), Path::new(&clone), &old, &target).map_err(failed)? {
    println!("{line}");
  }
  Ok(())
}

/// One key of the example. A key of a list's items is one key, `list[].key`, with a value for each item.
#[derive(Debug, Default)]
struct Key {
  /// The values of its uncommented occurrences, `None` when there is none.
  live: Option<Vec<String>>,
  /// The values of its commented-out occurrences.
  commented: Option<Vec<String>>,
  /// The comment above its first occurrence, or the one that trails it.
  comment: String,
  line: usize,
}

impl Key {
  /// The default the example states: the uncommented value, else the commented one.
  fn default_value(&self) -> String {
    self
      .live
      .as_ref()
      .or(self.commented.as_ref())
      .map(|values| {
        values.iter().filter(|value| !value.is_empty()).cloned().collect::<Vec<_>>().join(", ")
      })
      .unwrap_or_default()
  }

  fn same(&self, other: &Self) -> bool {
    self.live == other.live && self.commented == other.commented
  }
}

type Example = BTreeMap<String, Key>;

/// A key that holds the lines indented under it.
struct Open {
  indent: usize,
  path: String,
  /// The key has a value of its own, so no line under it is a child.
  scalar: bool,
}

/// The keys of an example text. A commented line counts as an optional key when it reads as YAML: a lower-case key
/// with a one-word, quoted, bracketed or `<placeholder>` value, or any value under a key that is itself commented out.
/// Every other comment is prose, and so is a commented line indented under a key that has a value: an example list
/// entry placed there belongs to no key.
fn parse(text: &str) -> Example {
  static KEY: OnceLock<Regex> = OnceLock::new();
  static SHORT_VALUE: OnceLock<Regex> = OnceLock::new();
  static TRAILING: OnceLock<Regex> = OnceLock::new();
  let key_line =
    KEY.get_or_init(|| Regex::new(r"^([a-z][a-z0-9_]*):(?:\s+(.*))?$").expect("the key pattern"));
  let short_value = SHORT_VALUE.get_or_init(|| {
    Regex::new(r#"^(?:<[^>]*>\S*|"[^"]*"|'[^']*'|\[.*\]|\{.*\}|[^\s#<"'\[{]\S*)?(?:\s+#.*)?$"#)
      .expect("the value pattern")
  });
  let trailing = TRAILING.get_or_init(|| Regex::new(r"(?:^|\s+)#\s*(.*)$").expect("the comment"));

  let mut keys = Example::new();
  let mut live: Vec<Open> = Vec::new();
  let mut commented: Vec<Open> = Vec::new();
  let mut prose = String::new();
  for (number, line) in text.lines().enumerate() {
    let trimmed = line.trim();
    let column = line.len() - line.trim_start().len();
    let (is_comment, mut indent, mut body) = match trimmed.strip_prefix('#') {
      // `  #   key:` stands where `key:` would stand with the `#` and one space removed.
      Some(rest) => {
        let spaces = rest.len() - rest.trim_start().len();
        (true, column + spaces.saturating_sub(1), rest.trim_start())
      }
      None => (false, column, trimmed),
    };
    if body.is_empty() {
      prose.clear();
      continue;
    }
    let item = body.strip_prefix("- ");
    let dash_indent = indent;
    if let Some(rest) = item {
      indent += 2;
      body = rest.trim_start();
    }
    let level = if item.is_some() { dash_indent + 1 } else { indent };
    let stack = if is_comment { &mut commented } else { &mut live };
    while stack.last().is_some_and(|open| open.indent >= level) {
      stack.pop();
    }
    // A commented line hangs under the deepest key above its column, commented or not.
    let parent = if is_comment {
      let inner = commented.last();
      let outer = live.iter().rev().find(|open| open.indent < level);
      match (inner, outer) {
        (Some(inner), Some(outer)) if outer.indent > inner.indent => Some((outer, false)),
        (Some(inner), _) => Some((inner, true)),
        (None, outer) => outer.map(|open| (open, false)),
      }
    } else {
      commented.clear();
      live.last().map(|open| (open, false))
    };
    let under_scalar = is_comment && parent.is_some_and(|(open, _)| open.scalar);
    let (parent_path, under_commented) =
      parent.map(|(open, inner)| (open.path.clone(), inner)).unwrap_or_default();

    let found = key_line.captures(body).filter(|found| {
      let value = found.get(2).map_or("", |value| value.as_str());
      !under_scalar && (!is_comment || under_commented || short_value.is_match(value))
    });
    let Some(found) = found else {
      if is_comment {
        if !prose.is_empty() {
          prose.push(' ');
        }
        prose.push_str(body);
      } else if item.is_some()
        && let Some(owner) = keys.get_mut(&parent_path)
      {
        owner.live.get_or_insert_default().push(body.to_string());
      }
      continue;
    };
    let stack = if is_comment { &mut commented } else { &mut live };
    let parent_path = if item.is_some() {
      let path = format!("{parent_path}[]");
      stack.push(Open { indent: level, path: path.clone(), scalar: false });
      path
    } else {
      parent_path
    };
    let name = &found[1];
    let path =
      if parent_path.is_empty() { name.to_string() } else { format!("{parent_path}.{name}") };
    let raw = found.get(2).map_or("", |value| value.as_str());
    let (value, after) = match trailing.captures(raw) {
      Some(found) => (&raw[..found.get(0).expect("a match").start()], found[1].to_string()),
      None => (raw, String::new()),
    };
    let key = keys.entry(path.clone()).or_insert_with(|| Key { line: number, ..Key::default() });
    if key.comment.is_empty() {
      key.comment = if after.is_empty() { std::mem::take(&mut prose) } else { after };
    }
    let values = if is_comment { &mut key.commented } else { &mut key.live };
    let value = value.trim();
    values.get_or_insert_default().push(value.to_string());
    prose.clear();
    let scalar = !matches!(value, "" | "[]" | "{}");
    stack.push(Open { indent, path, scalar });
  }
  keys
}

/// Whether the config sets `path`; a `[]` segment is set when any item of the list sets the rest.
fn sets(config: &Value, path: &str) -> bool {
  let (segment, rest) = match path.split_once('.') {
    Some((segment, rest)) => (segment, Some(rest)),
    None => (path, None),
  };
  let (name, list) = match segment.strip_suffix("[]") {
    Some(name) => (name, true),
    None => (segment, false),
  };
  let Some(found) = config.get(name) else { return false };
  let Some(rest) = rest else { return true };
  if list {
    found.as_array().is_some_and(|items| items.iter().any(|item| sets(item, rest)))
  } else {
    sets(found, rest)
  }
}

/// Whether a key above `path` is one of `listed`.
fn under_listed(path: &str, listed: &BTreeSet<&str>) -> bool {
  path.match_indices('.').any(|(end, _)| listed.contains(path[..end].trim_end_matches("[]")))
}

fn short(text: &str) -> String {
  match text.char_indices().nth(SHORT) {
    Some((end, _)) => format!("{}...", &text[..end]),
    None => text.to_string(),
  }
}

/// What the line says of `key`, or `None` when the change leaves nothing for the host to set.
fn describe(old: Option<&Key>, new: Option<&Key>) -> Option<String> {
  let shown = |key: &Key| {
    let value = key.default_value();
    short(if value.is_empty() { &key.comment } else { &value })
  };
  let with = |what: &str, label: &str, key: &Key| {
    let text = shown(key);
    if text.is_empty() { what.to_string() } else { format!("{what}, {label}: {text}") }
  };
  match (old, new) {
    (None, Some(new)) => Some(with("new", "example", new)),
    (Some(old), None) => Some(with("removed from the example", "was", old)),
    (Some(old), Some(new)) if old.live.is_some() && new.live.is_none() => {
      Some(with("default went away", "was", old))
    }
    (Some(old), Some(new)) if old.default_value() != new.default_value() => {
      let value = |key: &Key| match key.default_value() {
        value if value.is_empty() => "(no inline value)".to_string(),
        value => short(&value),
      };
      Some(format!("default changed: {} -> {}", value(old), value(new)))
    }
    _ => None,
  }
}

fn git(clone: &Path, args: &[&str]) -> Result<String> {
  let output =
    Command::new(GIT_PROGRAM).arg("-C").arg(clone).args(args).output().context("run git")?;
  if !output.status.success() {
    bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
  }
  String::from_utf8(output.stdout).context("git output is not UTF-8")
}

/// The example at `commit`. An example that cannot be read or is not YAML fails.
fn example_at(clone: &Path, commit: &str) -> Result<Example> {
  let text = git(clone, &["show", &format!("{commit}:{}", example_path())])?;
  serde_yaml::from_str::<serde_yaml::Value>(&text)
    .with_context(|| format!("{} at {commit} is not YAML", example_path()))?;
  Ok(parse(&text))
}

/// For each key, the last commit between `old` and `target` that changed it. The range is symmetric, so a switch back to
/// an older commit names the commits it leaves.
fn commits_by_key(clone: &Path, old: &str, target: &str) -> Result<HashMap<String, String>> {
  let log = git(
    clone,
    &["log", "--reverse", "--format=%h %s", &format!("{old}...{target}"), "--", &example_path()],
  )?;
  let mut commits = HashMap::new();
  for line in log.lines() {
    let (sha, subject) = line.split_once(' ').unwrap_or((line, ""));
    // A commit that adds the example has no earlier one, so all its keys are its own.
    let before = example_at(clone, &format!("{sha}^")).unwrap_or_default();
    let after = example_at(clone, sha)?;
    let label = format!("{sha} {}", short(subject));
    for path in before.keys().chain(after.keys()) {
      let unchanged =
        matches!((before.get(path), after.get(path)), (Some(a), Some(b)) if a.same(b));
      if !unchanged {
        commits.insert(path.clone(), label.clone());
      }
    }
  }
  Ok(commits)
}

fn report(home: &Path, clone: &Path, old: &str, target: &str) -> Result<Vec<String>> {
  let before = example_at(clone, old)?;
  let after = example_at(clone, target)?;
  // The parse error could quote the file, so it is dropped: no value of the home's config reaches the log.
  let file_name = config_file_name(home);
  let Ok(config) = read_config(home) else { bail!("cannot read the home's {file_name}") };

  let mut order: Vec<(usize, &String)> = after.iter().map(|(path, key)| (key.line, path)).collect();
  order.extend(
    before
      .iter()
      .filter(|(path, _)| !after.contains_key(*path))
      .map(|(path, key)| (key.line, path)),
  );
  order.sort();
  let found: Vec<(&String, String)> = order
    .into_iter()
    .filter(|(_, path)| !sets(&config, path))
    .filter_map(|(_, path)| Some((path, describe(before.get(path), after.get(path))?)))
    .collect();
  if found.is_empty() {
    return Ok(vec![format!(
      "none: {file_name} lacks nothing that {} added or changed from {old:.12} to {target:.12}",
      example_path()
    )]);
  }
  let listed: BTreeSet<&str> = found.iter().map(|(path, _)| path.as_str()).collect();
  let commits = commits_by_key(clone, old, target)?;
  Ok(
    found
      .iter()
      .filter(|(path, _)| !under_listed(path, &listed))
      .map(|(path, text)| {
        let commit = commits.get(*path).map_or("commit unknown", String::as_str);
        format!("{path}: {text} [{commit}]")
      })
      .collect(),
  )
}

#[cfg(test)]
mod tests {
  use tempfile::TempDir;

  use super::*;

  struct Repo {
    dir: TempDir,
  }

  impl Repo {
    fn new() -> Self {
      let repo = Self { dir: tempfile::tempdir().unwrap() };
      repo.run(&["init", "-q"]);
      repo
    }

    fn run(&self, args: &[&str]) -> String {
      let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
      git(self.dir.path(), &[&identity[..], args].concat()).unwrap().trim().to_string()
    }

    fn commit(&self, example: Option<&str>, subject: &str) -> String {
      let path = self.dir.path().join(example_path());
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      match example {
        Some(text) => std::fs::write(&path, text).unwrap(),
        None => std::fs::remove_file(&path).unwrap(),
      }
      self.run(&["add", "-A"]);
      self.run(&["commit", "-q", "-m", subject]);
      self.run(&["rev-parse", "HEAD"])
    }

    fn report(&self, config: &str, old: &str, new: &str) -> Result<Vec<String>> {
      let old = self.commit(Some(old), "old");
      let new = self.commit(Some(new), "change");
      let home = tempfile::tempdir().unwrap();
      std::fs::write(home.path().join("config.yaml"), config).unwrap();
      report(home.path(), self.dir.path(), &old, &new)
    }
  }

  fn lines(config: &str, old: &str, new: &str) -> Vec<String> {
    Repo::new().report(config, old, new).unwrap()
  }

  /// The lines without their commit.
  fn found(config: &str, old: &str, new: &str) -> Vec<String> {
    lines(config, old, new)
      .iter()
      .map(|line| line.rsplit_once(" [").map_or(line.clone(), |(text, _)| text.to_string()))
      .collect()
  }

  #[test]
  fn a_new_key_is_listed_with_its_commit_and_a_new_block_once() {
    let out = lines("a:\n  x: 1\n", "a:\n  x: 1\n", "a:\n  x: 1\n  y: 2\nb:\n  c: 3\n  d: 4\n");
    assert_eq!(out.len(), 2, "{out:?}");
    assert!(
      out[0].starts_with("a.y: new, example: 2 [") && out[0].ends_with(" change]"),
      "{out:?}"
    );
    assert!(out[1].starts_with("b: new"), "{out:?}");
  }

  #[test]
  fn a_new_commented_key_is_listed_and_prose_is_not() {
    let new = concat!(
      "a:\n  x: 1\n  # The address people use: no default.\n  # url: https://<host>:1\n",
      "  # billing: subscription | payg says how it is paid for.\n",
      "  calls:\n    first: one\n  # To add one, append:\n  #   - id: two\n  #     model: m\n",
      "  backends: {}\n  #  gemini:\n  #    label: Gemini Live\n",
    );
    assert_eq!(
      found("{}", "a:\n  x: 1\n  backends: {}\n  calls:\n    first: one\n", new),
      vec!["a.url: new, example: https://<host>:1", "a.backends.gemini: new"]
    );
  }

  #[test]
  fn a_changed_default_and_a_removed_default_are_listed() {
    let old = "a:\n  x: 1\n  y: gemini\n  z: 3\n";
    let new = "a:\n  x: 2\n  # y: gemini\n";
    assert_eq!(
      found("{}", old, new),
      vec![
        "a.x: default changed: 1 -> 2",
        "a.y: default went away, was: gemini",
        "a.z: removed from the example, was: 3",
      ]
    );
  }

  #[test]
  fn a_block_that_becomes_empty_is_listed_once() {
    let old = "a:\n  # The servers.\n  b:\n    c:\n      d: 1\n";
    let new = "a:\n  b: {}\n  #  c:\n  #    d: 1\n";
    assert_eq!(found("{}", old, new), vec!["a.b: default changed: (no inline value) -> {}"]);
  }

  #[test]
  fn a_key_the_home_sets_is_not_listed_and_no_home_value_is_printed() {
    let old = "a:\n  x: 1\n  list:\n    - id: one\n";
    let new = "a:\n  x: 2\n  list:\n    - id: one\n      bill: payg\n";
    let out = lines("a:\n  x: secret\n  list:\n    - bill: secret\n", old, new);
    assert_eq!(out.len(), 1, "{out:?}");
    assert!(out[0].starts_with("none: "), "{out:?}");
    assert!(!found("a:\n  x: secret\n", old, new).join("\n").contains("secret"));
  }

  #[test]
  fn an_unreadable_example_fails() {
    let repo = Repo::new();
    let old = repo.commit(Some("a: 1\n"), "old");
    let gone = repo.commit(None, "gone");
    let broken = repo.commit(Some("a: [\n"), "broken");
    let home = tempfile::tempdir().unwrap();
    for target in [gone, broken] {
      assert!(report(home.path(), repo.dir.path(), &old, &target).is_err());
    }
  }
}
