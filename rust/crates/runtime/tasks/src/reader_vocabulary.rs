//! The reader vocabulary of the opening, reply, status and page checks: the Vocabulary section of
//! `skills/writing-style/genres/explaining.md`, the reader's own name from `ui.user_name`, and the host's known terms
//! from `ui.known_terms`. The section holds the two structured lists, the agent-work terms, which the rules define, and
//! the terms the reader knows. The host's names and terms join the known terms, except a host entry that equals an
//! agent-work term, which stays an agent-work term. Code decides the agent-work terms: the opening check's candidates
//! drop the known terms and the agent-work terms, and the parsed `CODES:` lists drop the known terms. The probes carry
//! the known terms and the names; the reply probe carries the whole block.

use anyhow::bail;
use charliebot_core::config::UiConfig;
use charliebot_core::repo_root::RepoRoot;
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
  /// The terms the reader knows: the concepts the section lists, the reader's own name and the host's known terms.
  pub known_terms: Vec<String>,
  /// The block the reply check carries: the section's two lists as written, then the reader's own name and the host's
  /// known terms.
  pub block: String,
  /// The block the opening check's calls carry: the known concepts, the reader's own name and the host's known terms.
  /// The agent-work terms stay out, because code decides them.
  pub opening_block: String,
}

/// One top-level bullet of the section with its nested names.
struct Group {
  lines: Vec<String>,
  names: Vec<String>,
}

/// The reader vocabulary under `repo`, with the reader's name and the host's `known_terms` when they are set. The
/// section must hold exactly two lists of nested names: the agent-work terms first, then the known terms. Each call reads
/// the section afresh, and the host's names and terms come in from the caller's config as that config was loaded.
pub fn load(
  repo: &RepoRoot,
  user_name: Option<&str>,
  known_terms: &[String],
) -> anyhow::Result<ReaderVocabulary> {
  let section = file_section(repo, VOCABULARY_FILE, VOCABULARY_HEADING)?;
  let groups = groups(&section);
  let [agent_work, known] = groups.as_slice() else {
    bail!(
      "the {VOCABULARY_HEADING} section of {VOCABULARY_FILE} must hold two lists of nested names, found {}",
      groups.len()
    );
  };
  let is_agent_work =
    |term: &str| agent_work.names.iter().any(|listed| listed.eq_ignore_ascii_case(term));
  let name = user_name.map(str::trim).filter(|name| !is_agent_work(name));
  let host: Vec<String> = known_terms
    .iter()
    .map(|term| term.trim())
    .filter(|term| !is_agent_work(term))
    .map(str::to_string)
    .collect();
  let mut known_terms = known.names.clone();
  known_terms.extend(name.map(str::to_string));
  known_terms.extend(host.iter().cloned());
  let name_line = format!("The reader's own name: {}", user_name.map_or(NO_NAME, str::trim));
  let host_lines: Vec<String> = if host.is_empty() {
    Vec::new()
  } else {
    vec![format!("The host's known terms: {}", host.join(", "))]
  };
  let block = [
    vec![
      BLOCK_HEADER.to_string(),
      agent_work.lines.join("\n"),
      known.lines.join("\n"),
      name_line.clone(),
    ],
    host_lines.clone(),
  ]
  .concat()
  .join("\n");
  let opening_block =
    [vec![BLOCK_HEADER.to_string(), known.lines.join("\n"), name_line], host_lines]
      .concat()
      .join("\n");
  Ok(ReaderVocabulary {
    agent_work_terms: agent_work.names.clone(),
    known_terms,
    block,
    opening_block,
  })
}

/// The terms the reader knows under the server's profile: the vocabulary of its repo, with its configured user name and
/// host known terms. The server's checks read the known terms through this function, so they match the CLI's list.
pub fn known_terms_of_server(features: &FeatureContext) -> anyhow::Result<Vec<String>> {
  let config = features.config.get()?;
  Ok(
    load(&features.services.repo_root, config.ui.user_name.as_deref(), &config.ui.known_terms)?
      .known_terms,
  )
}

/// The block that a probe asking whether a word is unexplained carries: the known concepts, the reader's name and the
/// host's known terms, read fresh from the guide and from `ui`. The agent-work terms stay out, because code decides them.
pub fn probe_block(repo: &RepoRoot, ui: &UiConfig) -> anyhow::Result<String> {
  Ok(load(repo, ui.user_name.as_deref(), &ui.known_terms)?.opening_block)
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
      group
        .names
        .extend(item.split(',').map(str::trim).filter(|name| !name.is_empty()).map(str::to_string));
    }
  }
  bullets.extend(current.filter(|group| !group.names.is_empty()));
  bullets
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use super::{BLOCK_HEADER, VOCABULARY_FILE, groups, load};
  use charliebot_core::repo_root::RepoRoot;

  fn repo_root_at(path: &Path) -> RepoRoot {
    RepoRoot::new(Some(path.as_os_str().to_os_string())).expect("repo root is valid")
  }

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
    std::fs::create_dir_all(guide.parent().expect("the guide's directory"))
      .expect("the genres directory");
    std::fs::write(guide, format!("# Explaining to the User\n\n{section}")).expect("the guide");
    repo
  }

  #[test]
  fn the_two_lists_split_into_agent_work_terms_and_known_terms_with_the_user_name() {
    let repo = repo_with(SECTION);
    let vocabulary =
      load(&repo_root_at(repo.path()), Some(" Morgan "), &[]).expect("the vocabulary");
    assert_eq!(vocabulary.agent_work_terms, ["node", "父节点", "子节点", "line", "主线", "这条线"]);
    assert_eq!(vocabulary.known_terms, ["CharlieBot", "take off", "起飞", "agent", "Morgan"]);
    assert!(vocabulary.block.starts_with(BLOCK_HEADER), "{}", vocabulary.block);
    assert!(vocabulary.block.ends_with("The reader's own name: Morgan"), "{}", vocabulary.block);
    assert!(!vocabulary.block.contains("A gloss lives"), "{}", vocabulary.block);
    assert!(vocabulary.opening_block.starts_with(BLOCK_HEADER), "{}", vocabulary.opening_block);
    assert!(vocabulary.opening_block.contains("CharlieBot"), "{}", vocabulary.opening_block);
    assert!(!vocabulary.opening_block.contains("line, 主线"), "{}", vocabulary.opening_block);
    assert!(
      vocabulary.opening_block.ends_with("The reader's own name: Morgan"),
      "{}",
      vocabulary.opening_block
    );
  }

  #[test]
  fn an_unset_name_reads_as_none_and_exempts_nothing() {
    let repo = repo_with(SECTION);
    let vocabulary = load(&repo_root_at(repo.path()), None, &[]).expect("the vocabulary");
    assert_eq!(vocabulary.known_terms, ["CharlieBot", "take off", "起飞", "agent"]);
    assert!(vocabulary.block.ends_with("The reader's own name: none"), "{}", vocabulary.block);
  }

  #[test]
  fn host_known_terms_join_the_known_terms_and_both_blocks_and_an_unset_list_adds_no_line() {
    let repo = repo_with(SECTION);
    let terms = ["Harbor".to_string(), "Mira Vale".to_string()];
    let vocabulary =
      load(&repo_root_at(repo.path()), Some("Morgan"), &terms).expect("the vocabulary");
    assert_eq!(
      vocabulary.known_terms,
      ["CharlieBot", "take off", "起飞", "agent", "Morgan", "Harbor", "Mira Vale"]
    );
    assert!(
      vocabulary
        .block
        .ends_with("The reader's own name: Morgan\nThe host's known terms: Harbor, Mira Vale")
    );
    assert!(
      vocabulary
        .opening_block
        .ends_with("The reader's own name: Morgan\nThe host's known terms: Harbor, Mira Vale")
    );
    let unset = load(&repo_root_at(repo.path()), Some("Morgan"), &[]).expect("the vocabulary");
    assert!(!unset.block.contains("host's known terms"), "{}", unset.block);
  }

  #[test]
  fn a_host_entry_that_equals_an_agent_work_term_stays_an_agent_work_term() {
    let repo = repo_with(SECTION);
    let terms = ["LINE".to_string(), "Harbor".to_string()];
    let vocabulary = load(&repo_root_at(repo.path()), None, &terms).expect("the vocabulary");
    assert!(
      !vocabulary.known_terms.iter().any(|term| term.eq_ignore_ascii_case("line")),
      "{:?}",
      vocabulary.known_terms
    );
    assert!(vocabulary.known_terms.contains(&"Harbor".to_string()));
    assert_eq!(vocabulary.agent_work_terms, ["node", "父节点", "子节点", "line", "主线", "这条线"]);
    assert!(vocabulary.block.contains("The host's known terms: Harbor"), "{}", vocabulary.block);
  }

  #[test]
  fn a_section_without_two_lists_of_names_is_an_error() {
    let one_list = "## Vocabulary\n- Their names include:\n  - node\n";
    assert!(load(&repo_root_at(repo_with(one_list).path()), None, &[]).is_err());
    assert_eq!(groups(SECTION).len(), 2);
  }

  #[test]
  fn a_guide_without_the_vocabulary_section_is_an_error() {
    assert!(
      load(&repo_root_at(repo_with("## Why Before What\n- a reason\n").path()), None, &[]).is_err()
    );
  }

  #[test]
  fn a_missing_guide_is_an_error() {
    let repo = tempfile::tempdir().expect("a temporary repo");
    assert!(load(&repo_root_at(repo.path()), None, &[]).is_err());
  }
}
