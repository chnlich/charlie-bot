//! The wire form of a catch-up: the replay and its closing frame as one compressed message.

use std::io::Write;

use axum::extract::ws::{Message, WebSocket};
use flate2::Compression;
use flate2::write::GzEncoder;
use futures_util::SinkExt;
use futures_util::stream::SplitSink;
use serde_json::Value;

/// Sends one replay and its closing `catchup_complete` frame as a single gzip-compressed binary
/// message holding their JSON array, `complete` last. A reconnecting page's replay is the burst a
/// slow link feels most, and one deflate stream over the whole array costs a fraction of the frames
/// sent one by one — and of the link turns they would each take. The page inflates the batch and
/// dispatches each member as the frame it replaces. Returns whether the batch went out.
pub(super) async fn send_catchup_frames(
  sender: &mut SplitSink<WebSocket, Message>,
  mut frames: Vec<Value>,
  complete: &Value,
  session_id: &str,
) -> bool {
  frames.push(complete.clone());
  let payload = serde_json::to_vec(&frames).expect("JSON values serialize to WebSocket text");
  let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
  encoder.write_all(&payload).expect("gzip encoding to a Vec cannot fail");
  let compressed = encoder.finish().expect("gzip encoding to a Vec cannot fail");
  match sender.send(Message::Binary(compressed.into())).await {
    Ok(()) => true,
    Err(error) => {
      tracing::debug!(session_id, error = %error, "session_ws_catchup_send_failed");
      false
    }
  }
}
