//! The opening-term check's tests: the terms it decides, the terms it reports, and the quote, gloss,
//! identifier and fork-label rules behind them.

use super::*;
use crate::cold_read_opening::first_section;

fn vocabulary() -> ReaderVocabulary {
  ReaderVocabulary {
    agent_work_terms: vec!["line".into(), "这条线".into(), "放行".into(), "主线".into(), "Waiting on you".into()],
    known_terms: vec!["CharlieBot".into(), "take off".into(), "Chao".into()],
    block: String::new(),
    opening_block: String::new(),
  }
}

/// The findings and the candidates of `visible`, as texts. `marked` holds the page's marked terms.
fn decided(visible: &str, marked: &[&str], user_texts: &[&str]) -> (Vec<String>, Vec<String>) {
  let marked: Vec<String> = marked.iter().map(|term| term.to_string()).collect();
  let user_texts: Vec<String> = user_texts.iter().map(|text| text.to_string()).collect();
  let selection = select(visible, &[], &vocabulary(), &[], &marked, &user_texts, &[]).unwrap();
  let findings = selection.findings.iter().map(|term| term.text.clone()).collect();
  (findings, selection.candidate_texts())
}

fn latin(text: &str) -> Vec<&str> {
  latin_phrases(text, &[]).into_iter().map(|(start, end)| &text[start..end]).collect()
}

// The multiplication sign and the ellipsis as code points. The icon rule reads a `\u` escape of either as an icon, so
// the test data writes them this way; the characters are the same at run time.
fn times_sign() -> char {
  char::from_u32(0xd7).expect("the multiplication sign")
}

fn ellipsis_mark() -> char {
  char::from_u32(0x2026).expect("the ellipsis")
}

// Tests marked #[ignore = "integration"] call `Jieba::new()` on Chinese text (~0.20 s per nextest process, over
// the 0.15 s unit gate), so Integration runs them.

#[test]
#[ignore = "integration"]
fn an_unexplained_agent_work_term_is_a_finding_and_a_known_term_is_nothing() {
  let (findings, candidates) = decided("CharlieBot 的 manager 写了这条线，Chao 放行。line 也是", &[], &[]);
  assert_eq!(findings, ["这条线", "放行", "line"]);
  assert_eq!(candidates, ["manager"]);
}

#[test]
#[ignore = "integration"]
fn a_gloss_does_not_explain_an_agent_work_term_because_text_for_the_user_takes_plain_words() {
  assert_eq!(decided("这条线（指线程）后再说", &[], &[]).0, ["这条线"]);
  assert_eq!(decided("这条线：指线程", &[], &[]).0, ["这条线"]);
  assert_eq!(decided("Waiting on you  (the user's turn)", &[], &[]).0, ["Waiting on you"]);
}

#[test]
#[ignore = "integration"]
fn only_the_first_occurrence_decides_an_agent_work_term() {
  let (findings, _) = decided("这条线指线程。之后这条线（再次）出现", &[], &[]);
  assert_eq!(findings, ["这条线"]);
}

#[test]
#[ignore = "integration"]
fn a_chinese_agent_work_term_inside_a_longer_word_is_not_a_hit() {
  // 主线 is a listed term; 主线程 is a longer word that contains it.
  assert!(decided("主线程在跑", &[], &[]).0.is_empty());
  assert_eq!(decided("这条线的主线", &[], &[]).0, ["这条线", "主线"]);
  // A particle after the term keeps it whole, as in 这条线的.
  assert_eq!(decided("放行了", &[], &[]).0, ["放行"]);
}

#[test]
fn a_latin_agent_work_term_matches_only_as_a_whole_word() {
  assert!(decided("timeline 在跑", &[], &[]).0.is_empty());
  assert!(decided("lines 在跑", &[], &[]).0.is_empty());
  assert_eq!(decided("the line runs", &[], &[]).0, ["line"]);
  assert_eq!(decided("waiting on you 是状态", &[], &[]).0, ["waiting on you"]);
}

#[test]
fn a_quote_the_user_wrote_is_exempt_and_its_text_elsewhere_too() {
  let visible = "「所有agent都应该follow my intention」是用户的话，「读意图」不是，然后 读意图 出现";
  let user = ["我说：所有agent都应该follow my intention rather than what I expressed"];
  let (findings, candidates) = decided(visible, &[], &user);
  assert_eq!(findings, ["读意图"]);
  assert!(candidates.is_empty(), "{candidates:?}");
  let (findings, _) = decided("「re-login needed」是用户的话；另一处 re-login needed", &[], &["re-login needed"]);
  assert!(findings.is_empty(), "{findings:?}");
}

#[test]
fn an_unfound_quote_is_explained_when_a_gloss_follows_its_first_occurrence() {
  let (findings, candidates) = decided("「这台主机上有没有人用」（指主机）", &[], &[]);
  assert!(findings.is_empty(), "{findings:?}");
  assert!(candidates.is_empty(), "{candidates:?}");
  // A later repeat of the quote does not change its first occurrence, which holds no gloss here.
  let (findings, _) = decided("「这台主机上有没有人用」，之后「这台主机上有没有人用」（指主机）", &[], &[]);
  assert_eq!(findings, ["这台主机上有没有人用"]);
  assert_eq!(decided("「这台主机上有没有人用」", &[], &[]).0, ["这台主机上有没有人用"]);
}

#[test]
#[ignore = "integration"]
fn a_quoted_agent_work_term_stays_a_finding_when_a_gloss_or_a_fork_label_follows_it() {
  // A gloss or a fork label explains a quoted term the reader does not know. A listed agent-work term stays in text
  // between agents, and text for the user takes plain words in its place (explaining.md), so its quote and its later
  // bare use stay findings. The user's own quoted words still explain it.
  let (findings, _) = decided("「这条线」（指线程）后，这条线 又出现", &[], &[]);
  assert_eq!(findings, ["这条线"]);
  let labels = ["line 的处理".to_string()];
  let selection = select("「line 的处理」（指线程）", &[], &vocabulary(), &[], &[], &[], &labels).unwrap();
  assert_eq!(selection.failed(&[]), ["line 的处理"]);
  let user = ["我说：这条线先放着"];
  assert!(decided("「这条线」（指线程）后", &[], &user).0.is_empty());
}

#[test]
fn an_unfound_quote_with_a_label_its_own_option_line_defines_is_explained() {
  // The waiting genre's fork option line names its label with text after it and no gloss. The undo text repeats
  // the label with a unit word, and that repeat is explained by the same definition.
  let labels = ["管理会话也用 200K".to_string()];
  let visible = "「管理会话也用 200K」这 12 个会话改回普通分组；撤销：回复“管理会话也用 200K token”，我再切回";
  let selection = select(visible, &[], &vocabulary(), &[], &[], &[], &labels).unwrap();
  assert!(selection.findings.is_empty(), "{:?}", selection.failed(&[]));
  // A label that no option line defines stays a finding, and so does a quote that holds no label.
  let selection = select(visible, &[], &vocabulary(), &[], &[], &[], &[]).unwrap();
  assert_eq!(selection.failed(&[]), ["管理会话也用 200K", "管理会话也用 200K token"]);
  let other = ["管理会话保持不限上限".to_string()];
  let selection = select(visible, &[], &vocabulary(), &[], &[], &[], &other).unwrap();
  assert_eq!(selection.failed(&[]), ["管理会话也用 200K", "管理会话也用 200K token"]);
}

#[test]
fn a_number_in_a_unit_the_text_defined_is_explained_when_its_sentence_gives_its_role() {
  // Every set24 form: a number and its unit word, a bare number, a range and a sum; each sentence gives its role.
  let times = times_sign();
  let visible = format!(
    "200K token 的上下文上限（一次对话最多装 200K token）。余量只有约 8–18K token，一份稍大的材料就会越线。\
    压缩后第 1 次调用约 61K token，每次涨 44–49K token，一次涨约 59K token：第 3 次约 149–159K token，\
    又一次约 179K token，之前模拟过上限约 161K token，压缩后第 1 次调用约 61K，推算第 3 次约 61 + 2{times}(44–49) = 149–159K token"
  );
  let (_, candidates) = decided(&visible, &[], &[]);
  assert_eq!(candidates, ["200K token"]);
}

#[test]
fn a_decimal_number_in_a_defined_unit_is_explained_when_its_sentence_gives_its_role() {
  // 9.5K is one number, and the 200K before it defines K: the decimal point does not split the number.
  let visible = "200K token 的上下文上限（一次对话最多装 200K token）。余量只有约 9.5K token，\
    一份稍大的材料就会越线。";
  let (findings, candidates) = decided(visible, &[], &[]);
  assert!(findings.is_empty(), "{findings:?}");
  assert_eq!(candidates, ["200K token"]);
}

// The en dash in a marked range makes the term non-ASCII, so the segmenter loads (~0.20 s), over the unit gate.
#[test]
#[ignore = "integration"]
fn a_marked_number_or_identifier_that_the_text_explains_is_no_candidate() {
  // The page marks each number in bold or code at its first use. The marking does not make the number a coined term.
  let visible = "200K 的上下文上限（一次对话最多装 200K token）。压缩后第 1 次调用约 61K token，第 3 次约 149–159K token，\
    又一次约 179K token。12-14 失败的、名为 improve-decoupling 的那一轮的实测";
  let marked = ["200K token", "61K token", "149–159K token", "179K token", "improve-decoupling"];
  let (findings, candidates) = decided(visible, &marked, &[]);
  assert!(findings.is_empty(), "{findings:?}");
  // The first 200K defines nothing before it, so it stays a candidate; every marked term after it is explained.
  assert_eq!(candidates, ["200K"]);
}

#[test]
fn a_number_in_a_unit_the_text_did_not_define_or_with_no_role_stays_a_candidate() {
  // M is defined nowhere in the text, and 6K's sentence is empty: only the 200K definition stands.
  let (_, candidates) = decided("200K token 的上限；之前模拟过约 40M token", &[], &[]);
  assert!(candidates.contains(&"40M token".to_string()), "{candidates:?}");
  let (_, candidates) = decided("200K token 的上限。6K", &[], &[]);
  assert!(candidates.contains(&"6K".to_string()), "{candidates:?}");
}

#[test]
fn a_number_in_a_formula_takes_the_role_its_sentence_gives_before_the_formula() {
  // The 179K sits after a formula `61 + 2×59 =`, which adds no Han characters: the wording before its colon gives
  // its role. The page run showed this miss: the first visible 149–159K sat in a formula sentence and stayed a
  // candidate.
  let times = times_sign();
  let visible =
    format!("200K token 的上限。压缩后第 1 次调用约 61K token。推算，偏大的一轮：61 + 2{times}59 = 179K token");
  let (_, candidates) = decided(&visible, &[], &[]);
  assert_eq!(candidates, ["200K token"]);
}

#[test]
fn an_identifier_in_parentheses_after_the_noun_it_names_is_explained() {
  let (_, candidates) = decided("12-14 失败那一轮（improve-decoupling）的实测", &[], &[]);
  assert!(candidates.is_empty(), "{candidates:?}");
}

#[test]
fn an_identifier_that_a_naming_phrase_introduces_before_its_noun_is_explained() {
  let (_, candidates) = decided("12-14 失败的、名为 improve-decoupling 的那一轮的实测", &[], &[]);
  assert!(candidates.is_empty(), "{candidates:?}");
}

#[test]
fn a_bare_identifier_with_no_naming_noun_stays_a_candidate() {
  let (_, candidates) = decided("（improve-decoupling）的实测；improve-decoupling 也是", &[], &[]);
  assert_eq!(candidates, ["improve-decoupling"]);
}

#[test]
fn a_bare_identifier_in_parentheses_after_a_verb_stays_a_candidate() {
  // 定 is a verb: the Han character before the parenthesis does not make the identifier a noun phrase's name.
  let visible = "限额不算要登录已由你定（T1915）";
  let (findings, candidates) = decided(visible, &["T1915"], &[]);
  assert!(findings.is_empty(), "{findings:?}");
  assert_eq!(candidates, ["T1915"]);
}

#[test]
fn a_quote_with_an_ellipsis_is_the_user_s_words_when_each_segment_stands_in_one_message() {
  let ellipsis = ellipsis_mark();
  let visible = format!("「先做{ellipsis}后看」是页面的话");
  assert!(decided(&visible, &[], &["先做，然后后看"]).0.is_empty());
  assert_eq!(decided(&visible, &[], &["先做"]).0, [format!("先做{ellipsis}后看")]);
}

#[test]
fn a_quote_mark_holds_a_rule_word_without_counting_it_as_a_hit() {
  // The rule word inside a quote is part of the quote; the quote is the finding, not the word.
  let (findings, _) = decided("「这条线」是页面的话", &[], &[]);
  assert_eq!(findings, ["这条线"]);
}

// A sentence in the wording of the host3 page's build-directory line, with its two marked terms. A gloss right after a
// marked term, in either opener, explains the term and its words; without one, the term is the candidate and its words
// are no candidates of their own. The glosses are this test's own, not the page's. The sentence holds no agent-work
// word, so the test runs without the segmenter.
#[test]
fn a_marked_term_with_its_gloss_at_first_use_is_no_candidate_and_its_words_are_none() {
  let (findings, candidates) = decided(
    "构建目录，即 rust/target（编译输出目录）和 web/target：前端编译输出目录。",
    &["rust/target", "web/target"],
    &[],
  );
  assert!(findings.is_empty(), "{findings:?}");
  assert!(candidates.is_empty(), "{candidates:?}");
}

#[test]
fn a_marked_term_without_its_gloss_is_a_candidate_and_its_words_are_none() {
  let (findings, candidates) = decided("构建目录，即 rust/target 和 web/target。", &["rust/target", "web/target"], &[]);
  assert!(findings.is_empty(), "{findings:?}");
  assert_eq!(candidates, ["rust/target", "web/target"]);
}

// A glossed marked term at the end of a long Latin run makes the run prose, which is no candidate. Its words must not
// split the run into a shorter phrase that is a candidate.
#[test]
fn a_glossed_marked_term_does_not_split_a_long_latin_run_into_a_candidate() {
  let (findings, candidates) = decided("保留 keep the big rust/target（编译输出目录）。", &["rust/target"], &[]);
  assert!(findings.is_empty(), "{findings:?}");
  assert!(candidates.is_empty(), "{candidates:?}");
}

#[test]
#[ignore = "integration"]
fn a_marked_term_counts_only_when_the_opening_contains_it_outside_quotes() {
  assert_eq!(decided("按意图做事是规则", &["按意图做事", "不在开头"], &[]).1, ["按意图做事"]);
  assert!(decided("「按意图做事」", &["按意图做事"], &[]).1.is_empty());
}

#[test]
#[ignore = "integration"]
fn a_marked_term_whose_first_occurrence_is_glossed_is_explained_and_an_unglossed_one_reaches_the_judge() {
  assert!(decided("按意图做事（指意图）", &["按意图做事"], &[]).1.is_empty());
  assert_eq!(decided("这条线（指线程）后再说", &["这条线"], &[]).0, ["这条线"]);
  assert!(decided("这条线（指线程）后再说", &["这条线"], &[]).1.is_empty());
  assert_eq!(decided("按意图做事，然后 ext-4: 说明", &["按意图做事"], &[]).1, ["按意图做事"]);
  // Only the first occurrence decides: a gloss after a bare first use explains nothing.
  assert_eq!(decided("按意图做事，之后按意图做事（指意图）", &["按意图做事"], &[]).1, ["按意图做事"]);
  assert!(decided("ext-4（指账号）", &[], &[]).1.is_empty());
}

#[test]
fn a_marked_term_explained_at_its_first_use_passes_and_an_unexplained_one_reaches_the_judge_and_fails() {
  let (findings, candidates) = decided("tool-a（指远程构建机）后再说", &["tool-a"], &[]);
  assert!(findings.is_empty() && candidates.is_empty(), "{findings:?} {candidates:?}");

  let (findings, candidates) = decided("hot-d 后再说", &["hot-d"], &[]);
  assert!(findings.is_empty());
  assert_eq!(candidates, ["hot-d"]);
  assert_eq!(failed_terms("hot-d | FAIL", &candidates).unwrap(), ["hot-d"]);
}

#[test]
fn repeated_runs_on_one_opening_select_the_same_terms() {
  let visible = "tool-a（指远程构建机）上跑 run-b，hot-d 与 line 在 run-b 里；ext-4 的 hot-d 同样";
  let marked = ["tool-a", "run-b", "hot-d"];
  let first = decided(visible, &marked, &[]);
  assert_eq!(first, (vec!["line".to_string()], vec!["run-b".to_string(), "hot-d".into(), "ext-4".into()]));
  for _ in 0..5 {
    assert_eq!(decided(visible, &marked, &[]), first);
  }
}

#[test]
#[ignore = "integration"]
fn a_marked_agent_work_term_without_a_gloss_is_a_code_finding_and_no_candidate() {
  let (findings, candidates) = decided("这条线写了，这条线之后", &["这条线"], &[]);
  assert_eq!(findings, ["这条线"]);
  assert!(candidates.is_empty(), "{candidates:?}");
}

#[test]
fn a_latin_term_is_decided_by_its_first_occurrence_outside_quotes() {
  // A later unglossed use does not re-open a term whose first use is glossed.
  assert!(decided("host-x（指远程机器）后，host-x 不可用", &[], &[]).1.is_empty());
  assert_eq!(decided("host-x 不可用，之后 host-x（指远程机器）", &[], &[]).1, ["host-x"]);
}

#[test]
fn a_single_latin_letter_is_never_a_candidate() {
  assert_eq!(decided("A 与 B 的方案 A1", &[], &[]).1, ["A1"]);
}

#[test]
fn a_latin_identifier_with_an_underscore_is_one_term_and_a_gloss_after_it_explains_it() {
  // The underscore joins the identifier's parts as a dot or a colon does: no fragment of it
  // becomes a candidate.
  assert_eq!(decided("这次要包含 im:message.group_msg；之后再说", &[], &[]).1, ["im:message.group_msg"]);
  assert!(decided("这次要包含 im:message.group_msg（读群消息的权限）", &[], &[]).1.is_empty());
  // A proposed part of an identifier is no hit: `im:message.group` does not stand in
  // `im:message.group_msg`.
  let part = ["im:message.group".to_string()];
  let visible = "这次要包含 im:message.group_msg（读群消息的权限）";
  let selection = select(visible, &[], &vocabulary(), &part, &[], &[], &[]).unwrap();
  assert!(selection.reported.is_empty(), "{:?}", selection.reported_texts());
}

#[test]
fn a_proposed_latin_term_that_a_gloss_follows_at_its_first_use_is_not_reported() {
  let proposed = ["host-x".to_string()];
  let glossed = select("host-x（指远程机器）不可用", &[], &vocabulary(), &proposed, &[], &[], &[]).unwrap();
  assert!(glossed.reported.is_empty(), "{:?}", glossed.reported_texts());
  let bare = select("host-x 不可用", &[], &vocabulary(), &proposed, &[], &[], &[]).unwrap();
  assert_eq!(bare.reported_texts(), ["host-x"]);
}

#[test]
#[ignore = "integration"]
fn a_fork_label_glossed_at_its_first_use_and_defined_by_its_option_line_is_no_finding() {
  let visible = "请你回复「已发布」（表示你在后台发布了含机器人能力的新版本并已获批）或「先不弄」（表示暂时不用飞书）。\n\
    已发布：你在后台发布的版本已获批。先不弄：飞书入口继续关着。";
  let fork_labels = ["已发布".to_string(), "先不弄".to_string()];
  let proposed = ["已发布".to_string(), "先不弄".to_string()];
  let selection = select(visible, &[], &vocabulary(), &proposed, &[], &[], &fork_labels).unwrap();
  let finding_texts: Vec<&str> = selection.findings.iter().map(|term| term.text.as_str()).collect();
  assert!(finding_texts.is_empty(), "{finding_texts:?}");
  assert!(selection.candidates.is_empty(), "{:?}", selection.candidate_texts());
  assert!(selection.reported.is_empty(), "{:?}", selection.reported_texts());
}

/// The first section of a waiting page. Its fork labels are glossed at their first use, in the
/// paragraph above the fork and in the option line. Its permission identifier sits in a clause
/// that names it.
#[test]
#[ignore = "integration"]
fn a_waiting_page_with_glossed_fork_labels_has_no_finding_and_no_identifier_part_candidate() {
  let html = "<section id=\"q1\"><h2>1. 飞书机器人发布了吗</h2>\
    <p>请你回复「已发布」（表示你在后台发布了含机器人能力的新版本并已获批）或「先不弄」（表示暂时不用飞书）。</p>\
    <div class=\"fork\" id=\"fork-1\">\
    <p class=\"q\"><span class=\"fn\">1</span> 机器人能力和新版本现在发布并通过审批了吗？</p>\
    <ul>\
    <li>「已发布」：你在后台发布的版本含机器人能力和读群消息权限并已获批。</li>\
    <li>「先不弄」：飞书入口继续关着，本项从待办撤掉。</li>\
    </ul>\
    <p class=\"rec\"><b>推荐：</b>你有空时在后台发布版本，然后回「已发布」。</p>\
    <p>依据的先例：T1195（11-4：读群里全部消息，需要管理员批敏感权限 im:message.group_msg；这次后台审批要包含这项权限）。</p>\
    </div></section>";
  let visible = crate::cold_read::visible_text(html).unwrap();
  let marked = crate::cold_read_coined::marked_terms(html).unwrap();
  let fork_labels = fork_labels(html).unwrap();
  let proposed = ["已发布", "先不弄"].map(str::to_string);
  let selection = select(&visible, &[], &vocabulary(), &proposed, &marked, &[], &fork_labels).unwrap();
  let finding_texts: Vec<&str> = selection.findings.iter().map(|term| term.text.as_str()).collect();
  assert!(finding_texts.is_empty(), "{finding_texts:?}");
  assert!(selection.reported.is_empty(), "{:?}", selection.reported_texts());
  let candidates = selection.candidate_texts();
  assert!(!candidates.iter().any(|text| text == "已发布" || text == "先不弄"), "{candidates:?}");
  let parts = ["msg", "im:message.group"];
  assert!(!candidates.iter().any(|text| parts.contains(&text.as_str())), "{candidates:?}");
  assert_eq!(candidates, ["im:message.group_msg"]);
}

#[test]
#[ignore = "integration"]
fn a_proposed_term_that_no_mark_holds_is_reported_and_never_a_candidate() {
  let selection = select("方向文件只列三类问题", &[], &vocabulary(), &["方向文件".to_string()], &[], &[], &[]).unwrap();
  assert_eq!(selection.reported_texts(), ["方向文件"]);
  assert!(selection.candidates.is_empty());
  assert!(selection.findings.is_empty());
}

#[test]
#[ignore = "integration"]
fn a_proposed_term_the_user_quoted_is_not_reported_even_where_the_page_repeats_it_unquoted() {
  let visible = "「方向文件」之外，方向文件只列三类问题";
  let user_texts = ["请按方向文件处理".to_string()];
  let proposed = ["方向文件".to_string()];
  let selection = select(visible, &[], &vocabulary(), &proposed, &[], &user_texts, &[]).unwrap();
  assert!(selection.reported.is_empty(), "{:?}", selection.reported_texts());
  assert!(selection.candidates.is_empty());
  assert!(selection.findings.is_empty());
}

#[test]
#[ignore = "integration"]
fn a_proposed_term_that_a_mark_holds_is_a_candidate_and_known_or_agent_work_terms_are_not_reported() {
  let marked = ["方向文件".to_string()];
  let selection =
    select("方向文件只列三类问题", &[], &vocabulary(), &["方向文件".to_string()], &marked, &[], &[]).unwrap();
  assert_eq!(selection.candidate_texts(), ["方向文件"]);
  assert!(selection.reported.is_empty());
  let proposed = ["CharlieBot".to_string(), "take off".to_string(), "line".to_string()];
  let selection = select("CharlieBot 的 take off 与 line", &[], &vocabulary(), &proposed, &[], &[], &[]).unwrap();
  assert!(selection.reported.is_empty(), "{:?}", selection.reported_texts());
}

#[test]
#[ignore = "integration"]
fn a_marked_known_term_reaches_the_judge_and_a_proposed_known_term_is_no_report() {
  let vocabulary = ReaderVocabulary { known_terms: vec!["take off".into(), "起飞".into()], ..vocabulary() };
  let marked = ["起飞".to_string(), "take off".to_string()];
  let selection =
    select("现在起飞，take off 之后再看", &[], &vocabulary, &["起飞".to_string()], &marked, &[], &[]).unwrap();
  assert!(selection.reported.is_empty(), "{:?}", selection.reported_texts());
  assert!(selection.findings.is_empty());
  assert_eq!(selection.candidate_texts(), ["起飞", "take off"]);
}

#[test]
fn an_unclosed_quote_mark_is_an_error() {
  assert!(select("「没有结束", &[], &vocabulary(), &[], &[], &[], &[]).is_err());
}

#[test]
fn latin_phrases_join_at_most_three_words_and_keep_identifiers_with_letters() {
  assert_eq!(latin("improve loop, ext-4、A1–A9、12-09、d7645e8f"), ["improve loop", "ext-4", "A1–A9", "d7645e8f"]);
  assert_eq!(latin("the lead session 与"), ["the lead session"]);
}

#[test]
fn an_agent_work_term_is_removed_before_the_latin_words_join() {
  let (findings, candidates) = decided("the line item", &[], &[]);
  assert_eq!(findings, ["line"]);
  assert_eq!(candidates, ["the", "item"]);
}

#[test]
fn a_run_of_four_or_more_words_is_prose_and_only_its_identifiers_stand() {
  assert!(latin("The goal and reason are clear.").is_empty());
  assert_eq!(latin("The ext-4 account and the UTC plan"), ["ext-4", "UTC"]);
}

#[test]
fn a_timestamp_with_dots_and_colons_is_one_word() {
  assert_eq!(latin("状况 23:02:15.289Z 之后"), ["23:02:15.289Z"]);
  assert_eq!(latin("end. next"), ["end", "next"]);
}

#[test]
fn known_terms_are_removed_before_the_latin_words_join() {
  // Known words next to other Latin words leave no phrase: the reader knows each one, so none is a candidate.
  assert!(decided("CharlieBot take off 的结果", &[], &[]).1.is_empty());
  assert!(decided("charliebot TAKE OFF 的结果", &[], &[]).1.is_empty());
  assert_eq!(decided("CharlieBot take off ok 写的", &[], &[]).1, ["ok"]);
  assert_eq!(decided("CharlieBot manager 写的 improve loop", &[], &[]).1, ["manager", "improve loop"]);
  // A known word that is only part of a longer word is not removed.
  assert_eq!(decided("CharlieBotX 写的", &[], &[]).1, ["CharlieBotX"]);
}

#[test]
fn failed_terms_follows_the_judge_form() {
  let candidates = vec!["这条线".to_string(), "agent".to_string()];
  assert_eq!(failed_terms("这条线 | FAIL\nagent | PASS", &candidates).unwrap(), ["这条线"]);
  assert!(failed_terms("这条线 | PASS", &candidates).is_err());
  assert!(failed_terms("这条线 | MAYBE\nagent | PASS", &candidates).is_err());
  assert!(failed_terms("agent | PASS\n这条线 | FAIL", &candidates).is_err());
  assert!(failed_terms("这条线 is unclear\nagent | PASS", &candidates).is_err());
}

#[test]
#[ignore = "integration"]
fn the_failures_come_back_in_order_of_first_occurrence_across_code_and_judge() {
  let selection =
    select("放行的 ext-4 与「不转告」", &[], &vocabulary(), &[], &["ext-4".to_string()], &[], &[]).unwrap();
  assert_eq!(selection.candidate_texts(), ["ext-4"]);
  assert_eq!(selection.failed(&["ext-4".to_string()]), ["放行", "ext-4", "不转告"]);
  assert_eq!(selection.failed(&[]), ["放行", "不转告"]);
}

#[test]
#[ignore = "integration"]
fn a_chinese_term_followed_by_an_ordinary_verb_is_still_a_whole_word() {
  assert_eq!(decided("这条线写了草稿", &[], &[]).0, ["这条线"]);
  assert!(decided("主线程在这里", &[], &[]).0.is_empty());
}

#[test]
#[ignore = "integration"]
fn a_session_id_is_a_finding_unless_its_first_occurrence_is_glossed() {
  let (findings, candidates) = decided("总控会话 · d7645e8f 写了这条线", &[], &[]);
  assert_eq!(findings, ["d7645e8f", "这条线"]);
  assert!(candidates.is_empty(), "{candidates:?}");
  assert!(decided("总控会话 · d7645e8f（会话编号）", &[], &[]).0.is_empty());
  assert_eq!(decided("d7645e8f 后面，d7645e8f（再次）", &[], &[]).0, ["d7645e8f"]);
}

#[test]
fn a_uuid_and_a_commit_hash_are_ids_and_a_short_word_is_not() {
  assert_eq!(decided("见 d7645e8f-da69-5dc9-a149-f303ec84fe07", &[], &[]).0, ["d7645e8f-da69-5dc9-a149-f303ec84fe07"]);
  assert_eq!(decided("提交 9f49fffd13", &[], &[]).0, ["9f49fffd13"]);
  assert!(decided("ext-4 与 UTC 与 A1 与 deadbeef", &[], &[]).0.is_empty());
}

#[test]
#[ignore = "integration"]
fn an_id_never_reaches_the_judge_inside_a_phrase_or_a_proposal() {
  let (_, candidates) = decided("improve d7645e8f loop 与 总控会话 57bbd09d", &["总控会话 57bbd09d"], &[]);
  assert!(candidates.iter().all(|candidate| !candidate.contains("d7645e8f") && !candidate.contains("57bbd09d")));
  assert_eq!(candidates, ["improve", "loop"]);
}

#[test]
#[ignore = "integration"]
fn a_chinese_term_is_whole_only_when_the_pinned_segmenter_cuts_it_so() {
  // 副主线 and 放行权 are each one segment, so neither holds 主线 or 放行 as a whole word.
  assert!(decided("副主线", &[], &[]).0.is_empty());
  assert!(decided("放行权", &[], &[]).0.is_empty());
  assert_eq!(decided("这条线的主线", &[], &[]).0, ["这条线", "主线"]);
}

#[test]
#[ignore = "integration"]
fn a_marked_everyday_phrase_or_dictionary_word_reaches_the_judge() {
  // The page marks these terms, so the judge decides them: the everyday and dictionary filters stand for proposals.
  assert_eq!(decided("设计保持简单", &["设计保持简单"], &[]).1, ["设计保持简单"]);
  assert_eq!(decided("退避之后", &["退避"], &[]).1, ["退避"]);
  assert_eq!(decided("方向文件", &["方向文件"], &[]).1, ["方向文件"]);
}

#[test]
#[ignore = "integration"]
fn a_proposed_everyday_phrase_or_dictionary_word_is_no_report_and_a_noun_phrase_is() {
  let proposed = ["设计保持简单".to_string(), "退避".to_string(), "方向文件".to_string()];
  let selection = select("设计保持简单，退避，方向文件", &[], &vocabulary(), &proposed, &[], &[], &[]).unwrap();
  assert_eq!(selection.reported_texts(), ["方向文件"]);
}

#[test]
fn a_linked_session_must_be_a_session_id_with_a_log() {
  let home = tempfile::tempdir().unwrap();
  let sessions = home.path().join("sessions");
  let id = "d7645e8f-da69-5dc9-a149-f303ec84fe07";
  assert!(linked_session_dirs("<a href=\"?session=not-an-id\">x</a>", &sessions).is_err());
  assert!(linked_session_dirs(&format!("?session={id}\""), &sessions).is_err(), "no log");
  let log = sessions.join(id).join("data");
  std::fs::create_dir_all(&log).unwrap();
  std::fs::write(log.join("chat_events.jsonl"), "{\"type\": \"user\", \"content\": \"x\"}\n").unwrap();
  assert_eq!(
    linked_session_dirs(&format!("?session={id}\"&amp;?session={id}\""), &sessions).unwrap(),
    [sessions.join(id)]
  );
}

#[test]
fn user_texts_are_the_string_messages_of_the_user_in_archives_and_the_live_log() {
  use charliebot_store::layout;

  let session = tempfile::tempdir().unwrap();
  let archives = layout::archives_dir(session.path());
  std::fs::create_dir_all(&archives).unwrap();
  std::fs::write(
    archives.join("chat_events.20261201.jsonl"),
    "{\"type\": \"user\", \"content\": \"先做，然后后看\"}\n",
  )
  .unwrap();
  let live = layout::chat_events_path(session.path());
  std::fs::create_dir_all(live.parent().unwrap()).unwrap();
  std::fs::write(
    &live,
    "{\"type\": \"user\", \"content\": [{\"type\": \"tool_result\", \"text\": \"先做\"}]}\n\
     {\"type\": \"assistant\", \"content\": \"先做\"}\n",
  )
  .unwrap();
  let dirs = vec![session.path().to_path_buf()];
  let segments = ["先做".to_string()];

  assert_eq!(user_texts(&dirs, &segments, || Ok(())).unwrap(), ["先做，然后后看"]);
  assert!(user_texts(&dirs, &segments, || anyhow::bail!("past the deadline")).is_err());
  assert!(user_texts(&dirs, &[], || anyhow::bail!("never read")).unwrap().is_empty());
}

/// A waiting page of the feishu item as the page writes it: its top paragraph sits before its
/// first section, and the section holds the fork. `publish` and `hold` are the option names,
/// written the same in every place they appear. `extra` goes into the section before the fork.
fn feishu_waiting_page(publish: &str, hold: &str, extra: &str) -> String {
  format!(
    "<p>请你回复「{publish}」（表示你在后台发布了含机器人能力的新版本并已获批）或「{hold}」（表示暂时不用飞书）。</p>\
    <section id=\"q1\"><h2>1. 飞书机器人发布了吗</h2>\
    <p>你 12-15 在汇总页上回复飞书应用设置已做好。我们查了：飞书接口仍然返回错误码 11205。</p>{extra}\
    <div class=\"fork\" id=\"fork-1\">\
    <p class=\"q\"><span class=\"fn\">1</span> 飞书开发者后台里，机器人能力和新版本现在发布并通过审批了吗？</p>\
    <ul>\
    <li>「{publish}」：你在后台发布的版本含机器人能力和读群消息权限并已获批。</li>\
    <li>「{hold}」：飞书入口继续关着，本项从待办撤掉。</li>\
    </ul>\
    <p class=\"rec\"><b>推荐：</b>你有空时在后台发布版本，然后回「{publish}」。只有你的账号能改开发者后台。</p>\
    <p>依据的先例：T1195（11-4：读群里全部消息，需要管理员批敏感权限 im:message.group_msg；这次后台审批要包含这项权限）。</p>\
    </div></section>"
  )
}

/// The opening check's decisions on `source`, the opening or the whole page, with `proposed` as
/// the proposal's terms: the findings, the reported terms and the candidates.
fn decide_fork_labels(source: &str, proposed: &[&str]) -> (Vec<String>, Vec<String>, Vec<String>) {
  let visible = crate::cold_read::visible_text(source).unwrap();
  let marked = crate::cold_read_coined::marked_terms(source).unwrap();
  let fork_labels = fork_labels(source).unwrap();
  let proposed: Vec<String> = proposed.iter().map(|term| term.to_string()).collect();
  let selection = select(&visible, &[], &vocabulary(), &proposed, &marked, &[], &fork_labels).unwrap();
  let findings = selection.findings.iter().map(|term| term.text.clone()).collect();
  (findings, selection.reported_texts(), selection.candidate_texts())
}

#[test]
#[ignore = "integration"]
fn a_fork_option_label_is_defined_by_its_option_line_wherever_the_waiting_page_repeats_it() {
  // The labels as first written, and renamed to words that explain themselves. Each option line
  // defines its label, and the top paragraph and the recommendation repeat it. The precedent's
  // im:message.group_msg makes im:message.group a prefix that is no term of its own. Each decision
  // comes on each of eight runs.
  for (publish, hold) in [("已发布", "先不弄"), ("后台新版本已发布", "暂时不用飞书")] {
    let page = feishu_waiting_page(publish, hold, "");
    let proposed = [publish, hold, "im:message.group"];
    let opening = first_section(&page).unwrap();
    for source in [opening, page.as_str()] {
      let first = decide_fork_labels(source, &proposed);
      assert!(first.0.is_empty(), "{publish} / {hold}: findings {:?}", first.0);
      assert!(first.1.is_empty(), "{publish} / {hold}: reported {:?}", first.1);
      assert!(!first.2.iter().any(|text| proposed.contains(&text.as_str())), "{:?}", first.2);
      for _ in 0..8 {
        assert_eq!(decide_fork_labels(source, &proposed), first);
      }
    }
  }
}

#[test]
#[ignore = "integration"]
fn a_quote_that_no_option_line_defines_stays_a_finding_on_the_waiting_page() {
  let page = feishu_waiting_page("已发布", "先不弄", "<p>另外「后台审批通道」还没开。</p>");
  let (findings, _, _) = decide_fork_labels(first_section(&page).unwrap(), &["已发布", "先不弄"]);
  assert_eq!(findings, ["后台审批通道"]);
}

#[test]
#[ignore = "integration"]
fn a_fork_label_without_a_gloss_is_defined_by_its_option_line_in_each_repeat() {
  // Each option line names its label and no gloss follows it, and the top paragraph does not name the labels. The
  // recommendation and the undo text repeat the label in quotes, and each repeat is explained by its option line.
  let page = "<p>请你在下面的问题里选一项回复。</p>\
    <section id=\"q1\"><h2>1. 飞书机器人发布了吗</h2>\
    <div class=\"fork\" id=\"fork-1\">\
    <p class=\"q\"><span class=\"fn\">1</span> 飞书开发者后台里，机器人能力现在发布并通过审批了吗？</p>\
    <ul>\
    <li>「已发布」在后台发布了含机器人能力的新版本，并已获批。</li>\
    <li>「先不弄」暂时不用飞书，本项从待办撤掉。</li>\
    </ul>\
    <p class=\"rec\"><b>推荐：</b>你有空时在后台发布版本，然后回「已发布」。</p>\
    <p>撤销：回复「已发布」，我再切回。</p>\
    </div></section>";
  for source in [first_section(page).unwrap(), page] {
    let (findings, _, _) = decide_fork_labels(source, &[]);
    assert!(findings.is_empty(), "{findings:?}");
  }
}

// A file path is an address, not a term: no part of a path is a candidate at its place. A name that also stands in
// plain text is judged there, at its first use outside every path.

/// The flip A sentence: its directory and file names sit in a path, and only `bot` stands in plain text.
const PATH_SENTENCE: &str = "我们这边已经把你本人加进飞书允许名单（只有你能召唤 bot；备份在 ~/scripts/20261215_feishu_allowed/config.yaml.bak）。";

#[test]
fn a_name_inside_a_file_path_is_no_candidate_and_the_plain_word_beside_it_is() {
  let (findings, candidates) = decided(PATH_SENTENCE, &[], &[]);
  assert!(findings.is_empty(), "{findings:?}");
  assert_eq!(candidates, ["bot"]);
}

#[test]
fn a_name_in_a_path_and_in_plain_text_is_decided_by_its_first_plain_use() {
  // The copy in the path is no use, so the plain use after it is the first use, and its gloss explains it.
  assert!(decided("~/s/feishu_x/a.bak 之后，feishu_x（飞书名单）", &[], &[]).1.is_empty());
  // An unglossed first plain use is a candidate, and a gloss after a later use does not change that.
  assert_eq!(decided("feishu_x 之后，~/s/feishu_x/a.bak（指备份）", &[], &[]).1, ["feishu_x"]);
  assert_eq!(decided("~/s/feishu_x/a.bak 之后，feishu_x 再次", &[], &[]).1, ["feishu_x"]);
}

#[test]
fn each_path_form_is_an_address_and_its_names_are_no_candidate() {
  // The five starts of a path token: `~/`, `./`, `../`, `$NAME/` and `/name/`.
  let (findings, candidates) =
    decided("见 ~/a_dir/b、./c_dir/d、../e_dir/f、$G_HOME/h_dir/i 与 /j_dir/k/l。", &[], &[]);
  assert!(findings.is_empty() && candidates.is_empty(), "{findings:?} {candidates:?}");
}

#[test]
fn ci_cd_and_slash_joined_words_are_not_paths() {
  // Neither has a path start, so each word is judged as before paths were addresses.
  assert_eq!(decided("CI/CD 流程", &[], &[]).1, ["CI", "CD"]);
  assert_eq!(decided("input/output/feishu_name 之后", &[], &[]).1, ["input", "output", "feishu_name"]);
}

#[test]
fn a_session_id_or_commit_hash_inside_a_path_is_still_a_finding() {
  let (findings, candidates) =
    decided("备份在 ~/scripts/d7645e8f-da69-5dc9-a149-f303ec84fe07/config.yaml.bak", &[], &[]);
  assert_eq!(findings, ["d7645e8f-da69-5dc9-a149-f303ec84fe07"]);
  assert!(candidates.is_empty(), "{candidates:?}");
  assert_eq!(decided("见 /srv/9f49fffd13/x", &[], &[]).0, ["9f49fffd13"]);
}

#[test]
fn a_proposed_or_marked_name_that_stands_only_in_a_path_is_neither_reported_nor_a_candidate() {
  let proposed = ["20261215_feishu_allowed".to_string()];
  let marked = ["config.yaml.bak".to_string()];
  let selection = select(PATH_SENTENCE, &[], &vocabulary(), &proposed, &marked, &[], &[]).unwrap();
  assert!(selection.reported.is_empty(), "{:?}", selection.reported_texts());
  assert_eq!(selection.candidate_texts(), ["bot"]);
}

#[test]
fn a_path_starts_at_a_boundary_with_a_path_form_and_ends_at_a_non_path_character() {
  use crate::cold_read_path::path_spans;

  // `x~/` and `y/$H/` start inside a word, so they are no path; `~/c` and `./x` start after a space or a mark.
  let text = "x~/a y/$H/b 与 ~/c（d） 和 ./x ../y /k/l";
  let spans: Vec<&str> = path_spans(text, &[]).into_iter().map(|(start, end)| &text[start..end]).collect();
  assert_eq!(spans, ["~/c", "./x", "../y", "/k/l"]);
  // `/k` with no second `/`, `$H` with no slash, and a URL's `//host/x` start no path.
  let text = "/k 与 $H 与 http://host/x";
  assert!(path_spans(text, &[]).is_empty());
  // `:`, `+` and `=` are file-name marks, so they stay in the token; `,` and `)` end it.
  let text = "在:~/a/b:c+d=e,f 与 (~/g)";
  let spans: Vec<&str> = path_spans(text, &[]).into_iter().map(|(start, end)| &text[start..end]).collect();
  assert_eq!(spans, ["~/a/b:c+d=e", "~/g"]);
}

#[test]
fn a_file_name_mark_inside_a_path_does_not_end_the_path() {
  // `feishu_name` follows a `:` and a `+` inside the path, so it is no candidate; `bot` follows a comma and is plain.
  let (findings, candidates) = decided("备份在 ~/scripts/a:feishu_name+x=y/cfg，bot 说明", &[], &[]);
  assert!(findings.is_empty(), "{findings:?}");
  assert_eq!(candidates, ["bot"]);
}

#[test]
fn a_slash_after_a_letter_joins_prose_words_and_starts_no_path() {
  use crate::cold_read_path::path_spans;

  // `/name/` after a letter is `CI/CD`-like prose: its slash joins two words, so the words stay as they are. After a
  // mark or a space the same form starts a path.
  assert!(path_spans("流程/CI/CD 与 飞书/bot/钉钉", &[]).is_empty());
  assert_eq!(path_spans("在（/srv/x/y）", &[]).len(), 1);
  assert_eq!(decided("流程/CI/CD 说明", &[], &[]).1, ["CI", "CD"]);
  assert_eq!(decided("飞书/bot/钉钉 说明", &[], &[]).1, ["bot"]);
}

/// The findings and the candidates of an HTML page's opening, decided with the page's code-element spans.
fn decided_page(html: &str) -> (Vec<String>, Vec<String>) {
  let page = crate::cold_read::visible_page(html).unwrap();
  let marked = crate::cold_read_coined::marked_terms(html).unwrap();
  let selection = select(&page.text, &page.code_spans, &vocabulary(), &[], &marked, &[], &[]).unwrap();
  let findings = selection.findings.iter().map(|term| term.text.clone()).collect();
  (findings, selection.candidate_texts())
}

#[test]
fn a_path_in_a_code_element_after_a_chinese_character_is_no_candidate() {
  // The page writes `在<code>` with no space, so the path's slash follows a letter in the visible text. The code
  // element still starts the path, so its names are no candidate.
  let (findings, candidates) = decided_page("<p>在<code>/srv/x/y</code>已经写入。</p>");
  assert!(findings.is_empty(), "{findings:?}");
  assert!(candidates.is_empty(), "{candidates:?}");
}

#[test]
fn a_path_in_a_code_element_after_an_english_word_is_no_candidate_and_the_word_stays() {
  let (findings, candidates) = decided_page("<p>bot<code>/srv/x/y</code> 说明</p>");
  assert!(findings.is_empty(), "{findings:?}");
  assert_eq!(candidates, ["bot"]);
}

#[test]
fn a_code_element_ends_its_path_so_a_plain_word_right_after_it_stays_a_candidate() {
  let (_, candidates) = decided_page("<p>见<code>~/scripts/a/b</code>bot 说明</p>");
  assert_eq!(candidates, ["bot"]);
}
