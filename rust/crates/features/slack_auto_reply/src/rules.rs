//! The correction rules, kept in `$CHARLIEBOT_HOME/slack_auto_reply.md`: one `- ` line per rule under a fixed heading.
//! The file is the only store of the rules, and the page reads it on each load.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, bail};
use charliebot_core::home::{SLACK_AUTO_REPLY_FILE_NAME, charliebot_home_dir};

const HEADING: &str = "# Slack auto-reply rules";
const BULLET: &str = "- ";

/// Serializes the writes of this process, so two corrections cannot rewrite the file from one read.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// The rule file under the profile home.
pub fn default_path() -> anyhow::Result<PathBuf> {
  let home =
    charliebot_home_dir().context("finding the profile home for the Slack auto-reply rules")?;
  Ok(home.join(SLACK_AUTO_REPLY_FILE_NAME))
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
  let _guard = WRITE_LOCK.lock().expect("rule write lock is not poisoned");
  let mut rules = read(path)?;
  if rules.iter().any(|existing| existing == rule) {
    return Ok(false);
  }
  rules.push(rule.to_string());
  write_rules(path, &rules)?;
  Ok(true)
}

/// Removes the rule that equals `rule` from `path`. Returns false when no such rule is in the file.
pub fn remove(path: &Path, rule: &str) -> anyhow::Result<bool> {
  let _guard = WRITE_LOCK.lock().expect("rule write lock is not poisoned");
  let rules = read(path)?;
  let kept: Vec<String> =
    rules.iter().filter(|existing| existing.as_str() != rule).cloned().collect();
  if kept.len() == rules.len() {
    return Ok(false);
  }
  write_rules(path, &kept)?;
  Ok(true)
}

/// Writes the heading and one bullet per rule through a temporary file, so a reader never sees a partial file.
fn write_rules(path: &Path, rules: &[String]) -> anyhow::Result<()> {
  let mut text = format!("{HEADING}\n\n");
  for rule in rules {
    text.push_str(BULLET);
    text.push_str(rule);
    text.push('\n');
  }
  let temporary = path.with_extension("md.tmp");
  fs::write(&temporary, text).with_context(|| format!("writing {}", temporary.display()))?;
  fs::rename(&temporary, path).with_context(|| format!("replacing {}", path.display()))?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_rule_is_added_once_listed_and_removed() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join(SLACK_AUTO_REPLY_FILE_NAME);
    assert_eq!(read(&path).expect("missing file reads"), Vec::<String>::new());
    assert!(append(&path, "Say when a fix is still open.").expect("append"));
    assert!(!append(&path, "Say when a fix is still open.").expect("append again"));
    assert_eq!(read(&path).expect("read"), vec!["Say when a fix is still open.".to_string()]);
    assert!(remove(&path, "Say when a fix is still open.").expect("remove"));
    assert!(!remove(&path, "Say when a fix is still open.").expect("remove again"));
    assert_eq!(read(&path).expect("read after remove"), Vec::<String>::new());
  }

  #[test]
  fn a_rule_with_a_line_break_is_refused() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join(SLACK_AUTO_REPLY_FILE_NAME);
    assert!(append(&path, "first\n- second").is_err());
    assert!(!path.exists());
  }
}
