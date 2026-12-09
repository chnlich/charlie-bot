//! The ACTION BOUNDARIES block of a Waiting on you cold read: the Action Boundaries section of `prompts/master.md`,
//! which names the high-consequence steps that wait for the user's take off. The reader judges an item's kind against
//! it, so the block is read from the same file that the sessions read, never copied into the prompt.

use std::path::Path;

use anyhow::{Context, bail};

/// The header that the probe input puts above the section.
pub const BLOCK_HEADER: &str = "ACTION BOUNDARIES";
/// The master prompt under the repo root, and the heading of its Action Boundaries section.
const MASTER_PROMPT: &str = "prompts/master.md";
const SECTION_HEADING: &str = "## Action Boundaries";

/// The block for the probe input: the header, then the Action Boundaries section of the master prompt under `repo`, up
/// to the next section heading.
pub fn action_boundaries_block(repo: &Path) -> anyhow::Result<String> {
  let path = repo.join(MASTER_PROMPT);
  let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
  let Some(start) = text.find(SECTION_HEADING) else {
    bail!("{} has no `{SECTION_HEADING}` section", path.display());
  };
  let section = &text[start..];
  let end =
    section[SECTION_HEADING.len()..].find("\n## ").map_or(section.len(), |offset| SECTION_HEADING.len() + offset);
  Ok(format!("{BLOCK_HEADER}\n{}", section[..end].trim_end()))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_block_is_the_section_up_to_the_next_heading() {
    let repo = tempfile::tempdir().expect("a temporary repo");
    std::fs::create_dir(repo.path().join("prompts")).expect("the prompts directory");
    std::fs::write(
      repo.path().join(MASTER_PROMPT),
      "## Before\nkept out\n\n## Action Boundaries\nWait for a take off.\n- deleting data.\n\n## Lessons\nkept out\n",
    )
    .expect("the master prompt");

    let block = action_boundaries_block(repo.path()).expect("the block");

    assert_eq!(block, "ACTION BOUNDARIES\n## Action Boundaries\nWait for a take off.\n- deleting data.");
  }
}
