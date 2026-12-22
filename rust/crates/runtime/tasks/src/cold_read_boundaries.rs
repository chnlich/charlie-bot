//! The ACTION BOUNDARIES block of a Waiting on you cold read: the Action Boundaries section of `prompts/master.md`,
//! which names the high-consequence steps that wait for the user's take off. The reader judges an item's kind against
//! it, so the block is read from the same file that the sessions read, never copied into the prompt.

use charliebot_core::repo_root::RepoRoot;

use crate::master_section::master_section;

/// The header that the probe input puts above the section.
pub const BLOCK_HEADER: &str = "ACTION BOUNDARIES";
/// The heading of the Action Boundaries section in the master prompt.
const SECTION_HEADING: &str = "## Action Boundaries";

/// The block for the probe input: the header, then the Action Boundaries section of the master prompt of `repo`.
pub fn action_boundaries_block(repo: &RepoRoot) -> anyhow::Result<String> {
  Ok(format!("{BLOCK_HEADER}\n{}", master_section(repo, SECTION_HEADING)?))
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use super::*;

  fn repo_root_at(path: &Path) -> RepoRoot {
    RepoRoot::new(Some(path.as_os_str().to_os_string())).expect("repo root is valid")
  }

  #[test]
  fn the_block_is_the_section_up_to_the_next_heading() {
    let repo = tempfile::tempdir().expect("a temporary repo");
    std::fs::create_dir(repo.path().join("prompts")).expect("the prompts directory");
    std::fs::write(
      repo.path().join(crate::master_section::MASTER_PROMPT),
      "## Before\nkept out\n\n## Action Boundaries\nWait for a take off.\n- deleting data.\n\n## Lessons\nkept out\n",
    )
    .expect("the master prompt");

    let block = action_boundaries_block(&repo_root_at(repo.path())).expect("the block");

    assert_eq!(
      block,
      "ACTION BOUNDARIES\n## Action Boundaries\nWait for a take off.\n- deleting data."
    );
  }
}
