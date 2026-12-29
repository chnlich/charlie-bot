//! Outbound WebSocket connections with the TLS roots and HTTPS proxy rules shared with `http_client`.
//!
//! The voice relay can forward the returned error text to the browser. Each failure maps to its display text:
//!
//! | Failure | Display text |
//! | --- | --- |
//! | The server answers the opening request with a non-101 status | `server rejected WebSocket connection: HTTP {status}` |
//! | The proxy rejects `CONNECT` | `proxy rejected connection: HTTP {status}` |
//! | The opening timeout expires during connect, `CONNECT`, TLS, or handshake | `timed out during opening handshake` |
//! | A peer closes with a normal or an error close frame | `received {received}; then sent {sent}` or `sent {sent}; then received {received}` |
//! | An incoming message exceeds `max_size` | `sent 1009 (message too big) frame with {size} bytes exceeds limit of {max_size} bytes; no close frame received` |
//! | A keepalive ping receives no pong before `ping_timeout` | `sent 1011 (internal error) keepalive ping timeout; no close frame received` |
//! | A request header that HTTP cannot carry | `header {name}: {reason}`, which never shows the value |

use std::fmt::{self, Display, Formatter};
use std::future::{Future, pending, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine;
use futures_util::{SinkExt, Stream, StreamExt};
use http::{Request, Response};
use reqwest::Url;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio::time::error::Elapsed;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::error::{CapacityError, Error as TungsteniteError};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{
  CloseFrame as TungsteniteCloseFrame, Message as TungsteniteMessage, WebSocketConfig,
};
use tokio_tungstenite::{WebSocketStream, client_async_with_config};

pub use crate::http_client::Settings;
use crate::transport::ProxySettings;
use crate::ws_request::opening_request;

/// The client defaults used when a call site omits an option.
pub const WEBSOCKETS_16_DEFAULTS: Options = Options {
  open_timeout: Some(Duration::from_secs(10)),
  close_timeout: Some(Duration::from_secs(10)),
  max_size: Some(1_048_576),
  ping_interval: Some(Duration::from_secs(20)),
  ping_timeout: Some(Duration::from_secs(20)),
};

/// Connection timeouts, incoming-message limit, and keepalive settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
  pub open_timeout: Option<Duration>,
  pub close_timeout: Option<Duration>,
  pub max_size: Option<usize>,
  pub ping_interval: Option<Duration>,
  pub ping_timeout: Option<Duration>,
}

/// A WebSocket close frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseFrame {
  pub code: u16,
  pub reason: String,
}

/// The data messages the sender and receiver exchange.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
  Text(String),
  Binary(Vec<u8>),
  Close(Option<CloseFrame>),
}

/// A WebSocket connection failure. The display text follows the module table.
///
/// Close-frame text includes its code and reason. Normal and error closes share one base format. TLS, socket and
/// other transport errors keep their Rust text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
  InvalidUri(String, String),
  InvalidProxy(String, String),
  InvalidProxyMessage(String),
  InvalidProxyStatus(u16),
  InvalidRequest(String),
  InvalidStatus(u16),
  OpenTimeout,
  Settings(String),
  Tls(String),
  Io(String),
  Protocol(String),
  ConnectionClosed {
    received: Option<CloseFrame>,
    sent: Option<CloseFrame>,
    received_then_sent: Option<bool>,
  },
}

impl Display for Error {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    match self {
      Error::InvalidUri(uri, message) => write!(formatter, "{uri} isn't a valid URI: {message}"),
      Error::InvalidProxy(proxy, message) => {
        write!(formatter, "{proxy} isn't a valid proxy: {message}")
      }
      Error::InvalidProxyMessage(message) => formatter.write_str(message),
      Error::InvalidProxyStatus(status) => {
        write!(formatter, "proxy rejected connection: HTTP {status}")
      }
      Error::InvalidStatus(status) => {
        write!(formatter, "server rejected WebSocket connection: HTTP {status}")
      }
      Error::OpenTimeout => formatter.write_str("timed out during opening handshake"),
      Error::Settings(message)
      | Error::Tls(message)
      | Error::Io(message)
      | Error::Protocol(message) => formatter.write_str(message),
      Error::InvalidRequest(message) => formatter.write_str(message),
      Error::ConnectionClosed { received, sent, received_then_sent } => match (received, sent) {
        (None, None) => formatter.write_str("no close frame received or sent"),
        (None, Some(sent)) => write!(formatter, "sent {sent}; no close frame received"),
        (Some(received), None) => write!(formatter, "received {received}; no close frame sent"),
        (Some(received), Some(sent)) if *received_then_sent == Some(true) => {
          write!(formatter, "received {received}; then sent {sent}")
        }
        (Some(received), Some(sent)) => write!(formatter, "sent {sent}; then received {received}"),
      },
    }
  }
}

impl std::error::Error for Error {}

impl Display for CloseFrame {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    let explanation = match self.code {
      1000 => "OK",
      1001 => "going away",
      1002 => "protocol error",
      1003 => "unsupported data",
      1005 => "no status received [internal]",
      1006 => "abnormal closure [internal]",
      1007 => "invalid frame payload data",
      1008 => "policy violation",
      1009 => "message too big",
      1010 => "mandatory extension",
      1011 => "internal error",
      1012 => "service restart",
      1013 => "try again later",
      1014 => "bad gateway",
      3000..=3999 => "registered",
      4000..=4999 => "private use",
      _ => "unknown",
    };
    write!(formatter, "{} ({explanation})", self.code)?;
    if !self.reason.is_empty() {
      write!(formatter, " {}", self.reason)?;
    }
    Ok(())
  }
}

/// The sending half of a WebSocket connection.
pub struct Sender {
  commands: UnboundedSender<Command>,
  /// How the connection ended, set before the driver stops taking commands.
  ended: Arc<OnceLock<Error>>,
  abort: AbortHandle,
}

impl Sender {
  /// Send a text or binary message. Sending a close message performs a graceful close.
  pub async fn send(&self, message: Message) -> Result<(), Error> {
    match message {
      Message::Close(frame) => self.close_with(frame).await,
      message => {
        let (response, result) = oneshot::channel();
        self.commands.send(Command::Send(message, response)).map_err(|_| self.ended())?;
        result.await.map_err(|_| self.ended())?
      }
    }
  }

  /// Send a normal close frame and wait up to `close_timeout` for the peer's reply.
  pub async fn close(&self) -> Result<(), Error> {
    self.close_with(None).await
  }

  async fn close_with(&self, frame: Option<CloseFrame>) -> Result<(), Error> {
    let (response, result) = oneshot::channel();
    self.commands.send(Command::Close(frame, response)).map_err(|_| self.ended())?;
    result.await.map_err(|_| self.ended())?
  }

  /// The error of a call that found the connection over. It carries the close frames, so a caller that learns of the
  /// close from a send reads the same close code as one that learns of it from the receiver.
  fn ended(&self) -> Error {
    self.ended.get().cloned().unwrap_or_else(|| connection_closed(None, None, None))
  }

  /// Drop the transport immediately without a closing handshake.
  pub fn abort(&self) {
    self.abort.abort();
  }
}

impl Drop for Sender {
  fn drop(&mut self) {
    self.abort.abort();
  }
}

/// The receiving half of a WebSocket connection.
pub struct Receiver {
  messages: mpsc::Receiver<Result<Message, Error>>,
}

impl Receiver {
  /// Receive the next text, binary, or close message, or its connection error.
  pub async fn recv(&mut self) -> Option<Result<Message, Error>> {
    self.messages.recv().await
  }
}

impl Stream for Receiver {
  type Item = Result<Message, Error>;

  fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    self.messages.poll_recv(context)
  }
}

/// The target URL's scheme: `ws` reaches the host in plain text, `wss` wraps the connection in TLS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scheme {
  Ws,
  Wss,
}

impl Scheme {
  /// The scheme `url` names. Any other scheme is an error, reported against `original`.
  fn from_url(url: &Url, original: &str) -> Result<Self, Error> {
    match url.scheme() {
      "ws" => Ok(Scheme::Ws),
      "wss" => Ok(Scheme::Wss),
      _ => Err(Error::InvalidUri(original.to_string(), "scheme isn't ws or wss".to_string())),
    }
  }

  /// The port this scheme uses when the URL names none.
  fn default_port(self) -> u16 {
    match self {
      Scheme::Ws => 80,
      Scheme::Wss => 443,
    }
  }
}

/// Connect and complete the WebSocket opening handshake.
///
/// The open timeout covers TCP connect, an optional HTTP CONNECT tunnel, TLS, and the WebSocket handshake. `ws`
/// URLs connect directly. `wss` URLs use `HTTPS_PROXY` unless `NO_PROXY` matches the target host.
///
/// The handshake omits `User-Agent` and offers no `permessage-deflate`.
pub async fn connect(
  url: &str,
  options: &Options,
  settings: &Settings,
) -> Result<(Sender, Receiver), Error> {
  connect_with_headers(url, &[], options, settings).await
}

/// Connect like [`connect`], and send each `(name, value)` pair of `headers` with the opening request.
pub async fn connect_with_headers(
  url: &str,
  headers: &[(&str, &str)],
  options: &Options,
  settings: &Settings,
) -> Result<(Sender, Receiver), Error> {
  let target =
    Url::parse(url).map_err(|error| Error::InvalidUri(url.to_string(), error.to_string()))?;
  let scheme = Scheme::from_url(&target, url)?;
  let host = target
    .host_str()
    .ok_or_else(|| Error::InvalidUri(url.to_string(), "hostname isn't provided".to_string()))?
    .to_string();
  let port = target
    .port_or_known_default()
    .ok_or_else(|| Error::InvalidUri(url.to_string(), "port isn't provided".to_string()))?;
  let proxy = if scheme == Scheme::Wss {
    crate::transport::proxy_settings(settings)
      .map_err(|error| Error::Settings(error.to_string()))?
      .filter(|proxy| proxy.should_proxy_wss_host(&host, port))
  } else {
    None
  };
  let request = opening_request(&target, headers).map_err(Error::InvalidRequest)?;
  let open =
    connect_opening_handshake(request, host, port, proxy, options.max_size, settings, scheme);
  let (socket, _) = match options.open_timeout {
    Some(open_timeout) => timeout(open_timeout, open).await.map_err(|_| Error::OpenTimeout)??,
    None => open.await?,
  };
  let (commands, command_receiver) = mpsc::unbounded_channel();
  let (message_sender, messages) = mpsc::channel(16);
  let ended = Arc::new(OnceLock::new());
  let driver =
    tokio::spawn(drive(socket, *options, command_receiver, message_sender, Arc::clone(&ended)));
  let abort = driver.abort_handle();
  drop(driver);
  Ok((Sender { commands, ended, abort }, Receiver { messages }))
}

type WebSocket = WebSocketStream<Box<dyn AsyncIo>>;

trait AsyncIo: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncIo for T {}

async fn connect_opening_handshake(
  request: Request<()>,
  host: String,
  port: u16,
  proxy: Option<ProxySettings>,
  max_size: Option<usize>,
  settings: &Settings,
  scheme: Scheme,
) -> Result<(WebSocket, Response<Option<Vec<u8>>>), Error> {
  let tls =
    if scheme == Scheme::Wss || proxy.as_ref().is_some_and(|proxy| proxy.url.scheme() == "https") {
      Some(TlsConnector::from(Arc::new(
        crate::transport::tls_config(settings.cert_file.as_deref())
          .map_err(|error| Error::Settings(error.to_string()))?,
      )))
    } else {
      None
    };
  let stream = match proxy {
    Some(proxy) => connect_via_proxy(proxy, &host, port, tls.as_ref(), scheme).await?,
    None => connect_direct(&host, port, scheme, tls.as_ref()).await?,
  };
  let config = WebSocketConfig::default().max_message_size(max_size).max_frame_size(max_size);
  client_async_with_config(request, stream, Some(config)).await.map_err(map_tungstenite_error)
}

async fn connect_direct(
  host: &str,
  port: u16,
  scheme: Scheme,
  tls: Option<&TlsConnector>,
) -> Result<Box<dyn AsyncIo>, Error> {
  let stream = TcpStream::connect((unbracket(host), port))
    .await
    .map_err(|error| Error::Io(error.to_string()))?;
  match scheme {
    Scheme::Ws => Ok(Box::new(stream)),
    Scheme::Wss => {
      let connector = tls.expect("wss URLs have a TLS connector");
      tls_connect(connector, host, Box::new(stream)).await
    }
  }
}

async fn connect_via_proxy(
  proxy: ProxySettings,
  host: &str,
  port: u16,
  tls: Option<&TlsConnector>,
  scheme: Scheme,
) -> Result<Box<dyn AsyncIo>, Error> {
  let proxy_url = &proxy.url;
  let proxy_host = proxy_url.host_str().ok_or_else(|| {
    Error::InvalidProxy(proxy_url.to_string(), "hostname isn't provided".to_string())
  })?;
  let proxy_port = proxy_url
    .port_or_known_default()
    .ok_or_else(|| Error::InvalidProxy(proxy_url.to_string(), "port isn't provided".to_string()))?;
  if !matches!(proxy_url.scheme(), "http" | "https") {
    return Err(Error::InvalidProxy(
      proxy_url.to_string(),
      format!("scheme {} isn't supported", proxy_url.scheme()),
    ));
  }
  if !matches!(proxy_url.path(), "" | "/") {
    return Err(Error::InvalidProxy(proxy_url.to_string(), "path is meaningless".to_string()));
  }
  if proxy_url.query().is_some() {
    return Err(Error::InvalidProxy(proxy_url.to_string(), "query is meaningless".to_string()));
  }
  if proxy_url.fragment().is_some() {
    return Err(Error::InvalidProxy(proxy_url.to_string(), "fragment is meaningless".to_string()));
  }
  if !proxy_url.username().is_empty() && proxy_url.password().is_none() {
    return Err(Error::InvalidProxy(
      proxy_url.to_string(),
      "username provided without password".to_string(),
    ));
  }
  let stream = TcpStream::connect((unbracket(proxy_host), proxy_port))
    .await
    .map_err(|error| Error::Io(error.to_string()))?;
  let mut stream: Box<dyn AsyncIo> = if proxy_url.scheme() == "https" {
    tls_connect(tls.expect("secure proxy URLs have a TLS connector"), proxy_host, Box::new(stream))
      .await?
  } else {
    Box::new(stream)
  };
  connect_tunnel(&mut stream, proxy_url, host, port, scheme).await?;
  tls_connect(tls.expect("wss proxy tunnels have a TLS connector"), host, stream).await
}

async fn connect_tunnel(
  stream: &mut Box<dyn AsyncIo>,
  proxy: &Url,
  host: &str,
  port: u16,
  scheme: Scheme,
) -> Result<(), Error> {
  let authority = authority(host, port);
  let default_port = scheme.default_port();
  let host_header = if port == default_port { authority_host(host) } else { authority.clone() };
  let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {host_header}\r\n");
  if !proxy.username().is_empty() {
    let credentials = format!("{}:{}", proxy.username(), proxy.password().unwrap_or_default());
    let authorization = base64::engine::general_purpose::STANDARD.encode(credentials);
    request.push_str(&format!("Proxy-Authorization: Basic {authorization}\r\n"));
  }
  request.push_str("\r\n");
  stream.write_all(request.as_bytes()).await.map_err(|error| Error::Io(error.to_string()))?;
  stream.flush().await.map_err(|error| Error::Io(error.to_string()))?;
  let mut reader = BufReader::new(stream);
  let mut status_line = String::new();
  reader.read_line(&mut status_line).await.map_err(|_| {
    Error::InvalidProxyMessage("did not receive a valid HTTP response from proxy".to_string())
  })?;
  let status = parse_http_status(&status_line).ok_or_else(|| {
    Error::InvalidProxyMessage("did not receive a valid HTTP response from proxy".to_string())
  })?;
  loop {
    let mut line = String::new();
    reader.read_line(&mut line).await.map_err(|_| {
      Error::InvalidProxyMessage("did not receive a valid HTTP response from proxy".to_string())
    })?;
    if line.is_empty() {
      return Err(Error::InvalidProxyMessage(
        "did not receive a valid HTTP response from proxy".to_string(),
      ));
    }
    if line == "\r\n" || line == "\n" {
      break;
    }
  }
  if !(200..300).contains(&status) {
    return Err(Error::InvalidProxyStatus(status));
  }
  Ok(())
}

async fn tls_connect(
  connector: &TlsConnector,
  host: &str,
  stream: Box<dyn AsyncIo>,
) -> Result<Box<dyn AsyncIo>, Error> {
  let server_name = ServerName::try_from(unbracket(host).to_string())
    .map_err(|error| Error::Tls(error.to_string()))?;
  let stream =
    connector.connect(server_name, stream).await.map_err(|error| Error::Tls(error.to_string()))?;
  Ok(Box::new(stream))
}

fn parse_http_status(line: &str) -> Option<u16> {
  let mut fields = line.split_ascii_whitespace();
  if !fields.next()?.starts_with("HTTP/") {
    return None;
  }
  fields.next()?.parse().ok()
}

fn authority(host: &str, port: u16) -> String {
  format!("{}:{port}", authority_host(host))
}

fn authority_host(host: &str) -> String {
  if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() }
}

fn unbracket(host: &str) -> &str {
  host.strip_prefix('[').and_then(|host| host.strip_suffix(']')).unwrap_or(host)
}

fn map_tungstenite_error(error: TungsteniteError) -> Error {
  match error {
    TungsteniteError::Http(response) => Error::InvalidStatus(response.status().as_u16()),
    TungsteniteError::Tls(error) => Error::Tls(error.to_string()),
    TungsteniteError::Io(error) => Error::Io(error.to_string()),
    TungsteniteError::ConnectionClosed | TungsteniteError::AlreadyClosed => {
      connection_closed(None, None, None)
    }
    error => Error::Protocol(error.to_string()),
  }
}

enum Command {
  Send(Message, oneshot::Sender<Result<(), Error>>),
  Close(Option<CloseFrame>, oneshot::Sender<Result<(), Error>>),
}

#[derive(Default)]
struct CloseState {
  received: Option<CloseFrame>,
  sent: Option<CloseFrame>,
  received_then_sent: Option<bool>,
  deadline: Option<Instant>,
  waiters: Vec<oneshot::Sender<Result<(), Error>>>,
}

struct KeepaliveState {
  next_ping: Option<Instant>,
  timeout_deadline: Option<Instant>,
  next_payload: u64,
  pending_pong: Option<Vec<u8>>,
}

/// Runs one connection until it ends. It never waits on one direction with the other unserved: an undelivered message
/// pauses only the reading, and an unflushed write pauses only the next command. A caller may therefore await a send
/// while it receives nothing, and a peer that takes no writes is still read.
async fn drive(
  mut socket: WebSocket,
  options: Options,
  mut commands: UnboundedReceiver<Command>,
  messages: mpsc::Sender<Result<Message, Error>>,
  ended: Arc<OnceLock<Error>>,
) {
  let mut close = CloseState::default();
  let mut keepalive = KeepaliveState {
    next_ping: options.ping_interval.map(|interval| Instant::now() + interval),
    timeout_deadline: None,
    next_payload: 1,
    pending_pong: None,
  };
  // The message read and not yet delivered.
  let mut undelivered: Option<Message> = None;
  // Set while the socket holds a write it has not flushed, with the caller of a data send.
  let mut flushing = false;
  let mut writer: Option<oneshot::Sender<Result<(), Error>>> = None;

  // Each exit gives what the receiver still gets.
  let last: Vec<Result<Message, Error>> = loop {
    tokio::select! {
      event = poll_fn(|context| poll_socket(&mut socket, flushing, undelivered.is_none(), context)) => {
        match event {
          SocketEvent::Flushed(Ok(())) => {
            flushing = false;
            if let Some(writer) = writer.take() {
              let _ = writer.send(Ok(()));
            }
          }
          SocketEvent::Flushed(Err(error)) => {
            let error = map_tungstenite_error(error);
            if let Some(writer) = writer.take() {
              let _ = writer.send(Err(error.clone()));
            }
            break fail(&mut close.waiters, error);
          }
          SocketEvent::Incoming(incoming) => match incoming {
            Some(Ok(TungsteniteMessage::Text(text))) => {
              undelivered = Some(Message::Text(text.to_string()));
            }
            Some(Ok(TungsteniteMessage::Binary(data))) => {
              undelivered = Some(Message::Binary(data.to_vec()));
            }
            // The read queued the pong.
            Some(Ok(TungsteniteMessage::Ping(_))) => flushing = true,
            Some(Ok(TungsteniteMessage::Pong(data))) => {
              if keepalive.pending_pong.as_deref() == Some(data.as_ref()) {
                keepalive.pending_pong = None;
                keepalive.timeout_deadline = None;
                keepalive.next_ping = options.ping_interval.map(|interval| Instant::now() + interval);
              }
            }
            Some(Ok(TungsteniteMessage::Close(frame))) => {
              close.received = Some(frame.map(from_tungstenite_close).unwrap_or(CloseFrame {
                code: 1005,
                reason: String::new(),
              }));
              if close.sent.is_none() {
                close.sent = close.received.clone();
                close.received_then_sent = Some(true);
              } else {
                close.received_then_sent = Some(false);
              }
              // A peer that does not take the reply in time loses it.
              if let Ok(Err(error)) = bounded(options.close_timeout, socket.flush()).await {
                break fail(&mut close.waiters, map_tungstenite_error(error));
              }
              for waiter in close.waiters.drain(..) {
                let _ = waiter.send(Ok(()));
              }
              if let Some(writer) = writer.take() {
                let _ = writer.send(Ok(()));
              }
              break closed(close.received.clone(), close.sent.clone(), close.received_then_sent);
            }
            Some(Ok(TungsteniteMessage::Frame(_))) => {}
            Some(Err(TungsteniteError::Capacity(CapacityError::MessageTooLong { size, max_size }))) => {
              let reason = format!("frame with {size} bytes exceeds limit of {max_size} bytes");
              let frame = CloseFrame { code: 1009, reason };
              if let Err(error) = send_last_close(&mut socket, &options, &frame).await {
                break fail(&mut close.waiters, error);
              }
              close.sent = Some(frame);
              break closed(close.received.clone(), close.sent.clone(), close.received_then_sent);
            }
            Some(Err(TungsteniteError::ConnectionClosed | TungsteniteError::AlreadyClosed)) | None => {
              for waiter in close.waiters.drain(..) {
                let _ = waiter.send(Ok(()));
              }
              break vec![Err(connection_closed(close.received.clone(), close.sent.clone(), close.received_then_sent))];
            }
            Some(Err(error)) => break fail(&mut close.waiters, map_tungstenite_error(error)),
          },
        }
      }
      permit = messages.reserve(), if undelivered.is_some() => {
        let Ok(permit) = permit else { return };
        if let Some(message) = undelivered.take() {
          permit.send(Ok(message));
        }
        // The pong may be waiting behind the messages that were not read, so its time starts again.
        if keepalive.timeout_deadline.is_some() {
          keepalive.timeout_deadline = options.ping_timeout.map(|duration| Instant::now() + duration);
        }
      }
      command = commands.recv(), if writer.is_none() => {
        match command {
          Some(Command::Send(Message::Close(frame), response)) | Some(Command::Close(frame, response)) => {
            flushing |= begin_close(&mut socket, &options, frame, response, &mut close, &mut keepalive);
          }
          Some(Command::Send(message, response)) => {
            let message = match message {
              Message::Text(text) => TungsteniteMessage::Text(text.into()),
              Message::Binary(data) => TungsteniteMessage::Binary(data.into()),
              Message::Close(_) => unreachable!("the arm above takes each close"),
            };
            match socket.start_send_unpin(message) {
              Ok(()) => {
                writer = Some(response);
                flushing = true;
              }
              Err(error) => {
                let error = map_tungstenite_error(error);
                let _ = response.send(Err(error.clone()));
                break vec![Err(error)];
              }
            }
          }
          None => return,
        }
      }
      _ = sleep_until_some(close.deadline), if close.deadline.is_some() => {
        for waiter in close.waiters.drain(..) {
          let _ = waiter.send(Ok(()));
        }
        let error = connection_closed(close.received.clone(), close.sent.clone(), close.received_then_sent);
        let _ = ended.set(error.clone());
        let _ = messages.try_send(Err(error));
        return;
      }
      _ = sleep_until_some(keepalive.timeout_deadline),
        if keepalive.timeout_deadline.is_some() && undelivered.is_none() => {
        let frame = CloseFrame { code: 1011, reason: "keepalive ping timeout".to_string() };
        if let Err(error) = send_last_close(&mut socket, &options, &frame).await {
          break fail(&mut close.waiters, error);
        }
        close.sent = Some(frame);
        break closed(close.received.clone(), close.sent.clone(), close.received_then_sent);
      }
      _ = sleep_until_some(keepalive.next_ping),
        if keepalive.next_ping.is_some() && keepalive.pending_pong.is_none() && close.deadline.is_none() && !flushing => {
        let payload = keepalive.next_payload.to_be_bytes().to_vec();
        keepalive.next_payload = keepalive.next_payload.wrapping_add(1);
        if let Err(error) = socket.start_send_unpin(TungsteniteMessage::Ping(payload.clone().into())) {
          break fail(&mut close.waiters, map_tungstenite_error(error));
        }
        flushing = true;
        keepalive.pending_pong = Some(payload);
        keepalive.timeout_deadline = options.ping_timeout.map(|duration| Instant::now() + duration);
        keepalive.next_ping = None;
      }
    }
  };

  // No command is served from here, so a send waiting for its answer fails instead of waiting on the receiver.
  if let Some(Err(error)) = last.last() {
    let _ = ended.set(error.clone());
  }
  drop(commands);
  drop(writer);
  for message in undelivered.map(Ok).into_iter().chain(last) {
    if messages.send(message).await.is_err() {
      return;
    }
  }
}

enum SocketEvent {
  Flushed(Result<(), TungsteniteError>),
  Incoming(Option<Result<TungsteniteMessage, TungsteniteError>>),
}

/// Waits for the socket in both directions at once: the flush while `flushing`, the next frame while `reading`.
fn poll_socket(
  socket: &mut WebSocket,
  flushing: bool,
  reading: bool,
  context: &mut Context<'_>,
) -> Poll<SocketEvent> {
  if flushing && let Poll::Ready(result) = socket.poll_flush_unpin(context) {
    return Poll::Ready(SocketEvent::Flushed(result));
  }
  if reading && let Poll::Ready(incoming) = socket.poll_next_unpin(context) {
    return Poll::Ready(SocketEvent::Incoming(incoming));
  }
  Poll::Pending
}

async fn sleep_until_some(deadline: Option<Instant>) {
  match deadline {
    Some(deadline) => sleep_until(deadline).await,
    None => pending().await,
  }
}

async fn bounded<T>(
  limit: Option<Duration>,
  future: impl Future<Output = T>,
) -> Result<T, Elapsed> {
  timeout(limit.unwrap_or(Duration::MAX), future).await
}

/// Sends the close that ends a failed connection. A peer that does not take it within `close_timeout` gets none.
async fn send_last_close(
  socket: &mut WebSocket,
  options: &Options,
  frame: &CloseFrame,
) -> Result<(), Error> {
  let close = TungsteniteMessage::Close(Some(to_tungstenite_close(frame)));
  match bounded(options.close_timeout, socket.send(close)).await {
    Ok(result) => result.map_err(map_tungstenite_error),
    Err(_) => Ok(()),
  }
}

/// Queues our close frame, once. Returns true when the socket now has to flush it.
fn begin_close(
  socket: &mut WebSocket,
  options: &Options,
  frame: Option<CloseFrame>,
  response: oneshot::Sender<Result<(), Error>>,
  close: &mut CloseState,
  keepalive: &mut KeepaliveState,
) -> bool {
  let queued = close.sent.is_none();
  if queued {
    let frame = frame.unwrap_or(CloseFrame { code: 1000, reason: String::new() });
    if close.received_then_sent.is_none() {
      close.received_then_sent = Some(false);
    }
    if let Err(error) =
      socket.start_send_unpin(TungsteniteMessage::Close(Some(to_tungstenite_close(&frame))))
    {
      let _ = response.send(Err(map_tungstenite_error(error)));
      return false;
    }
    close.sent = Some(frame);
    close.deadline = options.close_timeout.map(|duration| Instant::now() + duration);
    keepalive.next_ping = None;
    keepalive.timeout_deadline = None;
  }
  close.waiters.push(response);
  queued
}

/// Fails each waiting close with `error`, and returns it for the receiver.
fn fail(
  waiters: &mut Vec<oneshot::Sender<Result<(), Error>>>,
  error: Error,
) -> Vec<Result<Message, Error>> {
  for waiter in waiters.drain(..) {
    let _ = waiter.send(Err(error.clone()));
  }
  vec![Err(error)]
}

/// What the receiver gets of a closed connection: the peer's close frame, if one came, then the close error.
fn closed(
  received: Option<CloseFrame>,
  sent: Option<CloseFrame>,
  received_then_sent: Option<bool>,
) -> Vec<Result<Message, Error>> {
  let frame = received.clone().map(|received| Ok(Message::Close(Some(received))));
  let error = Err(connection_closed(received, sent, received_then_sent));
  frame.into_iter().chain([error]).collect()
}

fn connection_closed(
  received: Option<CloseFrame>,
  sent: Option<CloseFrame>,
  received_then_sent: Option<bool>,
) -> Error {
  Error::ConnectionClosed { received, sent, received_then_sent }
}

fn from_tungstenite_close(frame: TungsteniteCloseFrame) -> CloseFrame {
  CloseFrame { code: u16::from(frame.code), reason: frame.reason.to_string() }
}

fn to_tungstenite_close(frame: &CloseFrame) -> TungsteniteCloseFrame {
  TungsteniteCloseFrame { code: CloseCode::from(frame.code), reason: frame.reason.clone().into() }
}

#[cfg(test)]
mod tests;
