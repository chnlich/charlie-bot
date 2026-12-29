use std::net::SocketAddr;
use std::sync::Arc;

use base64::Engine;
use futures_util::{FutureExt, SinkExt, StreamExt};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair};
use rustls::ServerConfig;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use sha1::{Digest, Sha1};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Duration, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message as ServerMessage;

use super::*;

struct TestTls {
  acceptor: TlsAcceptor,
  settings: Settings,
  _directory: TempDir,
}

fn test_tls() -> TestTls {
  let directory = tempfile::tempdir().expect("create synthetic TLS material");
  let ca_key = KeyPair::generate().expect("create throwaway CA key");
  let mut ca_params = CertificateParams::default();
  ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
  let ca = ca_params.self_signed(&ca_key).expect("create throwaway CA certificate");
  let leaf_key = KeyPair::generate().expect("create throwaway server key");
  let mut leaf_params = CertificateParams::new(vec!["localhost".to_string()])
    .expect("create server certificate parameters");
  leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
  let leaf = leaf_params.signed_by(&leaf_key, &ca, &ca_key).expect("sign the server certificate");
  let ca_file = directory.path().join("ca.pem");
  std::fs::write(&ca_file, ca.pem()).expect("write the throwaway CA bundle");
  let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
  let config =
    ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
      .with_safe_default_protocol_versions()
      .expect("configure TLS protocol versions")
      .with_no_client_auth()
      .with_single_cert(vec![leaf.der().clone()], key)
      .expect("configure the server certificate");
  let settings = Settings::from_lookup(|name| {
    (name == "SSL_CERT_FILE").then(|| ca_file.to_string_lossy().into_owned())
  });
  TestTls { acceptor: TlsAcceptor::from(Arc::new(config)), settings, _directory: directory }
}

fn options(
  max_size: Option<usize>,
  close_timeout: Duration,
  ping_interval: Option<Duration>,
  ping_timeout: Option<Duration>,
) -> Options {
  Options {
    open_timeout: Some(Duration::from_secs(2)),
    close_timeout: Some(close_timeout),
    max_size,
    ping_interval,
    ping_timeout,
  }
}

async fn tls_echo_server(listener: TcpListener, acceptor: TlsAcceptor) {
  let (stream, _) = listener.accept().await.expect("accept the TLS client");
  let stream = acceptor.accept(stream).await.expect("accept target TLS");
  let mut socket = accept_async(stream).await.expect("accept the WebSocket");
  while let Some(message) = socket.next().await {
    match message.expect("read a WebSocket message") {
      ServerMessage::Text(text) => {
        socket.send(ServerMessage::Text(text)).await.expect("echo the text")
      }
      ServerMessage::Close(_) => {
        socket.flush().await.expect("flush the close response");
        return;
      }
      ServerMessage::Binary(_)
      | ServerMessage::Ping(_)
      | ServerMessage::Pong(_)
      | ServerMessage::Frame(_) => {}
    }
  }
}

async fn proxy_tunnel(listener: TcpListener, target: SocketAddr) -> String {
  let (stream, _) = listener.accept().await.expect("accept the proxy connection");
  let mut reader = BufReader::new(stream);
  let mut request_line = String::new();
  reader.read_line(&mut request_line).await.expect("read CONNECT");
  loop {
    let mut header = String::new();
    reader.read_line(&mut header).await.expect("read CONNECT headers");
    if header == "\r\n" || header == "\n" {
      break;
    }
  }
  let mut client = reader.into_inner();
  client
    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
    .await
    .expect("accept the tunnel");
  let mut upstream = TcpStream::connect(target).await.expect("connect the TLS target");
  tokio::io::copy_bidirectional(&mut client, &mut upstream).await.expect("relay the TLS tunnel");
  request_line
}

async fn raw_websocket(stream: TcpStream) -> BufReader<TcpStream> {
  let mut reader = BufReader::new(stream);
  let mut key = String::new();
  let mut user_agent_present = false;
  let mut extensions_present = false;
  loop {
    let mut line = String::new();
    reader.read_line(&mut line).await.expect("read the opening request");
    if line.is_empty() {
      panic!("client closed during the opening request");
    }
    if let Some(value) =
      line.strip_prefix("Sec-WebSocket-Key:").or_else(|| line.strip_prefix("sec-websocket-key:"))
    {
      key = value.trim().to_string();
    }
    user_agent_present |= line.to_ascii_lowercase().starts_with("user-agent:");
    extensions_present |= line.to_ascii_lowercase().starts_with("sec-websocket-extensions:");
    if line == "\r\n" || line == "\n" {
      break;
    }
  }
  assert!(!key.is_empty(), "the request includes a WebSocket key");
  assert!(!user_agent_present, "the request omits User-Agent");
  assert!(!extensions_present, "the request omits permessage-deflate offers");
  let digest = Sha1::digest(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
  let accept = base64::engine::general_purpose::STANDARD.encode(digest);
  reader
    .get_mut()
    .write_all(
      format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
      )
      .as_bytes(),
    )
    .await
    .expect("write the WebSocket response");
  reader
}

struct RawFrame {
  opcode: u8,
  payload: Vec<u8>,
}

async fn read_raw_frame(reader: &mut BufReader<TcpStream>) -> RawFrame {
  let mut header = [0; 2];
  reader.read_exact(&mut header).await.expect("read a frame header");
  let masked = header[1] & 0x80 != 0;
  let mut length = u64::from(header[1] & 0x7f);
  if length == 126 {
    let mut extended = [0; 2];
    reader.read_exact(&mut extended).await.expect("read the 16-bit frame length");
    length = u64::from(u16::from_be_bytes(extended));
  } else if length == 127 {
    let mut extended = [0; 8];
    reader.read_exact(&mut extended).await.expect("read the 64-bit frame length");
    length = u64::from_be_bytes(extended);
  }
  let mut mask = [0; 4];
  if masked {
    reader.read_exact(&mut mask).await.expect("read the masking key");
  }
  let mut payload = vec![0; usize::try_from(length).expect("frame length fits in memory")];
  reader.read_exact(&mut payload).await.expect("read the frame payload");
  if masked {
    let indexed_bytes = payload.iter_mut().enumerate();
    for (index, byte) in indexed_bytes {
      *byte ^= mask[index % mask.len()];
    }
  }
  RawFrame { opcode: header[0] & 0x0f, payload }
}

async fn write_raw_text(reader: &mut BufReader<TcpStream>, text: &[u8]) {
  assert!(text.len() < 126);
  let mut frame = vec![0x81, text.len() as u8];
  frame.extend_from_slice(text);
  reader.get_mut().write_all(&frame).await.expect("send a server text frame");
}

fn close_code(frame: &RawFrame) -> u16 {
  assert_eq!(frame.opcode, 8);
  u16::from_be_bytes([frame.payload[0], frame.payload[1]])
}

#[tokio::test]
async fn wss_uses_connect_proxy_and_shared_custom_ca() {
  let tls = test_tls();
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the TLS target");
  let target = listener.local_addr().expect("read target address");
  let server = tokio::spawn(tls_echo_server(listener, tls.acceptor));
  let proxy_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the CONNECT proxy");
  let proxy_address = proxy_listener.local_addr().expect("read proxy address");
  let proxy = tokio::spawn(proxy_tunnel(proxy_listener, target));
  let proxy_url = format!("http://{proxy_address}");
  let settings = Settings::from_lookup(|name| match name {
    "HTTPS_PROXY" => Some(proxy_url.clone()),
    "NO_PROXY" => Some("bypass.invalid".to_string()),
    "SSL_CERT_FILE" => {
      tls.settings.cert_file.as_ref().map(|path| path.to_string_lossy().into_owned())
    }
    _ => None,
  });
  let url = format!("wss://localhost:{}/socket", target.port());
  let options = options(Some(1024), Duration::from_secs(1), None, None);
  let (sender, mut receiver) =
    connect(&url, &options, &settings).await.expect("connect through the proxy");
  timeout(Duration::from_secs(2), sender.send(Message::Text("synthetic message".to_string())))
    .await
    .expect("send completes")
    .expect("send text");
  assert_eq!(
    timeout(Duration::from_secs(2), receiver.recv())
      .await
      .expect("echo arrives")
      .expect("receive the echo")
      .expect("text succeeds"),
    Message::Text("synthetic message".to_string())
  );
  timeout(Duration::from_secs(2), sender.close())
    .await
    .expect("close completes")
    .expect("complete the close handshake");
  assert!(matches!(
    timeout(Duration::from_secs(2), receiver.recv()).await.expect("close frame arrives"),
    Some(Ok(Message::Close(_)))
  ));
  let close_error = timeout(Duration::from_secs(2), receiver.recv())
    .await
    .expect("close error arrives")
    .expect("receive the close error")
    .expect_err("close ends the stream");
  assert!(close_error.to_string().contains("1000 (OK)"));
  let request = timeout(Duration::from_secs(2), proxy)
    .await
    .expect("proxy task finishes")
    .expect("proxy task succeeds");
  assert_eq!(request, format!("CONNECT localhost:{} HTTP/1.1\r\n", target.port()));
  timeout(Duration::from_secs(2), server)
    .await
    .expect("TLS server finishes")
    .expect("TLS server succeeds");
}

#[tokio::test]
async fn non_switching_status_uses_websockets_invalid_status_text() {
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the rejecting peer");
  let address = listener.local_addr().expect("read peer address");
  let server = tokio::spawn(async move {
    let (stream, _) = listener.accept().await.expect("accept the client");
    let mut reader = BufReader::new(stream);
    loop {
      let mut line = String::new();
      reader.read_line(&mut line).await.expect("read the opening request");
      if line == "\r\n" || line == "\n" {
        break;
      }
    }
    reader
      .get_mut()
      .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
      .await
      .expect("reject the WebSocket request");
  });
  let url = format!("ws://{address}/socket");
  let error = match connect(
    &url,
    &options(Some(1024), Duration::from_secs(1), None, None),
    &Settings::default(),
  )
  .await
  {
    Err(error) => error,
    Ok(_) => panic!("HTTP 403 must reject the WebSocket opening handshake"),
  };
  assert_eq!(error.to_string(), "server rejected WebSocket connection: HTTP 403");
  timeout(Duration::from_secs(2), server)
    .await
    .expect("rejecting server finishes")
    .expect("server succeeds");
}

#[tokio::test]
async fn proxy_refusal_uses_websockets_invalid_proxy_status_text() {
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the rejecting proxy");
  let address = listener.local_addr().expect("read proxy address");
  let server = tokio::spawn(async move {
    let (stream, _) = listener.accept().await.expect("accept the proxy client");
    let mut reader = BufReader::new(stream);
    loop {
      let mut line = String::new();
      reader.read_line(&mut line).await.expect("read CONNECT");
      if line == "\r\n" || line == "\n" {
        break;
      }
    }
    reader
      .get_mut()
      .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n")
      .await
      .expect("reject CONNECT");
  });
  let proxy_url = format!("http://{address}");
  let settings = Settings::from_lookup(|name| (name == "HTTPS_PROXY").then(|| proxy_url.clone()));
  let error = match connect(
    "wss://target.invalid/socket",
    &options(Some(1024), Duration::from_secs(1), None, None),
    &settings,
  )
  .await
  {
    Err(error) => error,
    Ok(_) => panic!("HTTP 407 must reject the proxy tunnel"),
  };
  assert_eq!(error.to_string(), "proxy rejected connection: HTTP 407");
  timeout(Duration::from_secs(2), server)
    .await
    .expect("rejecting proxy finishes")
    .expect("server succeeds");
}

#[tokio::test]
async fn no_proxy_host_connects_directly() {
  let tls = test_tls();
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the TLS target");
  let target = listener.local_addr().expect("read target address");
  let server = tokio::spawn(tls_echo_server(listener, tls.acceptor));
  let proxy_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the unused proxy");
  let proxy_address = proxy_listener.local_addr().expect("read unused proxy address");
  let settings = Settings::from_lookup(|name| match name {
    "HTTPS_PROXY" => Some(format!("http://{proxy_address}")),
    "NO_PROXY" => Some("localhost".to_string()),
    "SSL_CERT_FILE" => {
      tls.settings.cert_file.as_ref().map(|path| path.to_string_lossy().into_owned())
    }
    _ => None,
  });
  assert!(
    !crate::transport::proxy_settings(&settings)
      .expect("build proxy matcher")
      .expect("proxy is configured")
      .should_proxy_wss_host("localhost", target.port()),
    "NO_PROXY bypasses the target host",
  );
  let url = format!("wss://localhost:{}/socket", target.port());
  let options = options(Some(1024), Duration::from_secs(1), None, None);
  let (sender, mut receiver) = connect(&url, &options, &settings).await.expect("bypass the proxy");
  timeout(Duration::from_secs(2), sender.send(Message::Text("direct".to_string())))
    .await
    .expect("send completes")
    .expect("send text");
  assert_eq!(
    timeout(Duration::from_secs(2), receiver.recv())
      .await
      .expect("echo arrives")
      .expect("receive echo")
      .expect("text succeeds"),
    Message::Text("direct".to_string())
  );
  timeout(Duration::from_secs(2), sender.close())
    .await
    .expect("close completes")
    .expect("close the direct connection");
  assert!(proxy_listener.accept().now_or_never().is_none(), "NO_PROXY bypasses the proxy");
  timeout(Duration::from_secs(2), server)
    .await
    .expect("TLS server finishes")
    .expect("TLS server succeeds");
}

#[tokio::test]
async fn oversize_message_closes_with_1009_and_fails_the_read() {
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the raw WebSocket peer");
  let address = listener.local_addr().expect("read peer address");
  let server = tokio::spawn(async move {
    let (stream, _) = listener.accept().await.expect("accept the client");
    let mut reader = raw_websocket(stream).await;
    write_raw_text(&mut reader, b"12345").await;
    close_code(&read_raw_frame(&mut reader).await)
  });
  let options = options(Some(4), Duration::from_secs(1), None, None);
  let url = format!("ws://{address}/socket");
  let (sender, mut receiver) =
    connect(&url, &options, &Settings::default()).await.expect("connect to peer");
  let error =
    receiver.recv().await.expect("receive the size failure").expect_err("oversize read fails");
  assert!(
    error
      .to_string()
      .contains("1009 (message too big) frame with 5 bytes exceeds limit of 4 bytes")
  );
  assert_eq!(server.await.expect("raw peer finishes"), 1009);
  sender.abort();
}

#[tokio::test]
async fn a_send_completes_while_more_messages_wait_than_the_receiver_holds() {
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the server");
  let url = format!("ws://{}/burst", listener.local_addr().expect("the address"));
  let server = tokio::spawn(async move {
    let (stream, _) = listener.accept().await.expect("accept the client");
    let mut socket = accept_async(stream).await.expect("accept the WebSocket");
    for index in 0..100 {
      socket.send(ServerMessage::Text(index.to_string().into())).await.expect("send the burst");
    }
    socket.next().await.expect("the client's frame").expect("the client's frame")
  });
  let (sender, mut receiver) =
    connect(&url, &WEBSOCKETS_16_DEFAULTS, &Settings::default()).await.expect("connect");

  timeout(Duration::from_secs(5), async {
    // Nothing reads the receiver, so the burst fills its queue and the driver is left with a message it cannot deliver.
    while receiver.messages.len() < receiver.messages.max_capacity() {
      tokio::time::sleep(Duration::from_millis(1)).await;
    }
    tokio::time::sleep(Duration::from_millis(5)).await;
    sender.send(Message::Text("up".to_string())).await.expect("send");
    for index in 0..100 {
      let message = receiver.recv().await.expect("a message").expect("a message");
      assert_eq!(message, Message::Text(index.to_string()));
    }
  })
  .await
  .expect("neither direction waits on the other");
  assert_eq!(server.await.expect("the server"), ServerMessage::Text("up".into()));
}

#[tokio::test]
async fn missing_pong_closes_with_1011_and_surfaces_the_error() {
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the raw WebSocket peer");
  let address = listener.local_addr().expect("read peer address");
  let server = tokio::spawn(async move {
    let (stream, _) = listener.accept().await.expect("accept the client");
    let mut reader = raw_websocket(stream).await;
    assert_eq!(read_raw_frame(&mut reader).await.opcode, 9, "client sends a ping");
    let close = read_raw_frame(&mut reader).await;
    (
      close_code(&close),
      String::from_utf8(close.payload[2..].to_vec()).expect("close reason is UTF-8"),
    )
  });
  let options = options(
    Some(1024),
    Duration::from_secs(1),
    Some(Duration::from_millis(3)),
    Some(Duration::from_millis(5)),
  );
  let url = format!("ws://{address}/socket");
  let (_sender, mut receiver) =
    connect(&url, &options, &Settings::default()).await.expect("connect to peer");
  let error = receiver
    .recv()
    .await
    .expect("receive keepalive error")
    .expect_err("missing pong fails the connection");
  assert_eq!(
    error.to_string(),
    "sent 1011 (internal error) keepalive ping timeout; no close frame received"
  );
  assert_eq!(
    server.await.expect("raw peer finishes"),
    (1011, "keepalive ping timeout".to_string())
  );
}

#[tokio::test]
async fn close_timeout_drops_a_connection_when_the_peer_does_not_reply() {
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the raw WebSocket peer");
  let address = listener.local_addr().expect("read peer address");
  let server = tokio::spawn(async move {
    let (stream, _) = listener.accept().await.expect("accept the client");
    let mut reader = raw_websocket(stream).await;
    let close = read_raw_frame(&mut reader).await;
    // The peer never answers the close frame. The client's own close deadline drops the socket.
    let mut byte = [0_u8; 1];
    while reader.read(&mut byte).await.unwrap_or(0) != 0 {}
    close_code(&close)
  });
  let options = options(Some(1024), Duration::from_millis(4), None, None);
  let url = format!("ws://{address}/socket");
  let (sender, _receiver) =
    connect(&url, &options, &Settings::default()).await.expect("connect to peer");
  let start = Instant::now();
  sender.close().await.expect("close returns when its deadline expires");
  assert!(start.elapsed() >= Duration::from_millis(3));
  assert!(start.elapsed() < Duration::from_millis(200));
  assert_eq!(server.await.expect("raw peer finishes"), 1000);
}

/// A caller can learn that the peer closed from a send, ahead of the close frame that waits in the receiver.
#[tokio::test]
async fn a_send_after_the_peer_closed_names_the_peers_close_code() {
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the peer");
  let address = listener.local_addr().expect("read the peer address");
  let server = tokio::spawn(async move {
    let (stream, _) = listener.accept().await.expect("accept the client");
    let mut socket = accept_async(stream).await.expect("accept the WebSocket");
    let frame = TungsteniteCloseFrame { code: CloseCode::from(4004), reason: "refused".into() };
    socket.close(Some(frame)).await.expect("close the connection");
    // The client's reply: its driver has read the close.
    while let Some(Ok(_)) = socket.next().await {}
  });
  let (sender, _receiver) = connect(
    &format!("ws://{address}/"),
    &options(None, Duration::from_secs(2), None, None),
    &Settings::from_lookup(|_| None),
  )
  .await
  .expect("connect to the peer");
  server.await.expect("the peer finishes");

  let error = sender.send(Message::Text("late".to_string())).await.expect_err("the peer closed");

  let Error::ConnectionClosed { received, .. } = &error else { panic!("{error}") };
  assert_eq!(received.as_ref().map(|frame| frame.code), Some(4004), "{error}");
}

#[tokio::test]
async fn opening_timeout_covers_a_server_that_never_answers() {
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind the stalled peer");
  let address = listener.local_addr().expect("read peer address");
  let server = tokio::spawn(async move {
    let (mut stream, _) = listener.accept().await.expect("accept the client");
    // The stalled peer reads the opening request but never answers. The open timeout drops the socket.
    let mut buffer = [0_u8; 256];
    while stream.read(&mut buffer).await.unwrap_or(0) != 0 {}
  });
  let mut options = options(Some(1024), Duration::from_secs(1), None, None);
  options.open_timeout = Some(Duration::from_millis(30));
  let url = format!("ws://{address}/socket");
  let error = match connect(&url, &options, &Settings::default()).await {
    Err(error) => error,
    Ok(_) => panic!("opening handshake should time out"),
  };
  assert_eq!(error.to_string(), "timed out during opening handshake");
  server.await.expect("stalled peer finishes");
}

#[tokio::test]
async fn a_url_of_another_scheme_is_rejected_before_its_host_and_port_are_read() {
  for url in ["http://example.invalid/socket", "mailto:user@example.com", "foo://example.com"] {
    match connect(url, &WEBSOCKETS_16_DEFAULTS, &Settings::default()).await {
      Err(Error::InvalidUri(reported, message)) => {
        assert_eq!(reported, url);
        assert!(message.contains("scheme"), "{url}: {message}");
      }
      Ok(_) => panic!("{url} is not a WebSocket target"),
      Err(other) => panic!("unexpected error: {other}"),
    }
  }
}
