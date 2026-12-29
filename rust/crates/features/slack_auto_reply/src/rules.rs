//! The correction rules, kept in `$CHARLIEBOT_HOME/slack_auto_reply.md`: each `- ` line is one rule. The operator
//! writes the rest of the file (title, introduction, section names), and a write here keeps it byte for byte.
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
/// The section that holds the rules `append` adds.
const LEARNED_SECTION: &str = "Learned from corrections";

/// Serializes the writes of this process, so two corrections cannot rewrite the file from one read.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// The rule file under the profile home.
pub fn path(features: &FeatureContext) -> PathBuf {
  features.store.config().charliebot_home.join(SLACK_AUTO_REPLY_FILE_NAME)
}

/// The rules in `path`, in file order. A missing file holds no rules.
pub fn read(path: &Path) -> anyhow::Result<Vec<String>> {
  Ok(read_text(path)?.lines().filter_map(rule_of).map(str::to_string).collect())
}

/// Adds `rule` to the learned section of `path`. Returns false when the file already holds it.
pub fn append(path: &Path, rule: &str) -> anyhow::Result<bool> {
  if rule.trim().is_empty() || rule.contains('\n') {
    bail!("a rule is one non-empty line");
  }
  change(path, |text| {
    let is_new = !text.lines().filter_map(rule_of).any(|existing| existing == rule);
    is_new.then(|| with_rule(text, rule))
  })
}

/// Removes each line of `path` whose rule equals `rule`. Returns false when no such rule is in the file.
pub fn remove(path: &Path, rule: &str) -> anyhow::Result<bool> {
  change(path, |text| {
    let kept: String =
      text.split_inclusive('\n').filter(|line| rule_of(line) != Some(rule)).collect();
    (kept.len() != text.len()).then_some(kept)
  })
}

/// The rule that `line` states, when it is a rule line.
fn rule_of(line: &str) -> Option<&str> {
  line.strip_prefix(BULLET).map(str::trim).filter(|rule| !rule.is_empty())
}

/// `text` with a line for `rule` after the last rule of the learned section. A text without that section gets it at
/// its end, and an empty one gets the title first.
fn with_rule(text: &str, rule: &str) -> String {
  let mut out = if text.is_empty() { format!("{HEADING}\n") } else { text.to_string() };
  let lines: Vec<&str> = out.split_inclusive('\n').collect();
  let Some(name) = lines.iter().position(|line| line.trim_end() == LEARNED_SECTION) else {
    let needs_blank = !lines.last().is_some_and(|line| line.trim().is_empty());
    if !out.ends_with('\n') {
      out.push('\n');
    }
    if needs_blank {
      out.push('\n');
    }
    out.push_str(&format!("{LEARNED_SECTION}\n{BULLET}{rule}\n"));
    return out;
  };
  // The next plain line starts a section, even when the learned section is empty.
  let mut after = name + 1;
  for (index, line) in lines.iter().enumerate().skip(name + 1) {
    let is_bullet = line.starts_with(BULLET);
    let is_plain = !is_bullet && !line.starts_with(char::is_whitespace);
    if is_plain {
      break;
    }
    // An indented line under a rule continues it, so the new rule goes after it.
    if is_bullet || (after == index && index > name + 1 && !line.trim().is_empty()) {
      after = index + 1;
    }
  }
  let mut offset: usize = lines[..after].iter().map(|line| line.len()).sum();
  if offset == out.len() && !out.ends_with('\n') {
    out.push('\n');
    offset += 1;
  }
  out.insert_str(offset, &format!("{BULLET}{rule}\n"));
  out
}

/// The text of `path`, empty for a missing file.
fn read_text(path: &Path) -> anyhow::Result<String> {
  match fs::read_to_string(path) {
    Ok(text) => Ok(text),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(String::new()),
    Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
  }
}

/// Writes the text that `edit` returns to `path`, and returns whether it returned one. The write goes through a
/// temporary file, so a reader never sees a partial file.
fn change(path: &Path, edit: impl FnOnce(&str) -> Option<String>) -> anyhow::Result<bool> {
  let _guard = WRITE_LOCK.lock().expect("rule write lock is not poisoned");
  let Some(text) = edit(&read_text(path)?) else {
    return Ok(false);
  };
  fsutil::atomic_write_text_renamed(path, &text)
    .with_context(|| format!("writing {}", path.display()))?;
  Ok(true)
}

#[cfg(test)]
mod tests {
  use super::*;
  use tempfile::TempDir;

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

  /// A file as an operator writes it: a title, an introduction and rules under plain section names.
  const WRITTEN: &str = "# Reply habits\n\nNotes for the writer,\nkept by hand.\n\nVoice\n- Be brief.\n- Greet once.\n\n\
                         Never in a reply\n- A delivery date.\n";

  fn file_of(text: &str) -> (TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(SLACK_AUTO_REPLY_FILE_NAME);
    fs::write(&path, text).unwrap();
    (home, path)
  }

  fn text_of(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
  }

  #[test]
  fn learned_rules_follow_the_written_text_in_one_section() {
    let (_home, path) = file_of(WRITTEN);
    assert!(append(&path, "Name the owner.").unwrap());
    assert!(append(&path, "Skip emoji.").unwrap());
    let learned = "\nLearned from corrections\n- Name the owner.\n- Skip emoji.\n";
    assert_eq!(text_of(&path), format!("{WRITTEN}{learned}"));
  }

  #[test]
  fn a_learned_rule_stays_in_its_section_when_another_follows() {
    let section = "\nLearned from corrections\n- Name the owner.\n  And the channel.\n";
    for next in ["\nHand over\n- Money questions.\n", "Hand over\n- Money questions.\n"] {
      let (_home, path) = file_of(&format!("{WRITTEN}{section}{next}"));
      assert!(append(&path, "Skip emoji.").unwrap());
      assert_eq!(text_of(&path), format!("{WRITTEN}{section}- Skip emoji.\n{next}"));
    }
    let (_home, path) = file_of("Learned from corrections\n\nHand over\n- Money questions.\n");
    assert!(append(&path, "Skip emoji.").unwrap());
    assert_eq!(
      text_of(&path),
      "Learned from corrections\n- Skip emoji.\n\nHand over\n- Money questions.\n"
    );
  }

  #[test]
  fn refilling_an_empty_section_keeps_the_next_heading_and_its_rules() {
    let (_home, path) = file_of("Learned from corrections\n- Old.\nVoice\n- Be brief.\n");
    assert!(remove(&path, "Old.").unwrap());
    assert!(append(&path, "New.").unwrap());
    assert_eq!(text_of(&path), "Learned from corrections\n- New.\nVoice\n- Be brief.\n");
  }

  #[test]
  fn inserting_before_another_section_keeps_its_unterminated_last_line() {
    let (_home, path) = file_of("Learned from corrections\n- Old.\n\nVoice\n- Be brief.");
    assert!(append(&path, "New.").unwrap());
    assert_eq!(text_of(&path), "Learned from corrections\n- Old.\n- New.\n\nVoice\n- Be brief.");
  }

  #[test]
  fn remove_takes_only_the_rule_line() {
    let learned = "\nLearned from corrections\n- Name the owner.\n";
    let (_home, path) = file_of(&format!("{WRITTEN}{learned}"));
    assert!(remove(&path, "Be brief.").unwrap());
    let shorter = WRITTEN.replace("- Be brief.\n", "");
    assert_eq!(text_of(&path), format!("{shorter}{learned}"));
    assert!(remove(&path, "Name the owner.").unwrap());
    assert_eq!(text_of(&path), format!("{shorter}\nLearned from corrections\n"));
  }

  #[test]
  fn append_then_remove_keeps_every_written_line() {
    let (_home, path) = file_of(WRITTEN);
    assert!(append(&path, "Skip emoji.").unwrap());
    assert!(remove(&path, "Skip emoji.").unwrap());
    assert_eq!(text_of(&path), format!("{WRITTEN}\nLearned from corrections\n"));
  }

  #[test]
  fn unfinished_missing_and_unchanged_files() {
    let unfinished = WRITTEN.trim_end();
    let (home, path) = file_of(unfinished);
    assert!(!append(&path, "Greet once.").unwrap());
    assert!(!remove(&path, "Skip emoji.").unwrap());
    assert_eq!(text_of(&path), unfinished);
    assert!(append(&path, "Skip emoji.").unwrap());
    assert_eq!(text_of(&path), format!("{WRITTEN}\nLearned from corrections\n- Skip emoji.\n"));

    let missing = home.path().join("missing.md");
    assert!(append(&missing, "Skip emoji.").unwrap());
    assert_eq!(
      text_of(&missing),
      format!("{HEADING}\n\nLearned from corrections\n- Skip emoji.\n")
    );
  }
}
