//! Wording holds and historical reads count toward the same two-hold limit.

use std::sync::Arc;

use charliebot_core::event_types::{
  COLD_READ_CHECK, RUN_ID, WEB_ASK_CHECK, WEB_REPLY, WEB_REPLY_CHECK,
};
use charliebot_services::FeatureContext;
use charliebot_store::{CompactValue, StoreError};
use charliebot_tasks::cold_read;
pub(crate) use charliebot_tasks::reply_rounds::{CheckRecord, Round, recorded_findings, round_of};

use crate::cold_read_record;
use crate::reply_shared::{REPLY_SHA256, WebReplyError};

/// Extract the findings shared by code holds and historical reads.
pub(crate) fn check_record_of(event: &CompactValue) -> CheckRecord {
  CheckRecord {
    findings: event
      .get("findings")
      .and_then(CompactValue::as_array)
      .map(|values| values.iter().filter_map(CompactValue::as_str).map(str::to_string).collect())
      .unwrap_or_default(),
  }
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
  use serde_json::{Value, json};

  use super::*;
  use crate::test_support::Home;

  /// Records the round of a submission that the unread answer held on its code findings: the verb records that round
  /// before it prints the findings.
  async fn record_held_round(home: &Home, sid: &str, text: &str, unread: &Value, run_id: &str) {
    let findings: Vec<String> =
      serde_json::from_value(unread["code_findings"].clone()).expect("the held findings");
    assert!(!findings.is_empty(), "the submission holds on a code finding");
    crate::reply::record_reply_check(&home.features, sid, text, &findings, Some(run_id))
      .await
      .expect("the held round is recorded");
  }

  #[tokio::test]
  async fn a_code_refusal_counts_as_a_submission() {
    use crate::reply::unread_reply;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "code-refusal-run";

    let unread = unread_reply(&home.features, &sid, "已合并 a6799847a。", Some(run_id), None)
      .await
      .expect("the code check refuses the bare hash");
    assert_eq!(unread["code_findings"].as_array().map(Vec::len), Some(1));
    record_held_round(&home, &sid, "已合并 a6799847a。", &unread, run_id).await;

    // The refusal is the first submission, so the fixed reply is the second and is read in round two.
    let unread = unread_reply(&home.features, &sid, "已合并此改动。", Some(run_id), None)
      .await
      .expect("the fixed reply is read in round two");
    assert_eq!(unread["code_findings"], json!([]));
  }

  #[test]
  fn code_refusal_keeps_known_terms_out_but_refuses_child_session_from_the_real_vocabulary() {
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

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "code-counts-run";
    let text = "F12 已修，结果已确认。";
    let refused = "F12 已修，已合并 a6799847a。";
    let first = "F12 stands without a gloss or a readable name";
    let code = "bare commit hash a6799847a stands without a readable name";

    record_reply_check(&home.features, &sid, text, &[first.to_string()], Some(run_id))
      .await
      .expect("the first hold is recorded");

    // The refused submission is the second one, so its code finding is recorded and the next submission posts.
    let unread = unread_reply(&home.features, &sid, refused, Some(run_id), None)
      .await
      .expect("the code check refuses");
    assert_eq!(unread["code_findings"], json!([code]));
    record_held_round(&home, &sid, refused, &unread, run_id).await;

    let unread = unread_reply(&home.features, &sid, text, Some(run_id), None)
      .await
      .expect("the third submission");
    assert_eq!(
      (&unread["unread"], &unread["remaining_findings"]),
      (&json!(false), &json!([first, code]))
    );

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
  async fn a_repeated_post_after_a_lost_response_stores_one_reply() {
    use crate::reply_post::post_web_reply_with_identity;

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

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "three-held-run";
    let [first, second, third] = ["已合并 a6799847a。", "已合并 b1234567c。", "已合并 c7654321d。"];

    let unread = unread_reply(&home.features, &sid, first, Some(run_id), None)
      .await
      .expect("the first submission");
    assert_eq!(unread["unread"], json!(true));
    assert_eq!(unread["code_findings"].as_array().map(Vec::len), Some(1));

    record_held_round(&home, &sid, first, &unread, run_id).await;

    let unread = unread_reply(&home.features, &sid, second, Some(run_id), None)
      .await
      .expect("the second submission");
    assert_eq!(unread["unread"], json!(true));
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

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let run_id = "boundary-at-count-run";
    let port = home.features.config.get().expect("the config loads").server.port;
    let missing = home.root().join("missing.html");
    let dead = format!("看这里 http://localhost:{port}/absolute_filepath{}", missing.display());

    for text in ["已合并 a6799847a。", "已合并 b1234567c。"] {
      let check = unread_reply(&home.features, &sid, text, Some(run_id), None)
        .await
        .expect("the wording check runs");
      record_held_round(&home, &sid, text, &check, run_id).await;
    }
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
}
