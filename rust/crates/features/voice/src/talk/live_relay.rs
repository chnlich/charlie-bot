//! The talk page's socket relay, `/ws/talk/relay`. With `voice.talk.use_relay` set, the page opens this socket in place of
//! the live service's. The server opens the live socket with the gateway key in its `Authorization` header and copies
//! frames both ways, unchanged, until one side closes; a close passes its code on to the other side. The server has one
//! login, so one relay is open at a time: a new relay closes the open one on both sides, then opens its own. Each relay
//! ends `TOKEN_LIFETIME` after it opens. The two directions are copied independently, and each send and close has a
//! time bound, so a side that reads nothing cannot hold the relay open. The key leaves through no frame, close reason or log line: refusals carry
//! fixed reasons, and error text is scrubbed before it is logged.

use std::fmt::Display;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::response::Response;
use charliebot_compat::http_client::Settings;
use charliebot_compat::ws_client::{
  self, CloseFrame as LiveClose, Message as LiveMessage, Options, Receiver, Sender,
  WEBSOCKETS_16_DEFAULTS,
};
use charliebot_core::headers::{AUTHORIZATION, X_GOOG_API_KEY, bearer_value};
use charliebot_core::logging::VOICE_LOG_TARGET;
use charliebot_services::{FeatureContext, WebSocketRequest};
use futures_util::future::BoxFuture;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::live_shared::{TOKEN_LIFETIME, live_url, scrub, talk_key};
use super::transcripts::{Feed, Lines, Transcripts};
use crate::config::{VOICE_SECTION_KEY, VoiceSettings};
#[cfg(test)]
use hooks::SendMark;

/// The path the page opens the relay at.
pub(crate) const RELAY_PATH: &str = "/ws/talk/relay";
/// The gateway's frame cap. A larger frame closes the live socket with 1009, so the relay takes no larger frame either.
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub(super) const LIVE_OPTIONS: Options =
  Options { max_size: Some(MAX_FRAME_BYTES), ..WEBSOCKETS_16_DEFAULTS };
const CLOSE_NORMAL: u16 = 1000;
const CLOSE_POLICY: u16 = 1008;
const CLOSE_INTERNAL: u16 = 1011;
/// Codes a close frame cannot carry (RFC 6455, section 7.4.1). A close that has one of them sends no code.
const RESERVED_CODES: [u16; 3] = [1005, 1006, 1015];
const REFUSED_UNAVAILABLE: &str = "the talk relay is not available";
pub(super) const REPLACED: &str = "a newer talk relay replaced this one";
const LIVE_FAILED: &str = "the live service did not open";
const LIVE_LOST: &str = "the live service failed";
const TIME_UP: &str = "the relay time is up";
/// The longest one frame may take to send. A phone on the road can pass nothing for several seconds and recover, so the
/// bound is well above that; a side that takes no frame for this long is lost, and the relay ends.
const SEND_BOUND: Duration = Duration::from_secs(30);
/// The longest a close may take. A healthy side answers well within it, and the person whose new relay waits for this
/// one is not held noticeably longer than that.
const CLOSE_BOUND: Duration = Duration::from_secs(2);

/// The close bound in force: `CLOSE_BOUND`, or the shorter one a test sets for its own thread.
fn close_bound() -> Duration {
  #[cfg(test)]
  if let Some(bound) = hooks::SHORT_CLOSE_BOUND.get() {
    return bound;
  }
  CLOSE_BOUND
}

/// Runs one frame's send. A test build marks it in flight, so a test can wait until a send stands still.
async fn in_flight<F: Future>(send: F) -> F::Output {
  #[cfg(test)]
  let _mark = SendMark::new();
  send.await
}

/// The relay slot. The server has one login, so one open relay is one per logged-in user. A relay that arrives ends the
/// newest relay, then waits until that relay has closed both its sockets, and only then opens its own.
pub(crate) struct RelaySlot {
  /// Ends the newest relay. Each relay that arrives replaces it, so a relay still waiting for its turn ends too.
  newest: std::sync::Mutex<Option<oneshot::Sender<()>>>,
  /// Held by the open relay from its start until both its sockets are closed. The next relay waits for it.
  turn: tokio::sync::Mutex<()>,
}

impl RelaySlot {
  pub(crate) const fn new() -> Self {
    Self { newest: std::sync::Mutex::new(None), turn: tokio::sync::Mutex::const_new(()) }
  }

  /// Ends the newest relay, and returns the stop signal of the relay that calls it.
  fn take_over(&self) -> oneshot::Receiver<()> {
    let (stop, stopped) = oneshot::channel();
    let previous = self.newest.lock().expect("the relay slot lock").replace(stop);
    // A relay that has already ended dropped its receiver, so the send fails and there is nothing left to end.
    if let Some(previous) = previous
      && previous.send(()).is_err()
    {
      tracing::debug!(target: VOICE_LOG_TARGET, "talk_relay_previous_already_ended");
    }
    stopped
  }
}

/// The one relay slot of the server: today's relay and the trial's share it, so one relay is open at a time.
static OPEN_RELAY: RelaySlot = RelaySlot::new();

/// The one relay slot, which today's relay and the trial's share.
pub(super) fn open_relay() -> &'static RelaySlot {
  &OPEN_RELAY
}

/// How a relay proves itself to the live service: the key it holds, and the header that carries it.
pub(crate) enum LiveAuth {
  /// `Authorization: Bearer <key>`, the gateway's form.
  Bearer(String),
  /// `x-goog-api-key: <key>`, the live service's own form.
  ApiKey(String),
}

impl LiveAuth {
  fn key(&self) -> &str {
    match self {
      Self::Bearer(key) | Self::ApiKey(key) => key,
    }
  }

  fn header(&self) -> (&'static str, String) {
    match self {
      Self::Bearer(key) => (AUTHORIZATION, bearer_value(key)),
      Self::ApiKey(key) => (X_GOOG_API_KEY, key.clone()),
    }
  }
}

/// A close the relay passes on: its code, when the code can be sent, and its reason.
#[derive(Debug, PartialEq, Eq)]
struct Close {
  code: Option<u16>,
  reason: String,
}

impl Close {
  fn new(code: u16, reason: &str) -> Self {
    Self { code: Some(code), reason: reason.to_string() }
  }

  fn none() -> Self {
    Self { code: None, reason: String::new() }
  }

  fn to_phone(&self) -> Message {
    Message::Close(self.code.map(|code| CloseFrame { code, reason: self.reason.clone().into() }))
  }

  fn to_live(&self) -> LiveMessage {
    LiveMessage::Close(self.code.map(|code| LiveClose { code, reason: self.reason.clone() }))
  }
}

/// `GET /ws/talk/relay`: the page's socket to the live service. The settings and the key are read as the page connects.
pub(crate) fn handler(
  features: Arc<FeatureContext>,
  request: WebSocketRequest,
) -> BoxFuture<'static, Response> {
  Box::pin(async move {
    let target = relay_target(&features);
    request.upgrade.max_message_size(MAX_FRAME_BYTES).max_frame_size(MAX_FRAME_BYTES).on_upgrade(
      move |socket| async move {
        match target {
          Ok((url, key)) => {
            bridge(socket, &url, &LiveAuth::Bearer(key), &OPEN_RELAY, TOKEN_LIFETIME, None).await
          }
          Err(reason) => refuse(socket, reason).await,
        }
      },
    )
  })
}

/// The live socket's URL and the key it opens with. A refusal gives a fixed reason; the cause goes to the log.
fn relay_target(features: &FeatureContext) -> Result<(String, String), &'static str> {
  let config = features.config.get().map_err(|error| {
    tracing::error!(target: VOICE_LOG_TARGET, error = %error, "talk_relay_config_unreadable");
    REFUSED_UNAVAILABLE
  })?;
  let settings = config.section::<VoiceSettings>(VOICE_SECTION_KEY);
  let talk = match &settings.talk {
    Some(talk) if talk.use_relay => talk.clone(),
    _ => {
      tracing::warn!(target: VOICE_LOG_TARGET, "talk_relay_refused_switch_off");
      return Err(REFUSED_UNAVAILABLE);
    }
  };
  let key = talk_key(features, &talk).map_err(|(_, message)| {
    tracing::error!(target: VOICE_LOG_TARGET, error = %message, "talk_relay_refused_no_key");
    REFUSED_UNAVAILABLE
  })?;
  Ok((live_url(talk.endpoint.trim_end_matches('/')), key))
}

/// Relays one page socket to one live socket at `url`, opened with `key`, until one side closes, `lifetime` passes or a
/// newer relay replaces it. The relay opens its live socket only once the open relay has closed both its sockets, and
/// it closes its page at once when a newer relay replaces it while it waits. The turn is released after both closes,
/// so the next relay never has a live socket open beside this one. With `transcripts`, the page's speech is also
/// transcribed and each utterance's text is sent to the page between the live socket's frames.
pub(crate) async fn bridge(
  socket: WebSocket,
  url: &str,
  auth: &LiveAuth,
  slot: &'static RelaySlot,
  lifetime: Duration,
  transcripts: Option<Transcripts>,
) {
  let key = auth.key();
  let mut replaced = slot.take_over();
  let (mut out, mut incoming) = socket.split();
  let turn = tokio::select! {
    biased;
    _ = &mut replaced => return close_phone(&mut out, &Close::new(CLOSE_NORMAL, REPLACED)).await,
    turn = slot.turn.lock() => turn,
  };
  let (header, value) = auth.header();
  let live = ws_client::connect_with_headers(
    url,
    &[(header, value.as_str())],
    &LIVE_OPTIONS,
    &Settings::from_env(),
  )
  .await;
  let (sender, mut receiver) = match live {
    Ok(pair) => pair,
    Err(error) => {
      tracing::error!(
        target: VOICE_LOG_TARGET,
        error = %scrub(&error.to_string(), key),
        "talk_relay_live_open_failed"
      );
      drop(turn);
      close_phone(&mut out, &Close::new(CLOSE_INTERNAL, LIVE_FAILED)).await;
      return;
    }
  };
  tracing::info!(target: VOICE_LOG_TARGET, "talk_relay_opened");
  let opened = Instant::now();
  let (mut feed, mut lines) = transcripts.map(Transcripts::start).unzip();
  let (close, ender) = tokio::select! {
    end = copy_to_live(&mut incoming, &sender, key, feed.as_mut()) => end,
    end = copy_to_phone(&mut out, &mut receiver, key, lines.as_mut()) => end,
    () = tokio::time::sleep(lifetime) => (Close::new(CLOSE_NORMAL, TIME_UP), Ender::Relay),
    _ = &mut replaced => (Close::new(CLOSE_NORMAL, REPLACED), Ender::Relay),
  };
  tracing::info!(
    target: VOICE_LOG_TARGET,
    code = ?close.code,
    seconds = opened.elapsed().as_secs(),
    "talk_relay_closed"
  );
  // Both closes run at once: neither side waits on the other's.
  let close_page = async {
    match ender {
      Ender::Page => flush_phone(&mut out).await,
      Ender::Live | Ender::Relay => close_phone(&mut out, &close).await,
    }
  };
  let close_service = async {
    if ender != Ender::Live {
      close_live(&sender, &close, key).await;
    }
  };
  tokio::join!(close_page, close_service);
  drop(turn);
}

/// Which side ended a relay. A page close is answered by its socket, which queued the reply when the close arrived, so
/// the page gets a flush and no close of ours; the live side then gets ours.
#[derive(Debug, PartialEq, Eq)]
enum Ender {
  /// The page sent its close.
  Page,
  /// The live socket closed or failed, so it needs no close of ours.
  Live,
  /// The relay ended here, by its lifetime, a newer relay or a failed page socket: both sides get our close.
  Relay,
}

/// Copies the page's frames to the live socket, in order, until the relay has to end. `feed` hears them too.
async fn copy_to_live(
  incoming: &mut SplitStream<WebSocket>,
  sender: &Sender,
  key: &str,
  mut feed: Option<&mut Feed>,
) -> (Close, Ender) {
  loop {
    let message = match incoming.next().await {
      Some(Ok(Message::Text(text))) => {
        if let Some(feed) = feed.as_deref_mut() {
          feed.frame(&text).await;
        }
        LiveMessage::Text(text.to_string())
      }
      Some(Ok(Message::Binary(bytes))) => LiveMessage::Binary(bytes.to_vec()),
      Some(Ok(Message::Close(frame))) => return (close_from_phone(frame), Ender::Page),
      Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
      Some(Err(error)) => {
        tracing::debug!(target: VOICE_LOG_TARGET, error = %error, "talk_relay_phone_read_failed");
        return (Close::none(), Ender::Relay);
      }
      None => return (Close::none(), Ender::Relay),
    };
    match timeout(SEND_BOUND, in_flight(sender.send(message))).await {
      Ok(Ok(())) => {}
      Ok(Err(error)) => {
        // A send fails once the live socket has closed. The other direction then reads that close and passes its code
        // on, so it gets the time to do so.
        tokio::time::sleep(close_bound()).await;
        return (live_lost(&error, key), Ender::Live);
      }
      Err(elapsed) => return (live_lost(&elapsed, key), Ender::Relay),
    }
  }
}

/// Copies the live socket's frames to the page, in order, until the relay has to end.
async fn copy_to_phone(
  out: &mut SplitSink<WebSocket, Message>,
  receiver: &mut Receiver,
  key: &str,
  mut lines: Option<&mut Lines>,
) -> (Close, Ender) {
  loop {
    let received = tokio::select! {
      received = receiver.recv() => received,
      line = async { lines.as_deref_mut().expect("the branch is on").next().await }, if lines.is_some() => {
        Some(Ok(LiveMessage::Text(line)))
      }
    };
    let message = match received {
      Some(Ok(LiveMessage::Text(text))) => Message::Text(text.into()),
      Some(Ok(LiveMessage::Binary(bytes))) => Message::Binary(bytes.into()),
      Some(Ok(LiveMessage::Close(frame))) => return (close_from_live(frame, key), Ender::Live),
      Some(Err(error)) => return (live_lost(&error, key), Ender::Live),
      None => return (Close::new(CLOSE_INTERNAL, LIVE_LOST), Ender::Live),
    };
    match timeout(SEND_BOUND, in_flight(out.send(message))).await {
      Ok(Ok(())) => {}
      Ok(Err(error)) => {
        tracing::debug!(target: VOICE_LOG_TARGET, error = %error, "talk_relay_phone_write_failed");
        return (Close::none(), Ender::Relay);
      }
      Err(_) => {
        tracing::warn!(target: VOICE_LOG_TARGET, "talk_relay_phone_reads_nothing");
        return (Close::none(), Ender::Relay);
      }
    }
  }
}

/// A refused page socket: it is accepted, then closed with the fixed reason, so the page sees the close.
async fn refuse(socket: WebSocket, reason: &str) {
  let (mut out, _) = socket.split();
  close_phone(&mut out, &Close::new(CLOSE_POLICY, reason)).await;
}

async fn close_phone(out: &mut SplitSink<WebSocket, Message>, close: &Close) {
  match timeout(close_bound(), out.send(close.to_phone())).await {
    Ok(Ok(())) => {}
    Ok(Err(error)) => {
      tracing::debug!(target: VOICE_LOG_TARGET, error = %error, "talk_relay_phone_close_failed");
    }
    Err(_) => tracing::debug!(target: VOICE_LOG_TARGET, "talk_relay_phone_close_timed_out"),
  }
}

/// Flushes the page socket after the page's own close. The socket queued its close reply, with the page's code, when
/// the close arrived; a close of ours would fail once the socket is closing, and the reply would never leave.
async fn flush_phone(out: &mut SplitSink<WebSocket, Message>) {
  match timeout(close_bound(), out.flush()).await {
    Ok(Ok(())) => {}
    Ok(Err(error)) => {
      tracing::debug!(target: VOICE_LOG_TARGET, error = %error, "talk_relay_phone_close_failed");
    }
    Err(_) => tracing::debug!(target: VOICE_LOG_TARGET, "talk_relay_phone_close_timed_out"),
  }
}

/// Closes the live socket. A socket that does not finish in time is dropped with its `Sender`.
async fn close_live(sender: &Sender, close: &Close, key: &str) {
  match timeout(close_bound(), sender.send(close.to_live())).await {
    Ok(Ok(())) => {}
    Ok(Err(error)) => {
      tracing::debug!(
        target: VOICE_LOG_TARGET,
        error = %scrub(&error.to_string(), key),
        "talk_relay_live_close_failed"
      );
    }
    Err(_) => tracing::debug!(target: VOICE_LOG_TARGET, "talk_relay_live_close_timed_out"),
  }
}

/// The live socket failed or closed without a close frame: the page gets an internal-error close, and the cause is logged.
fn live_lost(error: &impl Display, key: &str) -> Close {
  tracing::warn!(
    target: VOICE_LOG_TARGET,
    error = %scrub(&error.to_string(), key),
    "talk_relay_live_lost"
  );
  Close::new(CLOSE_INTERNAL, LIVE_LOST)
}

fn close_from_phone(frame: Option<CloseFrame>) -> Close {
  match frame {
    Some(frame) => Close { code: sendable(frame.code), reason: frame.reason.to_string() },
    None => Close::none(),
  }
}

fn close_from_live(frame: Option<LiveClose>, key: &str) -> Close {
  match frame {
    Some(frame) => Close { code: sendable(frame.code), reason: scrub(&frame.reason, key) },
    None => Close::none(),
  }
}

fn sendable(code: u16) -> Option<u16> {
  (!RESERVED_CODES.contains(&code)).then_some(code)
}

/// What a test sets and reads in a running relay. A `#[tokio::test]` runs its relay on the test's own thread, so each
/// test sees only its own values.
#[cfg(test)]
mod hooks {
  use std::cell::Cell;
  use std::time::Duration;

  thread_local! {
    /// The close bound a test gives its relay in place of `CLOSE_BOUND`.
    pub(super) static SHORT_CLOSE_BOUND: Cell<Option<Duration>> = const { Cell::new(None) };
    /// The number of the send in flight, if one is.
    pub(super) static SENDING: Cell<Option<u64>> = const { Cell::new(None) };
    static SENDS: Cell<u64> = const { Cell::new(0) };
  }

  /// Marks one send as in flight until it is dropped.
  pub(super) struct SendMark;

  impl SendMark {
    pub(super) fn new() -> Self {
      SENDS.set(SENDS.get() + 1);
      SENDING.set(Some(SENDS.get()));
      Self
    }
  }

  impl Drop for SendMark {
    fn drop(&mut self) {
      SENDING.set(None);
    }
  }
}

#[cfg(test)]
mod tests {
  use axum::Router;
  use axum::extract::ws::WebSocketUpgrade;
  use axum::routing::get;
  use charliebot_core::test_support::LogCapture;
  use futures_util::{Sink, SinkExt, StreamExt};
  use tokio::io::{AsyncRead, AsyncWrite};
  use tokio::net::{TcpListener, TcpSocket, TcpStream};
  use tokio_tungstenite::tungstenite::Message as TestMessage;
  use tokio_tungstenite::tungstenite::handshake::server::{
    ErrorResponse, Request, Response as HandshakeResponse,
  };
  use tokio_tungstenite::tungstenite::http::StatusCode;
  use tokio_tungstenite::tungstenite::protocol::CloseFrame as TestClose;
  use tokio_tungstenite::{WebSocketStream, accept_hdr_async, client_async, connect_async};

  use super::hooks::{SENDING, SHORT_CLOSE_BOUND};
  use super::*;

  const KEY: &str = "synthetic-gateway-key";
  const WAIT: Duration = Duration::from_secs(5);

  /// A relay slot for one test. Each relay server owns its slot, so tests do not share one.
  fn own_slot() -> &'static RelaySlot {
    Box::leak(Box::new(RelaySlot::new()))
  }

  /// Serves the relay at `/relay`: each page socket is bridged to `live`, with the key and the lifetime given. Returns the
  /// page's URL.
  async fn start_relay(live: String, slot: &'static RelaySlot, lifetime: Duration) -> String {
    start_relay_with(live, slot, lifetime, LiveAuth::Bearer(KEY.to_string())).await
  }

  async fn start_relay_with(
    live: String,
    slot: &'static RelaySlot,
    lifetime: Duration,
    auth: LiveAuth,
  ) -> String {
    let auth = Arc::new(auth);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the relay server");
    let address = listener.local_addr().expect("the relay address");
    let app = Router::new().route(
      "/relay",
      get(move |upgrade: WebSocketUpgrade| {
        let live = live.clone();
        let auth = auth.clone();
        async move {
          upgrade.on_upgrade(move |socket| async move {
            bridge(socket, &live, &auth, slot, lifetime, None).await;
          })
        }
      }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve the relay") });
    format!("ws://{address}/relay")
  }

  /// The receive buffer of a side that reads nothing. A fixed small one fills at once and then takes nothing more.
  const STUCK_BUFFER: u32 = 16 * 1024;

  /// A fake live service at a local address: the URL the relay opens, and its listener.
  async fn live_server() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the fake live service");
    live_at(listener)
  }

  /// A fake live service whose accepted sockets take little before their reader must read.
  fn small_buffer_live_server() -> (TcpListener, String) {
    let socket = TcpSocket::new_v4().expect("a socket");
    socket.set_recv_buffer_size(STUCK_BUFFER).expect("set the receive buffer");
    socket.bind("127.0.0.1:0".parse().expect("an address")).expect("bind the fake live service");
    live_at(socket.listen(8).expect("listen"))
  }

  fn live_at(listener: TcpListener) -> (TcpListener, String) {
    let url = format!("ws://{}/interactions/live", listener.local_addr().expect("the address"));
    (listener, url)
  }

  /// Accepts the relay's live connection. Returns the socket and the Authorization header the relay sent.
  // `accept_hdr_async` fixes its callback error to `ErrorResponse`, an HTTP response object.
  #[allow(clippy::result_large_err)]
  async fn accept_live(listener: &TcpListener) -> (WebSocketStream<TcpStream>, String) {
    let (stream, _) = timeout(listener.accept()).await.expect("the relay opens the live socket");
    let header = Arc::new(std::sync::Mutex::new(String::new()));
    let seen = header.clone();
    let record = move |request: &Request,
                       response: HandshakeResponse|
          -> Result<HandshakeResponse, ErrorResponse> {
      let value = request.headers().get("authorization").and_then(|v| v.to_str().ok());
      *seen.lock().expect("the header lock") = value.unwrap_or_default().to_string();
      Ok(response)
    };
    let socket = accept_hdr_async(stream, record).await.expect("accept the live connection");
    let received = header.lock().expect("the header lock").clone();
    (socket, received)
  }

  async fn timeout<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(WAIT, future).await.expect("the step finishes in time")
  }

  /// Reads a socket until its close: the code and reason it closed with, or none when it sent no code. The reply to the
  /// close goes out on the flush, as a live service's does; a page socket the relay already closed fails the flush, and
  /// the test does not need it.
  async fn close_of<S>(socket: &mut WebSocketStream<S>) -> (Option<u16>, String)
  where
    S: AsyncRead + AsyncWrite + Unpin,
  {
    loop {
      match timeout(socket.next()).await {
        Some(Ok(TestMessage::Close(frame))) => {
          let _ = socket.flush().await;
          return frame
            .map_or((None, String::new()), |f| (Some(u16::from(f.code)), f.reason.to_string()));
        }
        Some(Ok(_)) => continue,
        other => panic!("the socket ended without a close frame: {other:?}"),
      }
    }
  }

  #[tokio::test]
  async fn frames_are_copied_both_ways_and_the_key_goes_only_in_the_live_header() {
    let (listener, live) = live_server().await;
    let page = start_relay(live, own_slot(), TOKEN_LIFETIME).await;
    let (mut phone, phone_answer) = timeout(connect_async(page)).await.expect("the page connects");
    let (mut live_socket, header) = accept_live(&listener).await;
    assert_eq!(header, format!("Bearer {KEY}"));

    phone.send(TestMessage::Text("to the model".into())).await.expect("the page sends text");
    let received = timeout(live_socket.next()).await.expect("a frame").expect("a frame");
    assert_eq!(received, TestMessage::Text("to the model".into()));

    phone.send(TestMessage::Binary(vec![1, 2, 3].into())).await.expect("the page sends audio");
    let received = timeout(live_socket.next()).await.expect("a frame").expect("a frame");
    assert_eq!(received, TestMessage::Binary(vec![1, 2, 3].into()));

    live_socket.send(TestMessage::Binary(vec![4, 5].into())).await.expect("the model sends audio");
    let received = timeout(phone.next()).await.expect("a frame").expect("a frame");
    assert_eq!(received, TestMessage::Binary(vec![4, 5].into()));

    live_socket.send(TestMessage::Text("from the model".into())).await.expect("the model sends");
    let received = timeout(phone.next()).await.expect("a frame").expect("a frame");
    assert_eq!(received, TestMessage::Text("from the model".into()));

    for (name, value) in phone_answer.headers() {
      let shown = value.to_str().unwrap_or_default();
      assert!(!shown.contains(KEY), "the page's handshake holds the key in {name}");
    }
  }

  #[tokio::test]
  // `accept_hdr_async` fixes its callback error to `ErrorResponse`, an HTTP response object.
  #[allow(clippy::result_large_err)]
  async fn an_api_key_relay_sends_the_key_in_its_own_header_only() {
    let (listener, live) = live_server().await;
    let auth = LiveAuth::ApiKey(KEY.to_string());
    let page = start_relay_with(live, own_slot(), TOKEN_LIFETIME, auth).await;
    let (_phone, _) = timeout(connect_async(page)).await.expect("the page connects");
    let (stream, _) = timeout(listener.accept()).await.expect("the relay opens the live socket");
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = {
      let seen = seen.clone();
      move |request: &Request,
            response: HandshakeResponse|
            -> Result<HandshakeResponse, ErrorResponse> {
        for (name, value) in request.headers() {
          let value = value.to_str().unwrap_or_default().to_string();
          seen.lock().expect("the headers lock").push((name.as_str().to_string(), value));
        }
        assert!(!request.uri().to_string().contains(KEY), "the URL holds the key");
        Ok(response)
      }
    };
    let _socket = accept_hdr_async(stream, record).await.expect("accept the live connection");
    let holding: Vec<String> = seen
      .lock()
      .expect("the headers lock")
      .iter()
      .filter(|(_, value)| value.contains(KEY))
      .map(|(name, value)| format!("{name}: {value}"))
      .collect();
    assert_eq!(holding, [format!("x-goog-api-key: {KEY}")]);
  }

  #[tokio::test]
  async fn a_close_code_passes_on_from_the_live_side_and_from_the_page() {
    let (listener, live) = live_server().await;
    let page = start_relay(live, own_slot(), TOKEN_LIFETIME).await;
    let (mut phone, _) = timeout(connect_async(&page)).await.expect("the page connects");
    let (mut live_socket, _) = accept_live(&listener).await;
    let moved = TestClose { code: 1012u16.into(), reason: "moved".into() };
    live_socket.close(Some(moved)).await.expect("the live side closes");
    assert_eq!(close_of(&mut phone).await, (Some(1012), "moved".to_string()));

    let (mut phone, _) = timeout(connect_async(&page)).await.expect("the page connects");
    let (mut live_socket, _) = accept_live(&listener).await;
    let leaving = TestClose { code: 4000u16.into(), reason: "bye".into() };
    phone.close(Some(leaving)).await.expect("the page closes");
    assert_eq!(close_of(&mut live_socket).await, (Some(4000), "bye".to_string()));
    assert_eq!(close_of(&mut phone).await, (Some(4000), "bye".to_string()));
  }

  #[tokio::test]
  async fn a_new_relay_replaces_the_open_one_on_both_sides_and_then_works() {
    let (listener, live) = live_server().await;
    let page = start_relay(live, own_slot(), TOKEN_LIFETIME).await;
    let (mut first, _) = timeout(connect_async(&page)).await.expect("the first page connects");
    let (mut first_live, _) = accept_live(&listener).await;

    let (mut second, _) = timeout(connect_async(&page)).await.expect("the second page connects");
    assert_eq!(close_of(&mut first).await.0, Some(CLOSE_NORMAL));
    assert_eq!(close_of(&mut first_live).await.0, Some(CLOSE_NORMAL));
    let (mut second_live, header) = accept_live(&listener).await;
    assert_eq!(header, format!("Bearer {KEY}"));
    second.send(TestMessage::Text("second".into())).await.expect("the second page sends");
    let received = timeout(second_live.next()).await.expect("a frame").expect("a frame");
    assert_eq!(received, TestMessage::Text("second".into()));

    let (mut third, _) = timeout(connect_async(&page)).await.expect("the third page connects");
    assert_eq!(close_of(&mut second).await.0, Some(CLOSE_NORMAL));
    assert_eq!(close_of(&mut second_live).await.0, Some(CLOSE_NORMAL));
    let (mut third_live, _) = accept_live(&listener).await;
    third.send(TestMessage::Text("third".into())).await.expect("the third page sends");
    let received = timeout(third_live.next()).await.expect("a frame").expect("a frame");
    assert_eq!(received, TestMessage::Text("third".into()));
  }

  #[tokio::test]
  async fn a_relay_replaced_while_it_waits_opens_no_live_socket() {
    let (listener, live) = live_server().await;
    let page = start_relay(live, own_slot(), TOKEN_LIFETIME).await;
    let (mut first, _) = timeout(connect_async(&page)).await.expect("the first page connects");
    let (mut first_live, _) = accept_live(&listener).await;

    // The second relay ends the first, then waits for it: the first's gateway close is not answered yet.
    let (mut second, _) = timeout(connect_async(&page)).await.expect("the second page connects");
    assert_eq!(close_of(&mut first).await.0, Some(CLOSE_NORMAL));

    // The third relay replaces the second while it still waits.
    let (mut third, _) = timeout(connect_async(&page)).await.expect("the third page connects");
    assert_eq!(close_of(&mut second).await.0, Some(CLOSE_NORMAL));
    assert!(
      tokio::time::timeout(Duration::from_millis(50), listener.accept()).await.is_err(),
      "a replaced relay opens no live socket"
    );

    assert_eq!(close_of(&mut first_live).await.0, Some(CLOSE_NORMAL));
    let (mut third_live, _) = accept_live(&listener).await;
    third.send(TestMessage::Text("third".into())).await.expect("the third page sends");
    let received = timeout(third_live.next()).await.expect("a frame").expect("a frame");
    assert_eq!(received, TestMessage::Text("third".into()));
  }

  #[tokio::test]
  async fn a_live_burst_passes_while_the_page_sends_and_both_keep_their_order() {
    const FRAMES: u32 = 400;
    fn frame(index: u32) -> TestMessage {
      let mut bytes = vec![0; 32 * 1024];
      bytes[..4].copy_from_slice(&index.to_be_bytes());
      TestMessage::Binary(bytes.into())
    }
    async fn exchange<S>(socket: WebSocketStream<S>)
    where
      S: AsyncRead + AsyncWrite + Unpin,
    {
      let (mut sink, mut stream) = socket.split();
      let send = async {
        for index in 0..FRAMES {
          sink.send(frame(index)).await.expect("send a frame");
        }
      };
      let receive = async {
        for index in 0..FRAMES {
          let received = stream.next().await.expect("a frame").expect("a frame");
          assert!(received == frame(index), "frame {index} is out of order");
        }
      };
      tokio::join!(send, receive);
    }

    let (listener, live) = live_server().await;
    let page = start_relay(live, own_slot(), TOKEN_LIFETIME).await;
    let (phone, _) = timeout(connect_async(page)).await.expect("the page connects");
    let (live_socket, _) = accept_live(&listener).await;
    timeout(async { tokio::join!(exchange(phone), exchange(live_socket)) }).await;
  }

  /// Sends large frames into `socket` until its peer is gone, so a side that reads nothing fills every buffer.
  fn flood(mut socket: impl Sink<TestMessage> + Send + Unpin + 'static) {
    tokio::spawn(async move {
      while socket.send(TestMessage::Binary(vec![0; 1024 * 1024].into())).await.is_ok() {}
    });
  }

  /// Waits until one send stands still: the same send is in flight at each of several looks, with the runtime free to
  /// move bytes between them. A side that reads nothing brings this about once every buffer before it is full.
  async fn a_send_stalls() {
    const LOOK: Duration = Duration::from_millis(5);
    const SAME_LOOKS: u32 = 4;
    timeout(async {
      let (mut seen, mut same) = (None, 0);
      while same < SAME_LOOKS {
        tokio::time::sleep(LOOK).await;
        let sending = SENDING.get();
        same = if sending.is_some() && sending == seen { same + 1 } else { 0 };
        seen = sending;
      }
    })
    .await;
  }

  #[tokio::test]
  async fn a_new_relay_takes_over_from_a_page_that_reads_nothing() {
    SHORT_CLOSE_BOUND.set(Some(Duration::from_millis(10)));
    let log = LogCapture::default();
    let _capture = log.install();
    let (listener, live) = live_server().await;
    let page = start_relay(live, own_slot(), TOKEN_LIFETIME).await;
    let socket = TcpSocket::new_v4().expect("a socket");
    socket.set_recv_buffer_size(STUCK_BUFFER).expect("set the receive buffer");
    let address = page["ws://".len()..].split('/').next().expect("the relay address");
    let stream =
      timeout(socket.connect(address.parse().expect("an address"))).await.expect("connect");
    let (_stuck_phone, _) =
      timeout(client_async(&page, stream)).await.expect("the first page connects");
    let (first_live, _) = accept_live(&listener).await;
    flood(first_live);
    a_send_stalls().await;

    let (_second, _) = timeout(connect_async(&page)).await.expect("the second page connects");
    let _second_live = accept_live(&listener).await;
    assert!(log.text().contains("talk_relay_closed"), "the stuck relay logs its close");
  }

  #[tokio::test]
  async fn a_new_relay_takes_over_from_a_live_side_that_reads_nothing() {
    SHORT_CLOSE_BOUND.set(Some(Duration::from_millis(10)));
    let log = LogCapture::default();
    let _capture = log.install();
    let (listener, live) = small_buffer_live_server();
    let page = start_relay(live, own_slot(), TOKEN_LIFETIME).await;
    let (phone, _) = timeout(connect_async(&page)).await.expect("the first page connects");
    let _stuck_live = accept_live(&listener).await;
    flood(phone);
    a_send_stalls().await;

    let (_second, _) = timeout(connect_async(&page)).await.expect("the second page connects");
    let _second_live = accept_live(&listener).await;
    assert!(log.text().contains("talk_relay_closed"), "the stuck relay logs its close");
  }

  #[tokio::test]
  async fn the_relay_closes_both_sides_when_its_lifetime_passes() {
    let (listener, live) = live_server().await;
    let page = start_relay(live, own_slot(), Duration::from_millis(50)).await;
    let (mut phone, _) = timeout(connect_async(page)).await.expect("the page connects");
    let (mut live_socket, _) = accept_live(&listener).await;
    assert_eq!(close_of(&mut phone).await.0, Some(CLOSE_NORMAL));
    assert_eq!(close_of(&mut live_socket).await.0, Some(CLOSE_NORMAL));
  }

  // `accept_hdr_async` fixes its callback error to `ErrorResponse`, an HTTP response object.
  #[allow(clippy::result_large_err)]
  #[tokio::test]
  async fn a_live_refusal_closes_the_page_with_a_reason_that_holds_no_key() {
    let log = LogCapture::default();
    let _capture = log.install();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the refusing service");
    let live = format!("ws://{}/interactions/live", listener.local_addr().expect("the address"));
    tokio::spawn(async move {
      let (stream, _) = listener.accept().await.expect("accept the relay");
      let refusal =
        |_: &Request, _: HandshakeResponse| -> Result<HandshakeResponse, ErrorResponse> {
          let body = format!("refused for {KEY}");
          Err(
            tokio_tungstenite::tungstenite::http::Response::builder()
              .status(StatusCode::FORBIDDEN)
              .body(Some(body))
              .expect("the refusal builds"),
          )
        };
      let _ = accept_hdr_async(stream, refusal).await;
    });
    let page = start_relay(live, own_slot(), TOKEN_LIFETIME).await;
    let (mut phone, _) = timeout(connect_async(page)).await.expect("the page connects");
    let (code, reason) = close_of(&mut phone).await;
    assert_eq!(code, Some(CLOSE_INTERNAL));
    assert_eq!(reason, LIVE_FAILED);
    assert!(!reason.contains(KEY));
    assert!(!log.text().is_empty(), "the refusal is logged");
    assert!(!log.text().contains(KEY), "the server log holds the key");
  }

  #[test]
  fn a_close_with_a_reserved_code_sends_no_code() {
    assert_eq!(
      close_from_live(Some(LiveClose { code: 1005, reason: String::new() }), KEY).code,
      None
    );
    assert_eq!(
      close_from_live(Some(LiveClose { code: 1012, reason: String::new() }), KEY).code,
      Some(1012)
    );
  }

  #[test]
  fn a_live_close_reason_has_the_key_removed() {
    let frame = LiveClose { code: 1011, reason: format!("failed with {KEY}") };
    assert_eq!(close_from_live(Some(frame), KEY).reason, "failed with ***");
  }
}
