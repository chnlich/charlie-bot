//! One submission of the `web reply` verb: the unread check, then, when the server asks for a read, the model read and
//! its round record, then the post. The unread check records nothing. A submission that holds on its code findings or on
//! a read's findings records them as its round. A read with no verdict records its reason as a round and fails the
//! submission, so the third submission posts. A round that cannot be recorded fails the submission too, and nothing is
//! posted.

use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::timeouts::WEB_REPLY_CLIENT_LIMIT;
use charliebot_tasks::cold_read;
use serde::Serialize;
use serde_json::Value;

use crate::cli_requests::{ColdReadCheck, ReplyRequest, SessionText};
use crate::reach::REACH_INPUT_FIELD;
use crate::reply_holds::HELD_BACKEND;
use crate::reply_probe::ReplyRead;
use crate::reply_rounds::{UNANSWERED_READ_BACKEND, unanswered_finding};
use crate::route_paths::{COLD_READ_CHECK_PATH, REPLY_PATH, REPLY_UNREAD_PATH};

/// The server calls that the verb makes. The CLI posts them over HTTP; a test posts them through the server's routes in
/// process.
pub(crate) trait ServerCalls {
  fn post<Body: Serialize + ?Sized>(&self, endpoint: &str, body: &Body) -> Result<Value, CliExit>;
}

/// The verb's calls over the shared client, each waiting for the reply call's client limit.
pub(crate) struct HttpCalls;

impl ServerCalls for HttpCalls {
  fn post<Body: Serialize + ?Sized>(&self, endpoint: &str, body: &Body) -> Result<Value, CliExit> {
    client::post_typed_within::<_, Value>(endpoint, body, None, &[], WEB_REPLY_CLIENT_LIMIT)
  }
}

/// What a submission did: it held on its findings and posted nothing, or it posted and the server gave the receipt.
#[derive(Debug)]
pub(crate) enum Outcome {
  Held(Vec<String>),
  Posted(Value),
}

/// Runs one submission of the reply `text`. `read` gives the model read of the turn that the unread answer describes;
/// the server asks for it only in a round that a read must still fill. `digest_read` reads the reach input that the
/// server answers with for a reply it judges, and runs only when the submission posts.
pub(crate) fn run<C: ServerCalls>(
  calls: &C,
  read: &mut impl FnMut(&Value) -> Result<ReplyRead, CliExit>,
  digest_read: &mut impl FnMut(&str) -> bool,
  session_id: &str,
  text: &str,
  keep_language: Option<&str>,
) -> Result<Outcome, CliExit> {
  let unread_result = calls.post(REPLY_UNREAD_PATH, &SessionText { session_id, text })?;
  let unread = unread_result
    .get("unread")
    .and_then(Value::as_bool)
    .ok_or_else(|| CliExit::error("the reply-unread response lacks a boolean unread field"))?;
  if unread {
    if let Some(reason) = unread_result.get("no_verdict").and_then(Value::as_str) {
      return Err(unanswered_submission(calls, session_id, text, reason));
    }
    let code_findings = code_findings(&unread_result)?;
    let findings = if !code_findings.is_empty() {
      record_round(calls, session_id, text, HELD_BACKEND, None, &code_findings)?;
      code_findings
    } else {
      match read(&unread_result)? {
        ReplyRead::Verdict { backend, answer, findings } => {
          if !findings.is_empty() {
            record_round(calls, session_id, text, &backend, Some(&answer), &findings)?;
          }
          findings
        }
        ReplyRead::NoVerdict(reason) => {
          return Err(unanswered_submission(calls, session_id, text, &reason));
        }
      }
    };
    if !findings.is_empty() {
      return Ok(Outcome::Held(findings));
    }
  }
  let digest =
    unread_result.get(REACH_INPUT_FIELD).and_then(Value::as_str).is_some_and(digest_read);
  let request = ReplyRequest { session_id, text, keep_language, digest };
  Ok(Outcome::Posted(calls.post(REPLY_PATH, &request)?))
}

/// Records a submission whose read gave no verdict as a round, and returns the error that the submission exits with. A
/// round that the server does not record returns that error instead, so the submission does not count.
fn unanswered_submission<C: ServerCalls>(
  calls: &C,
  session_id: &str,
  text: &str,
  reason: &str,
) -> CliExit {
  match record_round(
    calls,
    session_id,
    text,
    UNANSWERED_READ_BACKEND,
    None,
    &[unanswered_finding(reason)],
  ) {
    Ok(()) => CliExit::error(format!(
      "The cold read of this reply {reason}. This submission counts as a round; nothing was posted."
    )),
    Err(error) => error,
  }
}

/// The code findings that the unread answer carries: the server raised them on this submission.
fn code_findings(unread_result: &Value) -> Result<Vec<String>, CliExit> {
  let items = unread_result
    .get("code_findings")
    .and_then(Value::as_array)
    .ok_or_else(|| CliExit::error("the reply-unread response lacks a code_findings array"))?;
  items
    .iter()
    .map(|finding| {
      finding.as_str().map(str::to_owned).ok_or_else(|| {
        CliExit::error("the reply-unread response carries a non-string code finding")
      })
    })
    .collect()
}

/// Records one read's round with its findings. A round that the server does not record fails the submission, which then
/// neither counts nor posts.
fn record_round<C: ServerCalls>(
  calls: &C,
  session_id: &str,
  text: &str,
  backend: &str,
  answer: Option<&str>,
  findings: &[String],
) -> Result<(), CliExit> {
  let check = ColdReadCheck {
    session_id,
    name: cold_read::REPLY,
    text: Some(text),
    item: None,
    backend,
    findings: Some(findings),
    answer,
  };
  calls.post(COLD_READ_CHECK_PATH, &check).map(|_| ()).map_err(|error| {
    CliExit::error(format!(
      "the cold-read round of this reply could not be recorded, so nothing was posted and the submission does not \
       count: {}",
      error.body
    ))
  })
}

/// The seam of the server's routes, in process, for the tests of the verb and of the measurement: each call runs the
/// handler that the server mounts for its endpoint. `fail_on` names an endpoint whose call fails before it reaches
/// the server.
#[cfg(test)]
pub(crate) mod test_calls {
  use axum::http::Method;
  use charliebot_cli_common::exit::CliExit;
  use serde::Serialize;
  use serde_json::Value;
  use tokio::runtime::Handle;

  use super::ServerCalls;
  use crate::test_support::Home;

  pub(crate) struct InProcess<'a> {
    pub(crate) home: &'a Home,
    pub(crate) fail_on: Option<&'static str>,
  }

  impl ServerCalls for InProcess<'_> {
    fn post<Body: Serialize + ?Sized>(
      &self,
      endpoint: &str,
      body: &Body,
    ) -> Result<Value, CliExit> {
      if self.fail_on == Some(endpoint) {
        return Err(CliExit::error("the store is unavailable"));
      }
      let body = serde_json::to_value(body).expect("the request body serializes");
      let (status, answer) = tokio::task::block_in_place(|| {
        Handle::current().block_on(self.home.send(Method::POST, endpoint, Some(body)))
      });
      if status.is_success() {
        Ok(answer)
      } else {
        Err(CliExit::error(format!("{endpoint} answered {status}: {answer}")))
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::cell::{Cell, RefCell};

  use charliebot_cli_common::exit::CliExit;
  use serde::Serialize;
  use serde_json::{Value, json};

  use super::test_calls::InProcess;
  use super::{Outcome, ServerCalls, run};
  use crate::reply_bound::UNREAD_LIMIT_REASON;
  use crate::reply_probe::ReplyRead;
  use crate::reply_rounds::unanswered_finding;
  use crate::route_paths::{COLD_READ_CHECK_PATH, REPLY_UNREAD_PATH};
  use crate::test_support::Home;

  fn now_read(_: &str) -> bool {
    false
  }

  fn posted_replies(home: &Home, session_id: &str) -> Vec<Value> {
    home.events(session_id).into_iter().filter(|event| event["type"] == "web_reply").collect()
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn each_reason_without_a_verdict_counts_a_round_and_the_third_submission_posts_with_it() {
    let reasons = [
      "did not answer in time: cold read reached its total limit of 300 s before a light backend answered; attempts: ",
      "could not start a reader: no probe backend resolvable: backends.calls.probe is unset",
      "gave three answers the reader could not read",
    ];
    for reason in reasons {
      let home = Home::new();
      let sid = home.manager("session", None).await;
      let text = "The 2-node path is ready.";
      let reads = Cell::new(0);
      let mut read = |_: &Value| -> Result<ReplyRead, CliExit> {
        reads.set(reads.get() + 1);
        Ok(ReplyRead::NoVerdict(reason.to_string()))
      };
      let calls = InProcess { home: &home, fail_on: None };

      for submission in 1..=2 {
        let error = run(&calls, &mut read, &mut now_read, &sid, text, None)
          .expect_err("a submission without a verdict fails");
        assert_eq!(error.code, 1, "submission {submission}");
        let message = error.body["error"].as_str().expect("the error names its reason");
        assert!(message.contains(reason), "submission {submission}: {message}");
        assert!(message.contains("nothing was posted"), "submission {submission}: {message}");
      }
      assert!(posted_replies(&home, &sid).is_empty(), "no reply posts before the third submission");

      let Outcome::Posted(receipt) = run(&calls, &mut read, &mut now_read, &sid, text, None)
        .expect("the third submission posts")
      else {
        panic!("the third submission posts, it does not hold on a finding");
      };
      assert_eq!(reads.get(), 2, "the third submission posts without a read");
      let finding = unanswered_finding(reason);
      assert_eq!(receipt["remaining_findings"], json!([finding]));
      let posted = posted_replies(&home, &sid);
      assert_eq!(posted.len(), 1, "exactly one reply is stored");
      assert_eq!(posted[0]["web_reply"]["findings"], json!([finding]));
    }
  }

  /// The server's answer to an unread check that passed its limit: no read has started, and the check says so.
  struct UnreadPastLimit {
    posted: RefCell<Vec<(String, Value)>>,
  }

  impl ServerCalls for UnreadPastLimit {
    fn post<Body: Serialize + ?Sized>(
      &self,
      endpoint: &str,
      body: &Body,
    ) -> Result<Value, CliExit> {
      let body = serde_json::to_value(body).expect("the request body serializes");
      self.posted.borrow_mut().push((endpoint.to_string(), body));
      if endpoint == REPLY_UNREAD_PATH {
        return Ok(json!({"unread": true, "no_verdict": UNREAD_LIMIT_REASON}));
      }
      Ok(json!({}))
    }
  }

  #[test]
  fn an_unread_check_past_the_server_limit_counts_a_round_and_starts_no_read() {
    let calls = UnreadPastLimit { posted: RefCell::new(Vec::new()) };
    let mut read = |_: &Value| -> Result<ReplyRead, CliExit> {
      unreachable!("the check passed its limit before any read")
    };

    let error = run(&calls, &mut read, &mut now_read, "session", "The 2-node path is ready.", None)
      .expect_err("a check past its limit fails the submission");

    assert_eq!(error.code, 1);
    let message = error.body["error"].as_str().expect("the error says why");
    assert!(
      message.contains(UNREAD_LIMIT_REASON) && message.contains("nothing was posted"),
      "{message}"
    );
    let posted = calls.posted.borrow();
    let endpoints: Vec<&str> = posted.iter().map(|(endpoint, _)| endpoint.as_str()).collect();
    assert_eq!(endpoints, [REPLY_UNREAD_PATH, COLD_READ_CHECK_PATH]);
    assert_eq!(posted[1].1["backend"], "none");
    assert_eq!(posted[1].1["findings"], json!([unanswered_finding(UNREAD_LIMIT_REASON)]));
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn a_round_that_cannot_be_recorded_fails_the_submission_and_posts_nothing() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let text = "The 2-node path is ready.";
    let reads = Cell::new(0);
    let mut read = |_: &Value| -> Result<ReplyRead, CliExit> {
      reads.set(reads.get() + 1);
      Ok(ReplyRead::NoVerdict("did not answer in time".to_string()))
    };
    let calls = InProcess { home: &home, fail_on: Some(COLD_READ_CHECK_PATH) };

    let error = run(&calls, &mut read, &mut now_read, &sid, text, None)
      .expect_err("an unrecorded round fails the submission");

    assert_eq!(error.code, 1);
    let message = error.body["error"].as_str().expect("the error says why");
    assert!(
      message.contains("could not be recorded") && message.contains("store is unavailable"),
      "{message}"
    );
    assert_eq!(reads.get(), 1);
    assert!(posted_replies(&home, &sid).is_empty());
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn a_read_with_findings_holds_the_first_and_second_submissions_and_the_third_posts_with_them()
   {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let text = "The 2-node path is ready.";
    let finding = "the words 'F12' have no gloss";
    let mut read = |_: &Value| -> Result<ReplyRead, CliExit> {
      Ok(ReplyRead::Verdict {
        backend: "probe".to_string(),
        answer: "(1) CODES: F12".to_string(),
        findings: vec![finding.to_string()],
      })
    };
    let calls = InProcess { home: &home, fail_on: None };

    for submission in 1..=2 {
      let Outcome::Held(held) = run(&calls, &mut read, &mut now_read, &sid, text, None)
        .expect("a held submission is an outcome")
      else {
        panic!("submission {submission} holds on its finding");
      };
      assert_eq!(held, [finding.to_string()], "submission {submission}");
    }
    let Outcome::Posted(receipt) =
      run(&calls, &mut read, &mut now_read, &sid, text, None).expect("the third submission posts")
    else {
      panic!("the third submission posts");
    };
    assert_eq!(receipt["remaining_findings"], json!([finding]));
    assert_eq!(posted_replies(&home, &sid)[0]["web_reply"]["findings"], json!([finding]));
  }

  /// A code finding holds the submission before any read, and the verb records that round before it prints the finding.
  /// The unread check records nothing, so each held submission adds exactly one round and the third one posts.
  #[tokio::test(flavor = "multi_thread")]
  async fn a_code_finding_records_one_round_per_held_submission_and_the_third_posts() {
    use crate::reply::reply_sha256;
    use crate::reply_rounds::check_records;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let text = "已合并 a6799847a。";
    let calls = InProcess { home: &home, fail_on: None };
    let mut read =
      |_: &Value| -> Result<ReplyRead, CliExit> { panic!("a code finding holds without a read") };

    for submission in 1..=2 {
      let Outcome::Held(held) = run(&calls, &mut read, &mut now_read, &sid, text, None)
        .expect("a held submission is an outcome")
      else {
        panic!("submission {submission} holds on its code finding");
      };
      assert_eq!(held.len(), 1, "submission {submission}");
      let rounds = check_records(&home.features, &sid, &reply_sha256(text), None)
        .await
        .expect("the rounds read");
      assert_eq!(rounds.len(), submission, "submission {submission} records its round once");
    }
    let Outcome::Posted(receipt) =
      run(&calls, &mut read, &mut now_read, &sid, text, None).expect("the third submission posts")
    else {
      panic!("the third submission posts");
    };
    assert!(receipt["remaining_findings"].as_array().is_some_and(|findings| !findings.is_empty()));
    assert_eq!(posted_replies(&home, &sid).len(), 1);
  }
}
