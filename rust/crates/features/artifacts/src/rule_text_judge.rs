//! The rule-text hint of a full page check. Each block of proposed rule text that a page marks with `data-rule-text`
//! goes to the rule-text judge once. The words the judge names print for the author, who decides which of them carry
//! behavior. The hint changes no exit status and no gate.

use std::path::Path;

use anyhow::anyhow;
use charliebot_agents::cli_host::CliHost;
use charliebot_core::config::CallClass;
use charliebot_tasks::cold_read_probe::{self, LightProbe};
use charliebot_tasks::prompts::RULE_TEXT_JUDGE;

use crate::page_dom;

/// The attribute that marks a block of proposed rule text (`RULE_TEXT_ATTRIBUTE`).
pub const RULE_TEXT_ATTRIBUTE: &str = "data-rule-text";
/// The leading words that name a block in its hint line (`LABEL_WORDS`).
const LABEL_WORDS: usize = 8;
/// The judge's answer line that names the words (`WORDS_PREFIX`).
const WORDS_PREFIX: &str = "WORDS:";

/// The hint lines of the page at `artifact`: one line per block whose judge answer names words, then one line that names
/// the blocks that were not judged. Empty when the page marks no block, so the judge is not asked.
pub fn hint_for_file(artifact: &Path, ask: &mut dyn FnMut(&str) -> anyhow::Result<String>) -> anyhow::Result<String> {
  let page = std::fs::read_to_string(artifact)?;
  hint_lines(&page, ask)
}

/// The hint lines of `page`, with `ask` as the judge: one call per marked block, with the block's text alone.
fn hint_lines(page: &str, ask: &mut dyn FnMut(&str) -> anyhow::Result<String>) -> anyhow::Result<String> {
  let mut lines = String::new();
  let mut not_judged = Vec::new();
  for block in marked_blocks(page)? {
    let label = block.split(' ').take(LABEL_WORDS).collect::<Vec<_>>().join(" ");
    match ask(&block).and_then(|answer| words_in(&answer)) {
      Ok(words) if words.is_empty() => {}
      Ok(words) => lines.push_str(&format!(
        "rule text hint: \"{label}\" can lose: {}; the author decides which of them carry behavior\n",
        words.join(" | ")
      )),
      Err(error) => not_judged.push(format!("\"{label}\" ({error:#})")),
    }
  }
  if !not_judged.is_empty() {
    lines.push_str(&format!("rule text hint: not judged: {}\n", not_judged.join("; ")));
  }
  Ok(lines)
}

/// The text of each block the page marks, in page order, with its whitespace collapsed to single spaces.
fn marked_blocks(page: &str) -> anyhow::Result<Vec<String>> {
  let nodes = page_dom::parse_dom(page)?;
  Ok(
    (0..nodes.len())
      .filter(|&index| nodes[index].attrs.contains_key(RULE_TEXT_ATTRIBUTE))
      .map(|index| page_dom::element_text(&nodes, index).split_whitespace().collect::<Vec<_>>().join(" "))
      .collect(),
  )
}

/// The words a judge answer names: the rest of its first `WORDS:` line, split on ` | `, where `none` names no word.
fn words_in(answer: &str) -> anyhow::Result<Vec<String>> {
  let rest = answer
    .lines()
    .map(str::trim)
    .find_map(|line| line.strip_prefix(WORDS_PREFIX))
    .ok_or_else(|| anyhow!("the answer has no {WORDS_PREFIX} line: {answer:?}"))?
    .trim();
  if rest == "none" {
    return Ok(Vec::new());
  }
  Ok(rest.split(" | ").map(str::trim).filter(|word| !word.is_empty()).map(str::to_owned).collect())
}

/// Asks the rule-text judge about one block: one call of the `rule_text_judge` call class, with the judge prompt as the
/// system prompt and the block as the message. Fails when the key is unset or no member answers.
pub fn ask_judge(host: &CliHost, block: &str) -> anyhow::Result<String> {
  let LightProbe { attempts, answer, .. } =
    cold_read_probe::block_on(cold_read_probe::run_class(host, CallClass::RuleTextJudge, block, RULE_TEXT_JUDGE))?;
  answer.ok_or_else(|| {
    let tried = attempts.iter().map(|(backend, error)| format!("{backend}: {error}")).collect::<Vec<_>>();
    anyhow!("no backend answered: {}", tried.join("; "))
  })
}

#[cfg(test)]
#[path = "rule_text_judge_tests.rs"]
mod tests;
