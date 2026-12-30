//! `/ws/browser`: the extension's connection. Its first message holds the connection code's secret and the sites with an
//! open tab with their steps, and the server answers `{"ready": true}` when it takes the connection.
//!
//! Close codes: 4003 the code is wrong, 4000 the code is right and no agent works now.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::response::Response;
use charliebot_services::{FeatureContext, WebSocketRequest};
use serde::Deserialize;
use serde_json::Value;
use tokio::time::{Instant, interval, timeout};

use crate::code;
use crate::hub::{Hub, Sites};

const WRONG_CODE: u16 = 4003;
const IDLE: u16 = 4000;
/// The extension sends a message every 20 seconds. A connection silent for longer than this is gone.
const SILENT: Duration = Duration::from_secs(60);
/// A screenshot arrives in one message.
const MAX_MESSAGE: usize = 64 << 20;

#[derive(Deserialize)]
struct Hello {
  code: String,
  sites: Sites,
  /// The extension only tests the code, from its settings page.
  #[serde(default)]
  probe: bool,
  /// The user stopped the extension while it had no connection here.
  #[serde(default)]
  stopped: bool,
}

pub(crate) async fn serve(
  hub: &'static Hub,
  features: Arc<FeatureContext>,
  request: WebSocketRequest,
) -> Response {
  request
    .upgrade
    .max_message_size(MAX_MESSAGE)
    .max_frame_size(MAX_MESSAGE)
    .on_upgrade(move |socket| async move { talk(hub, &features, socket).await })
}

async fn talk(hub: &Hub, features: &FeatureContext, mut socket: WebSocket) {
  let Ok(Some(Ok(Message::Text(first)))) = timeout(Duration::from_secs(10), socket.recv()).await
  else {
    return;
  };
  let Ok(hello) = serde_json::from_str::<Hello>(&first) else {
    return;
  };
  let key = features.credentials.get().ok().and_then(|held| held.access_key().ok().flatten());
  if !code::admits(&hello.code, key.as_deref()) {
    close(socket, WRONG_CODE).await;
    return;
  }
  if hello.stopped {
    hub.stop();
  }
  let attached = if hello.probe || hello.stopped { None } else { hub.attach(hello.sites) };
  let Some((id, mut outbound)) = attached else {
    close(socket, IDLE).await;
    return;
  };
  tracing::info!("browser_extension_connected");
  if socket.send(Message::text(r#"{"ready":true}"#)).await.is_ok() {
    let mut tick = interval(Duration::from_secs(1));
    let mut heard = Instant::now();
    loop {
      tokio::select! {
        message = outbound.recv() => {
          let Some(message) = message else { break };
          if socket.send(Message::text(message)).await.is_err() {
            break;
          }
        }
        message = socket.recv() => match message {
          Some(Ok(Message::Text(text))) => {
            heard = Instant::now();
            if let Ok(data) = serde_json::from_str::<Value>(&text) {
              hub.take(id, data);
            }
          }
          Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
          Some(Ok(_)) => heard = Instant::now(),
        },
        _ = tick.tick() => {
          if heard.elapsed() > SILENT || hub.finished(id) {
            break;
          }
        }
      }
    }
  }
  hub.detach(id);
  close(socket, IDLE).await;
  tracing::info!("browser_extension_disconnected");
}

async fn close(mut socket: WebSocket, code: u16) {
  // The peer may be gone already.
  let _ = socket.send(Message::Close(Some(CloseFrame { code, reason: "".into() }))).await;
}
