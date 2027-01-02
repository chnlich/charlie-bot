use charliebot_core::click_headers::{DIFF_COMMENTS_PREFIX, STATUS_CLICK};
use charliebot_core::{event_types, page_answer_message};
use charliebot_store::ChatEvent;
use charliebot_store::control_events::{ACTOR_FIELD, ACTOR_USER, SOURCE_SESSION_ID_FIELD};

fn typed(event: &ChatEvent) -> bool {
  let field = |key| event.get(key).and_then(ChatEvent::as_str);
  field("type") == Some(event_types::USER)
    && field(ACTOR_FIELD) == Some(ACTOR_USER)
    && field(event_types::REQUEST_ID).is_some()
    && field(event_types::INPUT_MODE) != Some("talk")
    && field(event_types::FROM_SESSION).is_none()
    && !switch_check(event)
}

fn switch_check(event: &ChatEvent) -> bool {
  let field = |key| event.get(key).and_then(ChatEvent::as_str);
  let (Some(id), Some(session)) = (field(event_types::REQUEST_ID), field(SOURCE_SESSION_ID_FIELD))
  else {
    return false;
  };
  [event_types::SWITCH_PROBE_REQUEST_PREFIX, event_types::SWITCH_CHAT_CHECK_REQUEST_PREFIX]
    .iter()
    .any(|prefix| event_types::is_switch_check_request(id, prefix, session))
}

pub fn dialog(event: &ChatEvent) -> Option<String> {
  let text = event.get("content")?.as_str()?;
  if typed(event) {
    let (_, body) = extract(text);
    return (!body.is_empty()).then(|| format!("User: {body}\n"));
  }
  (event.get("type")?.as_str()? == event_types::WEB_REPLY).then(|| format!("Agent: {text}\n"))
}

pub fn message(event: &ChatEvent) -> Option<String> {
  if !typed(event) {
    return None;
  }
  let (own, body) = extract(event.get("content")?.as_str()?);
  let mut words = 0;
  for token in own.split_whitespace() {
    if token.starts_with("https://") || token.starts_with("http://") {
      continue;
    }
    let mut in_word = false;
    for c in token.chars() {
      if matches!(c, '㐀'..='䶿' | '一'..='鿿' | '\u{20000}'..='\u{323af}') {
        words += 1;
        in_word = false;
      } else if c.is_alphanumeric() && !in_word {
        words += 1;
        in_word = true;
      }
      if words >= 3 {
        return Some(body);
      }
    }
  }
  None
}

fn extract(text: &str) -> (String, String) {
  let status = text.lines().next() == Some(STATUS_CLICK);
  let headed = |prefix| text.strip_prefix(prefix).is_some_and(|rest: &str| rest.starts_with(" · "));
  let diff = headed(DIFF_COMMENTS_PREFIX);
  if !diff && !status && !headed(page_answer_message::HEADER_PREFIX) {
    return (text.to_owned(), text.to_owned());
  }
  let mut own = Vec::new();
  let mut body = Vec::new();
  let mut entries = text.split("\n\n");
  let header = entries.next().unwrap_or_default();
  if diff && let Some((_, overall)) = header.split_once("\noverall: ") {
    own.push(overall.to_owned());
    body.push(overall.to_owned());
  }
  let marker = if diff { "\n   ▸ " } else { ". ▸ " };
  let indent = if diff { "\n      " } else { "\n   " };
  for entry in entries {
    let Some((_, entry)) = entry.split_once(marker) else { continue };
    let Some((reference, answer)) = entry.split_once("\n   ↳ ") else { continue };
    let answer = if status {
      let Some(reply) = answer.strip_prefix("Reply\n   ↳ ") else { continue };
      reply
    } else {
      if reference
        .strip_prefix('Q')
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
      {
        continue;
      }
      body.push(reference.replace(indent, "\n"));
      answer
    };
    let answer = if diff {
      answer.strip_prefix("suggested replacement:\n      ").unwrap_or(answer)
    } else {
      answer
    };
    let answer = answer.replace(indent, "\n");
    own.push(answer.clone());
    body.push(answer);
  }
  (own.join("\n"), body.join("\n"))
}
