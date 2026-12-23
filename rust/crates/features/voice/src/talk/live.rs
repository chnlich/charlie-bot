//! The live voice session the talk page connects to. This module writes the instruction the session runs on, declares its
//! one tool, and makes the calls that open it: the create, then, on the token path, a token for the page. The token
//! expires 30 minutes after the mint. On the relay path the session is created on a live socket instead (see
//! `live_create`), and the page connects to the server's relay, which holds the key; no token is minted. The key travels
//! only in the request header. Every error text leaves through [`scrub`], so no response or log holds the key.

use std::time::{Duration, SystemTime};

use charliebot_compat::http_client::{self, Settings};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::headers::X_GOOG_API_KEY;
use charliebot_core::timefmt::iso_from_system_time;
use reqwest::Client;
use reqwest::header::CONTENT_TYPE;
use serde::Serialize;
use serde_json::{Value, json};

use super::block::TalkSettings;
use super::languages::TalkTexts;
use super::live_create::create_on_socket;
use super::live_relay::RELAY_PATH;
use super::live_shared::{TOKEN_LIFETIME, live_url, scrub};

pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The one tool the session has: the page sends the confirmed text to the chief through it.
pub(crate) const SEND_TOOL: &str = "send_to_chief";

/// The session the page connects with. On the token path the page sends the token on the socket URL; on the relay path
/// there is no token. The page never receives the key.
#[derive(Debug, Serialize)]
pub(crate) struct OpenedSession {
  pub(crate) id: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) token: Option<String>,
  pub(crate) url: String,
}

/// The instruction the session runs on: its rules, the reply to read first when there is one, and the recent talk when
/// there is some. A reply names its session first.
pub(crate) fn instruction(texts: &TalkTexts, reply: &str, context: &str) -> String {
  let reply_text = if reply.is_empty() {
    texts.no_reply.to_string()
  } else {
    format!("{}\n{reply}", texts.reply_intro)
  };
  let context_text = if context.is_empty() {
    String::new()
  } else {
    format!("\n{}\n{context}", texts.context_intro)
  };
  format!("{}\n\n{reply_text}{context_text}", texts.rules)
}

const TOOL_DESCRIPTION: &str = "Propose one message to the chief session: the person's words. The page says them back \
and sends them only after the person says yes. Never call it for that yes.";

/// The tools the session is opened with.
fn tools() -> Value {
  json!([{
    "type": "function",
    "name": SEND_TOOL,
    "description": TOOL_DESCRIPTION,
    "parameters": {
      "type": "object",
      "properties": {"text": {"type": "string", "description": "The person's words."}},
      "required": ["text"],
    },
  }])
}

/// The token request: it expires `TOKEN_LIFETIME` after the mint. The API rejects a use count (`uses` is an unknown
/// parameter), so the mint sets no limit on sessions. The page asks for a new token for each connection, so each token
/// opens one session.
fn mint_body() -> Value {
  let expires_at = SystemTime::now() + TOKEN_LIFETIME;
  json!({"expire_time": iso_from_system_time(expires_at)})
}

/// Opens one session: creates it with `instruction`. On the token path the create is a REST call, and the call then
/// mints the token the page connects with. On the relay path the create runs on a live socket with the key, and the page
/// connects to the relay, which opens its own live socket with the key. The token path builds its own HTTP client, with
/// the process's proxy and trust roots. Failures come back as text with the key removed.
pub(crate) async fn open(
  settings: &TalkSettings,
  key: &str,
  instruction: &str,
) -> Result<OpenedSession, String> {
  let base = settings.endpoint.trim_end_matches('/');
  let body = json!({
    "model": settings.model,
    "store": false,
    "system_instruction": instruction,
    "tools": tools(),
  });
  if settings.use_relay {
    let id = create_on_socket(&live_url(base), key, &body, REQUEST_TIMEOUT).await?;
    return Ok(OpenedSession { id, token: None, url: RELAY_PATH.to_string() });
  }
  let client = http_client::client(&Settings::from_env())
    .map_err(|error| format!("cannot build the HTTP client: {error}"))?;
  let created = post_json(&client, &format!("{base}/interactions"), key, &body).await?;
  let id = created["id"]
    .as_str()
    .ok_or_else(|| "the voice service's create answer holds no interaction id".to_string())?
    .to_string();
  let minted =
    post_json(&client, &format!("{base}/interactions/{id}/auth_tokens"), key, &mint_body()).await?;
  let token = minted["auth_token"]
    .as_str()
    .ok_or_else(|| "the voice service's token answer holds no auth_token".to_string())?
    .to_string();
  Ok(OpenedSession { id, token: Some(token), url: live_url(base) })
}

async fn post_json(client: &Client, url: &str, key: &str, body: &Value) -> Result<Value, String> {
  let payload = serde_json::to_vec(body).map_err(|error| error.to_string())?;
  let response = client
    .post(url)
    .timeout(REQUEST_TIMEOUT)
    .header(X_GOOG_API_KEY, key)
    .header(CONTENT_TYPE, APPLICATION_JSON)
    .body(payload)
    .send()
    .await
    .map_err(|error| scrub(&error.to_string(), key))?;
  let status = response.status();
  let bytes = response.bytes().await.map_err(|error| scrub(&error.to_string(), key))?;
  if !status.is_success() {
    let text = String::from_utf8_lossy(&bytes);
    let shown: String = scrub(&text, key).chars().take(300).collect();
    return Err(format!("the voice service answered {status}: {shown}"));
  }
  serde_json::from_slice(&bytes).map_err(|error| scrub(&error.to_string(), key))
}

#[cfg(test)]
mod tests {
  use super::super::languages::texts;
  use super::*;
  use crate::transcription_session::CredentialRef;
  use std::io::Write;
  use std::net::{TcpListener, TcpStream};
  use std::thread::JoinHandle;

  const KEY: &str = "synthetic-key-value";

  /// A local HTTP server that answers each request in order with the next `(status, body)`. It returns the base URL and
  /// the requests it received, each as its head and body.
  fn fake_service(answers: Vec<(u16, &'static str)>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a local port");
    let address = listener.local_addr().expect("the local address");
    let handle = std::thread::spawn(move || {
      let mut requests = Vec::new();
      for (status, body) in answers {
        let (mut stream, _) = listener.accept().expect("accept a request");
        requests.push(read_request(&mut stream));
        let reply = format!(
          "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
          body.len()
        );
        stream.write_all(reply.as_bytes()).expect("write the answer");
      }
      requests
    });
    (format!("http://{address}/v1beta"), handle)
  }

  fn read_request(stream: &mut TcpStream) -> String {
    use std::io::Read;
    let mut data = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
      let read = stream.read(&mut chunk).expect("read the request");
      data.extend_from_slice(&chunk[..read]);
      let Some(end) = data.windows(4).position(|window| window == b"\r\n\r\n") else {
        continue;
      };
      let head = String::from_utf8_lossy(&data[..end]).to_string();
      let length = head
        .lines()
        .find_map(|line| {
          line.strip_prefix("content-length: ").or(line.strip_prefix("Content-Length: "))
        })
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
      if data.len() >= end + 4 + length {
        return String::from_utf8_lossy(&data[..end + 4 + length]).to_string();
      }
    }
  }

  fn settings(endpoint: String) -> TalkSettings {
    TalkSettings {
      model: "synthetic-live".to_string(),
      endpoint,
      credential: CredentialRef { section: "gemini".to_string(), field: "api_key".to_string() },
      use_relay: false,
      session: None,
      speech_model: None,
      trial: None,
    }
  }

  #[test]
  fn the_socket_url_swaps_the_scheme_and_adds_the_live_path() {
    assert_eq!(
      live_url("https://generativelanguage.googleapis.com/v1beta"),
      "wss://generativelanguage.googleapis.com/v1beta/interactions/live"
    );
  }

  #[test]
  fn the_instruction_reads_the_reply_first_and_leaves_the_reply_out_when_none() {
    let english = texts(&[]);
    let with = instruction(english, "Synthetic session: Synthetic reply", "earlier words");
    assert!(with.contains(english.reply_intro), "{with}");
    assert!(with.contains("Synthetic session: Synthetic reply"));
    assert!(with.ends_with("earlier words"));
    let without = instruction(english, "", "");
    assert!(without.contains(english.no_reply));
    assert!(!without.contains(english.context_intro));
  }

  #[test]
  fn the_instruction_follows_the_set_of_the_first_language() {
    let chinese = texts(&["zh".to_string()]);
    let instruction_zh = instruction(chinese, "", "");
    assert!(instruction_zh.contains(chinese.rules), "{instruction_zh}");
    assert!(!instruction_zh.contains(texts(&[]).rules));
    assert!(instruction_zh.contains(SEND_TOOL), "{instruction_zh}");
    let english = instruction(texts(&[]), "", "");
    assert!(english.contains(texts(&[]).rules));
    assert!(!english.contains(chinese.rules));
  }

  #[test]
  fn the_mint_names_an_expiry_thirty_minutes_away_and_no_use_count() {
    let before = SystemTime::now();
    let body = mint_body();
    let after = SystemTime::now();
    assert!(body.get("uses").is_none(), "{body}");
    let expires = body["expire_time"].as_str().expect("the expiry is a string");
    let lower = iso_from_system_time(before + TOKEN_LIFETIME);
    let upper = iso_from_system_time(after + TOKEN_LIFETIME);
    assert!(
      lower.as_str() <= expires && expires <= upper.as_str(),
      "{expires} is not 30 minutes out"
    );
  }

  #[test]
  fn scrub_removes_the_key_from_any_text() {
    assert_eq!(scrub(&format!("a {KEY} b {KEY}"), KEY), "a *** b ***");
  }

  #[tokio::test]
  async fn open_creates_the_session_then_mints_a_token_with_the_key_in_the_header_only() {
    let (endpoint, handle) = fake_service(vec![
      (200, r#"{"id":"synthetic-interaction"}"#),
      (200, r#"{"auth_token":"synthetic-token"}"#),
    ]);
    let opened =
      open(&settings(endpoint), KEY, "synthetic instruction").await.expect("the session opens");
    assert_eq!(opened.id, "synthetic-interaction");
    assert_eq!(opened.token.as_deref(), Some("synthetic-token"));
    assert!(opened.url.ends_with("/v1beta/interactions/live"), "{}", opened.url);
    let requests = handle.join().expect("the fake service finished");
    assert!(requests[0].starts_with("POST /v1beta/interactions "), "{}", requests[0]);
    assert!(requests[0].to_lowercase().contains(&format!("x-goog-api-key: {KEY}")));
    assert!(
      requests[1].starts_with("POST /v1beta/interactions/synthetic-interaction/auth_tokens ")
    );
    assert!(requests[1].contains("expire_time"), "{}", requests[1]);
    assert!(!format!("{opened:?}").contains(KEY));
  }

  #[test]
  fn the_relay_answer_holds_no_token_field() {
    let opened = OpenedSession {
      id: "synthetic-interaction".to_string(),
      token: None,
      url: RELAY_PATH.to_string(),
    };
    let answer = serde_json::to_value(&opened).expect("the session serializes");
    assert!(answer.get("token").is_none(), "{answer}");
    assert_eq!(answer["url"], RELAY_PATH);
  }

  #[tokio::test]
  async fn an_upstream_refusal_that_echoes_the_key_comes_back_scrubbed() {
    let (endpoint, handle) =
      fake_service(vec![(403, r#"{"error":"synthetic-key-value refused"}"#)]);
    let error =
      open(&settings(endpoint), KEY, "synthetic").await.expect_err("the refusal fails the open");
    assert!(error.contains("403"), "{error}");
    assert!(!error.contains(KEY), "{error}");
    handle.join().expect("the fake service finished");
  }
}
