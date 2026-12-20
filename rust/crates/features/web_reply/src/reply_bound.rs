//! The server's bound on one web reply call. The call runs as a task of its own, so a caller that disconnects leaves it
//! to finish, and the caller waits at most `WEB_REPLY_SERVER_LIMIT`.

use std::future::Future;
use std::time::Duration;

use axum::http::StatusCode;

use charliebot_cli_common::timeouts::WEB_REPLY_SERVER_LIMIT;
use serde_json::{Value, json};

use crate::reply_shared::WebReplyError;

const LIMIT_REASON: &str = "The reply call passed the server's limit. It keeps running and stores its result when it \
  finishes; retry the reply to read the stored receipt";

/// The unread check's answer when it passes the limit. The read it asks for has not started, so the CLI records the
/// submission as a round with this reason, and the third submission then posts without a read.
pub(crate) const UNREAD_LIMIT_REASON: &str =
  "did not answer in time: the reply's read inputs passed the server limit";

/// Run `call` as a task and wait for its result at most `WEB_REPLY_SERVER_LIMIT`. Past the limit the caller gets a
/// timeout error.
pub async fn run_bounded<Call>(call: Call) -> Result<Value, WebReplyError>
where
  Call: Future<Output = Result<Value, WebReplyError>> + Send + 'static,
{
  bounded_within(WEB_REPLY_SERVER_LIMIT, call, || {
    Err(WebReplyError::refused(StatusCode::GATEWAY_TIMEOUT, LIMIT_REASON))
  })
  .await
}

/// Run an unread check as [`run_bounded`] runs a post. Past the limit the check answers that no read answered in time,
/// so the submission counts as a round; the check itself keeps running to its end.
pub async fn run_bounded_unread<Call>(call: Call) -> Result<Value, WebReplyError>
where
  Call: Future<Output = Result<Value, WebReplyError>> + Send + 'static,
{
  bounded_within(WEB_REPLY_SERVER_LIMIT, call, || {
    Ok(json!({ "unread": true, "no_verdict": UNREAD_LIMIT_REASON }))
  })
  .await
}

/// Run `call` as a task and wait for its result at most `limit`; past it, answer with `on_limit`.
async fn bounded_within<Call, OnLimit>(
  limit: Duration,
  call: Call,
  on_limit: OnLimit,
) -> Result<Value, WebReplyError>
where
  Call: Future<Output = Result<Value, WebReplyError>> + Send + 'static,
  OnLimit: FnOnce() -> Result<Value, WebReplyError>,
{
  let task = tokio::spawn(call);
  match tokio::time::timeout(limit, task).await {
    Ok(joined) => joined.map_err(|error| WebReplyError::Failed(error.into()))?,
    Err(_) => on_limit(),
  }
}

#[cfg(test)]
mod tests {
  use std::future::poll_fn;
  use std::sync::Arc;
  use std::task::Poll;
  use std::time::Duration;

  use axum::http::StatusCode;
  use charliebot_cli_common::timeouts::{
    WEB_REPLY_CLIENT_LIMIT, WEB_REPLY_CLIENT_MARGIN, WEB_REPLY_SERVER_LIMIT,
  };
  use serde_json::json;
  use tokio::sync::oneshot;

  use super::{UNREAD_LIMIT_REASON, bounded_within};
  use crate::reply_post::post_web_reply_with_identity;
  use crate::reply_shared::WebReplyError;
  use crate::test_support::Home;

  fn reply_count(home: &Home, session_id: &str) -> usize {
    home.events(session_id).into_iter().filter(|event| event["type"] == "web_reply").count()
  }

  #[test]
  fn the_client_waits_the_server_limit_plus_a_margin() {
    assert!(WEB_REPLY_CLIENT_MARGIN > Duration::ZERO);
    assert_eq!(
      WEB_REPLY_CLIENT_LIMIT.checked_sub(WEB_REPLY_SERVER_LIMIT),
      Some(WEB_REPLY_CLIENT_MARGIN)
    );
  }

  #[tokio::test]
  async fn a_call_past_the_limit_answers_at_once_and_still_runs_to_its_end() {
    let (release, released) = oneshot::channel::<()>();
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&finished);
    let answer = bounded_within(
      Duration::from_millis(10),
      async move {
        released.await.expect("the test releases the call");
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(json!({"posted": true}))
      },
      || Err(WebReplyError::refused(StatusCode::GATEWAY_TIMEOUT, "over the limit")),
    )
    .await;

    let Err(WebReplyError::Refused { status, detail }) = answer else {
      panic!("a call past its limit answers with a refusal");
    };
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(detail, "over the limit");
    assert!(!finished.load(std::sync::atomic::Ordering::SeqCst), "the call waits for its release");

    release.send(()).expect("the call is still waiting");
    tokio::time::timeout(Duration::from_secs(5), async {
      while !finished.load(std::sync::atomic::Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(5)).await;
      }
    })
    .await
    .expect("the call runs to its end after the caller's answer");
  }

  /// An unread check past the limit answers that no read answered in time, and the check runs to its end.
  #[tokio::test]
  async fn an_unread_check_past_the_limit_answers_no_verdict_and_still_runs_to_its_end() {
    let (release, released) = oneshot::channel::<()>();
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&finished);
    let check = async move {
      released.await.expect("the test releases the check");
      flag.store(true, std::sync::atomic::Ordering::SeqCst);
      Ok(json!({"unread": true, "code_findings": [], "round": 1}))
    };
    let answer = bounded_within(Duration::from_millis(10), check, || {
      Ok(json!({"unread": true, "no_verdict": UNREAD_LIMIT_REASON}))
    })
    .await;

    let answer = answer.expect("an unread check past its limit answers");
    assert_eq!(answer["no_verdict"], json!(UNREAD_LIMIT_REASON));
    assert!(!finished.load(std::sync::atomic::Ordering::SeqCst), "the check waits for its release");
    release.send(()).expect("the check is still waiting");
  }

  /// A caller that disconnects after its post is accepted leaves the post to run. The stored reply then appears without
  /// any retry, and a resubmission of the same text in the same turn stores no second reply.
  #[tokio::test]
  async fn a_post_whose_caller_disconnects_runs_to_its_end_and_a_resubmission_stores_nothing() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let text = "The 2-node path is ready.";
    let (request_id, run_id) = (Some("abandoned-request"), Some("abandoned-run"));

    // The caller polls the post once, so the post is accepted, and then disconnects: its future is dropped.
    let mut posting =
      Box::pin(post_web_reply_with_identity(&home.features, &sid, text, None, request_id, run_id));
    poll_fn(|cx| {
      assert!(posting.as_mut().poll(cx).is_pending(), "the accepted post waits on its own task");
      Poll::Ready(())
    })
    .await;
    drop(posting);

    tokio::time::timeout(Duration::from_secs(20), async {
      while reply_count(&home, &sid) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
      }
    })
    .await
    .expect("the abandoned post stores its reply");

    post_web_reply_with_identity(&home.features, &sid, text, None, request_id, run_id)
      .await
      .expect("the resubmission answers from the stored reply");
    assert_eq!(reply_count(&home, &sid), 1, "exactly one reply is stored");
  }
}
