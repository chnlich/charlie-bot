//! The `discord` verbs: reply on a session's own Discord thread or a channel listener's named thread, read thread messages,
//! and check the bot's setup.
//!
//! `reply` posts the file's text to the thread the session was summoned from and prints the server's readback. `read`
//! reads the session's own thread and marks the unread messages it returned as read. With `--url` it reads the linked
//! channel or thread and marks nothing, and with `--before` it pages the thread's earlier history and marks nothing.
//! `check` prints the setup readback and exits 1 when `ok` is false.

use std::ffi::OsString;

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::channel_verb::{
  READ_LIMIT_DEFAULT, ReplyArgs, THREAD, post_check, post_read,
};
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::listen::{self, ListenArgs};
use clap::{Args, Parser, Subcommand};
use serde_json::{Map, json};

use crate::platforms::discord::api::{CHECK_PATH, READ_PATH, REPLY_CHECK_PATH, REPLY_PATH};
use crate::platforms::discord::config::NAME;
use crate::thread_reply_cli;

#[derive(Parser)]
#[command(name = "discord", about = "CharlieBot Discord thread verbs")]
struct DiscordCli {
  #[command(subcommand)]
  command: DiscordCommand,
}

#[derive(Subcommand)]
enum DiscordCommand {
  /// Post a reply to this session's Discord thread, or to the `--thread` it names; exits 3 when the cold read holds it
  Reply(DiscordReplyArgs),
  /// Add a Discord channel or thread link to the places this session listens to; `--move` takes it from the session that holds it
  Listen(ListenArgs),
  /// Read the unread thread messages, marking them read. `--before` reads earlier history instead
  Read(ReadArgs),
  /// Verify the Discord bot setup. Exits 1 when ok is false
  Check,
}

#[derive(Args)]
struct DiscordReplyArgs {
  #[command(flatten)]
  reply: ReplyArgs,
  /// Discord thread or message id to reply to; required when the session listens to several places or a whole channel
  #[arg(long, value_name = "MESSAGE_ID")]
  thread: Option<String>,
}

#[derive(Args)]
struct ReadArgs {
  /// Discord link to read instead of this session's own thread. Marks nothing read
  #[arg(long)]
  url: Option<String>,
  /// Earlier thread history: the `--limit` messages posted before MESSAGE_ID, oldest first. Marks nothing read. Page
  /// back by passing the oldest id of each page until `more_older` is 0. The thread's starter is not in these pages
  #[arg(long, value_name = "MESSAGE_ID", conflicts_with = "url")]
  before: Option<String>,
  /// Which place this read is for, as on `reply`; required when the session listens to several places
  #[arg(long, value_name = "MESSAGE_ID", conflicts_with = "url")]
  thread: Option<String>,
  /// Messages per page, 1..100 (default 50)
  #[arg(long, default_value_t = READ_LIMIT_DEFAULT, value_name = "N")]
  limit: i64,
  /// Session ID (optional; without it, the session of CHARLIEBOT_SESSION_ID or of the session directory the command
  /// runs in). With --url or --before (pure reads), --session names any session; plain read marks unread messages read
  /// and acts only on the run's own session.
  #[arg(long)]
  session: Option<String>,
}

/// The Discord CLI entry point, which parses the arguments and runs one verb. Parser errors print and exit on their
/// own (argparse-compatible: help 0, usage error 2).
pub fn main(args: &[OsString], host: &LazyHost) -> Result<(), CliExit> {
  let cli: DiscordCli = cli_args::parse("charliebot discord", args);
  match cli.command {
    DiscordCommand::Reply(args) => reply(&args, host),
    DiscordCommand::Read(args) => read(&args),
    DiscordCommand::Listen(args) => {
      listen::listen(NAME, &args.link, args.move_place, args.session.as_deref())
    }
    DiscordCommand::Check => check(),
  }
}

fn reply(args: &DiscordReplyArgs, host: &LazyHost) -> Result<(), CliExit> {
  let extra =
    args.thread.as_ref().map(|thread| Map::from_iter([(THREAD.to_string(), json!(thread))]));
  thread_reply_cli::post_reply(
    host,
    REPLY_CHECK_PATH,
    REPLY_PATH,
    args.reply.session.as_deref(),
    &args.reply.file,
    extra.clone(),
    extra,
  )
}

fn read(args: &ReadArgs) -> Result<(), CliExit> {
  let mut extra = Map::new();
  extra.insert("url".to_string(), json!(args.url));
  extra.insert("before".to_string(), json!(args.before));
  extra.insert(THREAD.to_string(), json!(args.thread));
  let pure_read = args.url.is_some() || args.before.is_some();
  post_read(READ_PATH, args.session.as_deref(), args.limit, pure_read, Some(extra))
}

fn check() -> Result<(), CliExit> {
  post_check(CHECK_PATH)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn reply_accepts_a_named_thread_for_a_channel_listener() {
    let cli = DiscordCli::try_parse_from([
      "discord",
      "reply",
      "--file",
      "answer.txt",
      "--thread",
      "123456789012345678",
    ])
    .unwrap();
    let DiscordCommand::Reply(args) = cli.command else {
      panic!("reply arguments produce the reply command");
    };
    assert_eq!(args.reply.file, "answer.txt");
    assert_eq!(args.thread.as_deref(), Some("123456789012345678"));
  }
}
