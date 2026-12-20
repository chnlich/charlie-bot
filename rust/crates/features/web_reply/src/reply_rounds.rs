//! The cold-read rounds of a web reply.
//!
//! The first read holds a reply on any finding. A first read with a finding leads to a second read,
//! which also holds on any finding. If both reads find something, the next submission posts with
//! their findings recorded. A read with no findings posts immediately. Every submission that a wording
//! hold refuses is recorded too, with its findings and no read, so each submission counts once. A
//! boundary refusal (a dead link, a taste page that fails its delivery gate) records nothing.

use std::sync::Arc;

use charliebot_core::event_types::{
  COLD_READ_CHECK, RUN_ID, WEB_ASK_CHECK, WEB_REPLY, WEB_REPLY_CHECK,
};
use charliebot_services::FeatureContext;
use charliebot_services::hooks::PageGenreFn;
use charliebot_store::{CompactValue, StoreError};
use charliebot_tasks::{cold_read, cold_read_advice, cold_read_answer, cold_read_shorthand};

use crate::cold_read_record;
use crate::reply_decisions;
use crate::reply_shared::{REPLY_SHA256, WebReplyError};

/// The finding that a submission records when its read gave no verdict. `reason` is the read's true reason: it did not
/// answer in time, no reader could start, or its answers were off-form. The submission counts as a round like any held
/// one, so a reader or configuration fault cannot keep a reply from its third submission; the third submission posts
/// with this finding printed and recorded. The text names an earlier read, because a later submission may read the reply
/// cleanly and still post with this finding recorded.
pub(crate) fn unanswered_finding(reason: &str) -> String {
  format!("An earlier cold read of this reply {reason}.")
}

/// The backend that an unanswered read records in place of an answering backend's name.
pub(crate) const UNANSWERED_READ_BACKEND: &str = "none";

/// One recorded submission of a reply: the findings it records. A held submission has findings and no read.
pub(crate) struct CheckRecord {
  pub(crate) findings: Vec<String>,
}

/// What the next submission of a reply does: read it cold in round `round`, or post it with `findings` recorded.
#[derive(Debug, PartialEq)]
pub(crate) enum Round {
  Read { round: usize },
  Post { findings: Vec<String> },
}

/// The round of the next submission, from the reply's recorded submissions (oldest first). One submission with a finding
/// is followed by the second read; any other history posts with the findings of its submissions recorded.
pub(crate) fn round_of(records: &[CheckRecord]) -> Round {
  match records {
    [] => Round::Read { round: 1 },
    [only] if !only.findings.is_empty() => Round::Read { round: 2 },
    _ => Round::Post { findings: recorded_findings(records) },
  }
}

/// The findings a reply records: the union of its submissions' findings. Empty when the reply has no submission.
pub(crate) fn recorded_findings(records: &[CheckRecord]) -> Vec<String> {
  let mut findings: Vec<String> = Vec::new();
  for record in records {
    for finding in &record.findings {
      if !findings.contains(finding) {
        findings.push(finding.clone());
      }
    }
  }
  findings
}

/// The model read that a cold-read event records: its findings. A round count reads each record through this.
pub(crate) fn check_record_of(event: &CompactValue) -> CheckRecord {
  CheckRecord {
    findings: event
      .get("findings")
      .and_then(CompactValue::as_array)
      .map(|values| values.iter().filter_map(CompactValue::as_str).map(str::to_string).collect())
      .unwrap_or_default(),
  }
}

/// The index of question (2), which lists the words the reader does not know; its findings carry the plain-words advice.
const WORDS_INDEX: usize = 1;

/// The advice that a finding of a question carries after it: question (2) names the plain words to use, and question (12)
/// names the choice to state with no undo. Other questions print their findings as they are.
fn advice_of(index: usize, undo_index: Option<usize>) -> Option<&'static str> {
  if index == WORDS_INDEX {
    Some(cold_read_advice::PLAIN_WORDS_ADVICE)
  } else if Some(index) == undo_index {
    Some(cold_read_advice::UNDO_ADVICE)
  } else {
    None
  }
}

/// The findings of a model read of a reply that answers the questions `numbers` names: the codes its CODES line lists,
/// other than the reader's known terms, the findings of its other questions, then each decision sentence that is judged
/// `other` or whose link is not a decision page. Each read holds the reply on any of them, and the read records them.
pub(crate) fn read_findings(
  answer: &str,
  numbers: &[usize],
  page_genre: PageGenreFn,
  known: &[String],
) -> anyhow::Result<Vec<String>> {
  let readings = cold_read_answer::parse_numbered_readings(answer, numbers)?;
  let mut findings: Vec<String> =
    cold_read_shorthand::unknown_codes_of(&readings[0].join("\n"), known)?
      .iter()
      .map(|code| cold_read_advice::finding_of(code))
      .collect();
  // The decision question is judged by its links, so it is cleared here rather than read as a finding of its own.
  let mut other_questions = readings.clone();
  other_questions[reply_decisions::DECISION_INDEX].clear();
  let undo_index =
    numbers.iter().position(|&number| number == cold_read::REPLY_UNDO_QUESTION_NUMBER);
  for (index, question) in
    cold_read_answer::findings_of(&other_questions, answer)?.iter().enumerate().skip(1)
  {
    let advice = advice_of(index, undo_index);
    findings.extend(question.iter().map(|finding| match advice {
      Some(advice) => cold_read_advice::with_advice(finding, advice),
      None => finding.clone(),
    }));
  }
  findings
    .extend(reply_decisions::findings(&readings[reply_decisions::DECISION_INDEX], page_genre)?);
  Ok(findings)
}

/// The submissions recorded for this reply, oldest first: the cold-read records of this run's next reply, or of this
/// reply text when no run id names it. A held submission has no answer and is returned all the same.
pub(crate) async fn check_records(
  features: &FeatureContext,
  session_id: &str,
  digest: &str,
  run_id: Option<&str>,
) -> Result<Vec<CheckRecord>, WebReplyError> {
  let store = Arc::clone(&features.store);
  let session_id = session_id.to_string();
  let digest = digest.to_string();
  let run_id = run_id.map(str::to_string);
  tokio::task::spawn_blocking(move || -> Result<Vec<CheckRecord>, StoreError> {
    let events = store.chat_facts_of_types_sync(
      &session_id,
      &[WEB_REPLY, COLD_READ_CHECK, WEB_REPLY_CHECK, WEB_ASK_CHECK],
    )?;
    let reply_index = run_id.as_deref().map(|run_id| {
      events
        .iter()
        .filter(|event| {
          event.get("type").and_then(CompactValue::as_str) == Some(WEB_REPLY)
            && event.get(RUN_ID).and_then(CompactValue::as_str) == Some(run_id)
        })
        .count()
    });
    let mut records = Vec::new();
    for event in events.iter() {
      let matches = match (run_id.as_deref(), reply_index) {
        (Some(run_id), Some(reply_index)) => {
          event.get(RUN_ID).and_then(CompactValue::as_str) == Some(run_id)
            && event.get("reply_index").and_then(CompactValue::as_u64) == Some(reply_index as u64)
        }
        (None, None) => event.get(REPLY_SHA256).and_then(CompactValue::as_str) == Some(&digest),
        _ => unreachable!("a reply index is present exactly when a run id is present"),
      };
      if cold_read_record::cold_read_record_name(event) == Some(cold_read::REPLY) && matches {
        records.push(check_record_of(event));
      }
    }
    Ok(records)
  })
  .await
  .map_err(|error| {
    WebReplyError::Failed(anyhow::anyhow!("the reply-check history read stopped: {error}"))
  })?
  .map_err(WebReplyError::from)
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;
  use crate::test_support::read_page_genre_fixture;

  /// Records the round of a submission that the unread answer held on its code findings: the verb records that round
  /// before it prints the findings.
  async fn record_held_round(
    home: &crate::test_support::Home,
    sid: &str,
    text: &str,
    unread: &serde_json::Value,
    run_id: &str,
  ) {
    let findings: Vec<String> =
      serde_json::from_value(unread["code_findings"].clone()).expect("the held findings");
    assert!(!findings.is_empty(), "the submission holds on a code finding");
    crate::reply::record_reply_check(
      &home.features,
      sid,
      text,
      crate::reply_holds::HELD_BACKEND,
      &findings,
      None,
      Some(run_id),
    )
    .await
    .expect("the held round is recorded");
  }

  fn model(findings: &[&str]) -> CheckRecord {
    CheckRecord { findings: findings.iter().map(|f| f.to_string()).collect() }
  }

  /// The numbers of a reply probe that asks question (11), as a turn with a user message or a Goal does.
  fn all_numbers() -> Vec<usize> {
    cold_read::reply_probe_numbers(true)
  }

  fn read(answer: &str) -> anyhow::Result<Vec<String>> {
    read_findings(answer, &all_numbers(), read_page_genre_fixture, &[])
  }

  const SENTENCE_ANSWER: &str = "(1) CODES: none\n(2) none\n(3) none\n(4) none\n(5) none\n\
    (6) 「要收回，回复“不是 e2e”」是指令菜单句。\n(7) none\n(8) none\n(9) none\n(10) none\n(11) none";

  /// The sentence answer with its twelfth reading, the undo question, appended to the eleven that the constant holds.
  fn sentence_answer() -> String {
    format!("{SENTENCE_ANSWER}\n(12) none")
  }

  /// A full answer to the reply prompt's twelve questions, with question (9) listing `decision`.
  fn decision_answer(decision: &str) -> String {
    format!(
      "(1) CODES: none\n(2) none\n(3) none\n(4) none\n(5) none\n(6) none\n(7) none\n(8) none\n(9) {decision}\n(10) none\n(11) none\n(12) none"
    )
  }

  #[test]
  fn an_unchecked_reply_is_read_in_round_one() {
    assert_eq!(round_of(&[]), Round::Read { round: 1 });
  }

  #[test]
  fn a_first_read_that_lists_codes_is_read_again_in_round_two() {
    let records = [model(&["F12 stands without a gloss or a readable name"])];

    assert_eq!(round_of(&records), Round::Read { round: 2 });
  }

  #[test]
  fn a_first_read_with_only_a_sentence_finding_is_read_again_in_round_two() {
    let records = [model(&["队列现在是空的 names no source"])];

    assert_eq!(round_of(&records), Round::Read { round: 2 });
  }

  #[test]
  fn a_first_read_with_no_finding_posts() {
    assert_eq!(round_of(&[model(&[])]), Round::Post { findings: Vec::new() });
  }

  #[test]
  fn an_unanswered_first_read_counts_and_the_second_submission_reads_again() {
    let unanswered = unanswered_finding("did not answer in time");
    assert_eq!(round_of(&[model(&[&unanswered])]), Round::Read { round: 2 });
  }

  #[test]
  fn two_unanswered_submissions_post_the_third_with_each_reason_named() {
    let timed_out = unanswered_finding("did not answer in time");
    let no_reader = unanswered_finding("could not start a reader: no probe backend");
    let records = [model(&[&timed_out]), model(&[&no_reader])];

    assert_eq!(
      round_of(&records),
      Round::Post { findings: vec![timed_out.clone(), no_reader.clone()] }
    );
  }

  #[test]
  fn a_first_read_whose_codes_open_with_none_posts_at_once() {
    // The live answer of 12-11 00:15Z: its CODES line opens with `none。`, and its comma split held the reply twice.
    let answer = "(1) CODES: none。T1474 列在 CHECKED 行中，\
      且原文已附说明（11-13：落地状态经现有路由发送）；4e7c15b1 前有「统计脚本」这个可读名称。\n\
      (2) none\n(3) none\n(4) none\n(5) none\n(6) none\n(7) none\n(8) none\n(9) none\n(10) none\n(11) none\n(12) none";

    assert_eq!(read(answer).expect("the first read"), Vec::<String>::new());
    assert_eq!(round_of(&[model(&[])]), Round::Post { findings: Vec::new() });
  }

  #[test]
  fn a_first_read_that_quotes_a_rule_wording_sentence_holds_the_reply_with_it() {
    // The sixth question judges sentences. Its finding holds the first read,
    // as the five earlier questions' findings do.
    assert_eq!(
      read(&sentence_answer()).expect("the first read"),
      vec!["「要收回，回复“不是 e2e”」是指令菜单句。".to_string()],
    );
  }

  #[test]
  fn two_reads_post_with_the_union_of_their_findings() {
    let records = [
      model(&["F12 stands without a gloss or a readable name"]),
      model(&["F12 stands without a gloss or a readable name", "D4 stands without a gloss"]),
    ];

    assert_eq!(
      round_of(&records),
      Round::Post {
        findings: vec![
          "F12 stands without a gloss or a readable name".to_string(),
          "D4 stands without a gloss".to_string()
        ]
      }
    );
  }

  #[test]
  fn a_second_read_that_still_quotes_the_sentence_finds_it_again() {
    // The CLI holds the reply on every finding of a read, so the repeated sentence holds it again.
    assert_eq!(
      read(&sentence_answer()).expect("the second read"),
      vec!["「要收回，回复“不是 e2e”」是指令菜单句。".to_string()],
    );
  }

  #[tokio::test]
  async fn a_code_refusal_before_the_first_read_is_a_recorded_submission() {
    use crate::reply::unread_reply;
    use crate::test_support::Home;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "code-refusal-run";

    let unread = unread_reply(&home.features, &sid, "已合并 a6799847a。", Some(run_id), None)
      .await
      .expect("the code check refuses the bare hash");
    assert_eq!(unread["code_findings"].as_array().map(Vec::len), Some(1));
    assert_eq!(unread["round"], json!(1));
    record_held_round(&home, &sid, "已合并 a6799847a。", &unread, run_id).await;

    // The refusal is the first submission, so the fixed reply is the second and is read in round two.
    let unread = unread_reply(&home.features, &sid, "已合并此改动。", Some(run_id), None)
      .await
      .expect("the fixed reply is read in round two");
    assert_eq!(unread["code_findings"], json!([]));
    assert_eq!(unread["round"], json!(2));
  }

  #[test]
  fn code_refusal_keeps_known_terms_out_but_refuses_child_session_from_the_real_vocabulary() {
    use crate::test_support::Home;
    use charliebot_tasks::reader_vocabulary;
    use charliebot_user_text_checks::{UserTextChecks, UserTextChecksConfig, VOCABULARY_RULE_TERM};

    let home = Home::new();
    let config = home.features.config.get().expect("the config loads");
    let vocabulary = reader_vocabulary::load(
      &home.features.services.repo_root,
      config.ui.user_name.as_deref(),
      &config.ui.known_terms,
    )
    .expect("the repository Vocabulary section loads");
    assert!(vocabulary.agent_work_terms.iter().any(|term| term == "node"));
    assert!(vocabulary.agent_work_terms.iter().any(|term| term == "divergence"));
    assert!(vocabulary.agent_work_terms.iter().any(|term| term == "子会话"));
    assert!(vocabulary.known_terms.iter().any(|term| term == "起飞"));

    let checks = UserTextChecks::new(
      config.section::<UserTextChecksConfig>(charliebot_user_text_checks::CONFIG_SECTION),
      &config.charliebot_home,
    )
    .expect("the reply checks load");
    for reply in ["The 2-node path is ready.", "KL divergence is measured.", "起飞 is familiar."]
    {
      let findings = checks.check_reply(reply).expect("the code-side reply check runs");
      assert!(
        findings.iter().all(|finding| finding.check != VOCABULARY_RULE_TERM),
        "{reply}: {findings:?}"
      );
    }

    let findings =
      checks.check_reply("子会话 is the internal term.").expect("the code-side reply check runs");
    assert_eq!(
      findings
        .iter()
        .filter(|finding| finding.check == VOCABULARY_RULE_TERM)
        .map(|finding| finding.snippet.as_str())
        .collect::<Vec<_>>(),
      ["子会话"]
    );
  }

  #[tokio::test]
  async fn a_code_refusal_counts_and_the_third_submission_posts_with_its_findings() {
    use crate::reply::{record_reply_check, unread_reply};
    use crate::reply_post::post_web_reply_with_identity;
    use crate::test_support::Home;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "code-counts-run";
    let text = "F12 已修，结果已确认。";
    let refused = "F12 已修，已合并 a6799847a。";
    let first = "F12 stands without a gloss or a readable name";
    let code = "bare commit hash a6799847a stands without a readable name";

    let unread =
      unread_reply(&home.features, &sid, text, Some(run_id), None).await.expect("round one reads");
    assert_eq!(unread["round"], json!(1));
    record_reply_check(
      &home.features,
      &sid,
      text,
      "probe",
      &[first.to_string()],
      Some("(1) CODES: F12"),
      Some(run_id),
    )
    .await
    .expect("the first read is recorded");

    // The refused submission is the second one, so its code finding is recorded and the next submission posts.
    let unread = unread_reply(&home.features, &sid, refused, Some(run_id), None)
      .await
      .expect("the code check refuses");
    assert_eq!(unread["round"], json!(2));
    assert_eq!(unread["code_findings"], json!([code]));
    record_held_round(&home, &sid, refused, &unread, run_id).await;

    let unread = unread_reply(&home.features, &sid, text, Some(run_id), None)
      .await
      .expect("the third submission");
    assert_eq!(unread, json!({"unread": false, "remaining_findings": [first, code]}));

    let receipt =
      post_web_reply_with_identity(&home.features, &sid, text, None, None, Some(run_id))
        .await
        .expect("the third submission posts");
    assert_eq!(receipt["remaining_findings"], json!([first, code]));
    let posted = home
      .events(&sid)
      .into_iter()
      .find(|event| event["type"] == "web_reply")
      .expect("the posted reply");
    assert_eq!(posted["web_reply"]["findings"], json!([first, code]));
  }

  #[tokio::test]
  async fn a_reader_that_never_answers_counts_each_submission_and_the_third_posts_once() {
    use crate::reply::{record_reply_check, unread_reply};
    use crate::reply_post::post_web_reply_with_identity;
    use crate::test_support::Home;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "unanswered-run";
    let text = "The 2-node path is ready.";
    let finding = unanswered_finding("did not answer in time");
    let unanswered = [finding.clone()];

    // Each submission whose read gave no answer is recorded as a round, so the next submission is counted.
    let unread =
      unread_reply(&home.features, &sid, text, Some(run_id), None).await.expect("round one reads");
    assert_eq!(unread["round"], json!(1));
    record_reply_check(
      &home.features,
      &sid,
      text,
      UNANSWERED_READ_BACKEND,
      &unanswered,
      None,
      Some(run_id),
    )
    .await
    .expect("the first unanswered read is recorded");

    let unread =
      unread_reply(&home.features, &sid, text, Some(run_id), None).await.expect("round two reads");
    assert_eq!(unread["round"], json!(2));
    record_reply_check(
      &home.features,
      &sid,
      text,
      UNANSWERED_READ_BACKEND,
      &unanswered,
      None,
      Some(run_id),
    )
    .await
    .expect("the second unanswered read is recorded");

    // The third submission posts without a read, and its receipt names the read that did not answer.
    let receipt =
      post_web_reply_with_identity(&home.features, &sid, text, None, None, Some(run_id))
        .await
        .expect("the third submission posts");
    assert_eq!(receipt["remaining_findings"], json!([finding]));
    let posted: Vec<serde_json::Value> =
      home.events(&sid).into_iter().filter(|event| event["type"] == "web_reply").collect();
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0]["web_reply"]["findings"], json!([finding]));
  }

  #[tokio::test]
  async fn a_repeated_post_after_a_lost_response_stores_one_reply() {
    use crate::reply_post::post_web_reply_with_identity;
    use crate::test_support::Home;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "lost-response-run";
    let text = "The 2-node path is ready.";

    post_web_reply_with_identity(
      &home.features,
      &sid,
      text,
      None,
      Some("agent-send-lost"),
      Some(run_id),
    )
    .await
    .expect("the reply posts");
    // The first answer was lost in transit, so the same request repeats; it must find the stored reply.
    post_web_reply_with_identity(
      &home.features,
      &sid,
      text,
      None,
      Some("agent-send-lost"),
      Some(run_id),
    )
    .await
    .expect("the repeated request answers from the stored reply");
    let posted = home.events(&sid).into_iter().filter(|event| event["type"] == "web_reply").count();
    assert_eq!(posted, 1);
  }

  #[tokio::test]
  async fn three_submissions_each_with_a_wording_finding_post_the_third_with_its_findings_printed()
  {
    use crate::reply::unread_reply;
    use crate::reply_post::post_web_reply_with_identity;
    use crate::test_support::Home;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "three-held-run";
    let [first, second, third] = ["已合并 a6799847a。", "已合并 b1234567c。", "已合并 c7654321d。"];

    let unread = unread_reply(&home.features, &sid, first, Some(run_id), None)
      .await
      .expect("the first submission");
    assert_eq!((unread["unread"].clone(), unread["round"].clone()), (json!(true), json!(1)));
    assert_eq!(unread["code_findings"].as_array().map(Vec::len), Some(1));

    record_held_round(&home, &sid, first, &unread, run_id).await;

    let unread = unread_reply(&home.features, &sid, second, Some(run_id), None)
      .await
      .expect("the second submission");
    assert_eq!((unread["unread"].clone(), unread["round"].clone()), (json!(true), json!(2)));
    assert_eq!(unread["code_findings"].as_array().map(Vec::len), Some(1));

    // The third submission posts. Its own finding is recorded with the two earlier ones and printed with them.
    record_held_round(&home, &sid, second, &unread, run_id).await;

    let unread = unread_reply(&home.features, &sid, third, Some(run_id), None)
      .await
      .expect("the third submission");
    assert_eq!(unread["unread"], json!(false));
    let receipt =
      post_web_reply_with_identity(&home.features, &sid, third, None, None, Some(run_id))
        .await
        .expect("the third submission posts");
    assert_eq!(receipt["remaining_findings"].as_array().map(Vec::len), Some(3));
    let posted = home
      .events(&sid)
      .into_iter()
      .find(|event| event["type"] == "web_reply")
      .expect("the posted reply");
    assert_eq!(posted["content"], json!(third));
    assert_eq!(posted["web_reply"]["findings"].as_array().map(Vec::len), Some(3));
  }

  #[tokio::test]
  async fn an_unread_check_that_holds_on_a_code_finding_records_no_round() {
    use crate::reply::{reply_sha256, unread_reply};
    use crate::test_support::Home;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "unread-records-nothing-run";
    let text = "已合并 a6799847a。";

    // The verb records the round when it prints the finding, so an unread check that the server answers past its limit
    // cannot leave a second round behind for the next submission to count.
    let unread = unread_reply(&home.features, &sid, text, Some(run_id), None)
      .await
      .expect("the code check refuses");
    assert_eq!(unread["code_findings"].as_array().map(Vec::len), Some(1));
    let records = check_records(&home.features, &sid, &reply_sha256(text), Some(run_id))
      .await
      .expect("the rounds read");
    assert!(records.is_empty(), "the unread check recorded a round");
  }

  #[tokio::test]
  async fn a_dead_link_is_a_boundary_refusal_at_the_third_submission_and_records_nothing() {
    use axum::http::StatusCode;

    use crate::reply::unread_reply;
    use crate::reply_holds::BOUNDARY_REFUSAL;
    use crate::reply_post::post_web_reply_with_identity;
    use crate::test_support::Home;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "boundary-at-count-run";
    let port = home.features.config.get().expect("the config loads").server.port;
    let missing = home.root().join("missing.html");
    let dead = format!("看这里 http://localhost:{port}/absolute_filepath{}", missing.display());

    unread_reply(&home.features, &sid, "已合并 a6799847a。", Some(run_id), None)
      .await
      .expect("the first submission");
    unread_reply(&home.features, &sid, "已合并 b1234567c。", Some(run_id), None)
      .await
      .expect("the second submission");
    let events_before = home.events(&sid).len();

    // The two holds make the next submission the third, which posts; a dead link still refuses it, with no record.
    let refusal =
      post_web_reply_with_identity(&home.features, &sid, &dead, None, None, Some(run_id))
        .await
        .expect_err("a dead link refuses at any count");
    let WebReplyError::Refused { status, detail } = refusal else {
      panic!("a dead link is a refusal, not a failure: {refusal:?}");
    };
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(detail.starts_with(BOUNDARY_REFUSAL), "{detail}");
    assert_eq!(home.events(&sid).len(), events_before, "the boundary refusal records nothing");
  }

  #[tokio::test]
  async fn a_sentence_finding_is_read_again_and_the_third_submission_posts_with_it_recorded() {
    use crate::reply::{record_reply_check, unread_reply};
    use crate::reply_post::post_web_reply_with_identity;
    use crate::test_support::Home;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "sentence-round-run";
    let text = "基线已经派出去跑了。如果还想要对比，说一声「还是要做对比」我就加回来。";
    let findings = read(&sentence_answer()).expect("the sentence answer parses");

    let unread =
      unread_reply(&home.features, &sid, text, Some(run_id), None).await.expect("round one reads");
    assert_eq!((unread["unread"].clone(), unread["round"].clone()), (json!(true), json!(1)));
    assert_eq!(unread["code_findings"], json!([]));
    record_reply_check(
      &home.features,
      &sid,
      text,
      "probe",
      &findings,
      Some(sentence_answer().as_str()),
      Some(run_id),
    )
    .await
    .expect("the first read is recorded");

    let unread =
      unread_reply(&home.features, &sid, text, Some(run_id), None).await.expect("round two reads");
    assert_eq!((unread["unread"].clone(), unread["round"].clone()), (json!(true), json!(2)));
    assert_eq!(unread["code_findings"], json!([]));
    record_reply_check(
      &home.features,
      &sid,
      text,
      "probe",
      &findings,
      Some(sentence_answer().as_str()),
      Some(run_id),
    )
    .await
    .expect("the second read is recorded");

    let unread = unread_reply(&home.features, &sid, text, Some(run_id), None)
      .await
      .expect("the third submission");
    assert_eq!(unread, json!({"unread": false, "remaining_findings": findings}));

    post_web_reply_with_identity(&home.features, &sid, text, None, None, Some(run_id))
      .await
      .expect("the third submission posts");
    let posted = home
      .events(&sid)
      .into_iter()
      .find(|event| event["type"] == "web_reply")
      .expect("the posted reply");
    assert_eq!(posted["web_reply"]["findings"], json!(findings));
  }

  #[tokio::test]
  async fn a_decision_sentence_with_no_link_holds_the_reply_until_it_is_read_again() {
    use crate::reply::{record_reply_check, unread_reply};
    use crate::test_support::Home;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "decision-held-run";
    let text = "要不要把 X 改成 Y？我这边不急，你定。";
    let answer = decision_answer("要不要把 X 改成 Y？ | KIND: review | LINK: none");
    let findings = read(&answer).expect("the answer parses");
    assert_eq!(findings, ["decision sentence \"要不要把 X 改成 Y？\" has no link".to_string()]);

    let unread =
      unread_reply(&home.features, &sid, text, Some(run_id), None).await.expect("round one reads");
    assert_eq!((unread["unread"].clone(), unread["round"].clone()), (json!(true), json!(1)));
    record_reply_check(
      &home.features,
      &sid,
      text,
      "probe",
      &findings,
      Some(answer.as_str()),
      Some(run_id),
    )
    .await
    .expect("the first read is recorded");

    let unread =
      unread_reply(&home.features, &sid, text, Some(run_id), None).await.expect("round two reads");
    assert_eq!((unread["unread"].clone(), unread["round"].clone()), (json!(true), json!(2)));
    assert!(
      home.events(&sid).iter().all(|event| event["type"] != "web_reply"),
      "the held reply posts nothing"
    );
  }

  #[tokio::test]
  async fn a_decision_sentence_with_a_plan_page_link_is_not_held_for_its_link() {
    use crate::reply_post::post_web_reply_with_identity;
    use crate::test_support::Home;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "decision-linked-run";
    let text = "要不要把 X 改成 Y？计划在这里：计划页。";
    let plan = "/absolute_filepath/srv/charliebot/sessions/s1/artifacts/plan_topic_v1.html";
    let answer = decision_answer(&format!("要不要把 X 改成 Y？ | KIND: review | LINK: {plan}"));

    let findings = read(&answer).expect("the answer parses");
    assert!(findings.is_empty(), "{findings:?}");
    post_web_reply_with_identity(&home.features, &sid, text, None, None, Some(run_id))
      .await
      .expect("the reply with a decision-page link posts without a held read");
    assert!(home.events(&sid).iter().any(|event| event["type"] == "web_reply"));
  }

  #[test]
  fn a_turn_with_no_message_or_goal_is_read_as_ten_questions_and_the_undo_question() {
    let ten = "(1) CODES: none\n(2) none\n(3) none\n(4) none\n(5) none\n(6) none\n(7) none\n(8) none\n(9) none\n(10) none\n(12) none";

    let numbers = cold_read::reply_probe_numbers(false);
    assert!(
      read_findings(ten, &numbers, read_page_genre_fixture, &[])
        .expect("the ten questions parse")
        .is_empty()
    );
    assert!(
      read_findings(ten, &all_numbers(), read_page_genre_fixture, &[]).is_err(),
      "the eleventh reading is missing"
    );
  }

  #[test]
  fn a_result_that_does_not_answer_the_user_message_is_a_finding() {
    let answer = decision_answer("none").replace(
      "(11) none",
      "(11) The B fix is merged; A is still slow, so the question is not answered.",
    );

    assert_eq!(
      read(&answer).expect("the answer parses"),
      ["The B fix is merged; A is still slow, so the question is not answered"]
    );
  }

  #[test]
  fn an_undo_offer_on_a_step_the_user_directed_is_a_finding_with_the_stop_advice() {
    let answer = decision_answer("none").replace(
      "(12) none",
      "(12) 「如果不对，告诉我改回去」 invites an objection to the field rename the user directed.",
    );

    let findings = read(&answer).expect("the answer parses");
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert!(findings[0].ends_with(&format!("; {}", cold_read_advice::UNDO_ADVICE)), "{findings:?}");
  }

  #[test]
  fn an_undo_offer_is_held_by_its_first_read() {
    let answer =
      decision_answer("none").replace("(12) none", "(12) 想撤销就回复“撤销”，我会还原该选择.");
    let findings = read(&answer).expect("the answer parses");

    assert_eq!(
      round_of(&[model(&findings.iter().map(String::as_str).collect::<Vec<_>>())]),
      Round::Read { round: 2 }
    );
  }

  #[test]
  fn a_reply_with_no_undo_sentence_posts_at_once() {
    let findings = read(&decision_answer("none")).expect("the answer parses");

    assert!(findings.is_empty());
    assert_eq!(round_of(&[model(&[])]), Round::Post { findings: Vec::new() });
  }
}
