//! The shorthand rule that the cold reads of a reply, a Waiting on you item and a page carry, and the `CODES:` line that
//! each of them answers with.
//!
//! The rule is the shorthand paragraph of the `## Naming` section of `prompts/master.md`, read from that file, so the
//! rule text has one home. A model cannot see the taste library, so the block also names the library ids that the code
//! has already judged in the text (the `CHECKED` line). The model's `CODES` line lists only the shorthand and bare
//! identifiers that the code did not judge.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, bail};
use charliebot_agents::cli_host::CliHost;
use charliebot_registry::Registry;

use crate::cold_read;

/// The hint that each hold prints, so the writing agent glosses shorthand at first use from then on.
pub const HINT: &str = "From now on, gloss each shorthand at its first occurrence in every reply, every page and every \
  Waiting on you item you write, as Naming in `prompts/master.md` states.";

/// The header that the probe input puts above the rule.
pub const BLOCK_HEADER: &str = "SHORTHAND RULE";
/// The label of the line that names the library ids the code judged.
const CHECKED_LABEL: &str = "CHECKED:";
/// The label of the line that a cold read answers with.
const CODES_LABEL: &str = "CODES:";
/// The master prompt under the repo root, its Naming section, and the sentence that opens the shorthand paragraph.
const MASTER_PROMPT: &str = "prompts/master.md";
const SECTION_HEADING: &str = "## Naming";
const PARAGRAPH_START: &str = "A shorthand is a short name";

/// The shorthand paragraph of the Naming section under `repo`: from its opening sentence to the blank line after it.
pub fn shorthand_paragraph(repo: &Path) -> anyhow::Result<String> {
  let path = repo.join(MASTER_PROMPT);
  let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
  let Some(start) = text.find(SECTION_HEADING) else {
    bail!("{} has no `{SECTION_HEADING}` section", path.display());
  };
  let section = &text[start..];
  let end =
    section[SECTION_HEADING.len()..].find("\n## ").map_or(section.len(), |offset| SECTION_HEADING.len() + offset);
  let section = &section[..end];
  let Some(paragraph) = section.find(PARAGRAPH_START) else {
    bail!("the `{SECTION_HEADING}` section of {} has no shorthand paragraph", path.display());
  };
  let rest = &section[paragraph..];
  Ok(rest[..rest.find("\n\n").unwrap_or(rest.len())].trim_end().to_string())
}

/// The SHORTHAND RULE block for a probe input: its header, the shorthand paragraph, then the `CHECKED` line that names
/// the library ids the code judged, or `none` when it judged none.
pub fn rule_block(repo: &Path, checked: &BTreeSet<String>) -> anyhow::Result<String> {
  let paragraph = shorthand_paragraph(repo)?;
  let checked =
    if checked.is_empty() { "none".to_string() } else { checked.iter().cloned().collect::<Vec<_>>().join(", ") };
  Ok(format!("{BLOCK_HEADER}\n{paragraph}\n{CHECKED_LABEL} {checked}"))
}

/// The codes that a cold read's `CODES:` line lists, in the order the line names them. The line is the answer's first
/// one, and `none` (with or without a trailing period) lists none. An answer without the line is refused.
pub fn codes_of(answer: &str) -> anyhow::Result<Vec<String>> {
  let Some(after_label) = answer.lines().find_map(codes_value) else {
    bail!("the cold-read answer has no `{CODES_LABEL}` line; the answer:\n{answer}");
  };
  let value = after_label.trim().trim_end_matches('.').trim();
  if matches!(value.to_ascii_lowercase().as_str(), "none" | "no" | "无" | "没有") {
    return Ok(Vec::new());
  }
  let codes: Vec<String> = value
    .split([',', '，', '、'])
    .map(|code| code.trim().trim_end_matches('.').trim().to_string())
    .filter(|code| !code.is_empty())
    .collect();
  if codes.is_empty() {
    bail!("the `{CODES_LABEL}` line names no code; the answer:\n{answer}");
  }
  Ok(codes)
}

/// The finding that a listed code makes: the code stands without a gloss or a readable name.
pub fn finding_of(code: &str) -> String {
  format!("{code} stands without a gloss or a readable name")
}

/// The library ids that `texts` cite, the `CHECKED` line's ids, judged through the registry's taste hooks.
pub fn checked_ids(registry: &Registry, home: &Path, texts: &[&str]) -> anyhow::Result<BTreeSet<String>> {
  registry.taste_hooks()?.library_ids_in(texts, home)
}

/// The SHORTHAND RULE block of a text that the host reads: the `CHECKED` line names the library ids that the text cites.
pub fn text_rule(host: &CliHost, text: &str) -> anyhow::Result<String> {
  let checked = checked_ids(&host.registry, &host.cfg.charliebot_home, &[text])?;
  rule_block(&host.repo_root, &checked)
}

/// The SHORTHAND RULE block of a page: the `CHECKED` line names the library ids that the page's visible text cites.
pub fn page_rule(registry: &Registry, home: &Path, repo: &Path, page_text: &str) -> anyhow::Result<String> {
  let visible = cold_read::visible_text(page_text)?;
  rule_block(repo, &checked_ids(registry, home, &[&visible])?)
}

/// The text after the `CODES:` label of `line`, with bold and code-tick markup removed, or `None` when the line has no
/// such label. The label match ignores case; ASCII case folding keeps byte offsets, so the offset indexes the plain line.
fn codes_value(line: &str) -> Option<String> {
  let plain = line.replace(['*', '`'], "");
  let at = plain.to_ascii_uppercase().find(CODES_LABEL)?;
  Some(plain[at + CODES_LABEL.len()..].to_string())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn repo_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
      .ancestors()
      .nth(4)
      .expect("the tasks crate sits four levels under the repo")
      .to_path_buf()
  }

  fn synthetic_repo(master: &str) -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("a temporary repo");
    std::fs::create_dir(repo.path().join("prompts")).expect("the prompts directory");
    std::fs::write(repo.path().join(MASTER_PROMPT), master).expect("the master prompt");
    repo
  }

  #[test]
  fn the_paragraph_is_the_one_that_opens_with_the_shorthand_sentence() {
    let repo = synthetic_repo(
      "## Naming\nAn identifier stands beside a name.\n\nA shorthand is a short name.\n- one;\n- two.\nLast sentence.\n\n## Direct Work\nkept out\n",
    );

    let paragraph = shorthand_paragraph(repo.path()).expect("the paragraph");

    assert_eq!(paragraph, "A shorthand is a short name.\n- one;\n- two.\nLast sentence.");
  }

  #[test]
  fn the_shipped_naming_section_carries_the_shorthand_paragraph() {
    assert!(shorthand_paragraph(&repo_root()).expect("the shipped paragraph").starts_with(PARAGRAPH_START));
  }

  #[test]
  fn a_section_without_the_shorthand_paragraph_is_refused() {
    let repo = synthetic_repo("## Naming\nOnly identifiers here.\n\n## Direct Work\n");

    assert!(shorthand_paragraph(repo.path()).is_err());
  }

  #[test]
  fn the_block_names_the_checked_ids_or_none() {
    let repo = synthetic_repo("## Naming\nA shorthand is a short name.\n\n## Direct Work\n");
    let checked: BTreeSet<String> = ["T978", "T1400"].iter().map(|id| id.to_string()).collect();

    let block = rule_block(repo.path(), &checked).expect("the block");
    let none = rule_block(repo.path(), &BTreeSet::new()).expect("the block");

    assert_eq!(block, "SHORTHAND RULE\nA shorthand is a short name.\nCHECKED: T1400, T978");
    assert!(none.ends_with("\nCHECKED: none"));
  }

  #[test]
  fn codes_name_each_listed_code_and_none_lists_nothing() {
    let answer = "(1) Reading one.\n(2) CODES: F12, D4.\n(3) none";

    assert_eq!(codes_of(answer).expect("codes"), ["F12", "D4"]);
    assert_eq!(codes_of("**CODES:** none.").expect("codes"), Vec::<String>::new());
    assert_eq!(codes_of("`CODES: 无`").expect("codes"), Vec::<String>::new());
  }

  #[test]
  fn an_answer_without_a_codes_line_is_refused() {
    assert!(codes_of("(1) none").is_err());
    assert!(codes_of("CODES:").is_err());
  }
}
