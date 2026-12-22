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
use charliebot_core::repo_root::RepoRoot;
use charliebot_services::RuntimeHooks;
use serde_json::Value;

use crate::cold_read;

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

/// The shorthand paragraph of the Naming section in the served master prompt of `repo`: from its opening sentence to
/// the blank line after it.
pub fn shorthand_paragraph(repo: &RepoRoot) -> anyhow::Result<String> {
  let path = repo.served_path(MASTER_PROMPT);
  let text =
    std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
  let Some(start) = text.find(SECTION_HEADING) else {
    bail!("{} has no `{SECTION_HEADING}` section", path.display());
  };
  let section = &text[start..];
  let end = section[SECTION_HEADING.len()..]
    .find("\n## ")
    .map_or(section.len(), |offset| SECTION_HEADING.len() + offset);
  let section = &section[..end];
  let Some(paragraph) = section.find(PARAGRAPH_START) else {
    bail!("the `{SECTION_HEADING}` section of {} has no shorthand paragraph", path.display());
  };
  let rest = &section[paragraph..];
  Ok(rest[..rest.find("\n\n").unwrap_or(rest.len())].trim_end().to_string())
}

/// The SHORTHAND RULE block for a probe input: its header, the shorthand paragraph, then the `CHECKED` line that names
/// the library ids the code judged, or `none` when it judged none.
pub fn rule_block(repo: &RepoRoot, checked: &BTreeSet<String>) -> anyhow::Result<String> {
  let paragraph = shorthand_paragraph(repo)?;
  let checked = if checked.is_empty() {
    "none".to_string()
  } else {
    checked.iter().cloned().collect::<Vec<_>>().join(", ")
  };
  Ok(format!("{BLOCK_HEADER}\n{paragraph}\n{CHECKED_LABEL} {checked}"))
}

/// The words that open a `CODES:` value which lists no codes. The Latin ones match in any letter case.
const NONE_WORDS: [&str; 4] = ["none", "no", "无", "没有"];
/// The marks that separate the terms of one `CODES:` line, ASCII and full-width. A mark inside a bracketed reason does
/// not separate terms.
const LIST_SEPARATORS: [char; 5] = [',', '，', '、', ';', '；'];
/// The marks that open a bracketed reason, and the marks that close one, ASCII and full-width.
const REASON_OPENERS: [char; 2] = ['(', '（'];
const REASON_CLOSERS: [char; 2] = [')', '）'];

/// The terms that a cold read's `CODES:` line lists, in the order the line names them. The line is the answer's first
/// one. A value whose first token is a none word, followed by nothing, punctuation or whitespace, lists no terms, and
/// the text after the word does not change that: `none。T1474 …` lists none. Any other value splits on the list
/// separators outside its brackets, and each fragment is one term, spaces included: `feishu skill, T12` lists two. A
/// value that names no term, a bracket that never closes, and an answer without the line, is refused.
pub fn codes_of(answer: &str) -> anyhow::Result<Vec<String>> {
  let Some(after_label) = answer.lines().find_map(codes_value) else {
    bail!("the cold-read answer has no `{CODES_LABEL}` line; the answer:\n{answer}");
  };
  let value = after_label.trim();
  if lists_no_codes(value) {
    return Ok(Vec::new());
  }
  let Some(fragments) = split_fragments(value) else {
    bail!("the `{CODES_LABEL}` line has a bracket that never closes; the answer:\n{answer}");
  };
  let terms: Vec<String> = fragments.into_iter().filter_map(term_of).collect();
  if terms.is_empty() {
    bail!("the `{CODES_LABEL}` line names no term; the answer:\n{answer}");
  }
  Ok(terms)
}

/// The terms of `codes_of` that the reader does not know. A term that a known term matches ignoring ASCII case is
/// no code, so a `CODES:` line that lists only the reader's known words lists none. `known` is the reader
/// vocabulary's known terms.
pub fn unknown_codes_of(answer: &str, known: &[String]) -> anyhow::Result<Vec<String>> {
  let mut codes = codes_of(answer)?;
  codes.retain(|code| !known.iter().any(|term| term.eq_ignore_ascii_case(code)));
  Ok(codes)
}

/// The fragments of a `CODES:` value: its text cut at each list separator that stands outside every bracket. `None`
/// when a bracket never closes, since the terms after it cannot be told apart from its reason.
fn split_fragments(value: &str) -> Option<Vec<&str>> {
  let mut fragments = Vec::new();
  let mut depth = 0usize;
  let mut start = 0;
  for (at, c) in value.char_indices() {
    if REASON_OPENERS.contains(&c) {
      depth += 1;
    } else if REASON_CLOSERS.contains(&c) {
      depth = depth.saturating_sub(1);
    } else if depth == 0 && LIST_SEPARATORS.contains(&c) {
      fragments.push(&value[start..at]);
      start = at + c.len_utf8();
    }
  }
  if depth > 0 {
    return None;
  }
  fragments.push(&value[start..]);
  Some(fragments)
}

/// The term that one fragment names: the fragment before the reason that its first opening bracket starts, without
/// that bracket's text, its final full stop and the quote marks around it. `None` when nothing is left.
fn term_of(fragment: &str) -> Option<String> {
  let before_reason = fragment.find(REASON_OPENERS).map_or(fragment, |at| &fragment[..at]);
  let term =
    before_reason.trim().trim_end_matches(['.', '。']).trim().trim_matches(QUOTE_MARKS).trim();
  (!term.is_empty()).then(|| term.to_string())
}

/// Whether a `CODES:` value lists no codes: its first token is a none word, and the word ends the value or is followed
/// by punctuation or whitespace. `none。T1474 列在 CHECKED 行中` lists none; `nonexistent` and `无法判断` do not.
fn lists_no_codes(value: &str) -> bool {
  NONE_WORDS.iter().any(|word| {
    value.get(..word.len()).is_some_and(|head| head.eq_ignore_ascii_case(word))
      && value[word.len()..]
        .chars()
        .next()
        .is_none_or(|next| next.is_whitespace() || is_punctuation(next))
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

/// The quote marks that may wrap a listed term, ASCII and CJK.
const QUOTE_MARKS: [char; 11] = ['"', '\'', '`', '“', '”', '‘', '’', '「', '」', '『', '』'];

/// The library ids that `texts` cite, the `CHECKED` line's ids, judged through the registry's taste hooks.
pub fn checked_ids(
  registry: &RuntimeHooks,
  home: &Path,
  texts: &[&str],
) -> anyhow::Result<BTreeSet<String>> {
  registry.taste_hooks()?.library_ids_in(texts, home)
}

/// The SHORTHAND RULE block of a text that the host reads: the `CHECKED` line names the library ids that the text cites.
pub fn text_rule(host: &CliHost, text: &str) -> anyhow::Result<String> {
  let checked = checked_ids(&host.registry, &host.cfg.charliebot_home, &[text])?;
  rule_block(&host.repo_root, &checked)
}

/// The SHORTHAND RULE block of a Waiting on you item: the item's text and context name the library ids the code judged.
pub fn item_rule(host: &CliHost, item: &Value) -> anyhow::Result<String> {
  let text = item.get("text").and_then(Value::as_str).context("a waiting item has no text")?;
  let texts: Vec<&str> =
    [Some(text), item.get("context").and_then(Value::as_str)].into_iter().flatten().collect();
  rule_block(&host.repo_root, &checked_ids(&host.registry, &host.cfg.charliebot_home, &texts)?)
}

/// The SHORTHAND RULE block of a page: the `CHECKED` line names the library ids that the page's visible text cites.
pub fn page_rule(
  registry: &RuntimeHooks,
  home: &Path,
  repo: &RepoRoot,
  page_text: &str,
) -> anyhow::Result<String> {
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

  fn repo_root_at(path: &Path) -> RepoRoot {
    RepoRoot::new(Some(path.as_os_str().to_os_string())).expect("repo root is valid")
  }

  fn repo_root() -> RepoRoot {
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
      .ancestors()
      .nth(4)
      .expect("the tasks crate sits four levels under the repo");
    repo_root_at(shipped)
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

    let paragraph = shorthand_paragraph(&repo_root_at(repo.path())).expect("the paragraph");

    assert_eq!(paragraph, "A shorthand is a short name.\n- one;\n- two.\nLast sentence.");
  }

  #[test]
  fn the_shipped_naming_section_carries_the_shorthand_paragraph() {
    assert!(
      shorthand_paragraph(&repo_root())
        .expect("the shipped paragraph")
        .starts_with(PARAGRAPH_START)
    );
  }

  #[test]
  fn a_section_without_the_shorthand_paragraph_is_refused() {
    let repo = synthetic_repo("## Naming\nOnly identifiers here.\n\n## Direct Work\n");

    assert!(shorthand_paragraph(&repo_root_at(repo.path())).is_err());
  }

  #[test]
  fn the_block_names_the_checked_ids_or_none() {
    let repo = synthetic_repo("## Naming\nA shorthand is a short name.\n\n## Direct Work\n");
    let checked: BTreeSet<String> = ["T978", "T1400"].iter().map(|id| id.to_string()).collect();

    let block = rule_block(&repo_root_at(repo.path()), &checked).expect("the block");
    let none = rule_block(&repo_root_at(repo.path()), &BTreeSet::new()).expect("the block");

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
    assert_eq!(
      codes_of("(1) CODES: None, the reply is clear.").expect("codes"),
      Vec::<String>::new()
    );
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
  fn each_listed_fragment_is_one_term_spaces_included() {
    assert_eq!(codes_of("**(7)** CODES: feishu skill").expect("codes"), ["feishu skill"]);
    assert_eq!(codes_of("(7) CODES: feishu skill, T12").expect("codes"), ["feishu skill", "T12"]);
    assert_eq!(codes_of("(7) CODES: Action Boundaries").expect("codes"), ["Action Boundaries"]);
    assert_eq!(codes_of("(7) CODES: agent box").expect("codes"), ["agent box"]);
    assert_eq!(
      codes_of("(7) CODES: T1474, v1.2/rc_3, a6799847a").expect("codes"),
      ["T1474", "v1.2/rc_3", "a6799847a"]
    );
    assert_eq!(
      codes_of("(7) CODES: E2E Handover（已核对）, T 代号（已核对）").expect("codes"),
      ["E2E Handover", "T 代号"]
    );
    assert_eq!(
      codes_of("(1) CODES: F12 is unclear, D4.").expect("codes"),
      ["F12 is unclear", "D4"]
    );
    assert_eq!(
      codes_of("(1) CODES: F12，队列现在：已经清空。").expect("codes"),
      ["F12", "队列现在：已经清空"]
    );
  }

  #[test]
  fn full_width_marks_separate_terms_and_a_final_full_stop_is_dropped() {
    assert_eq!(codes_of("(1) CODES: F12；D4。").expect("codes"), ["F12", "D4"]);
    assert_eq!(codes_of("(1) CODES: 三轮复测、F12").expect("codes"), ["三轮复测", "F12"]);
  }

  #[test]
  fn a_mark_inside_a_bracketed_reason_does_not_split_the_terms() {
    assert_eq!(
      codes_of("(7) CODES: T1328（11-08：不设压缩的开关，靠每小时的自动压缩）, lead 层")
        .expect("codes"),
      ["T1328", "lead 层"]
    );
    assert_eq!(
      codes_of("**(7)** CODES: GRAMMAR（写页规则注释的标签，页面只在来源行里出现）")
        .expect("codes"),
      ["GRAMMAR"]
    );
  }

  #[test]
  fn the_six_answers_the_12_11_parser_refused_now_parse() {
    // The CODES line of each answer the 12-11 parser refused. The long one is the answer of session 3de7c902: 31 terms,
    // whose reasons hold commas, and its last term `lead 层` comes after the bracketed ones.
    assert_eq!(codes_of("**(7)** CODES: feishu skill").expect("codes"), ["feishu skill"]);
    assert_eq!(codes_of("**(7)** CODES: Action Boundaries").expect("codes"), ["Action Boundaries"]);
    assert_eq!(codes_of("**(7)** CODES: agent box").expect("codes"), ["agent box"]);
    assert_eq!(
      codes_of("**(7)** CODES: GRAMMAR（写页规则注释的标签，页面只在来源行里出现）")
        .expect("codes"),
      ["GRAMMAR"]
    );
    let long = codes_of(LONG_CODES_LINE).expect("codes");
    assert_eq!(long.len(), 31);
    assert_eq!(long.first().map(String::as_str), Some("T780"));
    assert_eq!(long.last().map(String::as_str), Some("lead 层"));
    assert!(long.iter().all(|term| !term.contains(['（', '）', '(', ')'])), "{long:?}");
  }

  #[test]
  fn a_known_word_on_the_codes_line_is_no_code() {
    let known = ["take off".to_string(), "起飞".to_string()];

    assert_eq!(unknown_codes_of("(3) CODES: take off, F12", &known).expect("codes"), ["F12"]);
    assert_eq!(
      unknown_codes_of("(3) CODES: Take Off", &known).expect("codes"),
      Vec::<String>::new()
    );
    assert_eq!(unknown_codes_of("(3) CODES: F12", &known).expect("codes"), ["F12"]);
  }

  /// The CODES line of the 3de7c902 answer, verbatim.
  const LONG_CODES_LINE: &str = "(7) CODES: T780（10-19：空闲压缩的阈值是 100K）, \
    T1328（11-08：不设压缩的开关，靠每小时的自动压缩）, \
    T1322（11-08：登录池是模型的一种）, T1453（11-12：保留登录池的 id）, \
    T1879（12-04：登录池不分层）, \
    T1701（11-19：没有摘要时照常开跑并注明）, \
    T1700（11-19：摘要只带上一轮）, \
    T1369（11-09：任务记录写进系统提示）, \
    T1504（11-14：压缩或重建后重读备忘录）, \
    T1510（11-14：备忘录里写什么）, \
    T1513（11-14：备忘录只给 manager 会话）, \
    T621（09-26：每个会话最多 5 个进行中的等待）, \
    T622（09-26：新输入合并进一个回合）, \
    T1059（10-17：后台回合只在三种情况下给你发回复，子会话的进展写进状态）, \
    T1382（11-10：保留 lead 层，只做三项低风险削减）, \
    T1383（11-10：读 worker 报告的回合保持用 Opus）, \
    T1384（11-10：状态类消息不叫醒）, \
    T1781（11-21：只读排查交给归属会话直接处理）, \
    T991（10-23：委派结构的改动先等比较结果，暂不做）, \
    T1846（12-04：频道监听来的消息每批都叫醒）, \
    T673（10-13：无背景通读按核对类任务处理）, \
    T783（10-19：由路由服务选后端）, \
    T1098（11-02：路由服务选后端的范围）, \
    T1955（12-09：agent 可以借用本机凭据并报告）, \
    T1697（11-19：用量页的美元按 API 标价）, \
    T1321（11-08：计费标签按实际付费方式写）, \
    T1362（11-09：计费标签随实际付费方式）, \
    T1081（10-30：先列出来由你选，再改）, \
    T1966（12-09：已定的事放页末折叠块，一行一条）, \
    T1973（12-09：例行的选择按你以往的选择定）, lead 层";

  #[test]
  fn a_code_with_a_bracketed_reason_is_a_code() {
    // The live English answer to the withdrawal reply quoted its code and then gave the reason in brackets.
    assert_eq!(
      codes_of("(1) CODES: \"e2e\" (the label the block does not name)").expect("codes"),
      ["e2e"]
    );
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
  fn a_value_that_names_no_term_is_refused() {
    assert!(codes_of("(1) CODES:").is_err());
    assert!(codes_of("(1) CODES: 。").is_err());
    assert!(codes_of("(1) CODES: ，、").is_err());
    assert!(codes_of("(1) CODES: （已核对）").is_err());
  }

  #[test]
  fn a_bracket_that_never_closes_is_refused_rather_than_dropping_the_terms_after_it() {
    let error =
      codes_of("(7) CODES: T1328（11-08：不设压缩的开关，靠每小时的自动压缩）, lead 层（未闭合")
        .unwrap_err();
    assert!(error.to_string().contains("never closes"), "{error:#}");
    assert!(codes_of("(7) CODES: T12 (note, T13").is_err());
  }

  #[test]
  fn an_answer_without_a_codes_line_is_refused() {
    assert!(codes_of("(1) none").is_err());
    assert!(codes_of("CODES:").is_err());
  }
}
