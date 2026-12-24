//! The relay path's create. The gateway binds a session's resumption id to the key that created it. The REST create takes
//! the key in `x-goog-api-key`, and the id it answers with does not resume on a socket that carries the key as a Bearer
//! header (the gateway refuses it with 1008). So on the relay path the session is created on a live socket with the
//! Bearer header, which closes once it has the id. The page then resumes the id through the relay. The token path keeps
//! the REST create.

use std::time::Duration;

use charliebot_compat::http_client::Settings;
use charliebot_compat::ws_client::{self, CloseFrame, Message};
use charliebot_core::headers::{AUTHORIZATION, bearer_value};
use serde_json::Value;
use tokio::time::timeout;

use super::live_relay::LIVE_OPTIONS;
use super::live_shared::scrub;

/// Creates the session on a live socket at `url`, with the Bearer header, then closes the socket. `body` holds the
/// session's fields, as the REST create takes them; the frame adds the create's event type. Returns the interaction id
/// the gateway answers with. The wait for the answer ends after `answer_timeout`, as the REST create's request does.
/// Errors come back with the key removed.
pub(super) async fn create_on_socket(
  url: &str,
  key: &str,
  body: &Value,
  answer_timeout: Duration,
) -> Result<String, String> {
  let bearer = bearer_value(key);
  let (sender, mut receiver) = ws_client::connect_with_headers(
    url,
    &[(AUTHORIZATION, bearer.as_str())],
    &LIVE_OPTIONS,
    &Settings::from_env(),
  )
  .await
  .map_err(|error| scrub(&error.to_string(), key))?;
  let mut frame = body.clone();
  frame["event_type"] = Value::from("interaction.create");
  sender
    .send(Message::Text(frame.to_string()))
    .await
    .map_err(|error| scrub(&error.to_string(), key))?;
  let received = timeout(answer_timeout, receiver.recv()).await.map_err(|_| {
    format!("the voice service did not answer the create within {answer_timeout:?}")
  })?;
  // The gateway answers with the JSON in a binary frame, which the page reads the same way as a text frame.
  let answer = match received {
    Some(Ok(Message::Text(text))) => text,
    Some(Ok(Message::Binary(bytes))) => {
      String::from_utf8(bytes).map_err(|error| scrub(&error.to_string(), key))?
    }
    Some(Ok(Message::Close(frame))) => return Err(closed_before_create(frame, key)),
    Some(Err(error)) => return Err(scrub(&error.to_string(), key)),
    None => return Err("the voice service closed before it created the session".to_string()),
  };
  let created: Value =
    serde_json::from_str(&answer).map_err(|error| scrub(&error.to_string(), key))?;
  let event = created["event_type"].as_str().unwrap_or_default();
  if event != "interaction.created" {
    return Err(format!(
      "the voice service answered {} instead of interaction.created",
      scrub(event, key)
    ));
  }
  let id = created["interaction_id"]
    .as_str()
    .ok_or_else(|| "the voice service's created frame holds no interaction_id".to_string())?
    .to_string();
  sender.send(Message::Close(None)).await.map_err(|error| scrub(&error.to_string(), key))?;
  Ok(id)
}

/// The error for a close that comes before the create's answer: its code and reason, with the key removed.
fn closed_before_create(frame: Option<CloseFrame>, key: &str) -> String {
  match frame {
    Some(frame) => format!(
      "the voice service closed before it created the session: code {} {}",
      frame.code,
      scrub(&frame.reason, key)
    ),
    None => "the voice service closed before it created the session".to_string(),
  }
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex};

  use futures_util::{SinkExt, StreamExt};
  use serde_json::json;
  use tokio::net::TcpListener;
  use tokio::task::JoinHandle;
  use tokio_tungstenite::accept_async;
  use tokio_tungstenite::accept_hdr_async;
  use tokio_tungstenite::tungstenite::Message as TestMessage;
  use tokio_tungstenite::tungstenite::handshake::server::{
    ErrorResponse, Request, Response as HandshakeResponse,
  };

  use super::*;

  const KEY: &str = "synthetic-gateway-key";

  /// A fake live service that answers one create with `answer` in a binary frame, as the gateway does. Its task returns
  /// the Authorization header the create arrived with and the create frame.
  // `accept_hdr_async` fixes its callback error to `ErrorResponse`, an HTTP response object.
  #[allow(clippy::result_large_err)]
  async fn fake_live(answer: Value) -> (String, JoinHandle<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the fake live service");
    let url = format!("ws://{}/interactions/live", listener.local_addr().expect("the address"));
    let handle = tokio::spawn(async move {
      let (stream, _) = listener.accept().await.expect("the create connects");
      let header = Arc::new(Mutex::new(String::new()));
      let seen = header.clone();
      let record = move |request: &Request,
                         response: HandshakeResponse|
            -> Result<HandshakeResponse, ErrorResponse> {
        let value = request.headers().get("authorization").and_then(|v| v.to_str().ok());
        *seen.lock().expect("the header lock") = value.unwrap_or_default().to_string();
        Ok(response)
      };
      let mut socket = accept_hdr_async(stream, record).await.expect("accept the create");
      let frame = match socket.next().await {
        Some(Ok(TestMessage::Text(text))) => serde_json::from_str(&text).expect("a JSON create"),
        other => panic!("the create is not a text frame: {other:?}"),
      };
      socket
        .send(TestMessage::Binary(answer.to_string().into_bytes().into()))
        .await
        .expect("answer the create");
      loop {
        match socket.next().await {
          Some(Ok(TestMessage::Close(_))) => break,
          Some(Ok(_)) => continue,
          other => panic!("the create ended without a close: {other:?}"),
        }
      }
      socket.flush().await.expect("send the close reply");
      let header = header.lock().expect("the header lock").clone();
      (header, frame)
    });
    (url, handle)
  }

  #[tokio::test]
  async fn the_create_carries_the_bearer_key_and_returns_the_created_id() {
    let answer = json!({"event_type": "interaction.created", "interaction_id": "synthetic-id"});
    let (url, handle) = fake_live(answer).await;
    let body = json!({"model": "synthetic-live", "store": false});
    let id = create_on_socket(&url, KEY, &body, Duration::from_secs(5))
      .await
      .expect("the create succeeds");
    assert_eq!(id, "synthetic-id");
    let (header, frame) = handle.await.expect("the fake live service finished");
    assert_eq!(header, format!("Bearer {KEY}"));
    assert_eq!(frame["event_type"], "interaction.create");
    assert_eq!(frame["model"], "synthetic-live");
  }

  /// A fake live service that reads one create and never answers it. It holds the socket until its task is aborted.
  async fn silent_live() -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the silent service");
    let url = format!("ws://{}/interactions/live", listener.local_addr().expect("the address"));
    let handle = tokio::spawn(async move {
      let (stream, _) = listener.accept().await.expect("the create connects");
      let mut socket = accept_async(stream).await.expect("accept the create");
      socket.next().await;
      tokio::time::sleep(Duration::from_secs(60)).await;
    });
    (url, handle)
  }

  #[tokio::test]
  async fn a_create_the_service_never_answers_fails_at_the_timeout() {
    let (url, handle) = silent_live().await;
    let body = json!({"model": "synthetic-live"});
    let error = create_on_socket(&url, KEY, &body, Duration::from_millis(50))
      .await
      .expect_err("the create fails at the timeout");
    handle.abort();
    assert!(error.contains("did not answer the create within 50ms"), "{error}");
    assert!(!error.contains(KEY), "the error holds the key");
  }
}
