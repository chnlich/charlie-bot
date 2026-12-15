//! The reader vocabulary of the opening and reply checks: the Vocabulary section of
//! `skills/writing-style/genres/explaining.md`, and the reader's own name from `ui.user_name`. The section holds the two
//! structured lists, the agent-work terms, which the rules define, and the terms the reader knows. Code decides the
//! agent-work terms and removes the known terms from the opening check's candidates and from the parsed `CODES:` lists.
//! The opening check's probes carry the known terms and the name; the reply check's carries the whole block.

use std::path::Path;

use anyhow::bail;
use charliebot_services::FeatureContext;

use crate::master_section::file_section;

/// The guide whose Vocabulary section is the one home of both lists.
pub const VOCABULARY_FILE: &str = "skills/writing-style/genres/explaining.md";
/// The heading of the Vocabulary section in that guide.
pub const VOCABULARY_HEADING: &str = "## Vocabulary";
/// The header of the block that a probe carries.
pub const BLOCK_HEADER: &str = "READER VOCABULARY";
/// The reader's name when `ui.user_name` is unset.
const NO_NAME: &str = "none";

/// The reader vocabulary of one check: the term lists that its code uses, and the blocks that its probes carry.
pub struct ReaderVocabulary {
  /// The agent-work terms the rules define. Each comma-separated variant in a listed name is one term.
  pub agent_work_terms: Vec<String>,
  /// The terms the reader knows: the concepts the section lists and the reader's own name.
  pub known_terms: Vec<String>,
  /// The block the reply check carries: the section's two lists as written, then the reader's own name.
  pub block: String,
  /// The block the opening check's calls carry: the known concepts and the reader's own name. The agent-work terms stay
  /// out, because code decides them.
  pub opening_block: String,
}

/// One top-level bullet of the section with its nested names.
struct Group {
  lines: Vec<String>,
  names: Vec<String>,
}

/// The reader vocabulary under `repo`, with the reader's name when one is set. The section must hold exactly two lists
/// of nested names: the agent-work terms first, then the known terms.
pub fn load(repo: &Path, user_name: Option<&str>) -> anyhow::Result<ReaderVocabulary> {
  let section = file_section(repo, VOCABULARY_FILE, VOCABULARY_HEADING)?;
  let groups = groups(&section);
  let [agent_work, known] = groups.as_slice() else {
    bail!(
      "the {VOCABULARY_HEADING} section of {VOCABULARY_FILE} must hold two lists of nested names, found {}",
      groups.len()
    );
  };
  let user_name = user_name.map(str::trim);
  let mut known_terms = known.names.clone();
  known_terms.extend(user_name.map(str::to_string));
  let name_line = format!("The reader's own name: {}", user_name.unwrap_or(NO_NAME));
  let block =
    [BLOCK_HEADER.to_string(), agent_work.lines.join("\n"), known.lines.join("\n"), name_line.clone()].join("\n");
  let opening_block = [BLOCK_HEADER.to_string(), known.lines.join("\n"), name_line].join("\n");
  Ok(ReaderVocabulary { agent_work_terms: agent_work.names.clone(), known_terms, block, opening_block })
}

/// The terms the reader knows under the server's profile: the vocabulary of its repo, with its configured user
/// name. The server's checks read the known terms through this function, so they match the CLI's list.
pub fn known_terms_of_server(features: &FeatureContext) -> anyhow::Result<Vec<String>> {
  let user_name = features.config.get()?.ui.user_name.clone();
  Ok(load(features.services.repo_root.path(), user_name.as_deref())?.known_terms)
}

/// The top-level bullets of `section` that carry nested names, each with its lines and its names. A name is one item of
/// a nested list, and a comma splits an item into its variants.
fn groups(section: &str) -> Vec<Group> {
  let mut bullets: Vec<Group> = Vec::new();
  let mut current: Option<Group> = None;
  for line in section.lines().skip(1) {
    if line.starts_with("- ") {
      bullets.extend(current.take().filter(|group| !group.names.is_empty()));
      current = Some(Group { lines: vec![line.to_string()], names: Vec::new() });
      continue;
    }
    let Some(group) = current.as_mut() else { continue };
    group.lines.push(line.to_string());
    if let Some(item) = line.strip_prefix("  - ") {
      group.names.extend(item.split(',').map(str::trim).filter(|name| !name.is_empty()).map(str::to_string));
    }
  }
  bullets.extend(current.filter(|group| !group.names.is_empty()));
  bullets
}

#[cfg(test)]
mod tests {
  use super::{BLOCK_HEADER, VOCABULARY_FILE, groups, load};

  const SECTION: &str = "## Vocabulary
- Text for the user names each thing in the user's own words. Agent-work terms, with their established names:
  - node, 父节点, 子节点
  - line, 主线, 这条线
- The reader knows general engineering and ML, the reader's own name, and the established CharlieBot concepts:
  - CharlieBot
  - take off, 起飞
  - agent
- A gloss lives in the sentence of the term's first occurrence.
## Evidence
";

  fn repo_with(section: &str) -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("a temporary repo");
    let guide = repo.path().join(VOCABULARY_FILE);
    std::fs::create_dir_all(guide.parent().expect("the guide's directory")).expect("the genres directory");
    std::fs::write(guide, format!("# Explaining to the User\n\n{section}")).expect("the guide");
    repo
  }

  #[test]
  fn the_two_lists_split_into_agent_work_terms_and_known_terms_with_the_user_name() {
    let repo = repo_with(SECTION);
    let vocabulary = load(repo.path(), Some(" Chao ")).expect("the vocabulary");
    assert_eq!(vocabulary.agent_work_terms, ["node", "父节点", "子节点", "line", "主线", "这条线"]);
    assert_eq!(vocabulary.known_terms, ["CharlieBot", "take off", "起飞", "agent", "Chao"]);
    assert!(vocabulary.block.starts_with(BLOCK_HEADER), "{}", vocabulary.block);
    assert!(vocabulary.block.ends_with("The reader's own name: Chao"), "{}", vocabulary.block);
    assert!(!vocabulary.block.contains("A gloss lives"), "{}", vocabulary.block);
    assert!(vocabulary.opening_block.starts_with(BLOCK_HEADER), "{}", vocabulary.opening_block);
    assert!(vocabulary.opening_block.contains("CharlieBot"), "{}", vocabulary.opening_block);
    assert!(!vocabulary.opening_block.contains("line, 主线"), "{}", vocabulary.opening_block);
    assert!(vocabulary.opening_block.ends_with("The reader's own name: Chao"), "{}", vocabulary.opening_block);
  }

  #[test]
  fn an_unset_name_reads_as_none_and_exempts_nothing() {
    let repo = repo_with(SECTION);
    let vocabulary = load(repo.path(), None).expect("the vocabulary");
    assert_eq!(vocabulary.known_terms, ["CharlieBot", "take off", "起飞", "agent"]);
    assert!(vocabulary.block.ends_with("The reader's own name: none"), "{}", vocabulary.block);
  }

  #[test]
  fn a_section_without_two_lists_of_names_is_an_error() {
    let one_list = "## Vocabulary\n- Their names include:\n  - node\n";
    assert!(load(repo_with(one_list).path(), None).is_err());
    assert_eq!(groups(SECTION).len(), 2);
  }

  #[test]
  fn a_guide_without_the_vocabulary_section_is_an_error() {
    assert!(load(repo_with("## Why Before What\n- a reason\n").path(), None).is_err());
  }

  #[test]
  fn a_missing_guide_is_an_error() {
    let repo = tempfile::tempdir().expect("a temporary repo");
    assert!(load(repo.path(), None).is_err());
  }
}
