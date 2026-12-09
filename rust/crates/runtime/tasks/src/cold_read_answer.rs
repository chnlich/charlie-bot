//! The numbered answer format of the cold-read probes.
//!
//! A cold-read answer numbers each reading of its question: `(1)`, `1.`, `（1）` or `1、`. A numbered line starts a
//! reading, and a line without a number joins the reading before it. A one-question read is the exception: its answer
//! may leave the number off, and its unnumbered lines are the reading of that one question. The reply check, the Now
//! check, the optional-item check and the kind line of the ask check all read their labels here, so the format has one
//! owner.

/// The findings of each numbered question of an answer with `question_count` questions, in question order.
///
/// Each numbered line is a reading of its question. A question may repeat its numbered line: every reading that gives a
/// finding is reported as its own finding, and readings that all say none report nothing. A none reading beside a
/// finding reading for the same question conflicts, so the answer is refused. An answer that leaves a question without
/// a reading is refused too, except that a one-question answer's unnumbered lines are its reading.
pub fn parse_questions(answer: &str, question_count: usize) -> anyhow::Result<Vec<Vec<String>>> {
  let mut readings: Vec<Vec<String>> = vec![Vec::new(); question_count];
  let mut active = None;
  for line in answer.lines() {
    let trimmed = line.trim();
    let labelled = (0..question_count).find_map(|index| {
      number_labels(index + 1)
        .into_iter()
        .find_map(|label| trimmed.strip_prefix(label.as_str()).map(|rest| (index, rest)))
    });
    if let Some((index, rest)) = labelled {
      readings[index].push(rest.trim().trim_start_matches([':', '：', '.']).trim().to_string());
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

  let mut questions = Vec::with_capacity(question_count);
  let numbered_readings = readings.into_iter().enumerate();
  for (index, question) in numbered_readings {
    let mut question_findings = Vec::new();
    let mut none_count = 0;
    for reading in question {
      let without_trailing = reading.trim().trim_end_matches('.').trim();
      if without_trailing.is_empty() || is_none_verdict(without_trailing) {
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

/// The text after the number label of question `number` on `line`, for a line whose label may sit inside bold marks,
/// as in `**(9)** KIND: takeoff`. `None` when the line does not start with that label. Only the kind line of the ask
/// check reads it; `parse_questions` reads its labels without bold marks.
pub fn strip_question_label(line: &str, number: usize) -> Option<&str> {
  let unbolded = line.trim().trim_start_matches("**");
  let rest = number_labels(number).into_iter().find_map(|label| unbolded.strip_prefix(label.as_str()))?;
  Some(rest.trim_start_matches("**").trim_start())
}

/// The four labels of question `number`: `(1)`, `1.`, `（1）` and `1、`.
fn number_labels(number: usize) -> [String; 4] {
  [format!("({number})"), format!("{number}."), format!("（{number}）"), format!("{number}、")]
}

/// The terms of a term-list answer: one term per line, or a lone `none` line when no term is listed. Each line is one
/// term, so a term's continuation line would be a term of its own. A `none` line beside a term conflicts and refuses
/// the answer, and so does an answer with no line.
pub fn parse_term_list(answer: &str) -> anyhow::Result<Vec<String>> {
  let lines: Vec<&str> = answer.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
  anyhow::ensure!(!lines.is_empty(), "term-list answer is empty");
  let none_count = lines.iter().filter(|line| line.trim_end_matches('.').eq_ignore_ascii_case("none")).count();
  if none_count == lines.len() {
    return Ok(Vec::new());
  }
  anyhow::ensure!(none_count == 0, "term-list answer conflicts: a none line beside terms; raw answer:\n{answer}");
  let mut terms = Vec::with_capacity(lines.len());
  for line in lines {
    let term = line.trim_start_matches(['-', '•', '*']).trim();
    anyhow::ensure!(!term.is_empty(), "term-list answer has a bullet with no term; raw answer:\n{answer}");
    terms.push(term.to_string());
  }
  Ok(terms)
}

fn is_none_verdict(text: &str) -> bool {
  let end = text.find(['.', '!', '?', '。', '！', '？', ';', '；', ':', '：']).unwrap_or(text.len());
  let verdict = text[..end].trim();
  let lower = verdict.to_ascii_lowercase();
  lower == "none" || lower == "no" || verdict == "无" || verdict == "没有"
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::cold_read::{NOW_QUESTION_COUNT, REPLY_QUESTION_COUNT};

  /// The findings of every question of `answer`, in question order.
  fn findings(answer: &str, question_count: usize) -> anyhow::Result<Vec<String>> {
    parse_questions(answer, question_count).map(|questions| questions.concat())
  }

  #[test]
  fn findings_parser_extracts_findings_and_ignores_none_answers() {
    let clean = "(1) none\n(2) none\n(3) none";
    assert!(findings(clean, REPLY_QUESTION_COUNT).unwrap().is_empty());

    let with_findings = "(1) 0a1c1ef stands without a name.\n(2) 「读回」is a rule-defined agent term.\n(3) none";
    assert_eq!(
      findings(with_findings, REPLY_QUESTION_COUNT).unwrap(),
      vec!["0a1c1ef stands without a name", "「读回」is a rule-defined agent term"]
    );
  }

  #[test]
  fn findings_parser_takes_a_missing_decision_fact_as_the_third_finding() {
    let answer = "(1) none\n(2) none\n(3) The cost of option B is not stated; the deadline is missing.";

    assert_eq!(
      findings(answer, REPLY_QUESTION_COUNT).unwrap(),
      vec!["The cost of option B is not stated; the deadline is missing"]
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
  fn findings_parser_accepts_chinese_answer_labels() {
    let answers =
      ["（1）none\n（2）none\n（3）none", "（1）：none\n（2）：none\n（3）：none", "1、none\n2、none\n3、none"];
    for answer in answers {
      assert!(findings(answer, REPLY_QUESTION_COUNT).unwrap().is_empty(), "{answer}");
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
      let response = format!("(1) {answer}\n(2) none\n(3) none");
      assert!(findings(&response, REPLY_QUESTION_COUNT).unwrap().is_empty(), "{response}");
    }
  }

  #[test]
  fn findings_parser_keeps_a_finding_when_a_later_sentence_says_none() {
    let answer = r#"(1) 有三个：一是 "session" stands bare. None.
(2) none
(3) none"#;

    assert_eq!(findings(answer, REPLY_QUESTION_COUNT).unwrap(), [r#"有三个：一是 "session" stands bare. None"#]);
  }

  #[test]
  fn findings_parser_rejects_an_incomplete_answer() {
    assert!(findings("(1) none", REPLY_QUESTION_COUNT).is_err());
    assert!(findings("(1) none\n(2) none", REPLY_QUESTION_COUNT).is_err());
    assert!(findings("No findings.", REPLY_QUESTION_COUNT).is_err());
  }

  #[test]
  fn findings_parser_refuses_an_unnumbered_answer_to_a_multi_question_read() {
    assert!(findings("None.", NOW_QUESTION_COUNT).is_err());
    assert!(findings("None.\n(2) none.", NOW_QUESTION_COUNT).is_err());
    assert!(findings("None.", REPLY_QUESTION_COUNT).is_err());
  }

  #[test]
  fn one_question_answer_takes_its_unnumbered_lines_as_the_reading() {
    assert_eq!(parse_questions("None. Nothing here is optional.", 1).unwrap(), vec![Vec::<String>::new()]);
    assert_eq!(parse_questions("None.\nThe text says nothing about options.", 1).unwrap(), vec![Vec::<String>::new()]);
    assert_eq!(
      parse_questions("The review is optional.", 1).unwrap(),
      vec![vec!["The review is optional".to_string()]]
    );
    assert_eq!(parse_questions("(1) none", 1).unwrap(), vec![Vec::<String>::new()]);
    assert!(parse_questions("None.\n(1) The review is optional.", 1).is_err());
  }

  #[test]
  fn findings_parser_reports_an_unlabelled_answer() {
    let answer = "无。这条回复里没有 commit、session id ... 不构成裸标识符。";
    let error = findings(answer, REPLY_QUESTION_COUNT).unwrap_err().to_string();

    assert!(error.contains(answer), "{error}");
  }

  #[test]
  fn now_answer_keeps_the_findings_question_and_the_claim_question_apart() {
    let answer = "(1) \"Please approve the change.\"\n(2) \"The worker reports back here.\"";
    assert_eq!(
      parse_questions(answer, NOW_QUESTION_COUNT).unwrap(),
      vec![vec!["\"Please approve the change.\"".to_string()], vec!["\"The worker reports back here.\"".to_string()]]
    );
    assert_eq!(
      parse_questions("(1) none.\n(2) none.", NOW_QUESTION_COUNT).unwrap(),
      vec![Vec::<String>::new(), Vec::new()]
    );
  }

  #[test]
  fn now_answer_refuses_an_answer_that_leaves_a_question_unread() {
    assert!(parse_questions("(1) none.", NOW_QUESTION_COUNT).is_err());
    assert!(parse_questions("The status is clear.", NOW_QUESTION_COUNT).is_err());
  }

  #[test]
  fn now_answer_reports_each_line_of_a_repeated_question() {
    let n346 = concat!(
      r#"(1) "d4fa7106 等你定固定 IP 与联系刘旭" asks the user to decide the fixed IP and contact 刘旭."#,
      "\n",
      r#"(1) "fpt-k8s 的新版安装和 PodMonitor 同步等上手试跑结束后我发 resume" waits on the user's hands-on "#,
      r#"trial run to finish before the agent sends resume."#,
      "\n(2) none.",
    );
    assert_eq!(
      parse_questions(n346, NOW_QUESTION_COUNT).unwrap()[0],
      [
        "\"d4fa7106 等你定固定 IP 与联系刘旭\" asks the user to decide the fixed IP and contact 刘旭",
        concat!(
          "\"fpt-k8s 的新版安装和 PodMonitor 同步等上手试跑结束后我发 resume\" waits on the user's hands-on ",
          "trial run to finish before the agent sends resume",
        ),
      ]
    );

    let l0276 = concat!(
      r#"(1) "训练线计划待审" (the training-line plan is pending review; "#,
      r#"the Now text doesn't name the reviewer, "#,
      r#"but the approvals it lists suggest the user)"#,
      "\n",
      r#"(1) "接口计划 v3 已备（新增 sudo 取舍）" (the sudo trade-off in the interface plan "#,
      r#"may need the user's choice)."#,
      "\n(2) none.",
    );
    assert_eq!(
      parse_questions(l0276, NOW_QUESTION_COUNT).unwrap()[0],
      [
        concat!(
          "\"训练线计划待审\" (the training-line plan is pending review; ",
          "the Now text doesn't name the reviewer, ",
          "but the approvals it lists suggest the user)",
        ),
        "\"接口计划 v3 已备（新增 sudo 取舍）\" (the sudo trade-off in the interface plan may need the user's choice)",
      ]
    );
  }

  #[test]
  fn now_answer_refuses_a_repeated_question_whose_lines_conflict() {
    for answer in ["(1) none\n(1) \"Please approve the change.\"", "(1) \"Please approve the change.\"\n(1) none"] {
      let response = format!("{answer}\n(2) none.");
      let error = parse_questions(&response, NOW_QUESTION_COUNT).unwrap_err().to_string();
      assert!(error.contains("conflicts on question 1"), "{error}");
      assert!(error.contains(&response), "{error}");
    }
    let claim = "(2) none\n(2) \"The worker reports back here.\"";
    let response = format!("(1) none.\n{claim}");
    let error = parse_questions(&response, NOW_QUESTION_COUNT).unwrap_err().to_string();
    assert!(error.contains("conflicts on question 2"), "{error}");
    assert!(parse_questions("(1) none\n(1) none\n(2) none", NOW_QUESTION_COUNT).unwrap()[0].is_empty());
  }

  #[test]
  fn strip_question_label_reads_each_label_form_with_or_without_bold_marks() {
    let forms =
      ["9. KIND: takeoff", "(9) KIND: takeoff", "（9）KIND: takeoff", "9、KIND: takeoff", "**(9)** KIND: takeoff"];
    for line in forms {
      assert_eq!(strip_question_label(line, 9), Some("KIND: takeoff"), "{line:?}");
    }
    assert_eq!(strip_question_label("KIND: takeoff", 9), None, "a line with no label");
    assert_eq!(strip_question_label("8. KIND: takeoff", 9), None, "a label of another question");
  }
}
