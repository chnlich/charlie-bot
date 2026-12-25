//! The list page's template context: the derived messages in their groups, each row's data and actions, the rule list,
//! and the header's automatic-reply state. The page reads the log through [`crate::derive`], the rule file and the
//! state it is given, and no other store.

use anyhow::Context;
use charliebot_cli_common::draft::REGISTER_PATH;
use charliebot_core::reply_to::Place;
use charliebot_services::auto_reply::AutomaticState;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde_json::{Value, json};

use crate::paths;
use crate::{Message, NeedsKind, State};

/// The template context of the list page of `session_id`. `messages` are in list order, and each group keeps that order.
/// `automatic` is the header's state: whether the session's automatic replies are on, and the places that send by
/// themselves.
pub fn context(
  session_id: &str,
  messages: &[Message],
  rules: &[String],
  automatic: &AutomaticState,
  zone: &TimeZone,
) -> anyhow::Result<Value> {
  let mut needs = Vec::new();
  let mut drafts = Vec::new();
  let mut answered = Vec::new();
  let mut no_reply = Vec::new();
  for message in messages {
    let row = row(session_id, message, zone)?;
    match message.state {
      State::NeedsOperator(_) => needs.push(row),
      State::DraftToSend => drafts.push(row),
      State::Answered => answered.push(row),
      State::NoReply => no_reply.push(row),
    }
  }
  Ok(json!({
    "session_id": session_id,
    "paths": {
      "register": REGISTER_PATH,
      "seen": paths::seen_link(session_id),
      "rules": paths::rules_link(session_id),
      "remove": paths::RULE_REMOVE_PATH,
      "send_template": paths::send_link(session_id, "{draft_id}"),
    },
    "groups": {"needs": needs, "drafts": drafts, "answered": answered, "no_reply": no_reply},
    "rules": rules.iter().map(|rule| json!({"text": rule})).collect::<Vec<Value>>(),
    "automatic": {
      "on": automatic.enabled,
      "places": automatic.places.iter().map(|place| place_plural(*place)).collect::<Vec<_>>(),
    },
  }))
}

/// One message's row: who asked, where, when, the text, the AI's draft, and the actions the row offers.
fn row(session_id: &str, message: &Message, zone: &TimeZone) -> anyhow::Result<Value> {
  let moment = Timestamp::from_second(message.slack_ts.trunc() as i64)
    .with_context(|| format!("message {} is outside the calendar", message.key.ts))?;
  let time = moment.to_zoned(zone.clone()).strftime("%b %-d, %H:%M").to_string();
  let draft = message.draft.as_ref().map(|draft| {
    json!({
      "id": draft.draft_id,
      "body": draft.body,
      "send_path": paths::send_link(session_id, &draft.draft_id),
    })
  });
  let target_thread = match message.place {
    Place::Dm => Value::Null,
    Place::PublicChannel | Place::PrivateChannel | Place::GroupDm => {
      json!(correction_thread(message))
    }
  };
  Ok(json!({
    "channel": message.key.channel,
    "ts": message.key.ts,
    "asker": message.asker,
    "place": place_label(message.place),
    "time": time,
    "text": message.text,
    "tag": tag(message.state).map(|(label, class)| json!({"label": label, "class": class})),
    "handled": message.handled,
    "slack_link": charliebot_core::slack_permalink::message_link(&message.key.channel, &message.record_ts),
    "draft": draft,
    "sources": message.sources,
    "send": message.state == State::DraftToSend,
    "may_be_out": message.draft.as_ref().is_some_and(|draft| draft.may_be_out),
    "target_thread": target_thread,
  }))
}

/// The label and colour class of a row's state. A row with no reply needed carries none.
fn tag(state: State) -> Option<(&'static str, &'static str)> {
  match state {
    State::NeedsOperator(NeedsKind::NeedsOperator) => Some(("Only you can decide", "amb")),
    State::NeedsOperator(NeedsKind::Sensitive) => Some(("Sensitive, not answered", "red")),
    State::NeedsOperator(NeedsKind::External) => Some(("From outside, not answered", "red")),
    State::NeedsOperator(NeedsKind::Undecided) => Some(("No reply could be written", "red")),
    State::DraftToSend => Some(("Waiting for your click", "amb")),
    State::Answered => Some(("Answered", "grn")),
    State::NoReply => None,
  }
}

fn place_label(place: Place) -> &'static str {
  match place {
    Place::PublicChannel => "public channel",
    Place::PrivateChannel => "private channel",
    Place::GroupDm => "group message",
    Place::Dm => "direct message",
  }
}

/// A place's name in the header, where the switch says the drafts that go out by themselves land.
fn place_plural(place: Place) -> &'static str {
  match place {
    Place::PublicChannel => "public channels",
    Place::PrivateChannel => "private channels",
    Place::GroupDm => "group messages",
    Place::Dm => "direct messages",
  }
}

/// The Slack thread a correction posts into: the thread that the draft's reply goes to, else the record's own time (the
/// thread parent for a thread burst, else the asking message), which starts a thread of its own when the draft names no thread or the row has no draft.
fn correction_thread(message: &Message) -> &str {
  message.draft.as_ref().and_then(|draft| draft.thread.as_deref()).unwrap_or(&message.record_ts)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{Draft, MessageKey};

  fn automatic_off() -> AutomaticState {
    AutomaticState { enabled: false, places: Vec::new() }
  }

  fn message(ts: &str, state: State, handled: bool) -> Message {
    Message {
      key: MessageKey { channel: "C1".to_string(), ts: ts.to_string() },
      asker: "Colleague A".to_string(),
      text: "Can we have 8 GPUs next week?".to_string(),
      place: Place::Dm,
      sources: Vec::new(),
      record_ts: ts.to_string(),
      state,
      draft: None,
      handled,
      slack_ts: ts.parse().expect("fixture ts is a number"),
    }
  }

  fn ids(rows: &Value) -> Vec<String> {
    rows
      .as_array()
      .expect("rows are an array")
      .iter()
      .map(|row| row["ts"].as_str().expect("ts is text").to_string())
      .collect()
  }

  #[test]
  fn each_message_appears_once_in_its_group_in_list_order() {
    let messages = vec![
      message("300.1", State::NeedsOperator(NeedsKind::NeedsOperator), false),
      message("200.1", State::NeedsOperator(NeedsKind::Sensitive), false),
      message("100.1", State::DraftToSend, false),
      message("090.1", State::Answered, false),
      message("080.1", State::NoReply, false),
    ];
    let context = context("s1", &messages, &[], &automatic_off(), &TimeZone::UTC).expect("context");
    let groups = &context["groups"];
    assert_eq!(ids(&groups["needs"]), vec!["300.1", "200.1"]);
    assert_eq!(ids(&groups["drafts"]), vec!["100.1"]);
    assert_eq!(ids(&groups["answered"]), vec!["090.1"]);
    assert_eq!(ids(&groups["no_reply"]), vec!["080.1"]);
  }

  #[test]
  fn a_handled_message_keeps_its_group_and_says_so() {
    let messages = vec![message("300.1", State::NeedsOperator(NeedsKind::NeedsOperator), true)];
    let context = context("s1", &messages, &[], &automatic_off(), &TimeZone::UTC).expect("context");
    let row = &context["groups"]["needs"][0];
    assert_eq!(row["handled"], json!(true));
    assert_eq!(row["tag"]["label"], json!("Only you can decide"));
  }

  #[test]
  fn a_draft_row_carries_its_send_path_and_the_answer_link_names_the_message() {
    let mut draft_message = message("100.5", State::DraftToSend, false);
    draft_message.place = Place::PublicChannel;
    draft_message.draft = Some(Draft {
      draft_id: "d1".to_string(),
      body: "[AI auto reply] Yes.".to_string(),
      sent: false,
      may_be_out: false,
      thread: None,
    });
    let context =
      context("s1", &[draft_message], &[], &automatic_off(), &TimeZone::UTC).expect("context");
    let row = &context["groups"]["drafts"][0];
    assert_eq!(row["send"], json!(true));
    assert_eq!(row["draft"]["send_path"], json!("/api/sessions/s1/drafts/d1/send"));
    assert_eq!(row["slack_link"], json!("https://slack.com/archives/C1/p1005"));
    assert_eq!(row["target_thread"], json!("100.5"));
  }

  fn draft_in(thread: Option<&str>) -> Option<Draft> {
    Some(Draft {
      draft_id: "d1".to_string(),
      body: "[AI auto reply] Yes.".to_string(),
      sent: false,
      may_be_out: false,
      thread: thread.map(str::to_string),
    })
  }

  #[test]
  fn each_row_of_a_thread_keeps_its_own_text_and_draft_for_the_correction() {
    let burst = |ts: &str, text: &str, body: &str| {
      let mut burst = message(ts, State::DraftToSend, false);
      burst.place = Place::PublicChannel;
      burst.text = text.to_string();
      burst.draft = Some(Draft {
        draft_id: format!("d{ts}"),
        body: body.to_string(),
        sent: false,
        may_be_out: false,
        thread: Some("1000.0".to_string()),
      });
      burst
    };
    let messages = vec![
      burst("1000.9", "and when does it ship?", "[AI auto reply] later"),
      burst("1000.5", "what are the release notes?", "[AI auto reply] first"),
    ];

    let context = context("s1", &messages, &[], &automatic_off(), &TimeZone::UTC).expect("context");
    let rows = context["groups"]["drafts"].as_array().expect("draft rows are an array");

    assert_eq!(rows.len(), 2, "two bursts of one thread are two rows");
    assert_eq!(rows[0]["ts"], json!("1000.9"));
    assert_eq!(rows[0]["text"], json!("and when does it ship?"));
    assert_eq!(rows[0]["draft"]["id"], json!("d1000.9"));
    assert_eq!(rows[0]["draft"]["body"], json!("[AI auto reply] later"));
    assert_eq!(rows[0]["target_thread"], json!("1000.0"));
    assert_eq!(rows[1]["ts"], json!("1000.5"));
    assert_eq!(rows[1]["text"], json!("what are the release notes?"));
    assert_eq!(rows[1]["draft"]["id"], json!("d1000.5"));
    assert_eq!(rows[1]["draft"]["body"], json!("[AI auto reply] first"));
    assert_eq!(rows[1]["target_thread"], json!("1000.0"));
  }

  #[test]
  fn a_thread_row_without_a_draft_links_and_corrects_into_the_thread() {
    let events = [crate::fixtures::thread_skipped("1000.0", &["1000.5"], "sensitive")];
    let mut messages = crate::derive(&events).expect("the log derives");
    messages[0].place = Place::PublicChannel;

    let context = context("s1", &messages, &[], &automatic_off(), &TimeZone::UTC).expect("context");
    let row = &context["groups"]["needs"][0];

    assert_eq!(row["ts"], json!("1000.5"));
    assert_eq!(row["slack_link"], json!("https://slack.com/archives/D1/p10000"));
    assert_eq!(row["target_thread"], json!("1000.0"));
  }

  #[test]
  fn a_correction_in_a_thread_posts_to_the_thread_parent() {
    let mut reply = message("100.5", State::DraftToSend, false);
    reply.place = Place::PublicChannel;
    reply.draft = draft_in(Some("100.0"));
    let context = context("s1", &[reply], &[], &automatic_off(), &TimeZone::UTC).expect("context");
    assert_eq!(context["groups"]["drafts"][0]["target_thread"], json!("100.0"));
  }

  #[test]
  fn the_header_carries_the_switch_and_the_places_that_send_by_themselves() {
    let on = AutomaticState { enabled: true, places: vec![Place::PublicChannel, Place::Dm] };
    let page = context("s1", &[], &[], &on, &TimeZone::UTC).expect("context");
    assert_eq!(page["automatic"]["on"], json!(true));
    assert_eq!(page["automatic"]["places"].as_array().map(Vec::len), Some(2));
    let off = context("s1", &[], &[], &automatic_off(), &TimeZone::UTC).expect("context");
    assert_eq!(off["automatic"]["on"], json!(false));
    assert_eq!(off["automatic"]["places"], json!([]));
  }

  #[test]
  fn a_correction_of_a_top_level_message_posts_to_that_message() {
    let mut top = message("100.5", State::DraftToSend, false);
    top.place = Place::GroupDm;
    top.draft = draft_in(None);
    let mut without_draft = message("200.5", State::NeedsOperator(NeedsKind::NeedsOperator), false);
    without_draft.place = Place::PrivateChannel;
    let context =
      context("s1", &[top, without_draft], &[], &automatic_off(), &TimeZone::UTC).expect("context");
    assert_eq!(context["groups"]["drafts"][0]["target_thread"], json!("100.5"));
    assert_eq!(context["groups"]["needs"][0]["target_thread"], json!("200.5"));
  }

  #[test]
  fn a_dm_correction_keeps_its_target() {
    let dm = message("300.5", State::NeedsOperator(NeedsKind::NeedsOperator), false);
    let context = context("s1", &[dm], &[], &automatic_off(), &TimeZone::UTC).expect("context");
    assert_eq!(context["groups"]["needs"][0]["target_thread"], Value::Null);
  }
}
