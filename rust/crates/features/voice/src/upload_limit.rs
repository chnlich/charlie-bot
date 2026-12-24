//! The size limit on a recording upload, enforced while the body is read.

use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;
use charliebot_compat::extract::{self, Form};
use charliebot_compat::responses;
use futures_util::StreamExt;
use serde_json::json;

use crate::audio::{MAX_RECORDING_SAMPLES, SAMPLE_RATE};
use crate::wav;

/// Bytes for the multipart framing and the text fields (run id, backend, devices) that travel with the WAV.
const FORM_FIELDS_ALLOWANCE_BYTES: usize = 64 * 1024;

/// The largest upload body the recording route reads: the longest allowed recording as 16 kHz mono PCM16, the WAV
/// header that holds it, and the allowance for the form fields. A change to `MAX_RECORDING_SAMPLES` or to the sample
/// format moves it.
const UPLOAD_LIMIT_BYTES: usize =
  MAX_RECORDING_SAMPLES * wav::CHANNELS as usize * wav::SAMPLE_WIDTH as usize
    + wav::FILE_HEADER_BYTES
    + FORM_FIELDS_ALLOWANCE_BYTES;

/// Reads a recording upload's multipart form. The body is read chunk by chunk, and the chunk that would take it past
/// `UPLOAD_LIMIT_BYTES` is refused with 413 before any part is parsed or written. No more than the limit plus one chunk
/// is read, and a refused upload leaves no file behind. The recording route lifts axum's default body limit, which would
/// otherwise cap the buffered body at 2 MiB in the multipart parser; this limit replaces it.
pub(crate) async fn read_upload_form(request: Request) -> Result<Form, Box<Response>> {
  let (parts, body) = request.into_parts();
  let mut chunks = body.into_data_stream();
  let mut buffered: Vec<u8> = Vec::new();
  while let Some(chunk) = chunks.next().await {
    let chunk = chunk.map_err(|error| {
      Box::new(responses::fast_json(
        StatusCode::BAD_REQUEST,
        &json!({ "error": format!("voice upload body could not be read: {error}") }),
      ))
    })?;
    if buffered.len() + chunk.len() > UPLOAD_LIMIT_BYTES {
      return Err(Box::new(too_large()));
    }
    buffered.extend_from_slice(&chunk);
  }
  extract::read_form(Request::from_parts(parts, Body::from(buffered))).await
}

/// The 413 refusal, which names the byte limit and the recording length it holds.
fn too_large() -> Response {
  let message = format!(
    "voice upload exceeds the {UPLOAD_LIMIT_BYTES}-byte limit for a {}s recording",
    MAX_RECORDING_SAMPLES / SAMPLE_RATE
  );
  responses::fast_json(StatusCode::PAYLOAD_TOO_LARGE, &json!({ "error": message }))
}

#[cfg(test)]
mod tests {
  use std::path::{Path, PathBuf};
  use std::sync::Arc;
  use std::sync::atomic::{AtomicUsize, Ordering};

  use axum::Router;
  use axum::body::{Body, Bytes, to_bytes};
  use axum::extract::{DefaultBodyLimit, Request};
  use axum::http::{Method, StatusCode, header};
  use axum::response::Response;
  use axum::routing::post;
  use charliebot_compat::responses;
  use charliebot_services::{FeatureContext, RuntimeHooks};
  use futures_util::{StreamExt, stream};
  use serde_json::{Map, Value, json};
  use tempfile::TempDir;
  use tower::ServiceExt;

  use super::{UPLOAD_LIMIT_BYTES, read_upload_form};
  use crate::api::{DEVICE_FIELDS, routes};
  use crate::audio::{MAX_RECORDING_SAMPLES, SAMPLE_RATE};
  use crate::wav;

  const SESSION_ID: &str = "session-a";
  const RUN_ID: &str = "0a1b2c3d";
  const BOUNDARY: &str = "synthetic-boundary";
  const CHUNK_BYTES: usize = 64 * 1024;

  fn features_over_empty_home(home: &TempDir) -> Arc<FeatureContext> {
    std::fs::write(home.path().join("config.yaml"), "").expect("write the synthetic config");
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("features.voice", crate::entry::register_alone)
      .expect("register the voice config section");
    charliebot_services::test_home::features_over(home.path(), Arc::new(registry))
  }

  /// A multipart upload whose audio part streams `chunks` chunks of `chunk_bytes` zero bytes, counting each chunk the
  /// route pulls from the body into `pulled`.
  fn streaming_upload(chunks: usize, chunk_bytes: usize, pulled: &Arc<AtomicUsize>) -> Request {
    let head = format!(
      "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"audio\"; filename=\"recording.wav\"\r\n\
       Content-Type: audio/wav\r\n\r\n"
    );
    let counter = Arc::clone(pulled);
    let body = stream::once(async { Ok::<_, std::io::Error>(Bytes::from(head)) }).chain(
      stream::iter(0..chunks).map(move |_| {
        counter.fetch_add(chunk_bytes, Ordering::SeqCst);
        Ok::<_, std::io::Error>(Bytes::from(vec![0_u8; chunk_bytes]))
      }),
    );
    Request::builder()
      .method(Method::POST)
      .uri(format!("/api/voice/{SESSION_ID}"))
      .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"))
      .body(Body::from_stream(body))
      .expect("build the synthetic upload request")
  }

  /// The request carrying `body` in 64 KiB chunks, with a Content-Length header when `declare_length` is set.
  fn upload_request(body: &[u8], declare_length: bool) -> Request {
    let chunks: Vec<Result<Bytes, std::io::Error>> =
      body.chunks(CHUNK_BYTES).map(|chunk| Ok(Bytes::copy_from_slice(chunk))).collect();
    let mut builder = Request::builder()
      .method(Method::POST)
      .uri(format!("/api/voice/{SESSION_ID}"))
      .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"));
    if declare_length {
      builder = builder.header(header::CONTENT_LENGTH, body.len().to_string());
    }
    builder
      .body(Body::from_stream(stream::iter(chunks)))
      .expect("build the synthetic upload request")
  }

  /// A WAV of `samples` 16 kHz mono PCM16 samples, all silence.
  fn wav_of(samples: usize) -> Vec<u8> {
    let mut out = Vec::new();
    wav::write_to(&mut out, &vec![0_u8; samples * 2]).expect("write a synthetic WAV");
    out
  }

  /// The recording route's form read, answering the audio size and the text fields as JSON.
  async fn read_form_reply(request: Request) -> Response {
    match read_upload_form(request).await {
      Ok(form) => {
        let audio = form.file("audio").expect("the audio part is read");
        let audio_bytes = std::fs::metadata(audio.file.path()).expect("stat the audio part").len();
        responses::fast_json(
          StatusCode::OK,
          &json!({
            "audio_bytes": audio_bytes,
            "run_id": form.text("run_id"),
            "backend": form.text("backend"),
            "devices": form.text("devices"),
          }),
        )
      }
      Err(response) => *response,
    }
  }

  /// The form read behind the route's body-limit setting, so a test reads a body the way the route does.
  fn form_router() -> Router {
    Router::new()
      .route("/api/voice/{session_id}", post(read_form_reply).layer(DefaultBodyLimit::disable()))
  }

  /// Sends `body` through the form read and returns the reply's status and JSON.
  async fn read_reply(body: &[u8], declare_length: bool) -> (StatusCode, Value) {
    let response = form_router()
      .oneshot(upload_request(body, declare_length))
      .await
      .expect("the router is infallible");
    let status = response.status();
    let reply = to_bytes(response.into_body(), 4096).await.expect("read the reply");
    (status, serde_json::from_slice(&reply).expect("the reply is JSON"))
  }

  /// The devices form field: an object carrying exactly the device keys the route accepts.
  fn devices_json() -> String {
    let fields: Map<String, Value> =
      DEVICE_FIELDS.iter().map(|field| (field.to_string(), Value::Null)).collect();
    Value::Object(fields).to_string()
  }

  /// The multipart body of an upload: the `audio` part holding `audio`, then the run id, backend and devices fields.
  fn multipart_body(audio: &[u8]) -> Vec<u8> {
    let mut body = format!(
      "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"audio\"; filename=\"recording.wav\"\r\n\
       Content-Type: audio/wav\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(audio);
    body.extend_from_slice(b"\r\n");
    let devices = devices_json();
    for (name, value) in
      [("run_id", RUN_ID), ("backend", "openai_realtime"), ("devices", devices.as_str())]
    {
      body.extend_from_slice(
        format!(
          "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
        .as_bytes(),
      );
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
  }

  fn files_under(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else {
      return Vec::new();
    };
    entries
      .flat_map(|entry| {
        let path = entry.expect("read a directory entry").path();
        if path.is_dir() { files_under(&path) } else { vec![path] }
      })
      .collect()
  }

  #[tokio::test]
  async fn an_upload_far_past_the_recording_cap_is_refused_while_it_is_read() {
    const CHUNKS: usize = 800; // 50 MiB, several times the limit
    let home = tempfile::tempdir().expect("make a synthetic home");
    let features = features_over_empty_home(&home);
    let before = files_under(home.path());
    let pulled = Arc::new(AtomicUsize::new(0));
    let response = routes(&features)
      .oneshot(streaming_upload(CHUNKS, CHUNK_BYTES, &pulled))
      .await
      .expect("the router is infallible");
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let read = pulled.load(Ordering::SeqCst);
    assert!(read <= UPLOAD_LIMIT_BYTES + CHUNK_BYTES, "the read pulled {read} bytes");
    assert_eq!(files_under(home.path()), before, "a refused upload leaves no file");
  }

  #[tokio::test]
  async fn a_body_one_byte_over_the_limit_is_refused_with_413_with_and_without_a_content_length() {
    let overhead = multipart_body(&[]).len();
    let body = multipart_body(&vec![0_u8; UPLOAD_LIMIT_BYTES + 1 - overhead]);
    assert_eq!(body.len(), UPLOAD_LIMIT_BYTES + 1);
    for declare_length in [true, false] {
      let home = tempfile::tempdir().expect("make a synthetic home");
      let features = features_over_empty_home(&home);
      let before = files_under(home.path());
      let response = routes(&features)
        .oneshot(upload_request(&body, declare_length))
        .await
        .expect("the router is infallible");
      assert_eq!(
        response.status(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "with a Content-Length header: {declare_length}"
      );
      let reply = to_bytes(response.into_body(), 4096).await.expect("read the refusal");
      let reply: Value = serde_json::from_slice(&reply).expect("the refusal is JSON");
      let message = reply["error"].as_str().expect("the refusal carries an error text");
      assert!(message.contains(&UPLOAD_LIMIT_BYTES.to_string()), "the refusal is {message:?}");
      assert_eq!(files_under(home.path()), before, "a refused upload leaves no file");
    }
  }

  #[tokio::test]
  async fn a_body_exactly_at_the_limit_is_not_refused_for_its_size() {
    let overhead = multipart_body(&[]).len();
    let audio_bytes = UPLOAD_LIMIT_BYTES - overhead;
    let body = multipart_body(&vec![0_u8; audio_bytes]);
    let (status, reply) = read_reply(&body, true).await;
    assert_eq!(status, StatusCode::OK, "the reply is {reply}");
    assert_eq!(reply["audio_bytes"].as_u64(), Some(audio_bytes as u64));
  }

  #[tokio::test]
  async fn a_five_minute_wav_with_every_form_field_passes_the_limit() {
    let wav = wav_of(MAX_RECORDING_SAMPLES);
    let body = multipart_body(&wav);
    assert!(body.len() < UPLOAD_LIMIT_BYTES);
    let devices = devices_json();
    let (status, reply) = read_reply(&body, true).await;
    assert_eq!(status, StatusCode::OK, "the reply is {reply}");
    assert_eq!(reply["audio_bytes"].as_u64(), Some(wav.len() as u64));
    assert_eq!(reply["run_id"].as_str(), Some(RUN_ID));
    assert_eq!(reply["backend"].as_str(), Some("openai_realtime"));
    assert_eq!(reply["devices"].as_str(), Some(devices.as_str()));
  }

  #[tokio::test]
  async fn a_body_under_the_limit_that_holds_too_many_samples_keeps_its_400() {
    let home = tempfile::tempdir().expect("make a synthetic home");
    let features = features_over_empty_home(&home);
    let body = multipart_body(&wav_of(MAX_RECORDING_SAMPLES + 1));
    assert!(body.len() < UPLOAD_LIMIT_BYTES);
    let response = routes(&features)
      .oneshot(upload_request(&body, true))
      .await
      .expect("the router is infallible");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let reply = to_bytes(response.into_body(), 4096).await.expect("read the refusal");
    let reply: Value = serde_json::from_slice(&reply).expect("the refusal is JSON");
    let expected =
      format!("voice recording exceeds the {}s limit", MAX_RECORDING_SAMPLES / SAMPLE_RATE);
    assert_eq!(reply["error"].as_str(), Some(expected.as_str()));
  }
}
