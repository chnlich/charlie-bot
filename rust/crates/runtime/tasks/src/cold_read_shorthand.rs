//! The shorthand rule that the cold reads of a Waiting on you item and a page carry, and the `CODES:` line that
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
      codes_of("(7) CODES: Q1042（01-05：夜间归档默认保留三十天，跨月单独列出）, 速记层")
        .expect("codes"),
      ["Q1042", "速记层"]
    );
    assert_eq!(
      codes_of("**(7)** CODES: GRAMMAR（写页规则注释的标签，页面只在来源行里出现）")
        .expect("codes"),
      ["GRAMMAR"]
    );
  }

  #[test]
  fn the_six_answers_an_earlier_parser_refused_now_parse() {
    // The CODES line of each answer an earlier parser refused. The long one is made up: 31 terms, whose reasons hold
    // commas, and its last term `速记层` comes after the bracketed ones.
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
    assert_eq!(long.first().map(String::as_str), Some("Q1042"));
    assert_eq!(long.last().map(String::as_str), Some("速记层"));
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

  /// A made-up CODES line in the shape of the answers an earlier parser refused: 30 codes, each with a bracketed
  /// reason, and a bare CJK label last.
  const LONG_CODES_LINE: &str = "(7) CODES: Q1042（01-05：夜间归档默认保留三十天，跨月单独列出）, \
    M208（01-08：导出任务每页最多两百行，超出自动分批）, \
    Z91（01-11：花展（春季, 秋季），只在周末开放）, \
    F512（01-14：审计日志按周滚动，明文密钥一律不落盘）, \
    R330（01-17：告警合并窗口五分钟，重复项只记一次）, \
    K77（01-20：演练环境的时钟固定在样例日期）, \
    B204（01-23：配额报表按自然月汇总，跨年单独列）, \
    N618（01-26：备份校验每周抽一成样本做全量比对）, \
    V135（01-29：晨报只在有变化时发出，静默日不打扰）, \
    J-42（02-01：草稿卡片超过三天未动就自动归档）, \
    Q-2088（02-04：批量重命名先给预览，确认后才写入）, \
    M77（02-07：搜索索引每小时做一次增量更新）, \
    Z-340（02-10：演练数据每月清空重建，只留配置）, \
    F91（02-13：报表导出默认 CSV 格式，附注写明统计口径）, \
    R-1150（02-16：告警升级只在工作时间内生效）, \
    K204（02-19：样例页面的插画每季度换一轮）, \
    B-88（02-22：会议室预订冲突时保留先到的一方）, \
    N330（02-25：新成员的权限申请走两级审批）, \
    V-660（02-28：视频转码失败自动降一档重试一次）, \
    J104（03-03：草稿箱满一百封时提醒清理）, \
    Q77（03-06：问卷回收截止后自动生成汇总页）, \
    M-412（03-09：邮件模板改动需两人复核）, \
    Z205（03-12：演练租户的数据保留九十天）, \
    F-730（03-15：财务导出的金额一律四舍五入到分）, \
    R88（03-18：告警静默时段默认避开发布窗口）, \
    K-299（03-21：技能市场的评分只统计近三十天）, \
    B410（03-24：公告栏置顶内容每周复核一次）, \
    N-95（03-27：外协账号的访问日志保留一年）, \
    V208（03-30：语音转写的长录音按十分钟分段）, \
    J-315（04-02：日程冲突提醒提前十五分钟发出）, 速记层";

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
      codes_of("(7) CODES: Q1042（01-05：夜间归档默认保留三十天，跨月单独列出）, 速记层（未闭合")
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
