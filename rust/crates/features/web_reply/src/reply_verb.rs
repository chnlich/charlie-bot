//! Check wording, record a hold or post the reply with its delivery choice.

use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::timeouts::WEB_REPLY_CLIENT_LIMIT;
use charliebot_tasks::cold_read;
use serde::Serialize;
use serde_json::Value;

use crate::cli_requests::{ColdReadCheck, ReplyRequest, SessionText};
use crate::reach::REACH_INPUT_FIELD;
use crate::reply_holds::HELD_BACKEND;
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

pub(crate) fn run<C: ServerCalls>(
  calls: &C,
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
    let findings = code_findings(&unread_result)?;
    if !findings.is_empty() {
      record_hold(calls, session_id, text, &findings)?;
      return Ok(Outcome::Held(findings));
    }
  }
  let digest =
    unread_result.get(REACH_INPUT_FIELD).and_then(Value::as_str).is_some_and(digest_read);
  let request = ReplyRequest { session_id, text, keep_language, digest };
  Ok(Outcome::Posted(calls.post(REPLY_PATH, &request)?))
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

fn record_hold<C: ServerCalls>(
  calls: &C,
  session_id: &str,
  text: &str,
  findings: &[String],
) -> Result<(), CliExit> {
  let check = ColdReadCheck {
    session_id,
    name: cold_read::REPLY,
    text: Some(text),
    item: None,
    backend: HELD_BACKEND,
    findings: Some(findings),
    answer: None,
  };
  calls.post(COLD_READ_CHECK_PATH, &check).map(|_| ()).map_err(|error| {
    CliExit::error(format!(
      "the wording hold of this reply could not be recorded, so nothing was posted and the submission does not \
       count: {}",
      error.body
    ))
  })
}

/// Tests submit requests to the mounted handlers in process.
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
  }

  impl ServerCalls for InProcess<'_> {
    fn post<Body: Serialize + ?Sized>(
      &self,
      endpoint: &str,
      body: &Body,
    ) -> Result<Value, CliExit> {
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
  use super::test_calls::InProcess;
  use super::{Outcome, run};
  use crate::test_support::Home;
  use serde_json::Value;

  fn no_digest(_: &str) -> bool {
    false
  }

  fn posted_replies(home: &Home, session_id: &str) -> Vec<Value> {
    home.events(session_id).into_iter().filter(|event| event["type"] == "web_reply").collect()
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn a_code_finding_records_one_round_per_held_submission_and_the_third_posts() {
    use crate::reply::reply_sha256;
    use crate::reply_rounds::check_records;

    let home = Home::new();
    let sid = home.manager("session", None).await;
    let text = "已合并 a6799847a。";
    let calls = InProcess { home: &home };

    for submission in 1..=2 {
      let Outcome::Held(held) =
        run(&calls, &mut no_digest, &sid, text, None).expect("a held submission is an outcome")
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
      run(&calls, &mut no_digest, &sid, text, None).expect("the third submission posts")
    else {
      panic!("the third submission posts");
    };
    assert!(receipt["remaining_findings"].as_array().is_some_and(|findings| !findings.is_empty()));
    assert_eq!(posted_replies(&home, &sid).len(), 1);
  }
}
