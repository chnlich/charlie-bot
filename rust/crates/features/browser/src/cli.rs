//! `charliebot browser SITE VERB`: use a website in the Chrome window that the user's computer shares with the agent.

use std::ffi::OsString;
use std::io::Read;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::cli_output;
use clap::Parser;
use serde_json::Value;

use crate::command::{Action, Command, valid_site};
use crate::entry::COMMAND_PATH;

/// The wait for one command's response: the server waits for the extension to connect, then for its answer.
const RESPONSE_LIMIT: Duration = Duration::from_secs(150);
/// How long `ask` and `wait` go on before `TIME_LIMIT`.
const LIMIT: Duration = Duration::from_secs(24 * 60 * 60);
/// The exit status that marks a server which is still starting, inside the wait's retry.
const STARTING: i32 = 75;

/// Use a website in the Chrome window that the user's computer shares with the agent.
///
/// `ask` and `wait` print the word that ends the wait: LOOK (exit 0), a few seconds after the user stops, or after the
/// page changed its address by itself. TIME_LIMIT is exit 3. OFFLINE is exit 4: that Chrome is closed, the computer is
/// off or away, or the server restarted after the user stopped the extension. CLOSED (the tab is gone) and STOPPED (the
/// user pressed Cancel or the extension's icon) are exit 1. After STOPPED only the user's click on the icon starts it
/// again. Every other command prints these words too. STILL_LOADING means that `open` returned before the page finished
/// loading.
///
/// Every command runs inside an agent run. `ask` and `wait` may also be a trigger's `--cmd`: their wait goes on after
/// that run has ended and across a restart of the server. A later `ask` for the site ends an older wait with CLOSED.
#[derive(Parser)]
struct BrowserCli {
  /// Short lower-case name of the site.
  site: String,
  #[command(subcommand)]
  action: Action,
}

pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let BrowserCli { site, mut action } = cli_args::parse("charliebot browser", args);
  if !valid_site(&site) {
    return Err(CliExit::usage("SITE holds lower-case letters, digits and hyphens"));
  }
  if let Action::Type { text } = &mut action {
    std::io::stdin()
      .read_to_string(text)
      .map_err(|error| CliExit::error(format!("standard input: {error}")))?;
    text.truncate(text.trim_end_matches('\n').len());
  }
  let waits = matches!(action, Action::Ask { .. } | Action::Wait);
  let file = match &action {
    Action::Shot { file } => Some(file.clone()),
    _ => None,
  };
  let shows_text = matches!(action, Action::Text);
  let command = Command { site, ticket: None, action };
  let mut answer = Value::Null;
  if !matches!(command.action, Action::Wait) {
    answer = send(&command, &[])?;
    end_on_word(&answer)?;
  }
  if waits {
    return wait(command.site, ticket_of(&answer));
  }
  if let Some(file) = file {
    let png = answer["png"]
      .as_str()
      .and_then(|png| STANDARD.decode(png).ok())
      .ok_or_else(|| CliExit::error("the extension sent no picture"))?;
    std::fs::write(&file, png)
      .map_err(|error| CliExit::error(format!("{}: {error}", file.display())))?;
  } else if shows_text {
    println!("{}", answer["text"].as_str().unwrap_or_default());
  } else if answer["loaded"] == Value::Bool(false) {
    println!("STILL_LOADING");
  }
  Ok(())
}

fn send(command: &Command, rejection_exit_codes: &[(u16, i32)]) -> Result<Value, CliExit> {
  client::post_typed_within(COMMAND_PATH, command, None, rejection_exit_codes, RESPONSE_LIMIT)
}

/// Ask until a word ends the wait. The server holds each request for a few seconds, so a restart of the server only
/// costs some of them.
fn wait(site: String, ticket: Option<String>) -> Result<(), CliExit> {
  let mut command = Command { site, ticket, action: Action::Wait };
  let start = Instant::now();
  while start.elapsed() < LIMIT {
    match send(&command, &[(503, STARTING)]) {
      Ok(answer) => {
        end_on_word(&answer)?;
        // The ticket stays in this process: it is how the wait goes on after the run has ended.
        command.ticket = ticket_of(&answer).or(command.ticket);
      }
      Err(exit)
        if exit.code == STARTING
          || [client::SERVER_UNAVAILABLE_CODE, client::OUTCOME_UNKNOWN_CODE]
            .iter()
            .any(|code| exit.body["code"] == *code) =>
      {
        std::thread::sleep(Duration::from_secs(2));
      }
      Err(exit) => return Err(exit),
    }
  }
  end("TIME_LIMIT")
}

fn ticket_of(answer: &Value) -> Option<String> {
  answer["ticket"].as_str().map(str::to_string)
}

fn end_on_word(answer: &Value) -> Result<(), CliExit> {
  match answer["word"].as_str() {
    Some(word) => end(word),
    None => Ok(()),
  }
}

/// Print the word and leave with its exit status.
fn end(word: &str) -> Result<(), CliExit> {
  let status = match word {
    "LOOK" => 0,
    "TIME_LIMIT" => 3,
    "OFFLINE" => 4,
    _ => 1,
  };
  println!("{word}");
  cli_output::flush().map_err(|error| CliExit::error(format!("standard output: {error}")))?;
  std::process::exit(status);
}
