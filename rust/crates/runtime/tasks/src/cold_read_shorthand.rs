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
use charliebot_services::RuntimeHooks;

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

/// The words that open a `CODES:` value which lists no codes. The Latin ones match in any letter case.
const NONE_WORDS: [&str; 4] = ["none", "no", "无", "没有"];
/// The marks that separate the codes of one `CODES:` line, ASCII and full-width.
const LIST_SEPARATORS: [char; 5] = [',', '，', '、', ';', '；'];

/// The codes that a cold read's `CODES:` line lists, in the order the line names them. The line is the answer's first
/// one. A value whose first token is a none word, followed by nothing, punctuation or whitespace, lists no codes, and
/// the text after the word does not change that: `none。T1474 …` lists none. Any other value splits on the list
/// separators, and each fragment that is a shorthand-shaped token, or starts with one before an opening bracket, is a
/// code; a fragment that is a sentence is not one.
/// A value that lists no code is refused, and so is an answer without the line.
pub fn codes_of(answer: &str) -> anyhow::Result<Vec<String>> {
  let Some(after_label) = answer.lines().find_map(codes_value) else {
    bail!("the cold-read answer has no `{CODES_LABEL}` line; the answer:\n{answer}");
  };
  let value = after_label.trim();
  if lists_no_codes(value) {
    return Ok(Vec::new());
  }
  let codes: Vec<String> = value.split(LIST_SEPARATORS).filter_map(fragment_code).map(str::to_string).collect();
  if codes.is_empty() {
    bail!("the `{CODES_LABEL}` line names no code; the answer:\n{answer}");
  }
  Ok(codes)
}

/// Whether a `CODES:` value lists no codes: its first token is a none word, and the word ends the value or is followed
/// by punctuation or whitespace. `none。T1474 列在 CHECKED 行中` lists none; `nonexistent` and `无法判断` do not.
fn lists_no_codes(value: &str) -> bool {
  NONE_WORDS.iter().any(|word| {
    value.get(..word.len()).is_some_and(|head| head.eq_ignore_ascii_case(word))
      && value[word.len()..].chars().next().is_none_or(|next| next.is_whitespace() || is_punctuation(next))
  })
}

/// Whether `c` is an ASCII punctuation mark, or a mark of the general punctuation block, the CJK symbol and punctuation
/// block, or the full-width and halfwidth forms, which carry the full-width ASCII marks and the CJK brackets and stops.
fn is_punctuation(c: char) -> bool {
  c.is_ascii_punctuation()
    || matches!(
      u32::from(c),
      0x2010..=0x205E | 0x3000..=0x303F | 0xFF01..=0xFF0F | 0xFF1A..=0xFF20 | 0xFF3B..=0xFF40 | 0xFF5B..=0xFF65
    )
}

/// A listed fragment with its surrounding whitespace and its final full stop, ASCII or CJK, removed.
fn bare_fragment(fragment: &str) -> &str {
  fragment.trim().trim_end_matches(['.', '。']).trim()
}

/// Whether a fragment is a shorthand-shaped token: a run of letters and digits, ASCII or CJK, with `-`, `_`, `.`, `/`
/// or `#` after its first character, as the labels that the Naming section describes are (`F12`, `D4`, `三轮复测`).
/// Whitespace and any other punctuation make a fragment a sentence, so it is not a code.
fn is_code_token(fragment: &str) -> bool {
  fragment.starts_with(char::is_alphanumeric) && fragment.chars().all(is_code_char)
}

/// Whether `c` may stand inside a shorthand-shaped token.
fn is_code_char(c: char) -> bool {
  c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '#')
}

/// The quote marks that may wrap a listed code, ASCII and CJK.
const QUOTE_MARKS: [char; 11] = ['"', '\'', '`', '“', '”', '‘', '’', '「', '」', '『', '』'];

/// The code that a listed fragment names: the fragment itself when it is a code token, or its leading token when an
/// opening bracket follows that token, as in `"e2e" (the label the block does not name)`. Quotes around the token do
/// not count. A token followed by other words is a sentence, so it names no code.
fn fragment_code(fragment: &str) -> Option<&str> {
  let bare = bare_fragment(fragment).trim_matches(QUOTE_MARKS);
  if is_code_token(bare) {
    return Some(bare);
  }
  let end = bare.find(|c: char| !is_code_char(c)).unwrap_or(bare.len());
  let (token, rest) = bare.split_at(end);
  let after_token = rest.trim_start_matches(QUOTE_MARKS).trim_start();
  (is_code_token(token) && after_token.starts_with(['(', '（'])).then_some(token)
}

/// The finding that a listed code makes: the code stands without a gloss or a readable name.
pub fn finding_of(code: &str) -> String {
  format!("{code} stands without a gloss or a readable name")
}

/// The library ids that `texts` cite, the `CHECKED` line's ids, judged through the registry's taste hooks.
pub fn checked_ids(registry: &RuntimeHooks, home: &Path, texts: &[&str]) -> anyhow::Result<BTreeSet<String>> {
  registry.taste_hooks()?.library_ids_in(texts, home)
}

/// The SHORTHAND RULE block of a text that the host reads: the `CHECKED` line names the library ids that the text cites.
pub fn text_rule(host: &CliHost, text: &str) -> anyhow::Result<String> {
  let checked = checked_ids(&host.registry, &host.cfg.charliebot_home, &[text])?;
  rule_block(&host.repo_root, &checked)
}

/// The SHORTHAND RULE block of a page: the `CHECKED` line names the library ids that the page's visible text cites.
pub fn page_rule(registry: &RuntimeHooks, home: &Path, repo: &Path, page_text: &str) -> anyhow::Result<String> {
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
  fn a_value_that_opens_with_a_none_word_lists_no_codes_whatever_follows() {
    // The two live findings of 12-11 00:15Z were the halves of one answer split on its commas, the first opening with
    // `none。`.
    let live = "(1) CODES: none。T1474 列在 CHECKED 行中，\
      且原文已附说明（11-13：落地状态经现有路由发送）；4e7c15b1 前有「统计脚本」这个可读名称。";
    let ascii_commas = "(1) CODES: none。T1474 列在 CHECKED 行中, \
      且原文已附说明（11-13：落地状态经现有路由发送）；4e7c15b1 前有「统计脚本」这个可读名称。";

    assert_eq!(codes_of(live).expect("codes"), Vec::<String>::new());
    assert_eq!(codes_of(ascii_commas).expect("codes"), Vec::<String>::new());
    assert_eq!(codes_of("(1) CODES: None, the reply is clear.").expect("codes"), Vec::<String>::new());
    assert_eq!(codes_of("(1) CODES: 没有。").expect("codes"), Vec::<String>::new());
    assert_eq!(codes_of("(1) CODES: 无，已核对").expect("codes"), Vec::<String>::new());
    assert_eq!(codes_of("(1) CODES: 无．已核对").expect("codes"), Vec::<String>::new());
  }

  #[test]
  fn a_none_word_that_runs_on_into_letters_is_a_code() {
    // `nonexistent` starts with `none`, but the word goes on into letters, so the value is not a none verdict.
    assert_eq!(codes_of("(1) CODES: nonexistent").expect("codes"), ["nonexistent"]);
  }

  #[test]
  fn a_sentence_fragment_is_not_a_code_and_a_bare_code_still_is() {
    assert_eq!(codes_of("(1) CODES: F12，队列现在：已经清空。").expect("codes"), ["F12"]);
    assert_eq!(codes_of("(1) CODES: F12 is unclear, D4.").expect("codes"), ["D4"]);
    assert_eq!(codes_of("(1) CODES: F12；D4。").expect("codes"), ["F12", "D4"]);
    assert_eq!(codes_of("(1) CODES: T1474, v1.2/rc_3, a6799847a").expect("codes"), ["T1474", "v1.2/rc_3", "a6799847a"]);
  }

  #[test]
  fn a_code_with_a_bracketed_reason_is_a_code() {
    // The live English answer to the withdrawal reply quoted its code and then gave the reason in brackets.
    assert_eq!(codes_of("(1) CODES: \"e2e\" (the label the block does not name)").expect("codes"), ["e2e"]);
    assert_eq!(codes_of("(1) CODES: 「F12」（已核对），D4").expect("codes"), ["F12", "D4"]);
    assert_eq!(codes_of("(1) CODES: 'D4' (see the reply)").expect("codes"), ["D4"]);
  }

  #[test]
  fn a_coined_cjk_label_is_a_code() {
    // The reader prompt asks for coined labels such as 三轮复测, so a CJK label without punctuation is a code.
    assert_eq!(codes_of("(1) CODES: 三轮复测, F12").expect("codes"), ["三轮复测", "F12"]);
    assert_eq!(codes_of("(1) CODES: 无头模式").expect("codes"), ["无头模式"]);
  }

  #[test]
  fn a_value_of_sentences_only_is_refused() {
    assert!(codes_of("(1) CODES: 队列现在：已经清空。").is_err());
    assert!(codes_of("(1) CODES: F12 is unclear.").is_err());
  }

  #[test]
  fn an_answer_without_a_codes_line_is_refused() {
    assert!(codes_of("(1) none").is_err());
    assert!(codes_of("CODES:").is_err());
  }
}
