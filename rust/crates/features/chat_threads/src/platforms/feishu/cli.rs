//! The `feishu` verbs. `reply` posts on a session's topic or a group's named message thread, or with `--chat` posts a new
//! message in a group's main chat and listens to its thread. Plain `read` reads that topic and marks unread messages.
//! `--chat` and `--topic` read group messages without marking them. `download` saves a group image or file in the
//! session directory. `check` prints setup status, and the user-token verbs manage user authorization.

use std::ffi::OsString;

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::channel_verb::{
  CHAT, READ_LIMIT_DEFAULT, ReplyArgs, THREAD, post_check, post_read,
};
use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::fields::SESSION_ID;
use charliebot_cli_common::json_out;
use charliebot_cli_common::listen::{self, ListenArgs};
use charliebot_cli_common::request::{self, RequestArgs};
use charliebot_cli_common::resolve;
use clap::builder::PossibleValuesParser;
use clap::{Args, Parser, Subcommand};
use serde_json::{Map, Value, json};

use crate::platforms::feishu::api::{
  CHECK_PATH, DOWNLOAD_PATH, READ_PATH, REPLY_CHECK_PATH, REPLY_PATH,
};
use crate::platforms::feishu::fields::{
  DOWNLOAD_KINDS, FILE_KEY, KIND, MESSAGE_ID, OUTPUT, PAGE, READ_MODE, READ_MODE_CHAT,
  READ_MODE_TOPIC, TOPIC_ID,
};
use crate::platforms::feishu::package::NAME;
use crate::platforms::feishu::user_token::{self, Endpoints};
use crate::thread_reply_cli;

#[derive(Parser)]
#[command(name = "feishu", subcommand_required = true, arg_required_else_help = true)]
struct FeishuCli {
  #[command(subcommand)]
  command: FeishuCommand,
}

#[derive(Subcommand)]
enum FeishuCommand {
  /// A reply on this session's Feishu thread, or to the `--thread` it names; with `--chat`, a new message in that group's
  /// main chat whose thread this session then listens to. Exits 3 when the cold read holds it
  Reply(FeishuReplyArgs),
  /// Add a Feishu chat or topic link to the places this session listens to; `--move` takes it from the session that holds it
  Listen(ListenArgs),
  /// This session's topic, the group's main chat, or another topic
  Read(ReadArgs),
  /// One image or file from this session's group, downloaded into the session directory
  Download(DownloadArgs),
  /// The Feishu app setup check. Exits 1 when ok is false
  Check,
  /// One authenticated Feishu Open API request, sent as the user
  Request(RequestCommand),
  /// The browser URL that starts a re-authorization
  ConsentUrl(ConsentUrlArgs),
  /// An authorization code, exchanged for tokens and stored
  ExchangeCode(ExchangeCodeArgs),
}

#[derive(Args)]
struct FeishuReplyArgs {
  #[command(flatten)]
  reply: ReplyArgs,
  /// Feishu root message id to reply to; required when the session listens to several places or a whole group
  #[arg(long, value_name = "MESSAGE_ID", conflicts_with = "chat")]
  thread: Option<String>,
  /// Feishu group (`oc_…`) to post a new message in, sent by the bot, which must be in the group. This session then
  /// listens to that message's thread alone; the readback's `message_id` is the `--thread` of later replies there
  #[arg(long, value_name = "CHAT_ID")]
  chat: Option<String>,
}

#[derive(Args)]
struct ReadArgs {
  /// Messages per page, 1..100 (default 50)
  #[arg(long, default_value_t = READ_LIMIT_DEFAULT, value_name = "N")]
  limit: i64,
  /// The main chat of this session's group, newest first
  #[arg(long, conflicts_with = "topic")]
  chat: bool,
  /// One topic of this session's group, oldest first
  #[arg(long, value_name = "THREAD_ID", conflicts_with = "chat")]
  topic: Option<String>,
  /// The next page of a main-chat or topic listing
  #[arg(long, value_name = "TOKEN")]
  page: Option<String>,
  /// Which place this read is for, as on `reply`; required when the session listens to several places
  #[arg(long, value_name = "MESSAGE_ID")]
  thread: Option<String>,
  /// Session ID (optional; without it, the session of CHARLIEBOT_SESSION_ID or of the session directory the command
  /// runs in). With --chat or --topic (pure reads), --session names any session; plain read marks unread messages read
  /// and acts only on the run's own session.
  #[arg(long)]
  session: Option<String>,
}

#[derive(Args)]
struct DownloadArgs {
  /// The message that carries the resource
  message_id: String,
  /// The image key or file key the message's content names
  file_key: String,
  /// Whether the resource is an image or a file
  #[arg(long = "type", value_parser = PossibleValuesParser::new(DOWNLOAD_KINDS), value_name = "KIND")]
  kind: String,
  /// Where to write the bytes. It must resolve inside the session directory
  #[arg(long)]
  output: String,
  /// Which place this download is for, as on `reply`; required when the session listens to several places
  #[arg(long, value_name = "MESSAGE_ID")]
  thread: Option<String>,
  /// Session ID (optional). It is taken from the CHARLIEBOT_SESSION_ID the server writes into the master environment
  #[arg(long)]
  session: Option<String>,
}

#[derive(Args)]
struct RequestCommand {
  #[command(flatten)]
  request: RequestArgs,
}

#[derive(Args)]
struct ConsentUrlArgs {
  /// One granted scope. Repeat or list several.
  #[arg(long = "scope", required = true, num_args = 1.., value_name = "SCOPE")]
  scope: Vec<String>,
}

#[derive(Args)]
struct ExchangeCodeArgs {
  /// The `code` query parameter of the browser redirect.
  code: String,
}

/// The Feishu argument parse, then the run of one verb. Parser errors print and exit on their own
/// (argparse-compatible: help 0, usage error 2).
pub fn main(args: &[OsString], host: &LazyHost) -> Result<(), CliExit> {
  let cli: FeishuCli = cli_args::parse("charliebot feishu", args);
  match cli.command {
    FeishuCommand::Reply(args) => reply(host, &args),
    FeishuCommand::Read(args) => read(&args),
    FeishuCommand::Listen(args) => {
      listen::listen(NAME, &args.link, args.move_place, args.session.as_deref())
    }
    FeishuCommand::Download(args) => download(&args),
    FeishuCommand::Check => check(),
    FeishuCommand::Request(args) => {
      let home_dir = user_token::home_dir()?;
      request::write_stdout(&user_token::execute_request(
        &home_dir,
        &args.request,
        &Endpoints::production(),
      )?)
    }
    FeishuCommand::ConsentUrl(args) => {
      let home_dir = user_token::home_dir()?;
      println!("{}", user_token::consent_url(&home_dir, &args.scope, &Endpoints::production())?);
      Ok(())
    }
    FeishuCommand::ExchangeCode(args) => {
      let home_dir = user_token::home_dir()?;
      user_token::exchange_code(&home_dir, &args.code, &Endpoints::production())
    }
  }
}

/// The reply verb: `--thread` or `--chat` goes to the check and to the post.
fn reply(host: &LazyHost, args: &FeishuReplyArgs) -> Result<(), CliExit> {
  let Some(chat) = &args.chat else {
    let thread = args.thread.as_deref();
    return thread_reply_cli::post_thread_reply(
      host,
      REPLY_CHECK_PATH,
      REPLY_PATH,
      &args.reply,
      thread,
    );
  };
  let extra = Map::from_iter([(CHAT.to_string(), json!(chat))]);
  thread_reply_cli::post_reply(
    host,
    REPLY_CHECK_PATH,
    REPLY_PATH,
    args.reply.session.as_deref(),
    &args.reply.file,
    Some(extra.clone()),
    Some(extra),
  )
}

fn read(args: &ReadArgs) -> Result<(), CliExit> {
  let mut extra = read_mode_fields(args)?;
  if let Some(thread) = &args.thread {
    extra.get_or_insert_with(Map::new).insert(THREAD.to_string(), json!(thread));
  }
  let pure_read = args.chat || args.topic.is_some();
  post_read(READ_PATH, args.session.as_deref(), args.limit, pure_read, extra)
}

fn read_mode_fields(args: &ReadArgs) -> Result<Option<Map<String, Value>>, CliExit> {
  if args.page.is_some() && !args.chat && args.topic.is_none() {
    return Err(CliExit::usage("--page requires --chat or --topic"));
  }
  let fields = if args.chat {
    let mut fields = Map::from_iter([(READ_MODE.to_string(), json!(READ_MODE_CHAT))]);
    if let Some(page) = &args.page {
      fields.insert(PAGE.to_string(), json!(page));
    }
    fields
  } else if let Some(topic) = &args.topic {
    let mut fields = Map::from_iter([
      (READ_MODE.to_string(), json!(READ_MODE_TOPIC)),
      (TOPIC_ID.to_string(), json!(topic)),
    ]);
    if let Some(page) = &args.page {
      fields.insert(PAGE.to_string(), json!(page));
    }
    fields
  } else {
    return Ok(None);
  };
  Ok(Some(fields))
}

/// The server writes the file, so the output path goes over as an absolute path resolved here, in the caller's
/// working directory.
fn download(args: &DownloadArgs) -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(args.session.as_deref())?;
  let output = std::path::absolute(&args.output).map_err(|error| {
    CliExit::usage(format!("--output {} is not a usable path: {error}", args.output))
  })?;
  let output = output
    .to_str()
    .ok_or_else(|| CliExit::usage(format!("--output {} is not UTF-8", args.output)))?;
  let mut body = json!({
    (SESSION_ID): session_id,
    (MESSAGE_ID): args.message_id,
    (FILE_KEY): args.file_key,
    (KIND): args.kind,
    (OUTPUT): output,
  });
  if let Some(thread) = &args.thread {
    body[THREAD] = json!(thread);
  }
  let result = client::post(DOWNLOAD_PATH, body, None, &[])?;
  print!("{}", json_out::render(&result, None));
  Ok(())
}

fn check() -> Result<(), CliExit> {
  post_check(CHECK_PATH)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn read_modes_accept_only_their_declared_parameters() {
    assert!(FeishuCli::try_parse_from(["feishu", "read"]).is_ok());
    assert!(FeishuCli::try_parse_from(["feishu", "read", "--chat", "--page", "older"]).is_ok());
    assert!(FeishuCli::try_parse_from(["feishu", "read", "--topic", "omt_topic"]).is_ok());
    let topic =
      FeishuCli::try_parse_from(["feishu", "read", "--topic", "omt_topic", "--page", "older"])
        .unwrap();
    let FeishuCommand::Read(topic_args) = topic.command else {
      panic!("topic arguments produce the read command");
    };
    let fields = read_mode_fields(&topic_args).unwrap().unwrap();
    assert_eq!(fields["mode"], "topic");
    assert_eq!(fields["topic_id"], "omt_topic");
    assert_eq!(fields["page"], "older");
    assert!(
      FeishuCli::try_parse_from(["feishu", "read", "--chat", "--topic", "omt_topic"]).is_err()
    );
    let FeishuCommand::Read(args) =
      FeishuCli::try_parse_from(["feishu", "read", "--page", "older"]).unwrap().command
    else {
      panic!("read arguments produce the read command");
    };
    assert!(read_mode_fields(&args).is_err());
    assert!(FeishuCli::try_parse_from(["feishu", "read", "--group", "oc_other"]).is_err());
  }

  #[test]
  fn reply_accepts_a_named_thread_for_a_group_listener() {
    let cli = FeishuCli::try_parse_from([
      "feishu",
      "reply",
      "--file",
      "answer.txt",
      "--thread",
      "om_synthetic_root",
    ])
    .unwrap();
    let FeishuCommand::Reply(args) = cli.command else {
      panic!("reply arguments produce the reply command");
    };
    assert_eq!(args.reply.file, "answer.txt");
    assert_eq!(args.thread.as_deref(), Some("om_synthetic_root"));
  }

  #[test]
  fn reply_takes_a_chat_or_a_thread_but_not_both() {
    let cli =
      FeishuCli::try_parse_from(["feishu", "reply", "--file", "q.txt", "--chat", "oc_synthetic"])
        .unwrap();
    let FeishuCommand::Reply(args) = cli.command else {
      panic!("reply arguments produce the reply command");
    };
    assert_eq!(args.chat.as_deref(), Some("oc_synthetic"));
    let both = [
      "feishu",
      "reply",
      "--file",
      "q.txt",
      "--chat",
      "oc_synthetic",
      "--thread",
      "om_synthetic_root",
    ];
    assert!(FeishuCli::try_parse_from(both).is_err());
  }
}
