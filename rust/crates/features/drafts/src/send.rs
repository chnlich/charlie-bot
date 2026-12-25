//! The one send path of a registered draft: the sendability check under the draft's lock, the check of a send that the
//! program starts, the platform send, and the record of its outcome.
//!
//! The send route and the program's automatic send both run through [`send_draft`]. A caller's send checks that the
//! caller may send the body. An automatic send checks, through the [`AutomaticSendCheck`] the program passes in, that
//! the draft still belongs out. Only a send that the program starts can carry that check.

use std::sync::Arc;

use charliebot_cli_common::draft::AI_AUTO_REPLY_PREFIX;
use charliebot_core::event_types;
use charliebot_core::reply_to::{ReplyTo, from_stored};
use charliebot_core::run_token::user_step_refusal;
use charliebot_html::draft_card::DraftLink;
use charliebot_services::FeatureContext;
use charliebot_services::draft::{
  AnswerVerdict, DraftContext, DraftPlatform, DraftSent, Held, Origin, SendOutcome, Verdict,
};
use charliebot_services::hooks::PageAnswerClose;
use charliebot_store::StoreError;
use charliebot_store::control_events::{ACTOR_FIELD, ACTOR_SYSTEM};
use charliebot_store::metadata::UtcDateTime;
use charliebot_tasks::detached_run;
use charliebot_tasks::dispatch::Dispatcher;
use serde_json::{Value, json};

use crate::asked;
use crate::error::DraftError;
use crate::lock;
use crate::log::{self, RegisteredDraft, Sendability};
use crate::page_close;

/// Sends one registered draft under its lock, after the check that `origin` requires.
pub async fn send_draft(
  features: &Arc<FeatureContext>,
  dispatch: &Arc<Dispatcher>,
  session_id: &str,
  draft_id: &str,
  origin: Origin<'_>,
) -> Result<SendOutcome, DraftError> {
  // A copied draft is checked, locked and recorded in the session that registered it.
  let named = session_id;
  let lock::LockedDraft { guard, session_id, events } =
    lock::acquire_held(features, named, draft_id).await?;
  let session_id = session_id.as_str();
  let draft = match log::sendability(events.iter(), draft_id) {
    Sendability::Sendable(draft) => *draft,
    Sendability::Missing => {
      return Err(DraftError::NotRegistered(format!(
        "draft {draft_id} is not registered in session {session_id}"
      )));
    }
    Sendability::AlreadySent => {
      return Err(DraftError::AlreadySent(format!("draft {draft_id} was already sent")));
    }
    Sendability::Replaced => {
      return Err(DraftError::Replaced(format!("draft {draft_id} was replaced by a later draft")));
    }
    Sendability::Withdrawn => {
      return Err(DraftError::Withdrawn(format!(
        "draft {draft_id} was withdrawn, so it cannot be sent"
      )));
    }
  };
  let platform = platform(features, &draft.platform)?;
  // Held through the post, so that two drafts of one body to one place cannot both go out.
  let mut place_guard = None;
  let (verdict, wake) = match origin {
    Origin::Caller { caller, answers } => {
      if caller.is_operator() {
        (Verdict::Send, true)
      } else {
        if !draft.body.starts_with(AI_AUTO_REPLY_PREFIX) {
          return Err(DraftError::NotPermitted(user_step_refusal(&format!(
            "sending a draft whose body does not start with {AI_AUTO_REPLY_PREFIX}"
          ))));
        }
        if let Some(asked_by) = draft.asked_by {
          if caller.session_id() != Some(session_id) {
            return Err(DraftError::NotPermitted(format!(
              "only session {session_id} may send a draft that rests on its operator's message"
            )));
          }
          asked::operator_message(features, session_id, asked_by)?;
          place_guard = Some(lock::acquire(session_id, &asked::place_key(&draft)).await);
          match asked::sent_before(features, session_id, &draft)? {
            Some(reason) => (Verdict::Hold(reason), false),
            None => (Verdict::Send, false),
          }
        } else {
          match platform.check_answer(&draft.target, answers).await.map_err(DraftError::Invalid)? {
            AnswerVerdict::Send => (Verdict::Send, false),
            AnswerVerdict::Held(held) => return Ok(SendOutcome::Held(held)),
          }
        }
      }
    }
    Origin::Automatic(check) => {
      let reply_to = automatic_reply_to(&draft)?;
      let verdict = match check.check(&draft, &reply_to).await.map_err(DraftError::Check)? {
        // The program never posts again a message that may be out. The operator can, after a look at the target.
        Verdict::Send if log::may_be_out(events.iter(), draft_id) => {
          Verdict::Hold("an earlier send may have posted the message".to_string())
        }
        verdict => verdict,
      };
      (verdict, false)
    }
  };
  let posted = match verdict {
    Verdict::Hold(reason) => {
      return Ok(SendOutcome::Held(Held { reason, posts: Vec::new() }));
    }
    Verdict::AlreadyPosted(sent) => Some(sent),
    Verdict::Send => None,
  };
  // The post and its record run to their end, and the draft lock stays held until they do: a caller that leaves must
  // not free the draft for a second send or a withdrawal before the outcome is stored.
  let features = Arc::clone(features);
  let dispatch = Arc::clone(dispatch);
  let sessions = SendSessions { holder: session_id.to_string(), named: named.to_string() };
  let work = async move {
    let _held = (guard, place_guard);
    Ok::<_, StoreError>(
      post_and_record(&features, &dispatch, &sessions, &draft, platform, posted, wake).await,
    )
  };
  match detached_run::run_to_end(work).await {
    Ok(result) => result.map(SendOutcome::Sent),
    Err(error) => Err(DraftError::Internal(error.to_string())),
  }
}

/// The two sessions of one send: `holder` registered the draft and holds its state; `named` is the session that the
/// send named. They differ when `named` is a copy.
struct SendSessions {
  holder: String,
  named: String,
}

/// Posts the draft unless the platform already holds it, then appends `draft_sent`, or `draft_failed` for a refused or
/// unanswered post.
async fn post_and_record(
  features: &FeatureContext,
  dispatch: &Dispatcher,
  sessions: &SendSessions,
  draft: &RegisteredDraft,
  platform: Arc<dyn DraftPlatform>,
  posted: Option<DraftSent>,
  wake: bool,
) -> Result<DraftSent, DraftError> {
  let sent = match posted {
    Some(sent) => sent,
    None => match platform.send(&draft.target, &draft.body).await {
      Ok(sent) => sent,
      Err(failure) => {
        let event = json!({
          "type": event_types::DRAFT_FAILED,
          ACTOR_FIELD: ACTOR_SYSTEM,
          log::DRAFT_ID: draft.draft_id,
          log::ERROR: failure.detail,
          log::OUTCOME: failure.outcome.as_str(),
        });
        features
          .store
          .persist_and_broadcast(&sessions.holder, event)
          .await
          .map_err(|error| DraftError::Internal(error.to_string()))?;
        return Err(DraftError::Failed(failure));
      }
    },
  };
  append_sent(features, dispatch, sessions, draft, &sent, wake).await?;
  Ok(sent)
}

/// The `reply_to` of a draft that the program sends by itself. A draft without one is not an automatic send.
fn automatic_reply_to(draft: &RegisteredDraft) -> Result<ReplyTo, DraftError> {
  let Some(value) = draft.reply_to.clone() else {
    return Err(DraftError::Internal(format!(
      "draft {} has no reply_to, so the program may not send it automatically",
      draft.draft_id
    )));
  };
  from_stored(&value).map_err(|error| {
    DraftError::Internal(format!("draft {} has an unreadable reply_to: {error}", draft.draft_id))
  })
}

/// Appends `draft_sent` for a sent draft, with the items it closes, and wakes the named session after an operator's
/// send. The holder's record is the draft's state. A named copy gets the same record, so the result is heard where the
/// send was asked for; the holder's record then carries the no-wake mark.
async fn append_sent(
  features: &FeatureContext,
  dispatch: &Dispatcher,
  sessions: &SendSessions,
  draft: &RegisteredDraft,
  sent: &DraftSent,
  wake: bool,
) -> Result<(), DraftError> {
  let SendSessions { holder, named } = sessions;
  let copy = (named != holder).then_some(named);
  // Two sends of one page's drafts must not each read the other as unsent. The id order keeps two sends that share both
  // sessions from waiting on each other.
  let mut pages = Vec::new();
  if wake {
    let mut ids: Vec<&String> = std::iter::once(holder).chain(copy).collect();
    ids.sort();
    for id in ids {
      pages.push(lock::acquire(id, "page-close").await);
    }
  }
  let mut event = json!({
    "type": event_types::DRAFT_SENT,
    "content": format!("Draft {} sent by {}: {}", draft.draft_id, sent.sender, sent.url),
    ACTOR_FIELD: ACTOR_SYSTEM,
    log::DRAFT_ID: draft.draft_id,
    log::SHA256: draft.sha256,
    log::SENDER: sent.sender,
    log::URL: sent.url,
    log::SENT_AT: UtcDateTime::now().to_isoformat_text(),
  });
  let link = DraftLink { session_id: holder.clone(), draft_id: draft.draft_id.clone() };
  if let Some(copy) = copy {
    let mut held = event.clone();
    held[event_types::NO_WAKE] = json!(true);
    record_sent(features, holder, held, &link, wake).await?;
    record_sent(features, copy, event, &link, wake).await?;
  } else {
    record_sent(features, holder, event.take(), &link, wake).await?;
  }
  if wake && let Err(error) = dispatch.dispatch_pending(named).await {
    tracing::error!(session_id = %named, draft_id = %draft.draft_id, %error, "draft_sent_wake_failed");
  }
  Ok(())
}

/// Appends one `draft_sent` record to `session_id`, with the items of that session that the send closes.
async fn record_sent(
  features: &FeatureContext,
  session_id: &str,
  mut event: Value,
  sent: &DraftLink,
  close_items: bool,
) -> Result<(), DraftError> {
  let closed = if close_items { closed_items(features, session_id, sent).await } else { None };
  if let Some((_, ids)) = &closed {
    event[event_types::ANSWERED_ITEMS] = json!(ids);
  }
  features
    .store
    .persist_and_broadcast(session_id, event)
    .await
    .map_err(|error| DraftError::Internal(error.to_string()))?;
  if let Some((close, _)) = &closed
    && let Err(error) = (close.notify_answered)(features, session_id).await
  {
    tracing::warn!(session_id, error = %format!("{error:#}"), "draft_close_notice_failed");
  }
  Ok(())
}

/// The items this operator's send closes, with the hook that found them; `None` when it closes none. A failed check
/// closes nothing and never fails the send.
async fn closed_items(
  features: &FeatureContext,
  session_id: &str,
  sent: &DraftLink,
) -> Option<(PageAnswerClose, Vec<String>)> {
  let close = features.hooks.page_answer_close()?;
  match page_close::closed_items(features, &close, session_id, sent).await {
    Ok(ids) => (!ids.is_empty()).then_some((close, ids)),
    Err(error) => {
      let draft_id = sent.draft_id.as_str();
      tracing::warn!(session_id, draft_id, error = %format!("{error:#}"), "draft_close_check_failed");
      None
    }
  }
}

/// The platform that sends the drafts of one name, built from the feature context.
pub fn platform(
  features: &FeatureContext,
  name: &str,
) -> Result<Arc<dyn DraftPlatform>, DraftError> {
  let Some(factory) = features.hooks.draft_platform_factory(name) else {
    return Err(DraftError::Invalid(format!("no draft platform is registered as {name}")));
  };
  let context = DraftContext::new(Arc::clone(&features.config), Arc::clone(&features.credentials));
  factory(&context)
    .map_err(|error| DraftError::Internal(format!("building the {name} draft platform: {error:#}")))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::registration::register_draft;
  use crate::test_support::{self, Reply, SyntheticPlatform};
  use charliebot_core::reply_to::{Kind, Place};
  use charliebot_core::run_token::RunTokenClaims;
  use charliebot_services::caller_identity::CallerIdentity;
  use charliebot_services::draft::{AutomaticSendCheck, NewDraft, OperatorPost};
  use futures_util::future::BoxFuture;

  /// A check that gives the same verdict for every draft.
  struct Fixed(Verdict);

  impl AutomaticSendCheck for Fixed {
    fn check<'a>(
      &'a self,
      _draft: &'a RegisteredDraft,
      _reply_to: &'a ReplyTo,
    ) -> BoxFuture<'a, anyhow::Result<Verdict>> {
      let verdict = self.0.clone();
      Box::pin(async move { Ok(verdict) })
    }
  }

  fn reply_to() -> ReplyTo {
    ReplyTo {
      channel: "C1".to_string(),
      ts: "1700000000.000100".to_string(),
      asker: "the asker".to_string(),
      text: "a question".to_string(),
      place: Place::PublicChannel,
      kind: Kind::Answer,
      sources: vec!["https://example.com/message".to_string()],
      covered: vec!["1700000000.000100".to_string()],
    }
  }

  async fn register(features: &FeatureContext, session_id: &str, reply: Option<ReplyTo>) -> String {
    register_text(features, session_id, "the reply", reply).await
  }

  async fn register_text(
    features: &FeatureContext,
    session_id: &str,
    body: &str,
    reply: Option<ReplyTo>,
  ) -> String {
    register_draft(
      features,
      NewDraft {
        asked_by: None,
        session_id: session_id.to_string(),
        platform: "synthetic".to_string(),
        target: json!({"channel": "C1"}),
        body: body.to_string(),
        replaces: None,
        reply_to: reply,
        actor: ACTOR_SYSTEM,
      },
    )
    .await
    .expect("the draft registers")
  }

  fn logged(features: &FeatureContext, session_id: &str) -> Vec<Value> {
    features
      .store
      .load_chat_events_sync(session_id)
      .unwrap()
      .iter()
      .map(|event| event.to_value())
      .collect()
  }

  fn count(events: &[Value], kind: &str) -> usize {
    events.iter().filter(|event| event["type"] == kind).count()
  }

  #[tokio::test]
  async fn an_automatic_send_posts_the_draft_once_and_logs_it_sent() {
    let platform = SyntheticPlatform::scripted(vec![Reply::sent()]);
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "automatic-send").await;
    let draft_id = register(&features, &session, Some(reply_to())).await;
    let check = Fixed(Verdict::Send);

    let outcome =
      send_draft(&features, &tasks.dispatch, &session, &draft_id, Origin::Automatic(&check))
        .await
        .expect("the automatic send goes out");

    assert!(matches!(outcome, SendOutcome::Sent(_)));
    assert_eq!(platform.calls().len(), 1, "the platform posts the draft once");
    assert_eq!(count(&logged(&features, &session), event_types::DRAFT_SENT), 1);
    let again =
      send_draft(&features, &tasks.dispatch, &session, &draft_id, Origin::Automatic(&check)).await;
    assert!(matches!(again, Err(DraftError::AlreadySent(_))), "a sent draft is not sent again");
    assert_eq!(platform.calls().len(), 1);
  }

  #[tokio::test]
  async fn a_held_automatic_send_posts_and_logs_nothing() {
    let platform = SyntheticPlatform::scripted(Vec::new());
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "automatic-hold").await;
    let draft_id = register(&features, &session, Some(reply_to())).await;
    let before = logged(&features, &session).len();
    let check = Fixed(Verdict::Hold("the operator answered".to_string()));

    let outcome =
      send_draft(&features, &tasks.dispatch, &session, &draft_id, Origin::Automatic(&check))
        .await
        .expect("the held send is not an error");

    assert!(
      matches!(outcome, SendOutcome::Held(held) if held.reason == "the operator answered" && held.posts.is_empty())
    );
    assert!(platform.calls().is_empty(), "a held draft is not posted");
    assert_eq!(logged(&features, &session).len(), before, "a held draft writes no event");
  }

  #[tokio::test]
  async fn a_post_that_slack_already_holds_is_recorded_without_a_second_post() {
    let platform = SyntheticPlatform::scripted(Vec::new());
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "automatic-posted").await;
    let draft_id = register(&features, &session, Some(reply_to())).await;
    let posted = DraftSent {
      sender: "the operator".to_string(),
      url: "https://example.com/posted".to_string(),
    };
    let check = Fixed(Verdict::AlreadyPosted(posted.clone()));

    let outcome =
      send_draft(&features, &tasks.dispatch, &session, &draft_id, Origin::Automatic(&check))
        .await
        .expect("the recorded send goes through");

    assert!(matches!(outcome, SendOutcome::Sent(ref sent) if *sent == posted));
    assert!(platform.calls().is_empty(), "the message is already in Slack, so nothing is posted");
    let events = logged(&features, &session);
    let sent = events.iter().find(|event| event["type"] == event_types::DRAFT_SENT).unwrap();
    assert_eq!(sent["url"], "https://example.com/posted");
  }

  #[tokio::test]
  async fn a_held_agent_send_waits_for_one_operator_click_and_the_click_sends_it_once() {
    let held = Held {
      reason: "the operator posted in this conversation after the message it answers".to_string(),
      posts: vec![OperatorPost {
        at: "2026-12-12T09:00:00Z".to_string(),
        url: "https://chat.example/archives/C1/p1".to_string(),
        text: "I will review it".to_string(),
      }],
    };
    let platform = SyntheticPlatform::holding(held.clone());
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "agent-hold-click").await;
    let body = format!("{AI_AUTO_REPLY_PREFIX} the reply");
    let draft_id = register_text(&features, &session, &body, None).await;
    let agent = CallerIdentity::Agent {
      claims: RunTokenClaims {
        session_id: session.clone(),
        run_id: "run-1".to_string(),
        agent: "synthetic".to_string(),
      },
    };
    let answered = "1700000000.000100";

    let outcome = send_draft(
      &features,
      &tasks.dispatch,
      &session,
      &draft_id,
      Origin::Caller { caller: &agent, answers: Some(answered) },
    )
    .await
    .expect("the held agent send is not an error");

    assert!(matches!(outcome, SendOutcome::Held(ref got) if *got == held));
    assert!(platform.calls().is_empty(), "a held agent send posts nothing");
    assert_eq!(platform.answer_checks(), vec![Some(answered.to_string())]);
    assert_eq!(count(&logged(&features, &session), event_types::DRAFT_SENT), 0);

    let operator = CallerIdentity::Operator;
    let click = send_draft(
      &features,
      &tasks.dispatch,
      &session,
      &draft_id,
      Origin::Caller { caller: &operator, answers: None },
    )
    .await
    .expect("the operator's click sends the held draft");

    assert!(matches!(click, SendOutcome::Sent(_)));
    assert_eq!(platform.calls().len(), 1, "the click posts the draft once");
    assert_eq!(count(&logged(&features, &session), event_types::DRAFT_SENT), 1);

    let again = send_draft(
      &features,
      &tasks.dispatch,
      &session,
      &draft_id,
      Origin::Caller { caller: &operator, answers: None },
    )
    .await;
    assert!(matches!(again, Err(DraftError::AlreadySent(_))), "a sent draft is not clicked again");
    assert_eq!(platform.calls().len(), 1);
    assert_eq!(platform.answer_checks().len(), 1, "the click checks no answer");
  }

  #[tokio::test]
  async fn an_automatic_send_of_a_draft_without_reply_to_is_refused_before_the_check() {
    let platform = SyntheticPlatform::scripted(Vec::new());
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "automatic-no-reply").await;
    let draft_id = register(&features, &session, None).await;
    let check = Fixed(Verdict::Send);

    let error =
      send_draft(&features, &tasks.dispatch, &session, &draft_id, Origin::Automatic(&check))
        .await
        .expect_err("only a reply may be sent by the program");

    assert!(matches!(error, DraftError::Internal(ref detail) if detail.contains("no reply_to")));
    assert!(platform.calls().is_empty());
  }

  #[tokio::test]
  async fn an_automatic_send_does_not_post_again_after_an_unknown_outcome() {
    let platform =
      SyntheticPlatform::scripted(vec![Reply::unknown("timed out"), Reply::rejected("refused")]);
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "automatic-unknown").await;
    let draft_id = register(&features, &session, Some(reply_to())).await;
    let check = Fixed(Verdict::Send);
    let operator = CallerIdentity::Operator;
    let automatic =
      || send_draft(&features, &tasks.dispatch, &session, &draft_id, Origin::Automatic(&check));

    assert!(matches!(automatic().await, Err(DraftError::Failed(_))));
    assert!(matches!(automatic().await, Ok(SendOutcome::Held(_))));
    // A later refusal says nothing about the earlier post.
    let click = Origin::Caller { caller: &operator, answers: None };
    let clicked = send_draft(&features, &tasks.dispatch, &session, &draft_id, click).await;
    assert!(matches!(clicked, Err(DraftError::Failed(_))));
    assert!(matches!(automatic().await, Ok(SendOutcome::Held(_))));
    assert_eq!(platform.calls().len(), 2);
    // The card keeps saying that the message may be out.
    let events = features.store.load_all_facts_view_sync(&session).unwrap();
    let state = log::state(events.iter(), &draft_id).map(|(_, state)| state);
    assert!(matches!(state, Some(log::DraftState::Unknown { .. })), "{state:?}");
  }

  #[tokio::test]
  async fn a_failed_automatic_post_logs_the_failure_and_leaves_the_draft_sendable() {
    let platform = SyntheticPlatform::scripted(vec![
      Reply::rejected("the platform refused the post"),
      Reply::sent(),
    ]);
    let (_home, features, tasks) = test_support::home(Arc::clone(&platform));
    let session = test_support::create_session(&features, "automatic-failed").await;
    let draft_id = register(&features, &session, Some(reply_to())).await;
    let check = Fixed(Verdict::Send);

    let failed =
      send_draft(&features, &tasks.dispatch, &session, &draft_id, Origin::Automatic(&check)).await;

    assert!(matches!(failed, Err(DraftError::Failed(_))));
    let events = logged(&features, &session);
    assert_eq!(count(&events, event_types::DRAFT_FAILED), 1);
    assert_eq!(count(&events, event_types::DRAFT_SENT), 0);
    let retried =
      send_draft(&features, &tasks.dispatch, &session, &draft_id, Origin::Automatic(&check))
        .await
        .expect("the draft is still sendable after a failed post");
    assert!(matches!(retried, SendOutcome::Sent(_)));
  }
}
