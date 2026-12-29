//! The correction rules, kept in `$CHARLIEBOT_HOME/slack_auto_reply.md`: one `- ` line per rule under a fixed heading.
//! The file is the only store of the rules, and the page reads it on each load.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, bail};
use charliebot_core::fsutil;
use charliebot_core::home::SLACK_AUTO_REPLY_FILE_NAME;
use charliebot_services::FeatureContext;

const HEADING: &str = "# Slack auto-reply rules";
const BULLET: &str = "- ";

/// Serializes the writes of this process, so two corrections cannot rewrite the file from one read.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// The rule file under the profile home.
pub fn path(features: &FeatureContext) -> PathBuf {
  features.store.config().charliebot_home.join(SLACK_AUTO_REPLY_FILE_NAME)
}

/// The rules in `path`, in file order. A missing file holds no rules.
pub fn read(path: &Path) -> anyhow::Result<Vec<String>> {
  match fs::read_to_string(path) {
    Ok(text) => Ok(
      text
        .lines()
        .filter_map(|line| line.strip_prefix(BULLET))
        .map(|rule| rule.trim().to_string())
        .filter(|rule| !rule.is_empty())
        .collect(),
    ),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
    Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
  }
}

/// Adds `rule` to `path`. Returns false when the file already holds it.
pub fn append(path: &Path, rule: &str) -> anyhow::Result<bool> {
  if rule.trim().is_empty() || rule.contains('\n') {
    bail!("a rule is one non-empty line");
  }
  change(path, |rules| {
    let is_new = !rules.iter().any(|existing| existing == rule);
    if is_new {
      rules.push(rule.to_string());
    }
    is_new
  })
}

/// Removes the rule that equals `rule` from `path`. Returns false when no such rule is in the file.
pub fn remove(path: &Path, rule: &str) -> anyhow::Result<bool> {
  change(path, |rules| {
    let before = rules.len();
    rules.retain(|existing| existing != rule);
    rules.len() != before
  })
}

/// Writes the rules of `path` back when `edit` returns that it changed them, and returns the same. The file gets the
/// heading and one bullet per rule through a temporary file, so a reader never sees a partial file.
fn change(path: &Path, edit: impl FnOnce(&mut Vec<String>) -> bool) -> anyhow::Result<bool> {
  let _guard = WRITE_LOCK.lock().expect("rule write lock is not poisoned");
  let mut rules = read(path)?;
  let is_changed = edit(&mut rules);
  if is_changed {
    let bullets: String = rules.iter().map(|rule| format!("{BULLET}{rule}\n")).collect();
    fsutil::atomic_write_text(path, &format!("{HEADING}\n\n{bullets}"))
      .with_context(|| format!("writing {}", path.display()))?;
  }
  Ok(is_changed)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_rule_is_added_once_listed_and_removed() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(SLACK_AUTO_REPLY_FILE_NAME);
    assert_eq!(read(&path).unwrap(), Vec::<String>::new(), "a missing file");
    assert!(append(&path, "first\n- second").is_err(), "a rule is one line");
    let rule = "Say when a fix is still open.";
    assert!(append(&path, rule).unwrap());
    assert!(!append(&path, rule).unwrap());
    assert!(append(&path, "Keep it short.").unwrap());
    assert_eq!(read(&path).unwrap(), [rule, "Keep it short."]);
    assert!(remove(&path, rule).unwrap());
    assert!(!remove(&path, rule).unwrap());
    assert_eq!(read(&path).unwrap(), ["Keep it short."]);
  }
}
