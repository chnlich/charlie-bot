//! The numbered answer format of the cold-read probes.
//!
//! A cold-read answer numbers each reading of its question: `(1)`, `1.`, `（1）` or `1、`. A numbered line starts a
//! reading, and a line without a number joins the reading before it. A one-question read is the exception: its answer
//! may leave the number off, and its unnumbered lines are the reading of that one question. A one-question answer
//! labels its question `(1)` or `（1）` only, so its `1.` and `1、` lines are list marks that stay in the reading before
//! them. Markup around a label, such as bold marks, code ticks or a block-quote mark, does not change the label. The
//! reply check, the draft check, the Now check, the optional-item check and the kind line of the ask check all read
//! their labels here, so the format has one owner.
//!
//! A reading passes its question when it says none, or when its last sentence is the verdict `PASS` alone, on a line of
//! its own or after the end of a sentence.

/// The findings of each numbered question of an answer with `question_count` questions, in question order.
///
/// Each numbered line is a reading of its question. A question may repeat its numbered line: every reading that gives a
/// finding is reported as its own finding, and readings that all say none or close with `PASS` report nothing. A none
/// reading beside a
/// finding reading for the same question conflicts, so the answer is refused. An answer that leaves a question without a
/// reading is refused too, except that a one-question answer's unnumbered lines are its reading.
pub fn parse_questions(answer: &str, question_count: usize) -> anyhow::Result<Vec<Vec<String>>> {
  findings_of(&parse_readings(answer, question_count)?, answer)
}

/// The readings of each question of an answer with `question_count` questions, in question order. Each reading holds
/// its lines joined by newlines, `none` readings included, so a caller that judges the raw lines sees every one.
/// An answer that leaves a question without a reading is refused.
pub fn parse_readings(answer: &str, question_count: usize) -> anyhow::Result<Vec<Vec<String>>> {
  let numbers: Vec<usize> = (1..=question_count).collect();
  parse_numbered_readings(answer, &numbers)
}

/// The readings of the questions numbered `numbers`, in the order `numbers` gives: `parse_readings` for a question set
/// that is a part of the numbered questions, such as a draft's questions (2) and (6). Each question is labelled by its
/// own number, and the rules of `parse_readings` apply to each.
pub fn parse_numbered_readings(
  answer: &str,
  numbers: &[usize],
) -> anyhow::Result<Vec<Vec<String>>> {
  let question_count = numbers.len();
  let mut readings: Vec<Vec<String>> = vec![Vec::new(); question_count];
  let mut active = None;
  for line in answer.lines() {
    let labelled = numbers.iter().enumerate().find_map(|(index, &number)| {
      label_rest(line, number, question_count > 1).map(|rest| (index, rest))
    });
    let plain = plain_line(line);
    let trimmed = plain.as_str();
    if let Some((index, rest)) = labelled {
      readings[index]
        .push(plain_line(rest).trim_start_matches([':', '：', '.']).trim().to_string());
      active = Some((index, readings[index].len() - 1));
    } else if let Some((index, reading)) = active
      && !trimmed.is_empty()
    {
      let text = &mut readings[index][reading];
      text.push('\n');
      text.push_str(trimmed);
    } else if question_count == 1 && !trimmed.is_empty() {
      // Here `active` is `None`: the first unnumbered line opens the reading of the only question.
      readings[0].push(trimmed.to_string());
      active = Some((0, 0));
    }
  }
  anyhow::ensure!(
    readings.iter().all(|question| !question.is_empty()),
    "cold-read answer must answer all {question_count} numbered questions; raw answer:\n{answer}"
  );
  Ok(readings)
}

/// The findings of each question, in question order, from the readings `parse_readings` gives for `answer`. A reading
/// that says none reports nothing; a none reading beside a finding of the same question conflicts and is refused.
pub fn findings_of(readings: &[Vec<String>], answer: &str) -> anyhow::Result<Vec<Vec<String>>> {
  let mut questions = Vec::with_capacity(readings.len());
  for (index, question) in readings.iter().enumerate() {
    let mut question_findings = Vec::new();
    let mut none_count = 0;
    for reading in question {
      let without_trailing = reading.trim().trim_end_matches('.').trim();
      if without_trailing.is_empty()
        || is_none_verdict(without_trailing)
        || before_pass_line(reading).is_some()
      {
        none_count += 1;
      } else {
        question_findings.push(without_trailing.to_string());
      }
    }
    anyhow::ensure!(
      none_count == 0 || question_findings.is_empty(),
      "cold-read answer conflicts on question {}: lines say both none and a finding; raw answer:\n{}",
      index + 1,
      answer
    );
    questions.push(question_findings);
  }
  Ok(questions)
}

/// The text above a reading's closing `PASS`, or `None` when the reading does not end with one. `PASS` is the reader's
/// verdict that the text passes the question, written after the reasoning that led there. It counts when the last
/// sentence is that word alone, in capitals, with or without a final full stop: nothing stands before it, a line break
/// stands directly before it, or the last visible character before it ends a sentence. A word before it in the same
/// sentence, as in `no PASS`, keeps the reading from passing. A verdict on its own line also
/// accepts the trailing spaces and periods that the original line format allowed.
pub fn before_pass_line(reading: &str) -> Option<&str> {
  let reading = reading.trim();
  let lines = reading.trim_end_matches('.').trim_end();
  let (above, last) = lines.rsplit_once('\n').unwrap_or(("", lines));
  if last == "PASS" {
    return Some(above.trim_end());
  }
  let above = reading.strip_suffix(['.', '。']).unwrap_or(reading).strip_suffix("PASS")?;
  let before = above.trim_end_matches(|c: char| c.is_whitespace() && c != '\n');
  let stands_alone =
    before.chars().next_back().is_none_or(|c| c == '\n' || SENTENCE_END.contains(&c));
  stands_alone.then(|| above.trim_end())
}

/// The text of a kind line after the number label of any question and the markup around it, as in `8. KIND: takeoff`,
/// `**(9)** KIND: takeoff`, `9) KIND: takeoff` or `` `8. KIND: takeoff` ``. A line with no such label is returned
/// trimmed. The number is not checked, since a cold read numbers its kind line by its own count. The kind line of the ask
/// check reads its label here, so the label format of a kind line has one owner.
pub fn strip_any_question_label(line: &str) -> &str {
  line
    .trim()
    .trim_start_matches(|c: char| c.is_ascii_digit() || "().、*` （）".contains(c))
    .trim_start()
}

/// The text after the label of question `number` on `line`, with the markup around the label skipped. `None` when the
/// line does not start with a label of that question. `multi_question` says whether the answer numbers more than one
/// question.
fn label_rest(line: &str, number: usize, multi_question: bool) -> Option<&str> {
  let body = line.trim_start_matches(is_label_markup);
  let rest = reading_labels(number, multi_question)
    .into_iter()
    .find_map(|label| body.strip_prefix(label.as_str()))?;
  Some(rest.trim_start_matches(is_label_markup))
}

/// Whether `c` is a space, a bold star, a code tick or a block-quote mark: the markup that may sit around a label.
fn is_label_markup(c: char) -> bool {
  c.is_whitespace() || matches!(c, '*' | '`' | '>')
}

/// The labels that open a reading of question `number`: `(1)` and `（1）`, and also `1.` and `1、` when the answer
/// numbers more than one question.
fn reading_labels(number: usize, multi_question: bool) -> Vec<String> {
  let mut labels = vec![format!("({number})"), format!("（{number}）")];
  if multi_question {
    labels.extend([format!("{number}."), format!("{number}、")]);
  }
  labels
}

/// The characters that end a sentence, which the closing `PASS` may follow on its line.
const SENTENCE_END: [char; 8] = ['.', '!', '?', ';', '。', '！', '？', '；'];

/// The characters that end a verdict clause: a line break and the clause delimiters.
const VERDICT_END: [char; 11] = ['\n', '.', '!', '?', '。', '！', '？', ';', '；', ':', '：'];

/// Whether a reading's verdict is none. The verdict is the first clause of the reading's first line, or the clause
/// after a label colon, as in `引用：无` and `Quoted phrases: None.`. Text after the verdict explains it and does not
/// change it, except that a contrast opening the reason after a comma or bracket turns it into a finding.
pub fn is_none_verdict(text: &str) -> bool {
  let clause = verdict_clause(text);
  if is_none_clause(clause) {
    return true;
  }
  text[clause.len()..]
    .strip_prefix([':', '：'])
    .is_some_and(|after| is_none_clause(verdict_clause(after.trim_start())))
}

/// The text of `text` up to its first verdict delimiter or line break.
fn verdict_clause(text: &str) -> &str {
  &text[..text.find(VERDICT_END).unwrap_or(text.len())]
}

/// The words that give a none verdict: the English `none` and `no`, and the Chinese words for none and for no problem.
const NONE_WORDS: [&str; 6] = ["none", "no", "无", "没有", "无问题", "没有问题"];

/// The words that open a contrast after a none word: a reason that begins with one says a finding follows, as in
/// `无，但结尾缺少决策代价。` and `None, but the third term is unexplained.`
const CONTRAST_OPENERS: [&str; 6] = ["但", "不过", "然而", "可是", "只是", "除了"];
const ENGLISH_CONTRAST_OPENERS: [&str; 5] = ["but", "however", "except", "though", "although"];

/// Whether a clause is a none verdict: a none word alone, or a none word followed by a reason that opens no contrast.
/// A reason follows a separator (see `none_word_reads`), so `无，每句都是同事的口吻`, `none — every term is glossed` and
/// `None, every term is glossed` read as none, and `无（每句都是同事的口吻）` as well.
fn is_none_clause(clause: &str) -> bool {
  let clause = clause.trim();
  NONE_WORDS.iter().any(|word| none_word_reads(clause, word))
}

/// Whether `clause` opens with `word` as a whole word and that word is a none verdict. The word ends the clause, or a
/// gap of whitespace and marks follows it and the reason after the gap opens no contrast. The English words need a mark
/// in the gap, or a reason that opens with `because`: a bare space after `None` or `No` may open a finding, as in `No
/// term is glossed`. English `no` takes no ASCII comma either, so `No, the cost of option B is not stated` stays a
/// finding while `None, every term is glossed` is a verdict.
fn none_word_reads(clause: &str, word: &str) -> bool {
  let Some(head) = clause.get(..word.len()) else { return false };
  if !head.eq_ignore_ascii_case(word) {
    return false;
  }
  let rest = &clause[word.len()..];
  if rest.is_empty() {
    return true;
  }
  if rest.starts_with(char::is_alphanumeric) {
    return false;
  }
  let (gap, reason) = rest.split_at(rest.find(char::is_alphanumeric).unwrap_or(rest.len()));
  let reason = reason.trim_start();
  if word.is_ascii() {
    let marked = gap.chars().any(|c| !c.is_whitespace());
    if !(marked || starts_with_word(reason, "because")) {
      return false;
    }
    if word.eq_ignore_ascii_case("no") && gap.contains(',') {
      return false;
    }
  }
  !opens_contrast(reason)
}

/// Whether a reason opens with a contrast word, Chinese or English.
fn opens_contrast(reason: &str) -> bool {
  CONTRAST_OPENERS.iter().any(|opener| reason.starts_with(opener))
    || ENGLISH_CONTRAST_OPENERS.iter().any(|opener| starts_with_word(reason, opener))
}

/// Whether `text` begins with `word` in any letter case, and the word ends there.
fn starts_with_word(text: &str, word: &str) -> bool {
  let Some(head) = text.get(..word.len()) else { return false };
  head.eq_ignore_ascii_case(word) && !text[word.len()..].starts_with(char::is_alphanumeric)
}

/// The line with its bold stars, code ticks and block-quote mark removed, so that each label reads as plain text.
fn plain_line(line: &str) -> String {
  line.replace(['*', '`'], "").trim().trim_start_matches('>').trim().to_string()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::cold_read::NOW_QUESTION_COUNT;

  /// The question count of the multi-question answers below.
  const QUESTION_COUNT: usize = 12;

  /// The findings of every question of `answer`, in question order.
  fn findings(answer: &str, question_count: usize) -> anyhow::Result<Vec<String>> {
    parse_questions(answer, question_count).map(|questions| questions.concat())
  }

  #[test]
  fn an_answer_that_closes_with_pass_reports_nothing_and_a_finding_beside_a_passing_remark_stays() {
    let passing =
      "(1) The status line cites its page, so none.\n**PASS**\n(2) 这是撤回计划，可以通过。\nPASS.";
    assert!(findings(passing, 2).unwrap().is_empty());
    let real = "(1) 「线」 is a rule term; the other words pass.\n(2) none";
    assert_eq!(findings(real, 2).unwrap(), ["「线」 is a rule term; the other words pass"]);
  }

  #[test]
  fn pass_counts_only_as_a_last_sentence_of_its_own() {
    for (reading, above) in [
      ("PASS", ""),
      ("Reason\nPASS...", "Reason"),
      ("Each sentence is agent-side work\nPASS", "Each sentence is agent-side work"),
      ("Each sentence is agent-side work. PASS", "Each sentence is agent-side work."),
      ("每句都是本线的工作。PASS。", "每句都是本线的工作。"),
    ] {
      assert_eq!(before_pass_line(reading), Some(above), "{reading}");
      assert!(findings(reading, 1).unwrap().is_empty(), "{reading}");
    }
    for reading in [
      "The user only asked for a draft, so I write no PASS",
      "The answer is not PASS.",
      "Verdict: PASS",
      "Reason. PASS...",
      "Reason. PASS .",
      "这句不能 PASS",
      "The PASS mark stands bare.",
      "\"Reply HEADTEST PASS or HEADTEST FAIL.\"",
      "The check prints BYPASS",
      "Each sentence is agent-side work. pass",
      "The card says \"PASS\"",
    ] {
      assert_eq!(before_pass_line(reading), None, "{reading}");
      assert_eq!(findings(reading, 1).unwrap().len(), 1, "{reading}");
    }
  }

  #[test]
  fn findings_parser_extracts_findings_and_ignores_none_answers() {
    let clean = "(1) none\n(2) none\n(3) none\n(4) none\n(5) none\n(6) none\n(7) none\n(8) none\n(9) none\n(10) none\n(11) none\n(12) none";
    assert!(findings(clean, QUESTION_COUNT).unwrap().is_empty());

    let with_findings = "(1) 0a1c1ef stands without a name.\n(2) 「读回」is a rule-defined agent term.\n\
                         (3) none\n(4) none\n(5) none\n(6) none\n(7) none\n(8) none\n(9) none\n(10) none\n(11) none\n(12) none";
    assert_eq!(
      findings(with_findings, QUESTION_COUNT).unwrap(),
      vec!["0a1c1ef stands without a name", "「读回」is a rule-defined agent term"]
    );

    let current_state = "(1) none\n(2) none\n(3) none\n(4) The queue is empty now.\n(5) none\n(6) none\n(7) none\n(8) none\n(9) none\n(10) none\n(11) none\n(12) none";
    assert_eq!(findings(current_state, QUESTION_COUNT).unwrap(), vec!["The queue is empty now"]);
  }

  #[test]
  fn findings_parser_takes_a_missing_decision_fact_as_the_third_finding() {
    let answer = "(1) none\n(2) none\n\
                  (3) The cost of option B is not stated; the deadline is missing.\n(4) none\n(5) none\n(6) none\n(7) none\n(8) none\n(9) none\n(10) none\n(11) none\n(12) none";

    assert_eq!(
      findings(answer, QUESTION_COUNT).unwrap(),
      vec!["The cost of option B is not stated; the deadline is missing"]
    );
  }

  #[test]
  fn findings_parser_takes_an_implementation_detail_as_the_fifth_finding() {
    let answer = "(1) none\n(2) none\n(3) none\n(4) none\n\
                  (5) /etc/example/app.yaml and ~/.example/rc are raw file paths.\n(6) none\n(7) none\n(8) none\n(9) none\n(10) none\n(11) none\n(12) none";

    assert_eq!(
      findings(answer, QUESTION_COUNT).unwrap(),
      vec!["/etc/example/app.yaml and ~/.example/rc are raw file paths"]
    );
  }

  #[test]
  fn findings_parser_takes_a_rule_wording_sentence_as_the_sixth_finding() {
    let answer = concat!(
      "(1) CODES: none\n(2) none\n(3) none\n(4) none\n(5) none\n",
      "(6) 你之前的「提前批准」照旧有效，不需要你再点；要收回，回复“不是 e2e”。\n",
      "(7) none\n(8) none\n(9) none\n(10) none\n(11) none\n(12) none",
    );

    assert_eq!(
      findings(answer, QUESTION_COUNT).unwrap(),
      vec!["你之前的「提前批准」照旧有效，不需要你再点；要收回，回复“不是 e2e”。"]
    );
  }

  #[test]
  fn none_verdict_stops_at_semicolon_and_colon_delimiters() {
    let clean = [
      "无；文中的会话编号旁附有可读名称。",
      "没有；全部术语均已解释。",
      "无：未发现裸标识符。",
      "None; all identifiers have readable names.",
      "None: no missing decision facts.",
    ];
    for verdict in clean {
      assert!(is_none_verdict(verdict), "{verdict}");
    }

    let findings_text = [
      "文中未出现规则定义的代理工作术语，但结尾的「第二个测试槽」属于未作解释的陌生术语。",
      "No, the cost of option B is not stated.",
      "无，但结尾缺少决策代价。",
    ];
    for finding in findings_text {
      assert!(!is_none_verdict(finding), "{finding}");
    }
  }

  #[test]
  fn none_verdict_takes_a_full_width_comma_or_stop_before_a_reason_unless_a_contrast_opens_it() {
    let clean = [
      "无，每句都是同事的口吻。",
      "没有．全部句子都是日常说法",
      "引用：无，已核对。",
      "无（每句都是同事的口吻）",
      "none（每句都是同事的口吻）",
    ];
    for verdict in clean {
      assert!(is_none_verdict(verdict), "{verdict}");
    }

    let findings_text = [
      "无，但结尾缺少决策代价。",
      "没有，不过第三句是直译的规则用语。",
      "无，只是第二句有命令。",
      "无（但第三句是直译的规则用语）",
    ];
    for finding in findings_text {
      assert!(!is_none_verdict(finding), "{finding}");
    }
  }

  #[test]
  fn a_none_verdict_takes_a_trailing_reason_after_a_mark_a_dash_or_a_space() {
    let clean = [
      "none — every term is glossed",
      "none - every term is glossed",
      "none, every term is glossed",
      "NONE, every term is glossed",
      "none because every term is glossed",
      "none（every term is glossed）",
      "none。Every term is glossed.",
      "none; every term is glossed",
      "无 — 每个术语都已解释",
      "无 每个术语都已解释",
      "无、每个术语都已解释",
      "无\u{3000}每个术语都已解释",
      "没有问题。",
      "无问题，每个术语都已解释",
    ];
    for verdict in clean {
      assert!(is_none_verdict(verdict), "{verdict}");
    }
  }

  #[test]
  fn a_reading_that_opens_with_a_none_word_but_states_a_finding_stays_a_finding() {
    let findings_text = [
      "No, the cost of option B is not stated.",
      "No term is glossed here.",
      "None of the terms is glossed.",
      "None, but the third term is unexplained.",
      "无 — 但第三句是直译的规则用语",
      "无法判断第二句。",
      "没有问题的地方仍需解释",
      "nonexistent label stands bare",
    ];
    for finding in findings_text {
      assert!(!is_none_verdict(finding), "{finding}");
    }
  }

  #[test]
  fn a_now_answer_with_a_none_reason_in_each_language_and_mark_counts_no_finding() {
    let english = "(1) none — the Now text names no user action.\n(2) none.\n(3) none, the child is not named.\n(4) None. \
                   Each sentence reads as agent-side work.";
    assert!(findings(english, NOW_QUESTION_COUNT).unwrap().is_empty());

    let chinese =
      "（1）无，Now 没有让用户去做的事。\n（2）无。\n（3）没有（每句都是本线的工作）\n（4）无。";
    assert!(findings(chinese, NOW_QUESTION_COUNT).unwrap().is_empty());

    let mixed = "(1) none\u{3000}— the status names no user action.\n(2) 无；none.\n(3) none.\n(4) none, 无。";
    assert!(findings(mixed, NOW_QUESTION_COUNT).unwrap().is_empty());
  }

  #[test]
  fn findings_parser_takes_an_english_rule_wording_sentence_as_the_sixth_finding() {
    let clean = concat!(
      "(1) CODES: none\n(2) none\n(3) none\n(4) none\n(5) none\n",
      "(6) none. Every sentence reads as a colleague's speech.\n(7) none\n(8) none\n(9) none\n(10) none\n(11) none\n(12) none",
    );
    assert!(findings(clean, QUESTION_COUNT).unwrap().is_empty());

    let answer = concat!(
      "(1) CODES: none\n(2) none\n(3) none\n(4) none\n(5) none\n",
      "(6) \"To withdraw, reply 'not e2e'.\" tells the user to send a fixed phrase.\n(7) none\n(8) none\n(9) none\n(10) none\n(11) none\n(12) none",
    );
    let found = findings(answer, QUESTION_COUNT).unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("To withdraw, reply 'not e2e'"), "{found:?}");
  }

  #[test]
  fn findings_parser_accepts_chinese_answer_labels() {
    let answers = [
      "（1）none\n（2）none\n（3）none\n（4）none\n（5）none\n（6）none\n（7）none\n（8）none\n（9）none\n（10）none\n（11）none",
      "（1）：none\n（2）：none\n（3）：none\n（4）：none\n（5）：none\n（6）：无，每句都是同事的口吻。\n（7）：none\n（8）：none\n（9）：none\n（10）：none\n（11）：none",
      "1、none\n2、none\n3、none\n4、none\n5、none\n6、none\n7、none\n8、none\n9、none\n10、none\n11、none",
    ];
    // Each literal above holds questions 1 to 11 in its label style; question 12 is appended here in ASCII.
    for answer in answers {
      let answer = format!("{answer}\n(12) none");
      assert!(findings(&answer, QUESTION_COUNT).unwrap().is_empty(), "{answer}");
    }
  }

  #[test]
  fn findings_parser_ignores_explanations_after_chinese_none_verdicts() {
    let clean_answers = [
      "None. There are no bare identifiers.",
      "No. There are no unfamiliar terms.",
      "无。这条回复里没有 commit、session id ... 不构成裸标识符。",
      "没有。会话标识 dcbc00f8 已与可读名称「主动工作」并列并带链接，其余未出现裸标识符。",
    ];

    for answer in clean_answers {
      let response = format!(
        "(1) {answer}\n(2) none\n(3) none\n(4) none\n(5) none\n(6) none\n(7) none\n(8) none\n(9) none\n(10) none\n(11) none\n(12) none"
      );
      assert!(findings(&response, QUESTION_COUNT).unwrap().is_empty(), "{response}");
    }
  }

  #[test]
  fn findings_parser_reads_a_none_verdict_and_a_label_behind_bold_marks() {
    let none_answers = [
      "**引用：** 无",
      "**(1) 无。** 请求文本里没有。",
      "**Quoted phrases:** None.",
      "**(1)** none",
      "引用：\nnone",
    ];
    for answer in none_answers {
      assert!(parse_questions(answer, 1).unwrap()[0].is_empty(), "{answer}");
    }
    assert_eq!(
      parse_questions(
        "**(1)** \"Please approve the change.\"\n**(2)** none.\n**(3)** none.\n**(4)** none.",
        NOW_QUESTION_COUNT
      )
      .unwrap(),
      vec![
        vec!["\"Please approve the change.\"".to_string()],
        Vec::<String>::new(),
        Vec::<String>::new(),
        Vec::<String>::new(),
      ]
    );
  }

  #[test]
  fn findings_parser_keeps_a_finding_when_a_later_sentence_says_none() {
    let answer = r#"(1) 有三个：一是 "session" stands bare. None.
(2) none
(3) none
(4) none
(5) none
(6) none
(7) none
(8) none
(9) none
(10) none
(11) none
(12) none"#;

    assert_eq!(
      findings(answer, QUESTION_COUNT).unwrap(),
      [r#"有三个：一是 "session" stands bare. None"#]
    );
  }

  #[test]
  fn findings_parser_rejects_an_incomplete_answer() {
    assert!(findings("(1) none", QUESTION_COUNT).is_err());
    assert!(findings("(1) none\n(2) none", QUESTION_COUNT).is_err());
    assert!(findings("(1) none\n(2) none\n(3) none", QUESTION_COUNT).is_err());
    assert!(findings("(1) none\n(2) none\n(3) none\n(4) none", QUESTION_COUNT).is_err());
    assert!(findings("(1) none\n(2) none\n(3) none\n(4) none\n(5) none", QUESTION_COUNT).is_err());
    assert!(
      findings("(1) none\n(2) none\n(3) none\n(4) none\n(5) none\n(6) none", QUESTION_COUNT)
        .is_err()
    );
    assert!(findings("No findings.", QUESTION_COUNT).is_err());
  }

  #[test]
  fn findings_parser_reads_the_seventh_reply_question() {
    let answer = "(1) none\n(2) none\n(3) none\n(4) none\n(5) none\n(6) none\n(7) The clearance covers this page only.\n(8) none\n(9) none\n(10) none\n(11) none\n(12) none";

    assert_eq!(
      findings(answer, QUESTION_COUNT).unwrap(),
      vec!["The clearance covers this page only"]
    );
  }

  #[test]
  fn findings_parser_reads_the_undo_question_as_the_twelfth_reading() {
    let eleven_none = "(1) none\n(2) none\n(3) none\n(4) none\n(5) none\n(6) none\n(7) none\n(8) none\n(9) none\n(10) none\n(11) none";
    let flagged = format!("{eleven_none}\n(12) To undo it, delete the rejected line.");
    assert_eq!(
      findings(&flagged, QUESTION_COUNT).unwrap(),
      vec!["To undo it, delete the rejected line"]
    );
    let clean = format!("{eleven_none}\n(12) none");
    assert!(findings(&clean, QUESTION_COUNT).unwrap().is_empty());
  }

  #[test]
  fn findings_parser_refuses_an_unnumbered_answer_to_a_multi_question_read() {
    assert!(findings("None.", NOW_QUESTION_COUNT).is_err());
    assert!(findings("None.\n(2) none.", NOW_QUESTION_COUNT).is_err());
    assert!(findings("None.", QUESTION_COUNT).is_err());
  }

  #[test]
  fn one_question_answer_takes_its_unnumbered_lines_as_the_reading() {
    assert_eq!(
      parse_questions("None. Nothing here is optional.", 1).unwrap(),
      vec![Vec::<String>::new()]
    );
    assert_eq!(
      parse_questions("None.\nThe text says nothing about options.", 1).unwrap(),
      vec![Vec::<String>::new()]
    );
    assert_eq!(
      parse_questions("The review is optional.", 1).unwrap(),
      vec![vec!["The review is optional".to_string()]]
    );
    assert_eq!(parse_questions("(1) none", 1).unwrap(), vec![Vec::<String>::new()]);
    assert_eq!(
      parse_questions("None.\n1. The text says nothing.\n2. Nothing is optional.", 1).unwrap(),
      vec![Vec::<String>::new()]
    );
    assert!(parse_questions("None.\n(1) The review is optional.", 1).is_err());
  }

  #[test]
  fn findings_parser_reports_an_unlabelled_answer() {
    let answer = "无。这条回复里没有 commit、session id ... 不构成裸标识符。";
    let error = findings(answer, QUESTION_COUNT).unwrap_err().to_string();

    assert!(error.contains(answer), "{error}");
  }

  #[test]
  fn now_answer_keeps_the_findings_question_and_the_claim_question_apart() {
    let answer = "(1) \"Please approve the change.\"\n(2) none.\n(3) \"The worker reports back here.\"\n(4) none.";
    assert_eq!(
      parse_questions(answer, NOW_QUESTION_COUNT).unwrap(),
      vec![
        vec!["\"Please approve the change.\"".to_string()],
        Vec::new(),
        vec!["\"The worker reports back here.\"".to_string()],
        Vec::new(),
      ]
    );
    assert_eq!(
      parse_questions("(1) none.\n(2) none.\n(3) none.\n(4) none.", NOW_QUESTION_COUNT).unwrap(),
      vec![Vec::<String>::new(), Vec::new(), Vec::new(), Vec::new()]
    );
  }

  #[test]
  fn now_answer_takes_a_rule_wording_sentence_as_the_fourth_question() {
    let answer = "(1) none.\n(2) none.\n(3) none.\n(4) \"You approved in advance; to withdraw, reply 'not e2e'.\"";
    assert_eq!(
      parse_questions(answer, NOW_QUESTION_COUNT).unwrap(),
      vec![
        Vec::<String>::new(),
        Vec::new(),
        Vec::new(),
        vec!["\"You approved in advance; to withdraw, reply 'not e2e'.\"".to_string()],
      ]
    );
    assert!(parse_questions("(1) none.\n(2) none.\n(3) none.", NOW_QUESTION_COUNT).is_err());
  }

  #[test]
  fn now_answer_refuses_an_answer_that_leaves_a_question_unread() {
    assert!(parse_questions("(1) none.", NOW_QUESTION_COUNT).is_err());
    assert!(parse_questions("The status is clear.", NOW_QUESTION_COUNT).is_err());
  }

  #[test]
  fn now_answer_reports_each_line_of_a_repeated_question() {
    let first_reply = concat!(
      r#"(1) "0f0f0f0f 等你定备份时间与联系王小明" asks the user to decide the backup time and contact 王小明."#,
      "\n",
      r#"(1) "lab-k8s 的新版安装和指标同步等上手试跑结束后我发 resume" waits on the user's hands-on "#,
      r#"trial run to finish before the agent sends resume."#,
      "\n(2) none.\n(3) none.\n(4) none.",
    );
    assert_eq!(
      parse_questions(first_reply, NOW_QUESTION_COUNT).unwrap()[0],
      [
        "\"0f0f0f0f 等你定备份时间与联系王小明\" asks the user to decide the backup time and contact 王小明",
        concat!(
          "\"lab-k8s 的新版安装和指标同步等上手试跑结束后我发 resume\" waits on the user's hands-on ",
          "trial run to finish before the agent sends resume",
        ),
      ]
    );

    let second_reply = concat!(
      r#"(1) "迁移方案待审" (the migration plan is pending review; "#,
      r#"the Now text doesn't name the reviewer, "#,
      r#"but the approvals it lists suggest the user)"#,
      "\n",
      r#"(1) "导出方案 v2 已备（新增权限取舍）" (the permission trade-off in the export plan "#,
      r#"may need the user's choice)."#,
      "\n(2) none.\n(3) none.\n(4) none.",
    );
    assert_eq!(
      parse_questions(second_reply, NOW_QUESTION_COUNT).unwrap()[0],
      [
        concat!(
          "\"迁移方案待审\" (the migration plan is pending review; ",
          "the Now text doesn't name the reviewer, ",
          "but the approvals it lists suggest the user)",
        ),
        "\"导出方案 v2 已备（新增权限取舍）\" (the permission trade-off in the export plan may need the user's choice)",
      ]
    );
  }

  #[test]
  fn now_answer_refuses_a_repeated_question_whose_lines_conflict() {
    for answer in [
      "(1) none\n(1) \"Please approve the change.\"",
      "(1) \"Please approve the change.\"\n(1) none",
    ] {
      let response = format!("{answer}\n(2) none.\n(3) none.\n(4) none.");
      let error = parse_questions(&response, NOW_QUESTION_COUNT).unwrap_err().to_string();
      assert!(error.contains("conflicts on question 1"), "{error}");
      assert!(error.contains(&response), "{error}");
    }
    let claim = "(2) none\n(2) \"The worker reports back here.\"";
    let response = format!("(1) none.\n{claim}\n(3) none.\n(4) none.");
    let error = parse_questions(&response, NOW_QUESTION_COUNT).unwrap_err().to_string();
    assert!(error.contains("conflicts on question 2"), "{error}");
    assert!(
      parse_questions("(1) none\n(1) none\n(2) none\n(3) none\n(4) none", NOW_QUESTION_COUNT)
        .unwrap()[0]
        .is_empty()
    );
  }

  #[test]
  fn strip_any_question_label_reads_the_kind_line_under_any_number_label_form() {
    let forms = [
      "9. KIND: takeoff",
      "(9) KIND: takeoff",
      "（9）KIND: takeoff",
      "9、KIND: takeoff",
      "9) KIND: takeoff",
      "**(9)** KIND: takeoff",
      "8. `KIND: takeoff`",
    ];
    for line in forms {
      assert!(strip_any_question_label(line).starts_with("KIND: takeoff"), "{line:?}");
    }
    assert_eq!(strip_any_question_label("KIND: takeoff"), "KIND: takeoff", "a line with no label");
  }
}
