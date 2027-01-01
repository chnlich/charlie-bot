//! The Slack Web API tokens in the profile's `credentials.yaml`, and which methods each kind may call.

use std::path::Path;

use charliebot_cli_common::credentials::{unavailable, unreadable};
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::request::Request;
use charliebot_core::config::{CREDENTIALS_FILENAME, ConfigError};
use charliebot_core::credentials::{self, Credentials};
use charliebot_core::hot_reload::HotReload;
use reqwest::Url;
use serde_json::Value;

use crate::platforms::slack::auto_reply::reader::SlackReader;
use crate::platforms::slack::config;
use crate::platforms::slack::slack_client::{
  AUTH_TEST, CONVERSATIONS_HISTORY, CONVERSATIONS_LIST, CONVERSATIONS_REPLIES, SEARCH_MESSAGES,
  USERS_LIST,
};

/// Which Slack token a request authenticates with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
  /// `slack.user_token`: the user's own OAuth token, for one-off reads.
  User,
  /// `slack.bot_token`: the app's token, for posting.
  Bot,
}

impl TokenKind {
  /// The `slack` section key this kind reads.
  pub fn key(self) -> &'static str {
    match self {
      TokenKind::User => config::USER_TOKEN_FIELD,
      TokenKind::Bot => credentials::BOT_TOKEN_FIELD,
    }
  }
}

/// The named token from `<home>/credentials.yaml`.
pub fn token(home: &Path, kind: TokenKind) -> Result<String, ConfigError> {
  let credentials = credentials::load_credentials(home)?;
  config::require_credential(&credentials, kind.key())
}

/// The token of `kind`, or the refusal that says why the verb cannot use it.
pub(super) fn cli_token(home_dir: &Path, kind: TokenKind) -> Result<String, CliExit> {
  let path = home_dir.join(CREDENTIALS_FILENAME);
  let failure = || unavailable(config::NAME, kind.key(), Some(&path));
  let loaded = credentials::load_credentials(home_dir).map_err(|_| failure())?;
  loaded.get(config::NAME, kind.key()).map_err(|error| unreadable(&error))?;
  let token = config::require_credential(&loaded, kind.key()).map_err(|_| failure())?;
  if token.trim().is_empty() {
    return Err(failure());
  }
  Ok(token)
}

/// The CharlieBot bot's user id: the identity `auth.test` reports for the configured bot token.
pub(crate) async fn bot_user_id(
  credentials: &HotReload<Credentials>,
  api_base: String,
) -> anyhow::Result<String> {
  let token = config::require_credential(&*credentials.get()?, TokenKind::Bot.key())?;
  Ok(SlackReader::new(api_base, token)?.operator().await?.user_id)
}

/// The Slack Web API methods the user token may call through the CLI: the six read methods agents
/// use today. The user token is read-only in this CLI. A message in the user's own name goes through
/// `charliebot slack draft` and a bot post through `--token bot`.
pub const USER_READ_METHODS: [&str; 6] = [
  AUTH_TEST,
  USERS_LIST,
  CONVERSATIONS_LIST,
  CONVERSATIONS_HISTORY,
  CONVERSATIONS_REPLIES,
  SEARCH_MESSAGES,
];

/// The host of [`MCP_URL`].
pub const MCP_HOST: &str = "mcp.slack.com";

/// The hosts `slack request` sends a token to: the Web API and the MCP server.
pub const HOSTS: [&str; 2] = ["slack.com", MCP_HOST];

/// Slack's MCP server, which the draft sender posts through.
pub const MCP_URL: &str = "https://mcp.slack.com/mcp";

/// The JSON-RPC methods the user token may send to [`MCP_URL`] through the CLI: the ones that list the server's tools.
/// `tools/call` posts in the user's name, so it stays with `charliebot slack draft`.
const USER_MCP_METHODS: [&str; 3] = ["initialize", "notifications/initialized", "tools/list"];

/// Admit one user-token call of [`MCP_URL`]: a POST whose body is one JSON-RPC object with a method in
/// [`USER_MCP_METHODS`]. The returned request carries the body as it was parsed here, so that a repeated key cannot
/// read one way here and another way at the server. The refusal returns before any network call.
pub fn admit_mcp(method: &str, request: Request) -> Result<Request, CliExit> {
  let body = request.body_bytes().and_then(|body| serde_json::from_slice::<Value>(body).ok());
  match body {
    Some(body)
      if method.eq_ignore_ascii_case("POST")
        && body["jsonrpc"] == "2.0"
        && body.get("params").is_none_or(Value::is_object)
        && body.get("id").is_none_or(|id| id.is_string() || id.is_number())
        && body
          .get("method")
          .and_then(Value::as_str)
          .is_some_and(|name| USER_MCP_METHODS.contains(&name)) =>
    {
      Ok(request.body(serde_json::to_vec(&body).expect("a JSON value serializes")))
    }
    _ => Err(CliExit::error(format!(
      "the user token is read-only in this CLI: at {MCP_URL} it only sends a POST of one JSON-RPC object whose method is one of {}. For a message in the user's own name use `charliebot slack draft`.",
      USER_MCP_METHODS.join(", ")
    ))),
  }
}

/// The host that serves a Slack message file's `url_private` and `url_private_download`.
pub const FILE_HOST: &str = "files.slack.com";

/// Admit one `charliebot slack download` URL. A Slack-hosted file is a read, so either token may GET a
/// URL on [`FILE_HOST`]. Every other URL is refused before any network call.
pub fn admit_download(kind: TokenKind, url: &str) -> Result<(), CliExit> {
  let Ok(parsed) = Url::parse(url) else {
    return Err(CliExit::usage("URL must be an absolute http or https URL"));
  };
  if parsed.scheme() == "https" && parsed.host_str() == Some(FILE_HOST) {
    return Ok(());
  }
  Err(match kind {
    TokenKind::User => CliExit::error(format!(
      "{url} is not a Slack file URL: the user token may only download from https://{FILE_HOST}. For a message in the user's own name use `charliebot slack draft`; for a bot post use `--token bot`."
    )),
    TokenKind::Bot => CliExit::error(format!(
      "{url} is not a Slack file URL: download only from https://{FILE_HOST}."
    )),
  })
}

/// Admit one `slack request` call. The user token may only address one read method at a Slack Web API
/// method URL. The bot token keeps every method. The refusal returns before any network call.
pub fn admit(kind: TokenKind, url: &str) -> Result<(), CliExit> {
  if kind == TokenKind::Bot {
    return Ok(());
  }
  let refused = |subject: String| {
    CliExit::error(format!(
      "{subject}: the user token is read-only in this CLI and calls only {}. Another read goes through `--token bot`. For a message in the user's own name use `charliebot slack draft`; for a bot post use `--token bot`.",
      USER_READ_METHODS.join(", ")
    ))
  };
  let method = slack_api_method(url)
    .ok_or_else(|| refused(format!("{url} is not a Slack Web API method URL")))?;
  if !USER_READ_METHODS.contains(&method.as_str()) {
    return Err(refused(format!("the user token may not call {method}")));
  }
  Ok(())
}

/// The Slack Web API method a request URL addresses: the path segment after `/api/`.
pub(super) fn slack_api_method(url: &str) -> Option<String> {
  let parsed = Url::parse(url).ok()?;
  let segments: Vec<&str> =
    parsed.path().split('/').filter(|segment| !segment.is_empty()).collect();
  match segments.as_slice() {
    ["api", method] => Some((*method).to_string()),
    _ => None,
  }
}
