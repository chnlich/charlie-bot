//! `session dialog`: the chat's messages, read from the events route.
//!
//! `--from user` without `--turns` asks the route for the messages the dialog shows, so the history takes one request
//! per answer. `--turns` needs the separators and positions of every message, so it reads whole pages, and so does a
//! dialog without `--from`.

use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::fields::LIMIT;
use charliebot_cli_common::response::field;
use charliebot_cli_common::route;
use charliebot_core::event_types::{self, is_user_or_summon_message};
use charliebot_core::text_repr::{self, JsonStyle};
use charliebot_session_api::api as session_routes;
use charliebot_store::metadata::ARCHIVE_OFFSET;
use serde_json::Value;

/// The page size of the bounded reads (`--turns`, `--from user`).
const DIALOG_PAGE_LIMIT: i64 = 200;

/// The page size of the whole-history read, which has no early stop. The events endpoint clamps a page at 16384
/// lines (`EVENTS_PAGE_MAX_LIMIT` in session-api's detail.rs); 4000 stays well under it.
const DIALOG_HISTORY_PAGE_LIMIT: i64 = 4000;

/// The body style of a message's content: raw UTF-8, `, ` between items, `: ` after keys, no indent.
const JSON_ENSURE_ASCII_FALSE: JsonStyle = JsonStyle {
  ensure_ascii: false,
  sort_keys: false,
  item_separator: ", ",
  key_separator: ": ",
  indent: None,
};

/// Prints the dialog of `session_id`: the last `turns` complete turns plus the turn in progress when `turns` is set,
/// the real user messages and platform summons when `from_user`, and every message otherwise.
pub(super) fn print(session_id: &str, turns: Option<i64>, from_user: bool) -> Result<(), CliExit> {
  // The bootstrap payload is the newest page the chat UI opens with; its oldest_message_ordinal is
  // the cursor backward paging starts from, in the events endpoint's own cursor space.
  let boot =
    client::get(&route::fill(session_routes::SESSION_BOOTSTRAP_PATH, &[session_id]), None)?;
  if from_user && turns.is_none() {
    return print_user_messages(session_id, &boot);
  }
  print_pages(session_id, &boot, turns, from_user)
}

/// The dialog's user messages and summons, from the events route's `from=user` answers. The bootstrap's newest page is
/// filtered here, because the route answers from the cursor below it. A server without the parameter answers every
/// message, so each page is filtered here too; the output is the same either way.
fn print_user_messages(session_id: &str, boot: &Value) -> Result<(), CliExit> {
  let mut answers: Vec<Vec<Value>> = vec![dialog_messages(field(boot, "messages")?)];
  let mut cursor = cursor_field(boot, session_routes::OLDEST_MESSAGE_ORDINAL_FIELD)?;
  let mut has_more = text_repr::is_truthy(field(boot, session_routes::HAS_MORE_FIELD)?);
  while has_more {
    let page = client::get(
      &route::fill(session_routes::SESSION_EVENTS_PATH, &[session_id]),
      Some(vec![
        ("before".to_string(), cursor.to_string()),
        (LIMIT.to_string(), DIALOG_PAGE_LIMIT.to_string()),
        (
          session_routes::EVENTS_FROM_QUERY.to_string(),
          session_routes::EVENTS_FROM_USER.to_string(),
        ),
      ]),
    )?;
    answers.push(dialog_messages(field(&page, "messages")?));
    cursor = cursor_field(&page, session_routes::NEXT_BEFORE_FIELD)?;
    has_more = text_repr::is_truthy(field(&page, session_routes::HAS_MORE_FIELD)?);
  }
  let blocks: Vec<String> =
    answers.iter().rev().flatten().filter_map(format_message_block).collect();
  if blocks.is_empty() {
    return Ok(());
  }
  println!("{}", blocks.join("\n\n"));
  Ok(())
}

/// The messages of a page that the dialog shows.
fn dialog_messages(messages: &Value) -> Vec<Value> {
  messages
    .as_array()
    .into_iter()
    .flatten()
    .filter(|message| is_user_or_summon_message(message))
    .cloned()
    .collect()
}

/// Walks the pages back from the bootstrap cursor, one request per page, and prints the dialog from the oldest page.
fn print_pages(
  session_id: &str,
  boot: &Value,
  turns: Option<i64>,
  from_user: bool,
) -> Result<(), CliExit> {
  // Only the whole-history read (`turns` unset) takes the larger page; `--turns` keeps the bounded read's page.
  let page_limit = if turns.is_none() { DIALOG_HISTORY_PAGE_LIMIT } else { DIALOG_PAGE_LIMIT };
  let mut page_starts = vec![cursor_field(boot, session_routes::OLDEST_MESSAGE_ORDINAL_FIELD)?];
  let mut pages: Vec<Vec<Value>> = vec![messages_of(field(boot, "messages")?)];
  let mut cursor = page_starts[0];
  let mut has_more = text_repr::is_truthy(field(boot, session_routes::HAS_MORE_FIELD)?);
  let mut separators = count_separators(&pages[0]);
  // --turns stops once the fetched pages hold one separator more than the requested turn count —
  // everything after the (N+1)-th last separator is then the last N complete turns plus the turn
  // in progress.
  let turn_budget = turns.map(|turns| turns + 1);
  while has_more && turn_budget.is_none_or(|budget| (separators as i64) < budget) {
    let page = client::get(
      &route::fill(session_routes::SESSION_EVENTS_PATH, &[session_id]),
      Some(vec![
        ("before".to_string(), cursor.to_string()),
        (LIMIT.to_string(), page_limit.to_string()),
      ]),
    )?;
    let messages = messages_of(field(&page, "messages")?);
    separators += count_separators(&messages);
    pages.push(messages);
    let next_before = cursor_field(&page, session_routes::NEXT_BEFORE_FIELD)?;
    page_starts.push(next_before);
    cursor = next_before;
    has_more = text_repr::is_truthy(field(&page, session_routes::HAS_MORE_FIELD)?);
  }

  let mut cut = 0usize;
  if let Some(turns) = turns {
    let ascending: Vec<&Value> = pages.iter().rev().flatten().collect();
    let separator_positions: Vec<usize> = ascending
      .iter()
      .enumerate()
      .filter(|(_, message)| {
        message.get("role").and_then(Value::as_str) == Some(event_types::SEPARATOR_ROLE)
      })
      .map(|(index, _)| index)
      .collect();
    // Fewer than N+1 separators means the whole fetched history is N turns or less: print all of
    // it, cut 0 included.
    if separator_positions.len() > turns as usize {
      cut = separator_positions[separator_positions.len() - turns as usize - 1] + 1;
    }
  }

  let mut printed = 0usize;
  let mut blocks: Vec<String> = Vec::new();
  let mut first: Option<(i64, usize, Value)> = None;
  let newest_pages = page_starts.iter().rev().zip(pages.iter().rev());
  for (page_start, page) in newest_pages {
    let indexed_messages = page.iter().enumerate();
    for (position, message) in indexed_messages {
      if printed < cut {
        printed += 1;
        continue;
      }
      if from_user && !is_user_or_summon_message(message) {
        continue;
      }
      let Some(block) = format_message_block(message) else { continue };
      // The header's anchor is re-taken while the first block's event index is None.
      if first.as_ref().is_none_or(|(_, _, event_index)| event_index.is_null()) {
        first = Some((
          *page_start,
          position,
          message.get(event_types::EVENT_INDEX).cloned().unwrap_or(Value::Null),
        ));
      }
      blocks.push(block);
      printed += 1;
    }
  }
  if blocks.is_empty() {
    return Ok(());
  }
  if let Some(turns) = turns {
    let unit = earlier_unit(boot)?;
    let (page_start, position, event_index) =
      first.expect("the first printed message is recorded with the first block");
    blocks.insert(
      0,
      format!(
        "last {turns} turns · from event {} · {} earlier {unit}",
        text_repr::value_str(&event_index),
        page_start + position as i64
      ),
    );
  }
  println!("{}", blocks.join("\n\n"));
  Ok(())
}

fn messages_of(messages: &Value) -> Vec<Value> {
  messages.as_array().cloned().unwrap_or_default()
}

fn cursor_field(page: &Value, name: &str) -> Result<i64, CliExit> {
  field(page, name)?.as_i64().ok_or_else(|| CliExit::error(format!("{name} must be an integer")))
}

/// `_earlier_unit`: the bootstrap session's `archive_offset` says which cursor space the pages
/// use; without it the unit is a guess, so the command stops instead of printing one.
fn earlier_unit(boot: &Value) -> Result<&'static str, CliExit> {
  let offset =
    boot.get("session").and_then(|session| session.get(ARCHIVE_OFFSET)).and_then(Value::as_i64);
  match offset {
    Some(offset) => Ok(if offset > 0 { "events" } else { "messages" }),
    None => Err(CliExit::error(
      "bootstrap payload lacks the session's archive_offset; refusing to guess whether --turns counts messages or events",
    )),
  }
}

fn count_separators(page: &[Value]) -> usize {
  page
    .iter()
    .filter(|message| {
      message.get("role").and_then(Value::as_str) == Some(event_types::SEPARATOR_ROLE)
    })
    .count()
}

/// One block per chat message with a body or at least one tool call; `None` when the message has
/// neither (a turn divider prints nothing).
pub(super) fn format_message_block(message: &Value) -> Option<String> {
  let body = match message.get("content") {
    Some(Value::String(text)) => text.clone(),
    Some(Value::Null) | None => String::new(),
    Some(other) => text_repr::json_dumps(other, &JSON_ENSURE_ASCII_FALSE),
  };
  let tools = message.get("tools").and_then(Value::as_array).cloned().unwrap_or_default();
  if body.is_empty() && tools.is_empty() {
    return None;
  }
  let role = text_repr::value_str(message.get("role").unwrap_or(&Value::Null));
  let timestamp = message
    .get("timestamp")
    .filter(|timestamp| text_repr::is_truthy(*timestamp))
    .map(text_repr::value_str)
    .unwrap_or_default();
  let event_index =
    text_repr::value_str(message.get(event_types::EVENT_INDEX).unwrap_or(&Value::Null));
  // A chat platform message carries its sender's stored role on its platform block; the header prints it.
  let sender = event_types::ARRIVAL_PLATFORM_KEYS
    .iter()
    .find_map(|platform| {
      message
        .get(*platform)?
        .get(charliebot_chat_threads::listener::sender_role::SENDER_ROLE)?
        .as_str()
    })
    .map(|role| format!(" · sender {role}"))
    .unwrap_or_default();
  let mut lines = vec![format!("## {role} · {timestamp} · event {event_index}{sender}")];
  if !body.is_empty() {
    lines.push(body);
  }
  lines.extend(tools.iter().map(|tool| {
    let name = text_repr::value_str(tool.get("name").unwrap_or(&Value::Null));
    format!("$ {name} {}", charliebot_tasks::tool_line::tool_input_first_line(tool))
  }));
  Some(lines.join("\n"))
}
