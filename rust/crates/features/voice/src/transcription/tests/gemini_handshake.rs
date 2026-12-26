//! The opening request of the `gemini` protocol.

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

#[tokio::test]
async fn gemini_handshake_carries_the_key_only_in_its_header() {
  let (listener, endpoint) = fake_listener().await;
  let fake = tokio::spawn(async move {
    let (mut stream, _) = listener.accept().await.expect("accept the backend connection");
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
      request.push(stream.read_u8().await.expect("read the opening request"));
    }
    stream
      .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
      .await
      .expect("refuse the handshake");
    String::from_utf8(request).expect("the opening request is text")
  });
  let backend = Backend::gemini_for_test("synthetic-key", &format!("{endpoint}/live"));
  let (task, _events, _cancel) = start_transcription(backend, AudioQueue::new());
  assert_eq!(
    task.await.expect("Gemini task completes").unwrap_err(),
    "server rejected WebSocket connection: HTTP 403"
  );
  let request = fake.await.expect("fake server task").to_ascii_lowercase();
  assert!(request.starts_with("get /live http/1.1\r\n"), "{request}");
  assert!(request.contains("\r\nx-goog-api-key: synthetic-key\r\n"), "{request}");
}
