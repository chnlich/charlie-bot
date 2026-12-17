use std::future::Future;
use std::io;
use std::task::Poll;
use std::{pin::Pin, sync::Arc};

use charliebot_core::event_types;
use serde_json::json;
use tokio::io::AsyncWrite;

use super::codec;
use crate::midturn_delivery::DeliveryState;

struct FailAfterRelease {
  writes: usize,
  started: Option<tokio::sync::oneshot::Sender<()>>,
  release: tokio::sync::oneshot::Receiver<()>,
}

impl AsyncWrite for FailAfterRelease {
  fn poll_write(
    self: Pin<&mut Self>,
    cx: &mut std::task::Context<'_>,
    buf: &[u8],
  ) -> Poll<io::Result<usize>> {
    let this = self.get_mut();
    if this.writes == 0 {
      this.writes += 1;
      return Poll::Ready(Ok(buf.len()));
    }
    if let Some(started) = this.started.take() {
      started.send(()).expect("the test is waiting for the write to start");
    }
    match Pin::new(&mut this.release).poll(cx) {
      Poll::Ready(_) => Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed input"))),
      Poll::Pending => Poll::Pending,
    }
  }

  fn poll_flush(self: Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
    Poll::Ready(Ok(()))
  }

  fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> Poll<io::Result<()>> {
    Poll::Ready(Ok(()))
  }
}

#[tokio::test]
async fn an_earlier_response_cannot_ack_a_write_until_its_stdin_result_is_known() {
  let dir = tempfile::tempdir().unwrap();
  let state = DeliveryState::new("run-racing-write", codec());
  state.set_run_dir(dir.path()).unwrap();
  let (started_tx, started_rx) = tokio::sync::oneshot::channel();
  let (release_tx, release_rx) = tokio::sync::oneshot::channel();
  state
    .write_prompt(
      Box::new(FailAfterRelease { writes: 0, started: Some(started_tx), release: release_rx }),
      Arc::new(|| false),
      "prompt",
    )
    .await
    .unwrap();

  let write_state = Arc::clone(&state);
  let write =
    tokio::spawn(async move { write_state.offer(vec![("m1".into(), "message".into())]).await });
  started_rx.await.unwrap();

  let event = state
    .observe(&json!({"answer": true}))
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::INPUT_DELIVERED)
    .unwrap();
  let check_state = Arc::clone(&state);
  let check =
    tokio::spawn(async move { check_state.delivery_event_is_committed(&event).await.unwrap() });
  tokio::task::yield_now().await;
  assert!(!check.is_finished(), "the receipt waits for the in-flight write result");

  release_tx.send(()).unwrap();
  assert!(write.await.unwrap().is_err());
  assert!(!check.await.unwrap(), "a failed write cannot leave a delivery receipt in chat");
}
