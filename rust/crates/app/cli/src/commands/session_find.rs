//! `session find`: the server's session search, printed one session per line. The server owns matching and scope.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_session_api::api::{self as session_routes, ChatLeftOut, FindAnswer};

/// How long past the server's own limit `find` waits for the answer that limit produces.
const ANSWER_GRACE: Duration = Duration::from_secs(2);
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

  // The server ends the search at its limit and says how far it got. The wait is bounded here too, for a server that
  // does not answer.
  let wait = session_routes::FIND_CHAT_SEARCH_LIMIT + ANSWER_GRACE;
  // A search left behind ends with the process, and the server stops it when the connection closes.
  let (sender, receiver) = mpsc::channel();
  let needle = text.to_string();
  thread::spawn(move || {
    // Nobody receives an answer that arrives after the limit.
    let _ = sender.send(search(&needle, false));
  });
  let chat = match receiver.recv_timeout(wait) {
    Ok(chat) => chat?,
    Err(RecvTimeoutError::Timeout) => {
      println!("Chat text was left out: the server did not answer within {} s.", wait.as_secs());
      return Ok(());
    }
    Err(RecvTimeoutError::Disconnected) => {
      return Err(CliExit::error("the chat-text search stopped without an answer"));
    }
  };
  print("Chat text matches (open sessions)", &chat);
  match chat.left_out {
    Some(ChatLeftOut::Busy) => {
      println!("Chat text was left out: another chat-text search is running.");
    }
    Some(ChatLeftOut::TimeLimit { searched, total }) => println!(
      "Chat text was searched in {searched} of {total} open sessions before the {} s limit; the rest was left out.",
      session_routes::FIND_CHAT_SEARCH_LIMIT.as_secs()
    ),
    None if named.total == 0 && chat.total == 0 => {
      println!("No session matches by name, goal or chat text.");
    }
    None => {}
  }
  Ok(())
}
