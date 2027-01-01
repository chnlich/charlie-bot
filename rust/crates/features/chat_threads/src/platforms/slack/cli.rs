//! The `slack` verbs: `reply`, `ack`, `request`, `download`, and `draft`.
//!
//! `reply` posts the file's text to the session's thread and prints the server's readback; a session that listens to
//! several places or a whole channel names the one to reply to with `--thread`. Each `--image` picture uploads before
//! the text and shares into that thread after it. A picture Slack refuses leaves no part of the reply in the thread,
//! and the server refuses the reply before anything posts when a picture is missing, not an image, or over Slack's
//! limit. `ack` marks thread messages read by their ids, which releases a reply refused for them. `request` reads the
//! token inside this process, sends one request and prints the response body. `download` reads one Slack file's bytes
//! into a named path. The user token is read-only in this CLI. It admits only the read methods in
//! `token::USER_READ_METHODS`, the tool listing of Slack's MCP server (`token::admit_mcp`) and a GET of a file on
//! Slack's file host. The bot token keeps every method. `draft`
//! registers a channel post, thread reply, DM, or group DM. Its cold read runs before the card registers. For a target
//! that is people (`--users`, or a direct message's channel id), the command reads the recipients' names
//! (`draft_recipients`), and the cold read also holds a body that greets someone else. A body starting with `[AI auto
//! reply]` names the message it answers with `--answers`, or the operator's request with `--asked-by`, and is sent after
//! registration. It waits on its card instead when a read did not judge it, when the cold read finds that the
//! operator's words do not ask for it (`--asked-by`), or when the operator has posted in that conversation since the
//! answered message (`--answers`). Other bodies wait for the click. The server sends the body from the
//! operator's own account.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::channel_verb::ReplyArgs;
use charliebot_cli_common::client;
use charliebot_cli_common::credentials::{unavailable, unreadable};
use charliebot_cli_common::draft::DraftAction;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::fields::SESSION_ID;
use charliebot_cli_common::files;
use charliebot_cli_common::json_out;
use charliebot_cli_common::listen::{self, ListenArgs};
use charliebot_cli_common::request::{self, Hosts, Request, RequestArgs};
use charliebot_cli_common::{headers, resolve};
use charliebot_core::{config, credentials, home, paths};
use charliebot_tasks::cold_read_draft_card::{self, DraftRefs};
use clap::{Args, Parser, Subcommand};
use reqwest::Url;
use serde_json::{Map, Value, json};

use crate::listener::sender_role::SenderRole;
use crate::platforms::slack::api::{ACK_PATH, PICTURES, REPLY_CHECK_PATH, REPLY_PATH, THREAD};
use crate::platforms::slack::auto_reply::cli::{AutoReplyCommand, auto_reply};
use crate::platforms::slack::config as slack_config;
use crate::platforms::slack::dm_post_guard;
use crate::platforms::slack::download;
use crate::platforms::slack::draft_answers::answers_of;
use crate::platforms::slack::draft_recipients;
use crate::platforms::slack::draft_target;
use crate::platforms::slack::post_mention;
use crate::platforms::slack::slack_client::{USER, bot_marker};
use crate::platforms::slack::token::{self, TokenKind};
use crate::thread_entry::MESSAGE_IDS;
use crate::thread_reply_cli;

#[derive(Parser)]
#[command(name = "slack", about = "CharlieBot Slack thread verbs")]
struct SlackCli {
  #[command(subcommand)]
  command: SlackCommand,
}

#[derive(Subcommand)]
enum SlackCommand {
  /// Post a reply to this session's Slack thread; exits 3 when the cold read holds it
  Reply(SlackReplyArgs),
  /// Mark thread messages read by their ids, which releases a reply refused for them
  Ack(AckArgs),
  /// Add a Slack channel or thread link to the places this session listens to; `--move` takes it from the session that holds it
  Listen(ListenArgs),
  /// Send one authenticated Slack Web API request
  ///
  /// The command calls only the hosts of its service, over https with no port: slack.com and mcp.slack.com.
  ///
  /// With `--token bot`, a `chat.postMessage` that starts a conversation other people read must mention the operator.
  Request(RequestCommand),
  /// Download a Slack-hosted file, such as a message's `url_private`, to a local path
  Download(DownloadCommand),
  /// Register a message in the operator's name; `[AI auto reply]` names the message it answers with `--answers`, or
  /// the operator's request with `--asked-by`, and waits for the click, without the prefix, if a check held it
  Draft(DraftCommand),
  /// The auto-reply's read-only verbs, such as `backfill`, which records its decisions for past messages
  AutoReply(AutoReplyCommand),
}

#[derive(Args)]
pub(super) struct RequestCommand {
  #[command(flatten)]
  pub(super) request: RequestArgs,
  /// Which Slack token to authenticate with: the user token by default, the bot token with `bot`.
  #[arg(long, value_name = "KIND", default_value = "user", value_parser = ["user", "bot"])]
  pub(super) token: String,
}

#[derive(Args)]
struct DownloadCommand {
  /// The file URL from a message's `files[]`: its `url_private` or `url_private_download`
  url: String,
  /// Path to write the file's bytes to. The path is written only when the response is the file
  #[arg(long, value_name = "PATH")]
  output: PathBuf,
  /// Which Slack token to authenticate with: the user token by default, the bot token with `bot`.
  #[arg(long, value_name = "KIND", default_value = "user", value_parser = ["user", "bot"])]
  token: String,
}

#[derive(Args)]
struct SlackReplyArgs {
  #[command(flatten)]
  reply: ReplyArgs,
  /// The Slack ts of the thread or message to reply to. A session that listens to several places or to a whole channel
  /// must name it; a session that listens to one thread answers that thread
  #[arg(long, value_name = "TS")]
  thread: Option<String>,
  /// A picture file to attach to the reply (PNG, JPEG, GIF or WebP). It uploads before the text and shares into the same
  /// thread after it. Repeat the flag for each picture
  #[arg(long = "image", value_name = "PATH")]
  image: Vec<PathBuf>,
}

#[derive(Args)]
struct AckArgs {
  /// Slack ts of each message the session has read. Every message a reply was refused for must be included, and so
  /// must every listed id below the newest one. Repeat the flag or list several ids
  #[arg(long = "message-id", required = true, num_args = 1.., value_name = "TS")]
  message_id: Vec<String>,
  /// The Slack ts of the thread the ids are read in, as on `reply`; a session that listens to several places or to a
  /// whole channel must name it
  #[arg(long, value_name = "TS")]
  thread: Option<String>,
  /// Session ID (optional). It is taken from the CHARLIEBOT_SESSION_ID the server writes into the master environment
  #[arg(long)]
  session: Option<String>,
}

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
struct DraftCommand {
  #[command(subcommand)]
  action: Option<DraftAction>,
  #[command(flatten)]
  register: Option<DraftArgs>,
}

#[derive(Args)]
struct DraftArgs {
  /// Slack channel id for a channel post or thread reply
  #[arg(long, value_name = "CHANNEL")]
  channel: Option<String>,
  /// Thread timestamp. Turns the channel post into a thread reply
  #[arg(long, value_name = "TS")]
  thread: Option<String>,
  /// One or more Slack user ids, comma-separated: one user is a DM, several are a group DM
  #[arg(long, value_name = "ID", value_delimiter = ',')]
  users: Option<Vec<String>>,
  /// File holding the message body. - reads stdin
  #[arg(long)]
  file: String,
  /// Draft id this one replaces, whose card loses its button
  #[arg(long, value_name = "DRAFT_ID")]
  replaces: Option<String>,
  /// The Slack ts of the earliest message that this text answers. A body that starts with `[AI auto reply]` takes this
  /// or `--asked-by`
  #[arg(long, value_name = "TS", conflicts_with = "asked_by")]
  answers: Option<String>,
  /// The number of this session's event (`charliebot session dialog --from user` prints it) in which the operator asked
  /// for this message: typed on the web page, or posted by the operator in a chat place. A comment on a page and an
  /// answer to a Waiting on you item count as such a message. The page is read as it stood then: send the message
  /// before you change that page. The `[AI auto reply]` body is then sent without a click, to any channel, thread or
  /// person, when the cold read finds that those words ask for it
  #[arg(long, value_name = "EVENT")]
  asked_by: Option<u64>,
}

/// The Slack CLI entry point, which parses the arguments and runs one verb. Parser errors print and exit on their own
/// (argparse-compatible: help 0, usage error 2). `host` is the composed host that a draft's cold read reads through.
pub fn main(args: &[OsString], host: &LazyHost) -> Result<(), CliExit> {
  let cli: SlackCli = cli_args::parse("charliebot slack", args);
  match cli.command {
    SlackCommand::Reply(args) => reply(&args, host),
    SlackCommand::Ack(args) => ack(&args),
    SlackCommand::Listen(args) => {
      listen::listen(slack_config::NAME, &args.link, args.move_place, args.session.as_deref())
    }
    SlackCommand::Request(args) => run_request(&args),
    SlackCommand::Download(args) => run_download(&args),
    SlackCommand::Draft(DraftCommand { action: Some(action), .. }) => {
      charliebot_cli_common::draft::run(&action)
    }
    SlackCommand::Draft(DraftCommand { register, .. }) => {
      draft(&register.expect("clap requires the registration arguments"), host)
    }
    SlackCommand::AutoReply(args) => auto_reply(&args, host),
  }
}

/// The Slack draft registration. The target is validated and the body read before anything is sent, so an unparseable
/// target registers nothing. The body's cold read runs before the card registers.
fn draft(args: &DraftArgs, host: &LazyHost) -> Result<(), CliExit> {
  let (target, body) = prepare_draft(args)?;
  let answers = answers_of(args.answers.as_deref(), args.asked_by, &body)?;
  let people = target.clone();
  cold_read_draft_card::register_draft(
    host,
    slack_config::NAME,
    target,
    body,
    DraftRefs {
      replaces: args.replaces.as_deref(),
      answers: answers.as_deref(),
      asked_by: args.asked_by,
      decision: None,
      shows_sender: true,
    },
    |host| draft_recipients::recipients(host, &people),
  )
}

/// The validated target and the body, with no network call.
fn prepare_draft(args: &DraftArgs) -> Result<(Value, String), CliExit> {
  let target = match (&args.channel, &args.users) {
    (Some(_), Some(_)) => return Err(CliExit::usage("--channel and --users are exclusive")),
    (None, None) => return Err(CliExit::usage("one of --channel or --users is required")),
    (Some(channel), None) => json!({"channel": channel, "thread": args.thread}),
    (None, Some(users)) => {
      if args.thread.is_some() {
        return Err(CliExit::usage("--thread applies only to --channel"));
      }
      json!({"users": users})
    }
  };
  let target = draft_target::validate_target(&target).map_err(CliExit::usage)?;
  let body = files::read_exact_text(&args.file)?;
  Ok((target, body))
}

fn run_request(args: &RequestCommand) -> Result<(), CliExit> {
  let kind = token_kind(&args.token);
  let home_dir =
    home::charliebot_home_dir().map_err(|_| unavailable(slack_config::NAME, kind.key(), None))?;
  let hosts = Hosts::https(&token::HOSTS);
  run_request_at(&home_dir, args, headers::caller_session().is_some(), hosts)
}

/// `from_session` says that a CharlieBot session runs the command, whose post to the operator needs a listener.
pub(super) fn run_request_at(
  home_dir: &Path,
  args: &RequestCommand,
  from_session: bool,
  hosts: Hosts,
) -> Result<(), CliExit> {
  let kind = token_kind(&args.token);
  // Before the token read: a URL outside `hosts` stops here.
  let request = args.request.prepare(hosts)?;
  let token = cli_token(home_dir, kind)?;
  let body = execute_request(home_dir, &args.request, request, kind, &token, from_session)?;
  request::write_stdout(&label_thread_replies(home_dir, &args.request.url, body)?)
}

/// The `conversations.replies` body with each message's `role` added from the profile's `slack:` section: `operator`,
/// `other` or `bot`. Every other response passes unchanged.
fn label_thread_replies(home_dir: &Path, url: &str, body: Vec<u8>) -> Result<Vec<u8>, CliExit> {
  let parsed = Url::parse(url).map_err(|error| CliExit::usage(format!("invalid URL: {error}")))?;
  if !parsed.path().ends_with("/conversations.replies") {
    return Ok(body);
  }
  let slack =
    slack_config::read_section(home_dir).map_err(|error| CliExit::error(error.to_string()))?;
  let mut payload: Value =
    serde_json::from_slice(&body).map_err(|error| CliExit::error(error.to_string()))?;
  if let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) {
    for message in messages.iter_mut() {
      let bot = bot_marker(message, &slack.allowed_user_ids).is_some();
      let operator = message
        .get(USER)
        .and_then(Value::as_str)
        .is_some_and(|user| slack.allowed_user_ids.iter().any(|id| id == user));
      let role = SenderRole::of(bot, operator);
      if let Some(object) = message.as_object_mut() {
        object.insert("role".to_string(), Value::String(role.as_str().to_string()));
      }
    }
  }
  serde_json::to_vec(&payload).map_err(|error| CliExit::error(error.to_string()))
}

/// `from_session` says that a CharlieBot session is the caller.
fn execute_request(
  home_dir: &Path,
  args: &RequestArgs,
  mut request: Request,
  kind: TokenKind,
  token: &str,
  from_session: bool,
) -> Result<Vec<u8>, CliExit> {
  if kind == TokenKind::User && args.url == token::MCP_URL {
    request = token::admit_mcp(&args.method, request)?;
  } else {
    token::admit(kind, &args.url)?;
  }
  if kind == TokenKind::Bot {
    post_mention::check(home_dir, &request)?;
    if from_session {
      dm_post_guard::admit(home_dir, &args.url, &request, token)?;
    }
  }
  let response = request::send(&request.bearer(token), &[token])?;
  if !(200..300).contains(&response.status) || slack_error(&response.body) {
    return Err(request::http_failure(response.status, &response.body, &[token]));
  }
  Ok(request::redact_bytes(&response.body, &[token]))
}

fn run_download(args: &DownloadCommand) -> Result<(), CliExit> {
  let kind = token_kind(&args.token);
  let home_dir =
    home::charliebot_home_dir().map_err(|_| unavailable(slack_config::NAME, kind.key(), None))?;
  run_download_at(&home_dir, args)
}

fn run_download_at(home_dir: &Path, args: &DownloadCommand) -> Result<(), CliExit> {
  let kind = token_kind(&args.token);
  token::admit_download(kind, &args.url)?;
  let token = cli_token(home_dir, kind)?;
  let bytes = download::download(&args.url, &args.output, kind, &token)?;
  print!(
    "{}",
    json_out::render(&json!({"path": paths::display(&args.output), "bytes": bytes}), None)
  );
  Ok(())
}

/// The token of `kind`, or the refusal that says why the verb cannot use it.
fn cli_token(home_dir: &Path, kind: TokenKind) -> Result<String, CliExit> {
  let path = home_dir.join(config::CREDENTIALS_FILENAME);
  let failure = || unavailable(slack_config::NAME, kind.key(), Some(&path));
  let loaded = credentials::load_credentials(home_dir).map_err(|_| failure())?;
  loaded.get(slack_config::NAME, kind.key()).map_err(|error| unreadable(&error))?;
  let token = slack_config::require_credential(&loaded, kind.key()).map_err(|_| failure())?;
  if token.trim().is_empty() {
    return Err(failure());
  }
  Ok(token)
}

fn token_kind(name: &str) -> TokenKind {
  if name == "bot" { TokenKind::Bot } else { TokenKind::User }
}

/// Slack answers HTTP 200 with `"ok": false` for an API-level failure.
fn slack_error(body: &[u8]) -> bool {
  serde_json::from_slice::<Value>(body)
    .ok()
    .and_then(|payload| payload.get("ok").and_then(Value::as_bool))
    == Some(false)
}

fn reply(args: &SlackReplyArgs, host: &LazyHost) -> Result<(), CliExit> {
  // The server reads the pictures from this host's disk, so each path travels absolute.
  let pictures = args
    .image
    .iter()
    .map(|path| {
      let absolute = std::path::absolute(path)
        .map_err(|error| CliExit::usage(format!("--image {}: {error}", path.display())))?;
      absolute.into_os_string().into_string().map_err(|_| {
        CliExit::usage(format!("--image {}: the path is not valid UTF-8", path.display()))
      })
    })
    .collect::<Result<Vec<String>, CliExit>>()?;
  thread_reply_cli::post_reply(
    host,
    REPLY_CHECK_PATH,
    REPLY_PATH,
    &args.reply,
    args.thread.as_deref().map(|thread| (THREAD, thread)),
    Some((PICTURES, json!(pictures))),
  )
}

fn ack(args: &AckArgs) -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(args.session.as_deref())?;
  let mut payload = Map::new();
  payload.insert(SESSION_ID.to_string(), json!(session_id));
  payload.insert(MESSAGE_IDS.to_string(), json!(args.message_id));
  if let Some(thread) = &args.thread {
    payload.insert(THREAD.to_string(), json!(thread));
  }
  let readback = client::post(ACK_PATH, Value::Object(payload), None, &[])?;
  print!("{}", json_out::render(&readback, None));
  Ok(())
}

#[cfg(test)]
mod tests {
  use std::io::{Read, Write};
  use std::net::{SocketAddr, TcpListener, TcpStream};
  use std::sync::mpsc::{Receiver, TryRecvError};
  use std::thread::{self, JoinHandle};
  use std::time::Duration;

  use tempfile::TempDir;

  use super::*;

  mod hosts;
  mod mcp;
  mod send;

  use send::send_request;

  const USER_TOKEN: &str = "synthetic-user-token";
  const BOT_TOKEN: &str = "synthetic-bot-token";
  const TIMEOUT: Duration = Duration::from_secs(2);

  const TABLE: &str = concat!(
    "slack:\n",
    "  user_token: synthetic-user-token\n",
    "  bot_token: synthetic-bot-token\n",
  );

  fn credentials_home(text: &str) -> TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join(config::CREDENTIALS_FILENAME), text).unwrap();
    home
  }

  fn arguments(url: &str, kind: &str) -> RequestCommand {
    RequestCommand {
      request: RequestArgs {
        method: "GET".to_string(),
        url: url.to_string(),
        data_file: None,
        json: None,
        header: Vec::new(),
      },
      token: kind.to_string(),
    }
  }

  fn error_text(error: &CliExit) -> String {
    serde_json::to_string(&error.body).unwrap()
  }

  fn assert_no_token(text: &str) {
    assert!(!text.contains(USER_TOKEN));
    assert!(!text.contains(BOT_TOKEN));
  }

  /// One accepted connection answering a scripted status and body.
  fn stub(status: u16, body: &[u8]) -> (String, Receiver<Vec<u8>>) {
    stub_with_type(status, "application/json", body)
  }

  /// One accepted connection answering a scripted status, content type and body.
  fn stub_with_type(status: u16, content_type: &str, body: &[u8]) -> (String, Receiver<Vec<u8>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/api", listener.local_addr().unwrap());
    let body = body.to_vec();
    let content_type = content_type.to_string();
    let (sender, receiver) = std::sync::mpsc::channel();
    thread::spawn(move || {
      let (mut stream, _) = listener.accept().unwrap();
      sender.send(read_request(&mut stream)).unwrap();
      let response = format!(
        "HTTP/1.1 {status} Status\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
      );
      let _ = stream.write_all(response.as_bytes());
      let _ = stream.write_all(&body);
    });
    (url, receiver)
  }

  /// A local endpoint that records an accidental request and can be woken without waiting when no request is made.
  fn no_call_stub() -> (String, SocketAddr, Receiver<bool>, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("http://{address}/api");
    let (sender, receiver) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
      let (mut stream, _) = listener.accept().unwrap();
      let request = read_request(&mut stream);
      let received_request = !request.is_empty();
      sender.send(received_request).unwrap();
      if received_request {
        let body = br#"{"ok":true}"#;
        let response = format!(
          "HTTP/1.1 200 Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
          body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
      }
    });
    (url, address, receiver, server)
  }

  fn assert_no_request(address: SocketAddr, receiver: Receiver<bool>, server: JoinHandle<()>) {
    let no_request = matches!(receiver.try_recv(), Err(TryRecvError::Empty));
    if no_request {
      drop(TcpStream::connect(address).expect("the local stub wakes for cleanup"));
    }
    server.join().unwrap();
    assert!(no_request, "the request was sent before the policy refusal");
  }

  fn read_request(stream: &mut TcpStream) -> Vec<u8> {
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
      let read = stream.read(&mut buffer).unwrap();
      if read == 0 {
        return request;
      }
      request.extend_from_slice(&buffer[..read]);
      if request.windows(4).any(|window| window == b"\r\n\r\n") {
        return request;
      }
    }
  }

  #[test]
  fn help_lists_the_ack_verb_with_its_repeatable_message_id() {
    use clap::CommandFactory;
    let command = SlackCli::command();
    let ack = command.find_subcommand("ack").expect("the ack verb is listed");
    let message_id = ack
      .get_arguments()
      .find(|arg| arg.get_id() == "message_id")
      .expect("the ack takes --message-id");
    assert_eq!(message_id.get_long(), Some("message-id"));
    assert!(message_id.is_required_set());
    assert!(
      ack.get_arguments().any(|arg| arg.get_long() == Some("thread")),
      "the ack takes --thread"
    );
  }

  #[test]
  fn the_default_token_is_the_user_token() {
    let home = credentials_home(TABLE);
    let (url, receiver) = stub(200, br#"{"ok":true,"user_id":"U1"}"#);

    let token = token::token(home.path(), token_kind("user")).unwrap();
    let body = send_request(
      home.path(),
      &arguments(&format!("{url}/auth.test"), "user").request,
      TokenKind::User,
      &token,
      false,
    )
    .unwrap();
    let request = String::from_utf8(receiver.recv_timeout(TIMEOUT).unwrap()).unwrap();

    assert_eq!(token, USER_TOKEN);
    assert_eq!(body, br#"{"ok":true,"user_id":"U1"}"#.to_vec());
    assert!(request.to_ascii_lowercase().contains(&format!("authorization: bearer {USER_TOKEN}")));
    assert!(request.starts_with("GET /api/auth.test HTTP/1.1"));
    assert_no_token(&String::from_utf8_lossy(&body));
  }

  #[test]
  fn auth_test_reaches_the_send_step_with_the_user_token() {
    assert_user_read_method_reaches_send_step("auth.test");
  }

  #[test]
  fn users_list_reaches_the_send_step_with_the_user_token() {
    assert_user_read_method_reaches_send_step("users.list");
  }

  #[test]
  fn conversations_list_reaches_the_send_step_with_the_user_token() {
    assert_user_read_method_reaches_send_step("conversations.list");
  }

  #[test]
  fn conversations_history_reaches_the_send_step_with_the_user_token() {
    assert_user_read_method_reaches_send_step("conversations.history");
  }

  #[test]
  fn conversations_replies_reaches_the_send_step_with_the_user_token() {
    assert_user_read_method_reaches_send_step("conversations.replies");
  }

  #[test]
  fn search_messages_reaches_the_send_step_with_the_user_token() {
    assert_user_read_method_reaches_send_step("search.messages");
  }

  fn assert_user_read_method_reaches_send_step(method: &str) {
    let home = credentials_home(TABLE);
    let (url, receiver) = stub(200, br#"{"ok":true}"#);
    let command = arguments(&format!("{url}/{method}"), "user");

    run_request_at(home.path(), &command, false, Hosts::loopback()).unwrap();
    let request = String::from_utf8(receiver.recv_timeout(TIMEOUT).unwrap()).unwrap();

    assert!(request.starts_with(&format!("GET /api/{method} HTTP/1.1")), "{request}");
    assert!(request.to_ascii_lowercase().contains(&format!("authorization: bearer {USER_TOKEN}")));
  }

  #[test]
  fn a_user_token_write_is_refused_before_any_network_call() {
    let home = credentials_home(TABLE);
    for method in ["chat.postMessage", "reactions.add", "conversations.open", "files.upload"] {
      let (url, address, receiver, server) = no_call_stub();
      let command = arguments(&format!("{url}/{method}"), "user");

      let error = run_request_at(home.path(), &command, false, Hosts::loopback()).unwrap_err();
      let text = error_text(&error);

      assert_eq!(error.code, 1);
      assert!(text.contains(method), "{text}");
      assert!(text.contains("charliebot slack draft") && text.contains("--token bot"), "{text}");
      assert_no_token(&text);
      assert_no_request(address, receiver, server);
    }
  }

  #[test]
  fn a_refused_read_lists_the_user_token_methods_and_the_bot_token() {
    let refusal =
      token::admit(TokenKind::User, "https://slack.com/api/users.info?user=U1").unwrap_err();
    let text = error_text(&refusal);

    assert!(text.contains("users.info") && text.contains("--token bot"), "{text}");
    for method in token::USER_READ_METHODS {
      assert!(text.contains(method), "{text}");
    }
  }

  #[test]
  fn a_user_token_url_without_a_method_is_refused() {
    let home = credentials_home(TABLE);
    let (url, address, receiver, server) = no_call_stub();
    let command = arguments(&url, "user");

    let error = run_request_at(home.path(), &command, false, Hosts::loopback()).unwrap_err();

    assert_eq!(error.code, 1);
    assert!(error_text(&error).contains("not a Slack Web API method URL"));
    assert_no_token(&error_text(&error));
    assert_no_request(address, receiver, server);
  }

  #[test]
  fn the_bot_token_keeps_every_method() {
    let home = credentials_home(TABLE);
    let (url, receiver) = stub(200, br#"{"ok":true}"#);
    let command = arguments(&format!("{url}/chat.postMessage"), "bot");

    run_request_at(home.path(), &command, false, Hosts::loopback()).unwrap();
    let request = String::from_utf8(receiver.recv_timeout(TIMEOUT).unwrap()).unwrap();

    assert!(request.starts_with("GET /api/chat.postMessage HTTP/1.1"));
    assert!(request.to_ascii_lowercase().contains(&format!("authorization: bearer {BOT_TOKEN}")));
  }

  #[test]
  fn the_bot_flag_reads_the_bot_token() {
    let home = credentials_home(TABLE);
    let (url, receiver) = stub(200, br#"{"ok":true}"#);

    let token = token::token(home.path(), token_kind("bot")).unwrap();
    send_request(home.path(), &arguments(&url, "bot").request, TokenKind::Bot, &token, false)
      .unwrap();
    let request = String::from_utf8(receiver.recv_timeout(TIMEOUT).unwrap()).unwrap();

    assert_eq!(token, BOT_TOKEN);
    assert!(request.to_ascii_lowercase().contains(&format!("authorization: bearer {BOT_TOKEN}")));
  }

  #[test]
  fn an_ok_false_body_exits_one_and_redacts_the_token() {
    let home = credentials_home(TABLE);
    let (url, receiver) =
      stub(200, format!(r#"{{"ok":false,"error":"invalid_auth {USER_TOKEN}"}}"#).as_bytes());

    let error = send_request(
      home.path(),
      &arguments(&format!("{url}/search.messages"), "user").request,
      TokenKind::User,
      USER_TOKEN,
      false,
    )
    .unwrap_err();
    let _ = receiver.recv_timeout(TIMEOUT);
    let text = error_text(&error);

    assert_eq!(error.code, 1);
    assert_eq!(error.body["status"], 200);
    assert!(error.body["response"].as_str().unwrap().contains("[redacted]"));
    assert_no_token(&text);
  }

  #[test]
  fn a_non_2xx_status_exits_one() {
    let home = credentials_home(TABLE);
    let (url, receiver) = stub(429, br#"{"error":"rate_limited"}"#);

    let error = send_request(
      home.path(),
      &arguments(&format!("{url}/conversations.history"), "user").request,
      TokenKind::User,
      USER_TOKEN,
      false,
    )
    .unwrap_err();
    let _ = receiver.recv_timeout(TIMEOUT);

    assert_eq!(error.code, 1);
    assert_eq!(error.body["status"], 429);
    assert_no_token(&error_text(&error));
  }

  #[test]
  fn a_missing_token_is_a_credential_failure() {
    let home = credentials_home("slack:\n  bot_token: synthetic-bot-token\n");

    let error = run_request_at(
      home.path(),
      &arguments("http://127.0.0.1:1/api", "user"),
      false,
      Hosts::loopback(),
    )
    .unwrap_err();

    assert_eq!(error.code, 3);
    assert!(error_text(&error).contains("credentials.slack.user_token"));
    assert_no_token(&error_text(&error));
  }

  #[test]
  fn a_success_body_redacts_the_token() {
    let home = credentials_home(TABLE);
    let (url, receiver) = stub(200, format!(r#"{{"ok":true,"echo":"{USER_TOKEN}"}}"#).as_bytes());

    let body = send_request(
      home.path(),
      &arguments(&format!("{url}/users.list"), "user").request,
      TokenKind::User,
      USER_TOKEN,
      false,
    )
    .unwrap();
    let _ = receiver.recv_timeout(TIMEOUT);

    assert_eq!(body, br#"{"ok":true,"echo":"[redacted]"}"#.to_vec());
    assert_no_token(&String::from_utf8_lossy(&body));
  }

  #[test]
  fn usage_errors_exit_two_without_a_token() {
    let home = credentials_home(TABLE);
    let error = send_request(
      home.path(),
      &arguments("relative/path", "user").request,
      TokenKind::User,
      USER_TOKEN,
      false,
    )
    .unwrap_err();
    assert_eq!(error.code, 2);
    assert_no_token(&error_text(&error));
  }

  fn download_args(url: &str, output: &Path, kind: &str) -> DownloadCommand {
    DownloadCommand { url: url.to_string(), output: output.to_path_buf(), token: kind.to_string() }
  }

  fn output_path() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file.png");
    (dir, path)
  }

  #[test]
  fn a_download_admits_the_slack_file_host_for_both_tokens() {
    let url = format!("https://{}/files-pri/T0SYNTHETIC-F0SYNTHETIC/image.png", token::FILE_HOST);

    for kind in [TokenKind::User, TokenKind::Bot] {
      token::admit_download(kind, &url).unwrap();
    }
    // A Web API method URL stays admitted only by `slack request`, not by the download verb.
    let api = token::admit_download(TokenKind::User, "https://slack.com/api/conversations.history")
      .unwrap_err();
    assert_eq!(api.code, 1);
    assert!(error_text(&api).contains("not a Slack file URL"), "{}", error_text(&api));
    assert_no_token(&error_text(&api));
    let plain =
      token::admit_download(TokenKind::User, "http://files.slack.com/files-pri/T-F/image.png");
    assert_eq!(plain.unwrap_err().code, 1, "a file URL over http is not admitted");
  }

  #[test]
  fn a_user_token_download_writes_the_file_bytes_and_sends_the_token() {
    let home = credentials_home(TABLE);
    let (_dir, path) = output_path();
    let png = b"\x89PNG\r\n\x1a\nsynthetic-image-bytes";
    let (url, receiver) = stub_with_type(200, "image/png", png);
    let file_url = format!("{url}/files-pri/T0SYNTHETIC-F0SYNTHETIC/image.png");
    let user_token = token::token(home.path(), TokenKind::User).unwrap();

    let bytes = download::download(&file_url, &path, TokenKind::User, &user_token).unwrap();
    let request = String::from_utf8(receiver.recv_timeout(TIMEOUT).unwrap()).unwrap();

    assert_eq!(bytes, png.len());
    assert_eq!(std::fs::read(&path).unwrap(), png);
    assert!(
      request.starts_with("GET /api/files-pri/T0SYNTHETIC-F0SYNTHETIC/image.png HTTP/1.1"),
      "{request}"
    );
    assert!(request.to_ascii_lowercase().contains(&format!("authorization: bearer {USER_TOKEN}")));
    assert_no_token(&String::from_utf8_lossy(&std::fs::read(&path).unwrap()));
  }

  #[test]
  fn a_sign_in_page_exits_one_and_leaves_no_file() {
    let (_dir, path) = output_path();
    let (url, receiver) =
      stub_with_type(200, "text/html; charset=utf-8", b"<!DOCTYPE html><html>Sign in</html>");

    let error = download::download(
      &format!("{url}/files-pri/T-F/image.png"),
      &path,
      TokenKind::User,
      USER_TOKEN,
    )
    .unwrap_err();
    let _ = receiver.recv_timeout(TIMEOUT);

    assert_eq!(error.code, 1);
    assert!(error_text(&error).contains("sign-in page"), "{}", error_text(&error));
    assert!(error_text(&error).contains("files:read"), "{}", error_text(&error));
    assert_no_token(&error_text(&error));
    assert!(!path.exists(), "a non-file answer leaves no output file");
  }

  #[test]
  fn a_sign_in_redirect_exits_one_and_leaves_no_file() {
    let (_dir, path) = output_path();
    let (url, receiver) =
      stub_with_type(302, "text/html; charset=utf-8", b"<a href=\"signin\">Found</a>.");

    let error = download::download(
      &format!("{url}/files-pri/T-F/image.png"),
      &path,
      TokenKind::User,
      USER_TOKEN,
    )
    .unwrap_err();
    let _ = receiver.recv_timeout(TIMEOUT);

    assert_eq!(error.code, 1);
    assert!(error_text(&error).contains("redirected"), "{}", error_text(&error));
    assert!(error_text(&error).contains("files:read"), "{}", error_text(&error));
    assert!(!path.exists());
  }

  #[test]
  fn a_slack_api_error_exits_one_and_leaves_no_file() {
    let (_dir, path) = output_path();
    let (url, receiver) =
      stub_with_type(200, "application/json", br#"{"ok":false,"error":"file_not_found"}"#);

    let error = download::download(
      &format!("{url}/files-pri/T-F/image.png"),
      &path,
      TokenKind::Bot,
      BOT_TOKEN,
    )
    .unwrap_err();
    let _ = receiver.recv_timeout(TIMEOUT);

    assert_eq!(error.code, 1);
    assert!(error_text(&error).contains("file_not_found"), "{}", error_text(&error));
    assert!(error_text(&error).contains("slack.bot_token"), "{}", error_text(&error));
    assert_no_token(&error_text(&error));
    assert!(!path.exists());
  }

  #[test]
  fn a_download_off_the_slack_file_host_is_refused_before_any_network_call() {
    let home = credentials_home(TABLE);
    let (_dir, path) = output_path();
    let (url, address, receiver, server) = no_call_stub();

    let error = run_download_at(
      home.path(),
      &download_args(&format!("{url}/files-pri/T-F/image.png"), &path, "user"),
    )
    .unwrap_err();
    let text = error_text(&error);

    assert_eq!(error.code, 1);
    assert!(text.contains("not a Slack file URL"), "{text}");
    assert_no_token(&text);
    assert_no_request(address, receiver, server);
    assert!(!path.exists());
  }

  #[test]
  fn slack_request_still_refuses_a_file_url_for_the_user_token() {
    let home = credentials_home(TABLE);
    let (url, address, receiver, server) = no_call_stub();
    let command = arguments(&format!("{url}/files-pri/T-F/image.png"), "user");

    let error = run_request_at(home.path(), &command, false, Hosts::loopback()).unwrap_err();

    assert_eq!(error.code, 1);
    assert!(
      error_text(&error).contains("not a Slack Web API method URL"),
      "{}",
      error_text(&error)
    );
    assert_no_token(&error_text(&error));
    assert_no_request(address, receiver, server);
  }

  #[test]
  fn a_download_without_a_token_is_a_credential_failure() {
    let home = credentials_home("slack:\n  user_token: synthetic-user-token\n");
    let (_dir, path) = output_path();

    let error = run_download_at(
      home.path(),
      &download_args("https://files.slack.com/files-pri/T-F/image.png", &path, "bot"),
    )
    .unwrap_err();

    assert_eq!(error.code, 3);
    assert!(error_text(&error).contains("credentials.slack.bot_token"));
    assert_no_token(&error_text(&error));
  }

  fn draft_args(
    channel: Option<&str>,
    thread: Option<&str>,
    users: Option<&[&str]>,
    file: &str,
  ) -> DraftArgs {
    DraftArgs {
      channel: channel.map(str::to_string),
      thread: thread.map(str::to_string),
      users: users.map(|users| users.iter().map(|user| user.to_string()).collect()),
      file: file.to_string(),
      replaces: None,
      answers: None,
      asked_by: None,
    }
  }

  fn body_file(text: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("body.txt"), text).unwrap();
    dir
  }

  #[test]
  fn a_channel_draft_targets_the_channel_with_an_optional_thread() {
    let dir = body_file("the body");
    let file = dir.path().join("body.txt");
    let file = file.to_str().unwrap();

    let (target, body) = prepare_draft(&draft_args(Some("C0SYNTHETIC"), None, None, file)).unwrap();
    assert_eq!(target, json!({"channel": "C0SYNTHETIC", "thread": null}));
    assert_eq!(body, "the body");

    let (target, _) =
      prepare_draft(&draft_args(Some("C0SYNTHETIC"), Some("1700000000.000100"), None, file))
        .unwrap();
    assert_eq!(target, json!({"channel": "C0SYNTHETIC", "thread": "1700000000.000100"}));
  }

  #[test]
  fn a_users_draft_names_one_user_or_several() {
    let dir = body_file("the body");
    let file = dir.path().join("body.txt");
    let file = file.to_str().unwrap();

    let (dm, _) = prepare_draft(&draft_args(None, None, Some(&["U0SYNTHETIC"]), file)).unwrap();
    assert_eq!(dm, json!({"users": ["U0SYNTHETIC"]}));
    let (group, _) =
      prepare_draft(&draft_args(None, None, Some(&["U0SYNTHETIC", "U1SYNTHETIC"]), file)).unwrap();
    assert_eq!(group, json!({"users": ["U0SYNTHETIC", "U1SYNTHETIC"]}));
  }

  #[test]
  fn the_target_forms_are_exclusive_and_a_thread_needs_a_channel() {
    let dir = body_file("the body");
    let file = dir.path().join("body.txt");
    let file = file.to_str().unwrap();

    let both = prepare_draft(&draft_args(Some("C0SYNTHETIC"), None, Some(&["U0SYNTHETIC"]), file))
      .unwrap_err();
    assert_eq!(both.code, 2);
    assert!(
      error_text(&both).contains("--channel and --users are exclusive"),
      "{}",
      error_text(&both)
    );

    let neither = prepare_draft(&draft_args(None, None, None, file)).unwrap_err();
    assert_eq!(neither.code, 2);
    assert!(error_text(&neither).contains("one of --channel or --users is required"));

    let thread_on_users =
      prepare_draft(&draft_args(None, Some("1700000000.000100"), Some(&["U0SYNTHETIC"]), file))
        .unwrap_err();
    assert_eq!(thread_on_users.code, 2);
    assert!(error_text(&thread_on_users).contains("--thread applies only to --channel"));
  }

  #[test]
  fn an_unparseable_target_exits_two_before_registering() {
    let dir = body_file("the body");
    let file = dir.path().join("body.txt");
    let file = file.to_str().unwrap();

    let error = prepare_draft(&draft_args(Some("not a channel id"), None, None, file)).unwrap_err();
    assert_eq!(error.code, 2, "an invalid target never reaches the registration call");
    assert!(error_text(&error).contains("target.channel"));

    let error = prepare_draft(&draft_args(None, None, Some(&[]), file)).unwrap_err();
    assert_eq!(error.code, 2);
    assert!(error_text(&error).contains("at least one Slack user"));
  }

  #[test]
  fn a_missing_body_exits_two_before_registering() {
    let error =
      prepare_draft(&draft_args(Some("C0SYNTHETIC"), None, None, "/no/such/body")).unwrap_err();
    assert_eq!(error.code, 2);
    assert!(error_text(&error).contains("--file not found"));
  }

  #[test]
  fn thread_replies_carry_each_senders_role_from_the_slack_section() {
    let home = tempfile::tempdir().expect("temporary home");
    std::fs::write(
      home.path().join(config::CONFIG_FILENAME),
      "slack:\n  allowed_user_ids: [U_ALLOWED]\n",
    )
    .expect("config file");
    let body = br#"{"ok":true,"messages":[{"ts":"1","user":"U_ALLOWED"},{"ts":"2","user":"U_COLLEAGUE"},{"ts":"3","user":"U_OTHER"},{"ts":"4","user":"U_ALLOWED","app_id":"A_TEST","mcp_app":{},"app_attribution":{"type":"mcp"}},{"ts":"5","user":"U_COLLEAGUE","app_id":"A_TEST","mcp_app":{},"app_attribution":{"type":"mcp"}},{"ts":"6","user":"U_COLLEAGUE","app_id":"A_TEST","bot_id":"B_TEST"},{"ts":"7","user":"U_ALLOWED","subtype":"bot_message"}]}"#;
    let url = "https://slack.com/api/conversations.replies?channel=C_TEST&ts=1";

    let labeled = label_thread_replies(home.path(), url, body.to_vec()).expect("replies label");

    let payload: Value = serde_json::from_slice(&labeled).expect("labeled JSON");
    let roles: Vec<&str> = payload["messages"]
      .as_array()
      .expect("messages")
      .iter()
      .map(|message| message["role"].as_str().expect("a role"))
      .collect();
    assert_eq!(roles, ["operator", "other", "other", "bot", "other", "bot", "bot"]);
    let other_url = "https://slack.com/api/conversations.info?channel=C_TEST";
    assert_eq!(
      label_thread_replies(home.path(), other_url, body.to_vec()).expect("other responses pass"),
      body.to_vec()
    );
  }
}
