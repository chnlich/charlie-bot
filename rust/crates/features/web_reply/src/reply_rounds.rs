//! The cold-read rounds of a web reply.
//!
//! The first read holds a reply on any finding. A first read with a finding leads to a second read,
//! which also holds on any finding. If both reads find something, the next submission posts with
//! their findings recorded. A read with no findings posts immediately. Count only model reads
//! recorded for the reply. A code refusal records no model read, so it leaves the count unchanged.

use std::sync::Arc;

use charliebot_core::event_types::{COLD_READ_CHECK, RUN_ID, WEB_ASK_CHECK, WEB_REPLY, WEB_REPLY_CHECK};
use charliebot_services::FeatureContext;
use charliebot_store::{CompactValue, StoreError};
use charliebot_tasks::{cold_read, cold_read_answer, cold_read_shorthand};

use crate::cold_read_record;
use crate::reply_shared::{REPLY_SHA256, WebReplyError};

/// One recorded model read of a reply: the findings the read records. A code refusal records no read.
pub(crate) struct CheckRecord {
  pub(crate) findings: Vec<String>,
}

/// What the next submission of a reply does: read it cold in round `round`, or post it with `findings` recorded.
#[derive(Debug, PartialEq)]
pub(crate) enum Round {
  Read { round: usize },
  Post { findings: Vec<String> },
}

/// The round of the next submission, from the reply's recorded model reads (oldest first). One read with a finding is
/// followed by the second read; any other history posts with the findings of its reads recorded.
pub(crate) fn round_of(records: &[CheckRecord]) -> Round {
  match records {
    [] => Round::Read { round: 1 },
    [only] if !only.findings.is_empty() => Round::Read { round: 2 },
    _ => Round::Post { findings: recorded_findings(records) },
  }
}

/// The findings a reply records: the union of its model reads' findings. Empty when the reply has no read.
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

/// The findings of a model read of a reply: the codes its CODES line lists, then the findings of its other questions.
/// Each read holds the reply on any of them, and the read records them.
pub(crate) fn read_findings(answer: &str) -> anyhow::Result<Vec<String>> {
  let readings = cold_read_answer::parse_readings(answer, cold_read::REPLY_QUESTION_COUNT)?;
  let mut findings: Vec<String> = cold_read_shorthand::codes_of(&readings[0].join("\n"))?
    .iter()
    .map(|code| cold_read_shorthand::finding_of(code))
    .collect();
  findings.extend(cold_read_answer::findings_of(&readings, answer)?.iter().skip(1).flatten().cloned());
  Ok(findings)
}

/// The model reads recorded for this reply, oldest first: the cold-read records of this run's next reply, or of this
/// reply text when no run id names it. A record without an answer is no model read, so it is not returned.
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
    let events =
      store.chat_facts_of_types_sync(&session_id, &[WEB_REPLY, COLD_READ_CHECK, WEB_REPLY_CHECK, WEB_ASK_CHECK])?;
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
      if cold_read_record::cold_read_record_name(event) == Some(cold_read::REPLY)
        && matches
        && event.get("answer").and_then(CompactValue::as_str).is_some()
      {
        records.push(check_record_of(event));
      }
    }
    Ok(records)
  })
  .await
  .map_err(|error| WebReplyError::Failed(anyhow::anyhow!("the reply-check history read stopped: {error}")))?
  .map_err(WebReplyError::from)
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  fn model(findings: &[&str]) -> CheckRecord {
    CheckRecord { findings: findings.iter().map(|f| f.to_string()).collect() }
  }

  const SENTENCE_ANSWER: &str = "(1) CODES: none\n(2) none\n(3) none\n(4) none\n(5) none\n\
    (6) 「要收回，回复“不是 e2e”」是指令菜单句。\n(7) none";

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
  fn a_first_read_whose_codes_open_with_none_posts_at_once() {
    // The live answer of 12-11 00:15Z: its CODES line opens with `none。`, and its comma split held the reply twice.
    let answer = "(1) CODES: none。T1474 列在 CHECKED 行中，\
      且原文已附说明（11-13：落地状态经现有路由发送）；4e7c15b1 前有「统计脚本」这个可读名称。\n\
      (2) none\n(3) none\n(4) none\n(5) none\n(6) none\n(7) none";

    assert_eq!(read_findings(answer).expect("the first read"), Vec::<String>::new());
    assert_eq!(round_of(&[model(&[])]), Round::Post { findings: Vec::new() });
  }

  #[test]
  fn a_first_read_that_quotes_a_rule_wording_sentence_holds_the_reply_with_it() {
    // The sixth question judges sentences. Its finding holds the first read,
    // as the five earlier questions' findings do.
    assert_eq!(
      read_findings(SENTENCE_ANSWER).expect("the first read"),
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
      read_findings(SENTENCE_ANSWER).expect("the second read"),
      vec!["「要收回，回复“不是 e2e”」是指令菜单句。".to_string()],
    );
  }

  #[tokio::test]
  async fn a_code_refusal_before_the_first_read_writes_no_read() {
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

    // Nothing was recorded, so the fixed reply is still the first read.
    let unread = unread_reply(&home.features, &sid, "已合并此改动。", Some(run_id), None)
      .await
      .expect("the fixed reply is read in round one");
    assert_eq!(unread["code_findings"], json!([]));
    assert_eq!(unread["round"], json!(1));
  }

  #[tokio::test]
  async fn a_reply_listing_codes_is_read_twice_and_posts_with_both_rounds_recorded() {
    use crate::reply::{post_web_reply_with_identity, record_reply_check, unread_reply};
    use crate::test_support::Home;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "two-round-run";
    let text = "F12 已修，结果已确认。";
    let refused = "F12 已修，已合并 a6799847a。";
    let first = "F12 stands without a gloss or a readable name";
    let second = "D4 stands without a gloss or a readable name";

    let unread = unread_reply(&home.features, &sid, text, Some(run_id), None).await.expect("round one reads");
    assert_eq!(unread["round"], json!(1));
    record_reply_check(&home.features, &sid, text, "probe", &[first.to_string()], Some("(1) CODES: F12"), Some(run_id))
      .await
      .expect("the first read is recorded");

    // A code refusal writes no read, so the count stays at one and the second read still follows the first.
    let unread = unread_reply(&home.features, &sid, refused, Some(run_id), None).await.expect("the code check refuses");
    assert_eq!(unread["round"], json!(2));
    assert_eq!(unread["code_findings"].as_array().map(Vec::len), Some(1));
    let unread = unread_reply(&home.features, &sid, text, Some(run_id), None).await.expect("round two reads");
    assert_eq!(unread["round"], json!(2));

    record_reply_check(
      &home.features,
      &sid,
      text,
      "probe",
      &[first.to_string(), second.to_string()],
      Some("(1) CODES: F12, D4"),
      Some(run_id),
    )
    .await
    .expect("the second read is recorded");
    let unread = unread_reply(&home.features, &sid, text, Some(run_id), None).await.expect("the third submission");
    assert_eq!(unread, json!({"unread": false, "remaining_findings": [first, second]}));

    post_web_reply_with_identity(&home.features, &sid, text, None, None, Some(run_id))
      .await
      .expect("the third submission posts");
    let posted = home.events(&sid).into_iter().find(|event| event["type"] == "web_reply").expect("the posted reply");
    assert_eq!(posted["web_reply"]["findings"], json!([first, second]));
  }

  #[tokio::test]
  async fn a_sentence_finding_is_read_again_and_the_third_submission_posts_with_it_recorded() {
    use crate::reply::{post_web_reply_with_identity, record_reply_check, unread_reply};
    use crate::test_support::Home;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "sentence-round-run";
    let text = "基线已经派出去跑了。如果还想要对比，说一声「还是要做对比」我就加回来。";
    let findings = read_findings(SENTENCE_ANSWER).expect("the sentence answer parses");

    let unread = unread_reply(&home.features, &sid, text, Some(run_id), None).await.expect("round one reads");
    assert_eq!(unread, json!({"unread": true, "code_findings": [], "round": 1}));
    record_reply_check(&home.features, &sid, text, "probe", &findings, Some(SENTENCE_ANSWER), Some(run_id))
      .await
      .expect("the first read is recorded");

    let unread = unread_reply(&home.features, &sid, text, Some(run_id), None).await.expect("round two reads");
    assert_eq!(unread, json!({"unread": true, "code_findings": [], "round": 2}));
    record_reply_check(&home.features, &sid, text, "probe", &findings, Some(SENTENCE_ANSWER), Some(run_id))
      .await
      .expect("the second read is recorded");

    let unread = unread_reply(&home.features, &sid, text, Some(run_id), None).await.expect("the third submission");
    assert_eq!(unread, json!({"unread": false, "remaining_findings": findings}));

    post_web_reply_with_identity(&home.features, &sid, text, None, None, Some(run_id))
      .await
      .expect("the third submission posts");
    let posted = home.events(&sid).into_iter().find(|event| event["type"] == "web_reply").expect("the posted reply");
    assert_eq!(posted["web_reply"]["findings"], json!(findings));
  }
}
