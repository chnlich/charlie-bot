//! WebSocket upgrades: `/ws/sessions/{session_id}`, `/ws/terminal` and `/ws/voice/{session_id}`.
//!
//! A request whose `Connection` tokens include `upgrade` and whose `Upgrade` is
//! `websocket` goes to the WebSocket protocol, outside the HTTP middleware: no auth gate, no request log, no
//! gzip. An unknown path, an `Origin` that is not this server's own, or a `token` query parameter that is not the key closes
//! before accepting, which the protocol answers as a bare 403. A path registered for an extension takes no token and
//! only a `chrome-extension` origin. Each package registers its path, so the
//! registry's `websocket_match` is the one owner of the set: a path no package registers closes here.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{FromRequestParts, Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use charliebot_compat::mimetypes_table::TEXT_PLAIN;
use charliebot_core::event_types::REQUEST_EXCEPTION_EVENT;
use charliebot_services::{WebSocketAdmission, WebSocketRequest};
use http::{HeaderMap, HeaderName, StatusCode, header};

use crate::auth::{self, NonAsciiCredential};
use crate::request_path;
use crate::state::AppState;

/// The upgrade test: the last `Upgrade` value, lowercased, when the last `Connection` header's
/// comma-separated tokens include `upgrade`.
pub fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
  let last_text = |name: HeaderName| {
    headers.get_all(name).iter().next_back().map(|value| value.as_bytes().to_ascii_lowercase())
  };
  let connection_upgrade = last_text(header::CONNECTION).is_some_and(|value| {
    value.split(|byte| *byte == b',').any(|token| token.trim_ascii() == b"upgrade")
  });
  connection_upgrade && last_text(header::UPGRADE).is_some_and(|value| value == b"websocket")
}

/// The gate in front of the HTTP stack: upgrades end here.
pub async fn gate(State(state): State<Arc<AppState>>, request: Request, next: Next) -> Response {
  if !is_websocket_upgrade(request.headers()) {
    return next.run(request).await;
  }
  let path = request_path::of(&request).to_string();
  let Some(registered) = state.features.hooks.websocket_match(&path) else {
    return forbidden();
  };
  let admitted = match registered.admission {
    WebSocketAdmission::AccessKey => access_key_admits(&state, &request),
    WebSocketAdmission::Extension => auth::extension_origin_allowed(request.headers()),
  };
  if !admitted {
    return forbidden();
  }
  let (mut parts, _) = request.into_parts();
  let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
    Ok(upgrade) => upgrade,
    Err(rejection) => return rejection.into_response(),
  };
  let handler = registered.handler;
  let query = parts.uri.query().unwrap_or_default().to_string();
  handler(
    Arc::clone(&state.features),
    WebSocketRequest { path, segments: registered.segments, query, upgrade },
  )
  .await
}

/// The check of a route that takes the access key.
fn access_key_admits(state: &AppState, request: &Request) -> bool {
  let key = match state.access_key() {
    Ok(key) => key,
    Err(error) => {
      tracing::error!(error = %error, "{}", REQUEST_EXCEPTION_EVENT);
      return false;
    }
  };
  if request.headers().contains_key(header::ORIGIN) {
    let config = match state.config() {
      Ok(config) => config,
      Err(error) => {
        tracing::error!(error = %error, "{}", REQUEST_EXCEPTION_EVENT);
        return false;
      }
    };
    if !auth::websocket_origin_allowed(request.headers(), config.server.public_url.as_deref()) {
      return false;
    }
  }
  match auth::websocket_authorized(request.uri().query(), key.as_deref()) {
    Ok(admitted) => admitted,
    Err(NonAsciiCredential) => {
      tracing::error!(error = "TypeError", "{}", REQUEST_EXCEPTION_EVENT);
      false
    }
  }
}

/// The `websockets` protocol's answer to a close before accept.
fn forbidden() -> Response {
  Response::builder()
    .status(StatusCode::FORBIDDEN)
    .header(header::CONTENT_LENGTH, "0")
    .header(header::CONTENT_TYPE, TEXT_PLAIN)
    .header(header::CONNECTION, "close")
    .body(Body::empty())
    .expect("a fixed 403 response builds")
}

#[cfg(test)]
mod tests {
  use std::net::SocketAddr;
  use std::path::{Path, PathBuf};
  use std::sync::Arc;
  use std::sync::atomic::{AtomicU64, Ordering};

  use axum::ServiceExt;
  use axum::extract::ws::Message;

  use charliebot_compat::mimetypes::MimeTypes;
  use charliebot_core::run_token::RunTokenClaims;
  use charliebot_services::{FeatureContext, HookError, Late, RuntimeHooks, WebSocketRequest};

  use futures_util::StreamExt;
  use futures_util::future::BoxFuture;
  use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
  use tokio::net::{TcpListener, TcpStream};
  use tokio::task::JoinHandle;

  use super::*;
  use crate::buildinfo::BuildInfo;
  use crate::connection::ConnectionInfo;
  use crate::state::AppState;
  use http::HeaderValue;

  struct SyntheticHome(PathBuf);

  impl SyntheticHome {
    fn new() -> Self {
      static NEXT_HOME: AtomicU64 = AtomicU64::new(0);
      let sequence = NEXT_HOME.fetch_add(1, Ordering::Relaxed);
      let path = std::env::temp_dir()
        .join(format!("charliebot-websocket-test-{}-{sequence}", std::process::id()));
      std::fs::create_dir(&path).expect("create a synthetic home");
      Self(path)
    }
  }

  impl Drop for SyntheticHome {
    fn drop(&mut self) {
      std::fs::remove_dir_all(&self.0).expect("remove the synthetic home");
    }
  }

  impl AsRef<Path> for SyntheticHome {
    fn as_ref(&self) -> &Path {
      &self.0
    }
  }

  fn exchange(
    features: Arc<FeatureContext>,
    request: WebSocketRequest,
  ) -> BoxFuture<'static, Response> {
    let WebSocketRequest { path, segments, query, upgrade } = request;
    Box::pin(async move {
      upgrade.on_upgrade(move |mut socket| async move {
        features.config.get().expect("the handler reads the live config");
        let Some(Ok(Message::Text(text))) = socket.next().await else {
          return;
        };
        let reply = format!("{}|{}|{}|{}|{}", path, segments.join(","), query, text, "context");
        socket.send(Message::Text(reply.into())).await.expect("send the echo frame");
      })
    })
  }
  fn register_exchange(registry: &mut RuntimeHooks) -> Result<(), HookError> {
    registry.websocket("/ws/test/*", exchange)
  }

  fn app_state(registry: RuntimeHooks) -> (Arc<AppState>, SyntheticHome) {
    let home = SyntheticHome::new();
    std::fs::write(
      home.as_ref().join("credentials.yaml"),
      "charliebot:\n  access_key: synthetic-key\n",
    )
    .expect("write synthetic credentials");
    let features = charliebot_services::test_home::features_over(home.as_ref(), Arc::new(registry));
    let state = Arc::new(AppState {
      features,
      handles: Late::default(),
      build_info: BuildInfo { sha: "synthetic".to_string(), started_at: "synthetic".to_string() },
      static_mounts: Vec::new(),
      mime_types: MimeTypes::builtin(),
      lazy_highlight: true,
    });
    (state, home)
  }

  async fn start_server(state: Arc<AppState>) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind a loopback listener");
    let address = listener.local_addr().expect("read the loopback address");
    let service = ServiceExt::<Request>::into_make_service_with_connect_info::<ConnectionInfo>(
      crate::app::build(state),
    );
    let server = tokio::spawn(async move {
      axum::serve(listener, service).await.expect("serve the websocket test app");
    });
    (address, server)
  }

  async fn handshake(address: SocketAddr, path: &str) -> (BufReader<TcpStream>, u16) {
    handshake_with(address, path, "").await
  }

  async fn handshake_with(
    address: SocketAddr,
    path: &str,
    headers: &str,
  ) -> (BufReader<TcpStream>, u16) {
    let stream = TcpStream::connect(address).await.expect("connect to loopback server");
    let mut stream = BufReader::new(stream);
    let request = format!(
      "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
       Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{headers}\r\n"
    );
    stream.get_mut().write_all(request.as_bytes()).await.expect("write the websocket request");
    let mut status = String::new();
    stream.read_line(&mut status).await.expect("read the websocket status");
    let status = status
      .split_ascii_whitespace()
      .nth(1)
      .expect("the response has a status")
      .parse::<u16>()
      .expect("the response status is numeric");
    loop {
      let mut line = String::new();
      stream.read_line(&mut line).await.expect("read a response header");
      if line == "\r\n" || line.is_empty() {
        break;
      }
    }
    (stream, status)
  }

  async fn send_frame(stream: &mut BufReader<TcpStream>, text: &str) {
    let payload = text.as_bytes();
    let mask = [3, 7, 11, 19];
    let mut frame = vec![0x81];
    if payload.len() < 126 {
      frame.push(0x80 | payload.len() as u8);
    } else {
      frame.push(0x80 | 126);
      frame.extend((payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    frame.extend(payload.iter().enumerate().map(|(index, byte)| byte ^ mask[index % mask.len()]));
    stream.get_mut().write_all(&frame).await.expect("send a masked text frame");
  }

  async fn receive_text(stream: &mut BufReader<TcpStream>) -> String {
    let mut header = [0; 2];
    stream.read_exact(&mut header).await.expect("read a websocket frame header");
    assert_eq!(header[0] & 0x0f, 1);
    assert_eq!(header[1] & 0x80, 0);
    let length = usize::from(header[1] & 0x7f);
    assert!(length < 126);
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload).await.expect("read a websocket frame body");
    String::from_utf8(payload).expect("the reply is UTF-8")
  }

  #[test]
  fn upgrade_detection_follows_uvicorn() {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONNECTION, HeaderValue::from_static("keep-alive, Upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("WebSocket"));
    assert!(is_websocket_upgrade(&headers));
    headers.insert(header::UPGRADE, HeaderValue::from_static("h2c"));
    assert!(!is_websocket_upgrade(&headers));
    headers.remove(header::CONNECTION);
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    assert!(!is_websocket_upgrade(&headers));
  }

  #[tokio::test]
  async fn registered_routes_authorize_and_dispatch_and_an_unregistered_path_closes() {
    let mut registry = RuntimeHooks::new();
    registry.install_package("features.test", register_exchange).expect("register the test route");
    let (state, _home) = app_state(registry);
    let (address, server) = start_server(state).await;

    let (mut socket, status) =
      handshake(address, "/ws/test/first?token=synthetic-key&part=raw%20query").await;
    assert_eq!(status, 101);
    send_frame(&mut socket, "hello").await;
    assert_eq!(
      receive_text(&mut socket).await,
      "/ws/test/first|first|token=synthetic-key&part=raw%20query|hello|context"
    );

    let (_socket, status) = handshake(address, "/ws/test/unauthorized").await;
    assert_eq!(status, 403);

    let (_socket, status) = handshake(address, "/ws/terminal?token=synthetic-key").await;
    assert_eq!(status, 403);

    let cookie = crate::login_cookie::value("synthetic-key");
    let (_socket, status) = handshake(address, &format!("/ws/test/x?token={cookie}")).await;
    assert_eq!(status, 403);

    for (origin, expected) in [
      (format!("http://{address}"), 101),
      (format!("https://{address}"), 101),
      ("http://127.0.0.1:1".to_string(), 403),
      ("null".to_string(), 403),
    ] {
      let (_socket, status) =
        handshake_with(address, "/ws/test/x?token=synthetic-key", &format!("Origin: {origin}\r\n"))
          .await;
      assert_eq!(status, expected, "{origin}");
    }

    server.abort();
    let _ = server.await;
  }

  /// The close code of the next frame, which is a close.
  async fn receive_close(stream: &mut BufReader<TcpStream>) -> u16 {
    let mut frame = [0; 4];
    stream.read_exact(&mut frame).await.expect("read a close frame");
    assert_eq!(frame[0] & 0x0f, 8);
    u16::from_be_bytes([frame[2], frame[3]])
  }

  /// The connection code opens the extension's WebSocket and nothing else, no other credential opens that WebSocket, a
  /// web page's origin is refused there, and the page that shows the code opens for the user alone.
  #[tokio::test]
  async fn the_connection_code_opens_the_extension_socket_and_nothing_else() {
    const KEY: &str = "synthetic-key";
    let home = tempfile::tempdir().expect("a temporary home");
    std::fs::write(
      home.path().join("credentials.yaml"),
      "charliebot:\n  access_key: synthetic-key\n",
    )
    .expect("the credentials file");
    let (app, _features) = crate::composition::composed_app(home.path());

    let page = |session: Option<&str>| {
      let mut request = Request::builder()
        .uri("/browser/connect")
        .header(header::AUTHORIZATION, format!("Bearer {KEY}"));
      if let Some(session) = session {
        request = request.header(charliebot_core::run_token::CALLER_SESSION_HEADER, session);
      }
      tower::ServiceExt::oneshot(app.clone(), request.body(Body::empty()).expect("a request"))
    };
    let refused = page(Some("some-session")).await.expect("the app answers");
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let shown = page(None).await.expect("the app answers");
    assert_eq!(shown.status(), StatusCode::OK);
    let shown = axum::body::to_bytes(shown.into_body(), usize::MAX).await.expect("the page");
    let shown = String::from_utf8(shown.to_vec()).expect("the page is UTF-8");
    let secret = shown.split("data-secret=\"").nth(1).and_then(|rest| rest.split('"').next());
    let secret = secret.expect("the page holds the secret").to_string();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind a loopback listener");
    let address = listener.local_addr().expect("read the loopback address");
    let service = ServiceExt::<Request>::into_make_service_with_connect_info::<ConnectionInfo>(app);
    let server = tokio::spawn(async move {
      axum::serve(listener, service).await.expect("serve the app");
    });

    let extension = "Origin: chrome-extension://abcdefgh\r\n";
    let cookie = crate::login_cookie::value(KEY);
    let claims = RunTokenClaims {
      session_id: "s".to_string(),
      run_id: "r".to_string(),
      agent: "a".to_string(),
    };
    let token = charliebot_core::run_token::sign_run_token(&claims, KEY).expect("a run token");
    for (code, expected) in
      [(&secret, 4000), (&KEY.to_string(), 4003), (&cookie, 4003), (&token, 4003)]
    {
      let (mut socket, status) = handshake_with(address, "/ws/browser", extension).await;
      assert_eq!(status, 101);
      let hello = serde_json::json!({ "code": code, "sites": {}, "probe": true }).to_string();
      send_frame(&mut socket, &hello).await;
      assert_eq!(receive_close(&mut socket).await, expected, "{code}");
    }
    let (_socket, status) = handshake(address, "/ws/browser").await;
    assert_eq!(status, 403, "no origin");
    for origin in
      [format!("http://{address}"), "https://example.invalid".to_string(), "null".to_string()]
    {
      let (_socket, status) =
        handshake_with(address, "/ws/browser", &format!("Origin: {origin}\r\n")).await;
      assert_eq!(status, 403, "{origin}");
    }
    for (path, headers) in [
      (format!("/ws/terminal?token={secret}"), String::new()),
      (format!("/ws/sessions/s?token={secret}"), String::new()),
    ] {
      let (_socket, status) = handshake_with(address, &path, &headers).await;
      assert_eq!(status, 403, "{path}");
    }
    for header in [
      format!("Authorization: Bearer {secret}"),
      format!("Cookie: {}={secret}", crate::login_cookie::NAME),
    ] {
      let mut stream = TcpStream::connect(address).await.expect("connect");
      let request = format!("GET /api/auth/check HTTP/1.1\r\nHost: {address}\r\n{header}\r\n\r\n");
      stream.write_all(request.as_bytes()).await.expect("write the request");
      let mut status = String::new();
      BufReader::new(stream).read_line(&mut status).await.expect("read the status");
      assert!(status.contains(" 401 "), "{header}: {status}");
    }

    server.abort();
    let _ = server.await;
  }
}
