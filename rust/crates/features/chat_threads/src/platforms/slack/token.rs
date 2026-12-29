//! The Slack Web API tokens in the profile's `credentials.yaml`, and which methods each kind may call.

use std::path::Path;

use charliebot_cli_common::exit::CliExit;
use charliebot_core::config::ConfigError;
use charliebot_core::credentials::{self, Credentials};
use charliebot_core::hot_reload::HotReload;
use reqwest::Url;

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
