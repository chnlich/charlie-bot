//! The `<service> request` verb: one HTTP request whose credential is minted inside the CLI process.
//!
//! `charliebot google request`, `charliebot feishu request` and `charliebot slack request` all share
//! this module. The module owns argument parsing for the method, URL, body and headers, the send, the
//! response printing, the exit codes and the redaction. A 2xx response prints its body on stdout and exits 0.
//! Another status or a transport failure exits 1 with a JSON object on stderr. A usage error exits 2.
//! The service's credential failure keeps its own code (the Linear table's 3).
//!
//! [`RequestArgs::prepare`] is the one way from a caller's URL to a [`Request`], and it takes the service's [`Hosts`], so
//! a command cannot send its credential to a host it did not name.

use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Duration;

use charliebot_compat::http_client::{self, Policy};
use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::credentials::REDACTED;
use charliebot_core::headers::{AUTHORIZATION, CONTENT_TYPE, bearer_value};
use clap::Args;
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::{Client, Method, Url};
use serde_json::json;
use tokio::runtime::{Builder, Runtime};

use crate::exit::{self, CliExit};

/// The request timeout: 30 seconds.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Where one service's `request` command may send its credential.
#[derive(Debug, Clone, Copy)]
pub struct Hosts(Allowed);

#[derive(Debug, Clone, Copy)]
enum Allowed {
  Https(&'static [&'static str]),
  #[cfg(any(test, feature = "test-support"))]
  Loopback,
}

impl Hosts {
  /// An https URL that names no port, on exactly one of `names`.
  pub const fn https(names: &'static [&'static str]) -> Hosts {
    Hosts(Allowed::Https(names))
  }

  /// The listeners of a test, `http://127.0.0.1:<port>`. Only test code builds it.
  #[cfg(any(test, feature = "test-support"))]
  pub const fn loopback() -> Hosts {
    Hosts(Allowed::Loopback)
  }

  /// Refuse `parsed`, the parse of `url`, unless it is inside these hosts.
  fn admit(self, url: &str, parsed: &Url) -> Result<(), CliExit> {
    match self.0 {
      Allowed::Https(names) => {
        if parsed.scheme() == "https"
          && !names_a_port(url, parsed)
          && parsed.host_str().is_some_and(|host| names.contains(&host))
        {
          return Ok(());
        }
        // The URL stays out of the text: its query can carry a secret.
        Err(CliExit::usage(format!(
          "refused: this command sends its credential only to an https URL without a port, on one of these hosts: {}",
          names.join(", ")
        )))
      }
      #[cfg(any(test, feature = "test-support"))]
      Allowed::Loopback => {
        if parsed.scheme() == "http" && parsed.host_str() == Some("127.0.0.1") {
          return Ok(());
        }
        Err(CliExit::usage("refused: not a loopback URL"))
      }
    }
  }
}

/// Whether `url` writes a port. The parser drops a scheme's default port, so the same text is also parsed as http, which
/// keeps `:443`.
fn names_a_port(url: &str, parsed: &Url) -> bool {
  let as_http = url.split_once(':').and_then(|(_, rest)| Url::parse(&format!("http:{rest}")).ok());
  parsed.port().is_some() || as_http.is_none_or(|url| url.port().is_some())
}

/// The arguments every `<service> request` verb shares.
#[derive(Args, Debug, Clone)]
pub struct RequestArgs {
  /// The HTTP method.
  pub method: String,
  /// The absolute URL.
  pub url: String,
  /// The file that holds the request body.
  #[arg(long, value_name = "PATH", conflicts_with = "json")]
  pub data_file: Option<PathBuf>,
  /// The text sent as the request body, with a JSON content type.
  #[arg(long, value_name = "TEXT", conflicts_with = "data_file")]
  pub json: Option<String>,
  /// One request header, `NAME:VALUE`. Repeat for more.
  #[arg(long = "header", value_name = "NAME:VALUE")]
  pub header: Vec<String>,
}

impl RequestArgs {
  /// The request these arguments describe, with a body from `--data-file` or `--json` when either is given. A URL
  /// outside `hosts` is refused.
  ///
  /// The arguments are validated here, and the credential's bearer header is added later, so a command calls this
  /// before it reads a credential.
  pub fn prepare(&self, hosts: Hosts) -> Result<Request, CliExit> {
    let method = parse_method(&self.method)?;
    let url = parse_url(&self.url, hosts)?;
    let headers = self.headers()?;
    let body = match (&self.data_file, &self.json) {
      (Some(path), _) => {
        Some(std::fs::read(path).map_err(|_| CliExit::usage("could not read the request body"))?)
      }
      (None, Some(text)) => Some(text.clone().into_bytes()),
      (None, None) => None,
    };
    Ok(Request { method, url, headers, body })
  }

  /// The user's headers, plus a JSON content type when `--json` supplied the body and the user did
  /// not set one.
  fn headers(&self) -> Result<Vec<(String, String)>, CliExit> {
    let mut headers = Vec::new();
    for header in &self.header {
      let Some((name, value)) = header.split_once(':') else {
        return Err(CliExit::usage("each --header must be NAME:VALUE"));
      };
      let (name, value) = (name.trim(), value.trim());
      if name.is_empty()
        || value.contains(['\r', '\n'])
        || name.contains(['\r', '\n'])
        || HeaderName::from_bytes(name.as_bytes()).is_err()
        || HeaderValue::from_str(value).is_err()
      {
        return Err(CliExit::usage("each --header must be one NAME:VALUE line"));
      }
      if name.eq_ignore_ascii_case(AUTHORIZATION) {
        return Err(CliExit::usage("the Authorization header is set by the command"));
      }
      headers.push((name.to_string(), value.to_string()));
    }
    let has_content_type = headers.iter().any(|(name, _)| name.eq_ignore_ascii_case(CONTENT_TYPE));
    if self.json.is_some() && !has_content_type {
      headers.push((CONTENT_TYPE.to_string(), APPLICATION_JSON.to_string()));
    }
    Ok(headers)
  }
}

/// One request ready for the transport.
#[derive(Debug, Clone)]
pub struct Request {
  method: Method,
  url: String,
  headers: Vec<(String, String)>,
  body: Option<Vec<u8>>,
}

impl Request {
  /// One request with no header and no body.
  pub fn new(method: Method, url: impl Into<String>) -> Request {
    Request { method, url: url.into(), headers: Vec::new(), body: None }
  }

  /// The absolute URL.
  pub fn url(&self) -> &str {
    &self.url
  }

  /// The headers, in send order.
  pub fn headers(&self) -> &[(String, String)] {
    &self.headers
  }

  /// The request with one more header.
  pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Request {
    self.headers.push((name.into(), value.into()));
    self
  }

  /// The request with this body.
  pub fn body(mut self, body: Vec<u8>) -> Request {
    self.body = Some(body);
    self
  }

  /// The body bytes this request sends.
  pub fn body_bytes(&self) -> Option<&[u8]> {
    self.body.as_deref()
  }

  /// The request with the credential's bearer header. Nothing else carries the token out of the process.
  pub fn bearer(self, token: &str) -> Request {
    self.header(AUTHORIZATION, bearer_value(token))
  }
}

/// One response as the request verb sees it.
#[derive(Debug, Clone)]
pub struct Response {
  pub status: u16,
  pub body: Vec<u8>,
  /// The `Content-Type` header, when the server sent one.
  pub content_type: Option<String>,
}

/// The send of one prepared request.
pub fn send(request: &Request, redactions: &[&str]) -> Result<Response, CliExit> {
  HttpClient::new()?.send(request, redactions)
}

/// The HTTP client and runtime of one command operation.
pub struct HttpClient {
  client: Client,
  runtime: Runtime,
}

impl HttpClient {
  /// The transport for one high-level command operation.
  pub fn new() -> Result<HttpClient, CliExit> {
    let runtime = Builder::new_current_thread()
      .enable_all()
      .build()
      .map_err(|error| transport_failure(&error.to_string(), &[]))?;
    let client = runtime
      .block_on(async {
        // curl without `-L` does not follow a redirect, and the command replaced curl in the skills.
        // An unexpected redirect then surfaces as its status instead of silently changing the target.
        http_client::client_with(Policy::Reqwest { follow_redirects: false })
      })
      .map_err(|error| transport_failure(&error.to_string(), &[]))?;
    Ok(HttpClient { client, runtime })
  }

  /// One request sent through the operation's client and runtime.
  pub fn send(&self, request: &Request, redactions: &[&str]) -> Result<Response, CliExit> {
    self.runtime.block_on(async {
      let mut pending = self.client.request(request.method.clone(), &request.url).timeout(TIMEOUT);
      for (name, value) in &request.headers {
        pending = pending.header(name.as_str(), value.as_str());
      }
      if let Some(body) = &request.body {
        pending = pending.body(body.clone());
      }
      let response = pending
        .send()
        .await
        .map_err(|error| transport_failure(&exit::source_chain(&error), redactions))?;
      let status = response.status().as_u16();
      let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
      let body = response
        .bytes()
        .await
        .map_err(|error| transport_failure(&exit::source_chain(&error), redactions))?;
      Ok(Response { status, body: body.to_vec(), content_type })
    })
  }

  /// The 2xx response body. Another status is an HTTP failure on stderr with exit 1.
  pub fn fetch(&self, request: &Request, redactions: &[&str]) -> Result<Vec<u8>, CliExit> {
    let response = self.send(request, redactions)?;
    if !(200..300).contains(&response.status) {
      return Err(http_failure(response.status, &response.body, redactions));
    }
    Ok(redact_bytes(&response.body, redactions))
  }
}

/// The response body of a 2xx answer. Another status is an HTTP failure on stderr with exit 1.
pub fn fetch(request: &Request, redactions: &[&str]) -> Result<Vec<u8>, CliExit> {
  HttpClient::new()?.fetch(request, redactions)
}

/// The successful answer written to stdout.
pub fn write_stdout(body: &[u8]) -> Result<(), CliExit> {
  io::stdout().write_all(body).map_err(|_| CliExit::error("could not write the response"))
}

/// The exit-1 failure of a non-2xx status: the status and the redacted response body on stderr.
pub fn http_failure(status: u16, body: &[u8], redactions: &[&str]) -> CliExit {
  let response = redact(&String::from_utf8_lossy(body), redactions);
  CliExit::contract(json!({ "status": status, "response": response }), 1)
}

/// The exit-1 failure of a transport error: the redacted cause on stderr.
pub fn transport_failure(cause: &str, redactions: &[&str]) -> CliExit {
  CliExit::contract(
    json!({ "status": null, "response": "request failed", "error": redact(cause, redactions) }),
    1,
  )
}

/// The redacted `text`: every non-empty secret replaced, so a credential never reaches a log or a transcript.
pub fn redact(text: &str, redactions: &[&str]) -> String {
  let mut text = text.to_string();
  let non_empty_secrets = redactions.iter().filter(|secret| !secret.is_empty());
  for secret in non_empty_secrets {
    text = text.replace(secret, REDACTED);
  }
  text
}

/// A response body with every non-empty secret replaced, preserving bytes that are not a secret.
pub fn redact_bytes(body: &[u8], redactions: &[&str]) -> Vec<u8> {
  let mut body = body.to_vec();
  let non_empty_secrets = redactions.iter().filter(|secret| !secret.is_empty());
  for secret in non_empty_secrets {
    let secret = secret.as_bytes();
    let mut redacted = Vec::with_capacity(body.len());
    let mut position = 0;
    while position < body.len() {
      if body[position..].starts_with(secret) {
        redacted.extend_from_slice(REDACTED.as_bytes());
        position += secret.len();
      } else {
        redacted.push(body[position]);
        position += 1;
      }
    }
    body = redacted;
  }
  body
}

fn parse_method(method: &str) -> Result<Method, CliExit> {
  let upper = method.to_ascii_uppercase();
  Method::from_bytes(upper.as_bytes())
    .map_err(|_| CliExit::usage("METHOD must be an HTTP method name"))
}

fn parse_url(url: &str, hosts: Hosts) -> Result<String, CliExit> {
  let invalid = || CliExit::usage("URL must be an absolute http or https URL");
  let parsed = Url::parse(url).map_err(|_| invalid())?;
  if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
    return Err(invalid());
  }
  hosts.admit(url, &parsed)?;
  Ok(parsed.into())
}

#[cfg(test)]
mod tests {
  use std::io::{ErrorKind, Read, Write};
  use std::net::{TcpListener, TcpStream};
  use std::sync::mpsc::Receiver;
  use std::thread;

  use super::*;

  const TOKEN: &str = "synthetic-access-token";

  fn args(method: &str, url: &str) -> RequestArgs {
    RequestArgs {
      method: method.to_string(),
      url: url.to_string(),
      data_file: None,
      json: None,
      header: Vec::new(),
    }
  }

  fn stub(status: u16, body: &[u8]) -> (String, Receiver<Vec<u8>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/api", listener.local_addr().unwrap());
    let body = body.to_vec();
    let (sender, receiver) = std::sync::mpsc::channel();
    thread::spawn(move || {
      let (mut stream, _) = listener.accept().unwrap();
      sender.send(read_request(&mut stream)).unwrap();
      let response = format!(
        "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
      );
      let _ = stream.write_all(response.as_bytes());
      let _ = stream.write_all(&body);
    });
    (url, receiver)
  }

  fn read_request(stream: &mut TcpStream) -> Vec<u8> {
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
      let read = stream.read(&mut buffer).unwrap();
      if read == 0 {
        return request;
      }
      request.extend_from_slice(&buffer[..read]);
      if request.windows(4).any(|window| window == b"\r\n\r\n") {
        return request;
      }
    }
  }

  fn text(error: &CliExit) -> String {
    serde_json::to_string(&error.body).unwrap()
  }

  #[test]
  fn prepare_sends_the_json_body_headers_and_bearer() {
    let (url, receiver) = stub(200, br#"{"ok":true}"#);
    let mut arguments = args("post", &url);
    arguments.json = Some(r#"{"title":"x"}"#.to_string());
    arguments.header = vec!["Accept: application/json".to_string()];

    let body =
      fetch(&arguments.prepare(Hosts::loopback()).unwrap().bearer(TOKEN), &[TOKEN]).unwrap();
    let request =
      String::from_utf8(receiver.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap();
    let lowered = request.to_ascii_lowercase();

    assert_eq!(body, br#"{"ok":true}"#.to_vec());
    assert!(request.starts_with("POST /api HTTP/1.1\r\n"));
    assert!(lowered.contains("authorization: bearer synthetic-access-token"));
    assert!(lowered.contains("content-type: application/json"));
    assert!(lowered.contains("accept: application/json"));
    assert!(request.ends_with(r#"{"title":"x"}"#));
  }

  #[test]
  fn a_user_authorization_header_is_a_usage_error() {
    let mut arguments = args("GET", "http://127.0.0.1:1/api");
    arguments.header = vec![format!("Authorization: Bearer {TOKEN}")];
    let error = arguments.prepare(Hosts::loopback()).unwrap_err();
    assert_eq!(error.code, 2);
    assert!(!text(&error).contains(TOKEN));
  }

  #[test]
  fn usage_errors_are_exit_two_and_echo_no_secret() {
    for arguments in [
      args("GET", "relative/path"),
      args("G ET", "http://127.0.0.1:1/api"),
      RequestArgs {
        method: "POST".to_string(),
        url: "http://127.0.0.1:1/api".to_string(),
        data_file: Some(PathBuf::from("/nonexistent/body")),
        json: None,
        header: Vec::new(),
      },
    ] {
      let error = arguments.prepare(Hosts::loopback()).unwrap_err();
      assert_eq!(error.code, 2);
      assert!(!text(&error).contains(TOKEN));
    }
  }

  #[test]
  fn a_non_2xx_status_reports_the_redacted_body_and_exits_one() {
    let (url, receiver) = stub(401, format!("denied {TOKEN}").as_bytes());
    let error =
      fetch(&args("GET", &url).prepare(Hosts::loopback()).unwrap().bearer(TOKEN), &[TOKEN])
        .unwrap_err();
    let _ = receiver.recv_timeout(Duration::from_secs(2));

    assert_eq!(error.code, 1);
    assert_eq!(error.body["status"], 401);
    assert_eq!(error.body["response"], "denied [redacted]");
    assert!(!text(&error).contains(TOKEN));
  }

  #[test]
  fn a_success_body_redacts_the_bearer_token_and_preserves_binary_bytes() {
    let response = [b"echo ".as_slice(), TOKEN.as_bytes(), b"\xff".as_slice()].concat();
    let (url, receiver) = stub(200, &response);
    let body =
      fetch(&args("GET", &url).prepare(Hosts::loopback()).unwrap().bearer(TOKEN), &[TOKEN])
        .unwrap();
    let _ = receiver.recv_timeout(Duration::from_secs(2));

    assert_eq!(body, [b"echo [redacted]".as_slice(), b"\xff".as_slice()].concat());
    assert!(!body.windows(TOKEN.len()).any(|window| window == TOKEN.as_bytes()));
  }

  #[test]
  fn only_an_https_url_without_a_port_on_a_named_host_is_admitted() {
    let hosts = Hosts::https(&["slack.com"]);
    for url in ["https://slack.com/api/auth.test", "HTTPS://SLACK.COM/x?at=a:443"] {
      assert!(args("GET", url).prepare(hosts).is_ok(), "{url}");
    }
    for url in [
      "https://evil.example/x",
      "http://slack.com/x",
      "https://slack.com:8443/x",
      "https://slack.com:443/x",
      "https://slack.com:80/x",
      "https://slack.com.evil.example/x",
      "https://evilslack.com/x",
      "https://slack.com@evil.example/x",
      "https://evil.example\\@slack.com/x",
      "https://files.slack.com/x",
      "https://slack.com./x",
      "http://127.0.0.1:1/x",
    ] {
      let error = args("GET", url).prepare(hosts).unwrap_err();
      assert_eq!(error.code, 2, "{url}");
      assert!(text(&error).contains("only to an https URL"), "{url}");
    }
  }

  #[test]
  fn a_redirect_is_not_followed() {
    let second = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    second.set_nonblocking(true).unwrap();
    let location = format!("http://{}/next", second.local_addr().unwrap());
    let first = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/api", first.local_addr().unwrap());
    thread::spawn(move || {
      let (mut stream, _) = first.accept().unwrap();
      read_request(&mut stream);
      let response = format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
      );
      let _ = stream.write_all(response.as_bytes());
    });

    let request = args("GET", &url).prepare(Hosts::loopback()).unwrap().bearer(TOKEN);
    let response = send(&request, &[TOKEN]).unwrap();

    assert_eq!(response.status, 302);
    assert_eq!(second.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
  }
}
