//! The cold-read rounds of a web reply.
//!
//! The first read of a reply holds it on any finding. The second read runs only when the first read's `CODES:` line
//! lists codes, and it holds the reply only when its own `CODES:` line lists codes. The third submission posts, and the
//! findings of both reads are recorded on the reply. The count is the model reads recorded for the reply: a code
//! refusal records no model read, so it leaves the count as it was.

use std::sync::Arc;

use charliebot_core::event_types::{COLD_READ_CHECK, RUN_ID, WEB_ASK_CHECK, WEB_REPLY, WEB_REPLY_CHECK};
use charliebot_services::FeatureContext;
use charliebot_store::{CompactValue, StoreError};
use charliebot_tasks::{cold_read, cold_read_answer, cold_read_shorthand};

use crate::cold_read_record;
use crate::reply_shared::{REPLY_SHA256, WebReplyError};

/// One recorded model read of a reply: the answer and the findings the read records. A code refusal records no read.
pub(crate) struct CheckRecord {
  pub(crate) answer: String,
  pub(crate) findings: Vec<String>,
}

/// What the next submission of a reply does: read it cold in round `round`, or post it with `findings` recorded.
#[derive(Debug, PartialEq)]
pub(crate) enum Round {
  Read { round: usize },
  Post { findings: Vec<String> },
}

/// The round of the next submission, from the reply's recorded model reads (oldest first).
pub(crate) fn round_of(records: &[CheckRecord]) -> anyhow::Result<Round> {
  if records.is_empty() {
    return Ok(Round::Read { round: 1 });
  }
  if let [only] = records
    && !cold_read_shorthand::codes_of(&only.answer)?.is_empty()
  {
    return Ok(Round::Read { round: 2 });
  }
  Ok(Round::Post { findings: recorded_findings(records) })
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

/// The findings of a model read of a reply in `round`: the findings the read records, and the findings that hold the
/// reply. The first read holds on any finding; the second holds only on the codes its CODES line lists.
pub(crate) fn read_findings(answer: &str, round: u64) -> anyhow::Result<(Vec<String>, Vec<String>)> {
  let readings = cold_read_answer::parse_readings(answer, cold_read::REPLY_QUESTION_COUNT)?;
  let codes: Vec<String> = cold_read_shorthand::codes_of(&readings[0].join("\n"))?
    .iter()
    .map(|code| cold_read_shorthand::finding_of(code))
    .collect();
  let mut recorded = codes.clone();
  recorded.extend(cold_read_answer::findings_of(&readings, answer)?.iter().skip(1).flatten().cloned());
  let held = if round == 1 { recorded.clone() } else { codes };
  Ok((recorded, held))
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
        && let Some(answer) = event.get("answer").and_then(CompactValue::as_str)
      {
        records.push(CheckRecord {
          answer: answer.to_string(),
          findings: event
            .get("findings")
            .and_then(CompactValue::as_array)
            .map(|values| values.iter().filter_map(CompactValue::as_str).map(str::to_string).collect())
            .unwrap_or_default(),
        });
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

  fn model(answer: &str, findings: &[&str]) -> CheckRecord {
    CheckRecord { answer: answer.to_string(), findings: findings.iter().map(|f| f.to_string()).collect() }
  }

  const CODES_ANSWER: &str = "(1) CODES: F12\n(2) none";
  const NONE_ANSWER: &str = "(1) CODES: none\n(2) 队列现在是空的";

  #[test]
  fn an_unchecked_reply_is_read_in_round_one() {
    assert_eq!(round_of(&[]).unwrap(), Round::Read { round: 1 });
  }

  #[test]
  fn a_first_read_that_lists_codes_is_read_again_in_round_two() {
    let records = [model(CODES_ANSWER, &["F12 stands without a gloss or a readable name"])];

    assert_eq!(round_of(&records).unwrap(), Round::Read { round: 2 });
  }

  #[test]
  fn a_first_read_without_codes_posts_with_its_findings() {
    let records = [model(NONE_ANSWER, &["队列现在是空的 names no source"])];

    assert_eq!(
      round_of(&records).unwrap(),
      Round::Post { findings: vec!["队列现在是空的 names no source".to_string()] }
    );
  }

  #[test]
  fn a_first_read_whose_codes_open_with_none_posts_at_once() {
    // The live answer of 12-11 00:15Z: its CODES line opens with `none。`, and its comma split held the reply twice.
    let answer = "(1) CODES: none。T1474 列在 CHECKED 行中，\
      且原文已附说明（11-13：落地状态经现有路由发送）；4e7c15b1 前有「统计脚本」这个可读名称。\n\
      (2) none\n(3) none\n(4) none\n(5) none\n(6) none";

    assert_eq!(read_findings(answer, 1).expect("the first read"), (Vec::new(), Vec::new()));
    assert_eq!(round_of(&[model(answer, &[])]).unwrap(), Round::Post { findings: Vec::new() });
  }

  #[test]
  fn a_first_read_that_quotes_a_rule_wording_sentence_holds_the_reply_with_it() {
    // The sixth question judges sentences. Its finding holds the first read,
    // as the five earlier questions' findings do.
    let answer = "(1) CODES: none\n(2) none\n(3) none\n(4) none\n(5) none\n\
      (6) 「要收回，回复“不是 e2e”」是指令菜单句。";

    assert_eq!(
      read_findings(answer, 1).expect("the first read"),
      (
        vec!["「要收回，回复“不是 e2e”」是指令菜单句。".to_string()],
        vec!["「要收回，回复“不是 e2e”」是指令菜单句。".to_string()],
      )
    );
  }

  #[test]
  fn two_reads_post_with_the_union_of_their_findings() {
    let records = [
      model(CODES_ANSWER, &["F12 stands without a gloss or a readable name"]),
      model(CODES_ANSWER, &["F12 stands without a gloss or a readable name", "D4 stands without a gloss"]),
    ];

    assert_eq!(
      round_of(&records).unwrap(),
      Round::Post {
        findings: vec![
          "F12 stands without a gloss or a readable name".to_string(),
          "D4 stands without a gloss".to_string()
        ]
      }
    );
  }

  #[test]
  fn a_recorded_read_without_a_codes_line_is_refused() {
    assert!(round_of(&[model("(1) unclear", &["unclear"])]).is_err());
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
}
