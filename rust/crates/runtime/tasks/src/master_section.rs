//! One section of a repo's markdown prompt or guide, read from the served file that every reader shares. The checks
//! that name a section read it here, so the heading rule lives in one place.

use anyhow::{Context, bail};
use charliebot_core::repo_root::RepoRoot;

/// The master prompt in the served tree of the repo.
pub const MASTER_PROMPT: &str = "prompts/master.md";

/// The section of the master prompt under `heading`; see `file_section`.
pub fn master_section(repo: &RepoRoot, heading: &str) -> anyhow::Result<String> {
  file_section(repo, MASTER_PROMPT, heading)
}

/// The section of the file `relative` in the served tree of the repo that sits under `heading`, its heading line
/// included, up to the next heading of the same or a higher level. A heading inside a fenced code block is not a
/// heading. `heading` is the whole heading line, such as `## Action Boundaries`. A missing file, a missing heading, or
/// one that appears twice, is an error.
pub fn file_section(repo: &RepoRoot, relative: &str, heading: &str) -> anyhow::Result<String> {
  let path = repo.served_path(relative);
  let text =
    std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
  section_of(&text, heading).with_context(|| format!("in {}", path.display()))
}

/// The section of `text` under `heading`; see `master_section`.
fn section_of(text: &str, heading: &str) -> anyhow::Result<String> {
  let Some(level) = heading_level(heading) else {
    bail!("`{heading}` is not a markdown heading line");
  };
  let lines: Vec<&str> = text.lines().collect();
  let levels = line_levels(&lines);
  let starts: Vec<usize> =
    (0..lines.len()).filter(|&index| lines[index].trim_end() == heading).collect();
  let [start] = starts.as_slice() else {
    bail!("`{heading}` must appear once, found {} times", starts.len());
  };
  let end = (start + 1..lines.len())
    .find(|&index| levels[index].is_some_and(|other| other <= level))
    .unwrap_or(lines.len());
  Ok(lines[*start..end].join("\n").trim_end().to_string())
}

/// The heading level of each line (`None` for a line that is not a heading or sits in a fenced code block).
fn line_levels(lines: &[&str]) -> Vec<Option<usize>> {
  let mut in_fence = false;
  lines
    .iter()
    .map(|line| {
      if line.trim_start().starts_with("```") {
        in_fence = !in_fence;
        return None;
      }
      if in_fence { None } else { heading_level(line) }
    })
    .collect()
}

/// The level of a markdown heading line: the count of its leading `#`, when a space follows them.
fn heading_level(line: &str) -> Option<usize> {
  let hashes = line.bytes().take_while(|&byte| byte == b'#').count();
  (hashes > 0 && line[hashes..].starts_with(' ')).then_some(hashes)
}

#[cfg(test)]
mod tests {
  use super::section_of;

  const TEXT: &str = "# Title\n## Before\nkept out\n\n## Action Boundaries\nWait for a take off.\n### Detail\nstays\n```\n## not a heading\n```\n- deleting data.\n\n## Lessons\nkept out\n";

  #[test]
  fn the_section_runs_to_the_next_heading_of_its_level_or_higher() {
    assert_eq!(
      section_of(TEXT, "## Action Boundaries").unwrap(),
      "## Action Boundaries\nWait for a take off.\n### Detail\nstays\n```\n## not a heading\n```\n- deleting data."
    );
  }

  #[test]
  fn a_deeper_heading_ends_a_section_only_at_its_own_level() {
    let text = "#### Vocabulary\n- a\n#### Evidence\n- b\n";
    assert_eq!(section_of(text, "#### Vocabulary").unwrap(), "#### Vocabulary\n- a");
  }

  #[test]
  fn a_missing_or_repeated_heading_is_an_error() {
    assert!(section_of(TEXT, "## Missing").is_err());
    assert!(section_of("## A\n\n## A\n", "## A").is_err());
  }
}
