//! `session find`: the server's session search, printed one session per line. The server owns matching and scope.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_session_api::api::{self as session_routes, FindAnswer};

/// How long the chat-text search may take before `find` leaves it out.
const CHAT_SEARCH_LIMIT: Duration = Duration::from_secs(15);
/// The characters of a session name one line holds.
const NAME_CHARS: usize = 60;

fn search(text: &str, titles_phase: bool) -> Result<FindAnswer, CliExit> {
  let mut params = vec![
    (session_routes::SESSIONS_SEARCH_TEXT_QUERY.to_string(), text.to_string()),
    (session_routes::SESSIONS_SEARCH_FIND_QUERY.to_string(), "true".to_string()),
  ];
  if titles_phase {
    params.push((
      session_routes::SESSIONS_SEARCH_PHASE_QUERY.to_string(),
      session_routes::SESSIONS_SEARCH_TITLES_PHASE.to_string(),
    ));
  }
  let value = client::get(session_routes::SESSIONS_SEARCH_PATH, Some(params))?;
  serde_json::from_value(value).map_err(|error| {
    CliExit::error(format!("the response does not have the expected shape: {error}"))
  })
}

fn print(heading: &str, answer: &FindAnswer) {
  if answer.matches.is_empty() {
    return;
  }
  println!("{heading}:");
  for found in &answer.matches {
    let name: String = found.name.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = name.chars().take(NAME_CHARS).collect();
    let created: String = found.created_at.chars().take(16).collect();
    println!("{}  {name}  [{}, created {created}Z]  {}", found.id, found.state, found.text);
  }
  let left_out = answer.total - answer.matches.len();
  if left_out > 0 {
    let more = if answer.more { " or more" } else { "" };
    println!("({left_out}{more} further matches left out; search a longer text)");
  }
}

pub(super) fn run(text: &str) -> Result<(), CliExit> {
  let text = text.trim();
  if text.is_empty() {
    return Err(CliExit::usage("find needs a text to search for"));
  }
  // Printed before the chat-text search starts, so these never wait for it.
  let named = search(text, true)?;
  print("Name or goal matches", &named);

  // The wait is bounded here, not by the transport: a search left behind ends with the process.
  let (sender, receiver) = mpsc::channel();
  let needle = text.to_string();
  thread::spawn(move || {
    // Nobody receives an answer that arrives after the limit.
    let _ = sender.send(search(&needle, false));
  });
  let chat = match receiver.recv_timeout(CHAT_SEARCH_LIMIT) {
    Ok(chat) => chat?,
    Err(RecvTimeoutError::Timeout) => {
      println!(
        "Chat text was left out after {} s. The first search after a server start takes about half a minute; \
         run the same command again after that to print it.",
        CHAT_SEARCH_LIMIT.as_secs()
      );
      return Ok(());
    }
    Err(RecvTimeoutError::Disconnected) => {
      return Err(CliExit::error("the chat-text search stopped without an answer"));
    }
  };
  print("Chat text matches (open sessions)", &chat);
  if named.total == 0 && chat.total == 0 {
    println!("No session matches by name, goal or chat text.");
  }
  Ok(())
}
