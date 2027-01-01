//! The draft commands' shared registration, send and withdrawal routes, the `draft withdraw` subcommand, and what a
//! command does with a draft once it registers.

use std::time::Duration;

use clap::Subcommand;
use serde_json::{Value, json};

use crate::exit::CliExit;
use crate::fields::SESSION_ID;
use crate::wire::Method;
use crate::{client, json_out, resolve, route};

/// The internal route that registers a draft.
pub const REGISTER_PATH: &str = "/api/internal/drafts";

/// The read a draft's card is drawn from.
pub const READ_PATH: &str = "/api/sessions/{session_id}/drafts/{draft_id}";

/// The route that sends a registered draft.
pub const SEND_PATH: &str = "/api/sessions/{session_id}/drafts/{draft_id}/send";

/// The route that withdraws an unsent draft.
pub const WITHDRAW_PATH: &str = "/api/sessions/{session_id}/drafts/{draft_id}/withdraw";

/// The route that answers whether an event is the operator's own message, with the messages around it and
/// what the operator was looking at.
pub const ASKED_PATH: &str = "/api/internal/drafts/asked-by";

/// The registration payload's field names that belong to the draft alone. The session field comes from `crate::fields`.
/// The `charliebot-drafts` package's register route declares the same names, and its draft events carry them.
pub const PLATFORM: &str = "platform";
pub const TARGET: &str = "target";
pub const BODY: &str = "body";
pub const REPLACES: &str = "replaces";
/// The optional Slack message an AI reply answers. The `charliebot-drafts` package validates its shape.
pub const REPLY_TO: &str = "reply_to";
/// The event index of the operator's message that asked for the draft, as `session dialog` prints it. The server
/// checks it.
pub const ASKED_BY: &str = "asked_by";
/// The send answer's and the readback's line about who waits for a reply to the sent message.
pub const REPLY_LINE: &str = "reply_line";
/// The draft's id: the registration returns it, and the send route and the draft events name it.
pub const DRAFT_ID: &str = "draft_id";

/// What `draft` does besides registering, shared by the platforms' `draft` verbs.
#[derive(Subcommand)]
pub enum DraftAction {
  /// Withdraw an unsent draft, so that it can never be sent
  Withdraw {
    /// The full draft id that the registration returned
    #[arg(value_name = "DRAFT_ID")]
    draft_id: String,
    /// The session that registered the draft, when it is not this one
    #[arg(long, value_name = "SESSION_ID")]
    session: Option<String>,
  },
}

/// Runs one [`DraftAction`] and prints the server's answer.
pub fn run(action: &DraftAction) -> Result<(), CliExit> {
  let DraftAction::Withdraw { draft_id, session } = action;
  let session_id = resolve::resolve_read_from_env(session.as_deref())?;
  let path = route::fill(WITHDRAW_PATH, &[&session_id, draft_id]);
  let answer = client::post(&path, json!({}), None, &[])?;
  print!("{}", json_out::render(&answer, None));
  Ok(())
}

/// What the command does with a draft once it registers.
#[derive(Clone, Copy)]
pub enum AfterRegister<'a> {
  /// Leave it on its card: only the operator's click was ever to send it.
  Wait,
  /// Send it. `answers` names the message that the body answers, and the send carries it.
  Send { answers: Option<&'a str> },
  /// The server reads a decision before sending it. Allow the read its full budget.
  ReadDecision(Duration),
  /// Leave a draft that could go out without a click on its card, and print `reason`.
  Hold { reason: &'a str },
}

/// Registers a draft, then does what `next` says.
///
/// `asked_by` names the operator's message that asks for this one; the draft stores it, and the server's send rests on
/// it. Without it, the server holds the send for the operator's click when the operator has posted there since the
/// answered message.
///
/// The caller validates the target and reads the body first: a failed validation never reaches this call, so an
/// unparseable target registers nothing. A sent or held draft prints one readback with its card and message links.
pub fn register(
  platform: &str,
  target: Value,
  body: String,
  replaces: Option<&str>,
  asked_by: Option<u64>,
  next: AfterRegister<'_>,
) -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(None)?;
  let post = |endpoint: &str, payload: Value| {
    if let AfterRegister::ReadDecision(budget) = next
      && endpoint != REGISTER_PATH
    {
      return client::call_typed_within(
        Method::Post,
        endpoint,
        Some(&payload),
        None,
        &[],
        budget + crate::timeouts::HTTP_INTERNAL_API_TIMEOUT,
      );
    }
    client::post(endpoint, payload, None, &[])
  };
  let mut payload = json!({
    (SESSION_ID): session_id,
    (PLATFORM): platform,
    (TARGET): target,
    (BODY): body,
    (REPLACES): replaces,
  });
  if let Some(asked_by) = asked_by {
    payload[ASKED_BY] = json!(asked_by);
  }
  let readback = register_draft(&session_id, payload, next, post)?;
  print!("{}", json_out::render(&readback, None));
  Ok(())
}

fn register_draft(
  session_id: &str,
  payload: Value,
  next: AfterRegister<'_>,
  mut post: impl FnMut(&str, Value) -> Result<Value, CliExit>,
) -> Result<Value, CliExit> {
  let registered = post(REGISTER_PATH, payload)?;
  let draft_id = registered[DRAFT_ID].as_str().expect("draft registration returns a draft_id");
  let card = registered["card"].as_str().expect("draft registration returns a card link");
  let answers = match next {
    AfterRegister::Wait => return Ok(registered),
    AfterRegister::Send { answers } => answers,
    AfterRegister::ReadDecision(_) => None,
    AfterRegister::Hold { reason } => return Ok(held_readback(draft_id, card, reason, json!([]))),
  };
  let send_path = route::fill(SEND_PATH, &[session_id, draft_id]);
  let send_body = match answers {
    Some(answers) => json!({"answers": answers}),
    None => json!({}),
  };
  let sent = match post(&send_path, send_body) {
    Ok(sent) => sent,
    Err(mut error) => {
      let failure = error.body.as_object_mut().expect("CLI failures carry an object body");
      failure.insert(DRAFT_ID.to_string(), json!(draft_id));
      failure.insert("card".to_string(), json!(card));
      // The registration already changed the session, and this command cannot tell whether the platform took the
      // message. The failure reports its effect as unknown and names the card to check before a click.
      failure.insert("effect".to_string(), json!("unknown"));
      return Err(error);
    }
  };
  if sent["outcome"] == "held" {
    let reason = sent["reason"].as_str().expect("a held send response returns a reason");
    return Ok(held_readback(draft_id, card, reason, sent["posts"].clone()));
  }
  let sender = sent["sender"].as_str().expect("draft send response returns a sender");
  let url = sent["url"].as_str().expect("draft send response returns a message link");
  let mut readback = json!({
    (DRAFT_ID): draft_id,
    "card": card,
    "outcome": "sent",
    "sender": sender,
    "url": url,
  });
  if let Some(line) = sent.get(REPLY_LINE) {
    readback[REPLY_LINE] = line.clone();
  }
  Ok(readback)
}

/// The readback of a draft that the command would have sent, and that waits for the operator's click.
fn held_readback(draft_id: &str, card: &str, reason: &str, posts: Value) -> Value {
  json!({
    (DRAFT_ID): draft_id,
    "card": card,
    "outcome": "held",
    "sent": false,
    "reason": reason,
    "posts": posts,
  })
}

#[cfg(test)]
mod tests {
  use charliebot_core::event_types::AI_AUTO_REPLY_PREFIX;
  use serde_json::json;

  use super::*;

  fn payload(body: impl Into<String>) -> Value {
    json!({"session_id": "session-1", "platform": "slack", "target": {"channel": "C1"}, "body": body.into()})
  }

  fn registered() -> Value {
    json!({"draft_id": "draft-1", "card": "/?session=session-1#draft-draft-1"})
  }

  #[test]
  fn a_prefixed_draft_registers_then_sends_and_returns_both_links() {
    let body = format!("{AI_AUTO_REPLY_PREFIX} Hello");
    let mut requests = Vec::new();

    let readback = register_draft(
      "session-1",
      payload(body.clone()),
      AfterRegister::Send { answers: Some("1700000000.000100") },
      |path, payload| {
        requests.push((path.to_string(), payload));
        match path {
          REGISTER_PATH => Ok(registered()),
          _ => Ok(json!({"sender": "U-SYNTHETIC", "url": "https://chat.example/message/1"})),
        }
      },
    )
    .unwrap();

    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].0, REGISTER_PATH);
    assert_eq!(requests[0].1["body"], body);
    assert_eq!(requests[1].0, "/api/sessions/session-1/drafts/draft-1/send");
    assert_eq!(requests[1].1, json!({"answers": "1700000000.000100"}));
    assert_eq!(
      readback,
      json!({
        "draft_id": "draft-1",
        "card": "/?session=session-1#draft-draft-1",
        "outcome": "sent",
        "sender": "U-SYNTHETIC",
        "url": "https://chat.example/message/1",
      })
    );
  }

  #[test]
  fn a_draft_that_waits_registers_without_sending() {
    let mut requests = Vec::new();

    let readback =
      register_draft("session-1", payload("Hello"), AfterRegister::Wait, |path, payload| {
        requests.push((path.to_string(), payload));
        Ok(registered())
      })
      .unwrap();

    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, REGISTER_PATH);
    assert_eq!(readback, registered());
  }

  #[test]
  fn a_failed_auto_send_keeps_the_card_link_in_a_nonzero_failure() {
    let mut requests = Vec::new();

    let error = register_draft(
      "session-1",
      payload(format!("{AI_AUTO_REPLY_PREFIX} Hello")),
      AfterRegister::Send { answers: Some("1700000000.000100") },
      |path, payload| {
        requests.push((path.to_string(), payload));
        match path {
          REGISTER_PATH => Ok(registered()),
          _ => Err(CliExit::contract(
            json!({"error": "send refused", "code": "server_error", "effect": "none"}),
            1,
          )),
        }
      },
    )
    .unwrap_err();

    assert_eq!(requests.len(), 2);
    assert_eq!(error.code, 1);
    assert_eq!(error.body["error"], "send refused");
    assert_eq!(error.body["draft_id"], "draft-1");
    assert_eq!(error.body["card"], "/?session=session-1#draft-draft-1");
    assert_eq!(error.body["effect"], "unknown");
  }

  #[test]
  fn a_held_send_reads_back_as_not_sent_with_the_posts_that_hold_it() {
    let posts = json!([{"at": "2026-12-12T09:00:00Z", "url": "https://chat.example/p1", "text": "I will look"}]);
    let mut requests = Vec::new();

    let readback = register_draft(
      "session-1",
      payload(format!("{AI_AUTO_REPLY_PREFIX} Hello")),
      AfterRegister::Send { answers: Some("1700000000.000100") },
      |path, payload| {
        requests.push((path.to_string(), payload));
        match path {
          REGISTER_PATH => Ok(registered()),
          _ => {
            Ok(json!({"outcome": "held", "reason": "the operator posted", "posts": posts.clone()}))
          }
        }
      },
    )
    .expect("a held draft is registered, so the command succeeds");

    assert_eq!(requests.len(), 2, "the held send is still asked of the server");
    assert_eq!(
      requests[1].1["answers"], "1700000000.000100",
      "the send names the answered message"
    );
    assert_eq!(
      readback,
      json!({
        "draft_id": "draft-1",
        "card": "/?session=session-1#draft-draft-1",
        "outcome": "held",
        "sent": false,
        "reason": "the operator posted",
        "posts": posts,
      })
    );
  }
}
