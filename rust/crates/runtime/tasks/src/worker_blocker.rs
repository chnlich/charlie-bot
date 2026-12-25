//! A worker's blocked report begins with `BLOCKED:` followed by the action that blocks the run. White space, the
//! replacement and byte-order marks, and the bold and heading marks may stand before the word or between it and its
//! colon, so a damaged or marked-up first line still declares its blocker.

use std::path::Path;

/// The word that declares a blocker, before its colon.
pub const WORD: &str = "BLOCKED";

/// Read the run conclusion when its first line declares a blocking action.
pub fn read_report(run_dir: &Path) -> anyhow::Result<Option<String>> {
  let Some(conclusion) = charliebot_store::run_conclusion::read_run_conclusion(run_dir)? else {
    return Ok(None);
  };
  Ok(declared_blocker(&conclusion).is_some().then_some(conclusion))
}

/// The action of the blocker that `conclusion` declares on its first line, followed by its other lines.
pub fn declared_blocker(conclusion: &str) -> Option<&str> {
  let first_line = conclusion.lines().next()?;
  let action = declared_action(first_line)?;
  if action.chars().all(is_mark) {
    return None;
  }
  // `action` is a slice of the first line, which starts the conclusion.
  Some(&conclusion[action.as_ptr() as usize - conclusion.as_ptr() as usize..])
}

/// Whether `c` is a mark a damaged or marked-up declaration may hold around `BLOCKED:`: white space, the
/// replacement character U+FFFD, the byte-order mark U+FEFF, and the bold and heading marks `*` and `#`.
fn is_mark(c: char) -> bool {
  c.is_whitespace() || matches!(c, '\u{FFFD}' | '\u{FEFF}' | '*' | '#')
}

/// The action of the blocker `first_line` declares: the text after the colon of a `BLOCKED` the line opens with,
/// under any mix of marks before the word — `## BLOCKED: ...` — or between it and its colon — `**BLOCKED**: ...`.
fn declared_action(first_line: &str) -> Option<&str> {
  let line = first_line.trim_start_matches(is_mark);
  let line = line.strip_prefix(WORD)?.trim_start_matches(is_mark);
  line.strip_prefix(':')
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Read `text` as a run's report through `read_report`.
  fn read(text: &str) -> Option<String> {
    let dir = tempfile::tempdir().expect("temporary directory is available");
    std::fs::write(dir.path().join(charliebot_store::run_conclusion::REPORT_FILE_NAME), text)
      .expect("the report is written");
    read_report(dir.path()).expect("the report reads")
  }

  #[test]
  fn a_first_line_that_declares_a_blocker_reads_its_whole_report() {
    for first in [
      "BLOCKED: the user must approve the server login",
      "\u{FFFD}BLOCKED: lab-b three-copy period stopped in preparation, before any change — no attempt used.",
      "**BLOCKED: 任务 G 的 Goal 未达成。取样脚本有缺陷，需要上级安排一次仓库改动后才能重跑。**",
      "## BLOCKED: approve the login",
      "**BLOCKED:** approve the login",
      "**BLOCKED**: approve the login",
      "\u{FEFF}  **# BLOCKED:**  approve the login",
    ] {
      let report = format!("{first}\nthen the details\n");
      assert_eq!(read(&report).as_deref(), Some(report.as_str()), "{first:?}");
    }
  }

  #[test]
  fn a_first_line_that_only_mentions_a_block_declares_nothing() {
    for text in [
      "**BLOCKED:**",
      "**BLOCKED**:",
      "BLOCKED:",
      "BLOCKED:   ",
      "BLOCKED: ***",
      "The run was BLOCKED: approve the login",
      "blocked: approve the login",
      "the scripts ran\nBLOCKED: approve the login",
      "no report at all",
    ] {
      assert_eq!(read(text), None, "{text:?}");
    }
  }
}
