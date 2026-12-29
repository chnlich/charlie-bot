//! The list page's template context: the derived messages in their groups, each row's data and actions, the rule list,
//! and the header's automatic-reply state. The page reads the log through [`crate::record::derive`], the rule file and the
//! state it is given, and no other store.

use std::collections::BTreeMap;

use anyhow::Context;
use charliebot_cli_common::draft::{REGISTER_PATH, SEND_PATH};
use charliebot_core::reply_to::Place;
use charliebot_core::slack_permalink;
use charliebot_services::auto_reply::AutomaticState;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde_json::{Value, json};

use crate::paths::{self, session_link};
use crate::record::{Message, State};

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
  let mut groups: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
  for message in messages {
    let (group, tag) = group_and_tag(message.state);
    groups.entry(group).or_default().push(row(session_id, message, tag, zone)?);
  }
  let places = automatic.places.iter().map(|place| format!("{}s", place_label(*place)));
  Ok(json!({
    "session_id": session_id,
    "paths": {
      "register": REGISTER_PATH,
      "seen": session_link(paths::SEEN_PATH, session_id),
      "rules": session_link(paths::RULES_PATH, session_id),
      "remove": paths::RULE_REMOVE_PATH,
      "send_template": session_link(SEND_PATH, session_id),
    },
    "groups": groups,
    "rules": rules,
    "automatic": {"on": automatic.enabled, "places": places.collect::<Vec<_>>()},
  }))
}

/// One message's row: who asked, where, when, the text, the AI's draft, and the actions the row offers. `tag` is the
/// label and colour class of its state.
fn row(
  session_id: &str,
  message: &Message,
  tag: Option<(&str, &str)>,
  zone: &TimeZone,
) -> anyhow::Result<Value> {
  let channel = &message.key.channel;
  let moment = Timestamp::from_second(message.slack_ts.trunc() as i64)
    .with_context(|| format!("message {} is outside the calendar", message.key.ts))?;
  let draft = message.draft.as_ref();
  // A correction posts into the thread that the draft's reply goes to, else to the record's own time: the thread parent
  // for a thread burst, else the asking message, which starts a thread of its own. A DM keeps its target.
  let thread = draft.and_then(|draft| draft.thread.as_ref()).unwrap_or(&message.record_ts);
  Ok(json!({
    "channel": channel,
    "ts": message.key.ts,
    "asker": message.asker,
    "place": place_label(message.place),
    "time": moment.to_zoned(zone.clone()).strftime("%b %-d, %H:%M").to_string(),
    "text": message.text,
    "tag": tag.map(|(label, class)| json!({"label": label, "class": class})),
    "handled": message.handled,
    "slack_link": slack_permalink::message_link(channel, &message.record_ts),
    "draft": draft.map(|draft| json!({
      "id": draft.draft_id,
      "body": draft.body,
      "send_path": session_link(SEND_PATH, session_id).replace("{draft_id}", &draft.draft_id),
    })),
    "sources": message.sources,
    "send": message.state == State::DraftToSend,
    "may_be_out": draft.is_some_and(|draft| draft.may_be_out),
    "target_thread": (message.place != Place::Dm).then_some(thread),
  }))
}

/// The group that lists a state, and the label and colour class of its rows. A row with no reply needed carries no tag.
fn group_and_tag(state: State) -> (&'static str, Option<(&'static str, &'static str)>) {
  match state {
    State::NeedsOperator => ("needs", Some(("Only you can decide", "amb"))),
    State::Sensitive => ("needs", Some(("Sensitive, not answered", "red"))),
    State::External => ("needs", Some(("From outside, not answered", "red"))),
    State::Undecided => ("needs", Some(("No reply could be written", "red"))),
    State::DraftToSend => ("drafts", Some(("Waiting for your click", "amb"))),
    State::Answered => ("answered", Some(("Answered", "grn"))),
    State::NoReply => ("no_reply", None),
  }
}

/// A place's name on a row. The header names the places that send by themselves in the plural, with an `s`.
fn place_label(place: Place) -> &'static str {
  match place {
    Place::PublicChannel => "public channel",
    Place::PrivateChannel => "private channel",
    Place::GroupDm => "group message",
    Place::Dm => "direct message",
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::fixtures::{draft, in_thread, seen, sent, skipped};
  use crate::record::derive;

  fn context_of(events: &[Value], automatic: AutomaticState) -> Value {
    context("s1", &derive(events).unwrap(), &[], &automatic, &TimeZone::UTC).unwrap()
  }

  #[test]
  fn each_state_has_its_group_and_its_tag() {
    let events = [
      draft("d1", "needs_operator", &["1.0"]),
      seen("1.0"),
      skipped("sensitive", &["2.0"]),
      skipped("external", &["3.0"]),
      skipped("undecided", &["4.0"]),
      draft("d5", "answer", &["5.0"]),
      draft("d6", "answer", &["6.0"]),
      sent("d6"),
      skipped("no_reply", &["7.0"]),
    ];
    let page = context_of(&events, AutomaticState { enabled: false, places: Vec::new() });
    let rows = |group: &str| {
      let rows = page["groups"][group].as_array().unwrap().iter();
      let row = |row: &Value| json!([row["ts"], row["tag"]["label"], row["handled"], row["send"]]);
      rows.map(row).collect::<Vec<Value>>()
    };
    assert_eq!(
      rows("needs"),
      [
        json!(["1.0", "Only you can decide", true, false]),
        json!(["2.0", "Sensitive, not answered", false, false]),
        json!(["3.0", "From outside, not answered", false, false]),
        json!(["4.0", "No reply could be written", false, false]),
      ]
    );
    assert_eq!(rows("drafts"), [json!(["5.0", "Waiting for your click", false, true])]);
    assert_eq!(rows("answered"), [json!(["6.0", "Answered", false, false])]);
    assert_eq!(rows("no_reply"), [json!(["7.0", null, false, false])]);
    assert_eq!(
      page["groups"]["drafts"][0]["draft"]["send_path"],
      "/api/sessions/s1/drafts/d5/send"
    );
  }

  #[test]
  fn a_correction_posts_into_the_conversation_of_the_asking_message() {
    let answer = || draft("d1", "answer", &["1000.5"]);
    let held = || skipped("sensitive", &["1000.5"]);
    for (place, event, thread, link) in [
      ("public_channel", in_thread(answer()), json!("1000.0"), "p10000"),
      ("private_channel", in_thread(held()), json!("1000.0"), "p10000"),
      ("group_dm", answer(), json!("1000.5"), "p10005"),
      ("public_channel", held(), json!("1000.5"), "p10005"),
      ("dm", in_thread(answer()), Value::Null, "p10000"),
    ] {
      let mut messages = derive(&[event]).unwrap();
      messages[0].place = serde_json::from_value(json!(place)).unwrap();
      let row = row("s1", &messages[0], None, &TimeZone::UTC).unwrap();
      assert_eq!(row["target_thread"], thread, "{place}");
      assert_eq!(row["slack_link"], format!("https://slack.com/archives/D1/{link}"), "{place}");
    }
  }

  #[test]
  fn the_header_names_the_places_that_send_by_themselves() {
    let places = vec![Place::PublicChannel, Place::PrivateChannel, Place::GroupDm, Place::Dm];
    let page = context_of(&[], AutomaticState { enabled: true, places });
    let names = ["public channels", "private channels", "group messages", "direct messages"];
    assert_eq!(page["automatic"], json!({"on": true, "places": names}));
  }
}
