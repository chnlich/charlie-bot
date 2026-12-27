//! The stub HTTP server that the CLI contract tests script and read back.
//!
//! The server binds `127.0.0.1` port 0 and answers each request with the next scripted response, in order. It records
//! each request it reads, so a test can check what the CLI sent after the process has exited.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

/// One request the stub received, in the shape `expect.requests` records.
#[derive(Debug, Clone)]
pub struct RecordedRequest {
  pub method: String,
  pub path: String,
  pub query: String,
  pub authorization: Option<String>,
  pub caller_session: Option<String>,
  pub body: Value,
}

enum ScriptedResponse {
  Answer { status: u16, body: Value, delay: Duration },
  DropAfterRequest,
}

pub struct StubServer {
  pub port: u16,
  pub requests: Arc<Mutex<Vec<RecordedRequest>>>,
  stop: Arc<AtomicBool>,
}

impl StubServer {
  /// The requests read so far, in arrival order.
  pub fn sent(&self) -> Vec<RecordedRequest> {
    self.requests.lock().unwrap().clone()
  }

  /// The requests read so far as `METHOD path` lines, in arrival order.
  pub fn routes(&self) -> Vec<String> {
    self.sent().iter().map(|request| format!("{} {}", request.method, request.path)).collect()
  }

  pub fn stop(&self) {
    self.stop.store(true, Ordering::Relaxed);
  }
}

impl Drop for StubServer {
  fn drop(&mut self) {
    self.stop();
  }
}

/// Start a stub that answers the requests with `responses` in order. A response is `{"status", "body", "delay_ms"}`, or
/// `{"drop_after_request": true}` for a request whose answer never arrives.
pub fn start_stub(responses: &[Value]) -> StubServer {
  let listener = TcpListener::bind(("127.0.0.1", 0)).expect("a free port binds");
  let port = listener.local_addr().unwrap().port();
  let mut scripted: VecDeque<ScriptedResponse> = responses
    .iter()
    .map(|response| {
      if response.get("drop_after_request").is_some() {
        ScriptedResponse::DropAfterRequest
      } else {
        ScriptedResponse::Answer {
          status: response["status"].as_u64().unwrap_or(200) as u16,
          body: response["body"].clone(),
          delay: Duration::from_millis(response["delay_ms"].as_u64().unwrap_or(0)),
        }
      }
    })
    .collect();
  let requests = Arc::new(Mutex::new(Vec::new()));
  let stop = Arc::new(AtomicBool::new(false));
  let thread_requests = requests.clone();
  let thread_stop = stop.clone();
  std::thread::spawn(move || {
    let _ = listener.set_nonblocking(true);
    loop {
      match listener.accept() {
        Ok((mut stream, _)) => {
          if let Some(request) = read_request(&mut stream) {
            thread_requests.lock().unwrap().push(request);
            match scripted.pop_front() {
              Some(ScriptedResponse::Answer { status, body, delay }) => {
                std::thread::sleep(delay);
                write_response(&mut stream, status, &body)
              }
              Some(ScriptedResponse::DropAfterRequest) => {}
              None => write_response(
                &mut stream,
                500,
                &json!({ "detail": "the stub has no scripted response for this request" }),
              ),
            }
          }
        }
        Err(error) if error.kind() == ErrorKind::WouldBlock => {
          if thread_stop.load(Ordering::Relaxed) {
            break;
          }
          std::thread::sleep(Duration::from_millis(5));
        }
        Err(_) => break,
      }
    }
  });
  StubServer { port, requests, stop }
}
fn read_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
  let mut buffer = Vec::new();
  let mut chunk = [0u8; 4096];
  let header_end = loop {
    if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
      break position;
    }
    let read = stream.read(&mut chunk).ok()?;
    if read == 0 {
      return None;
    }
    buffer.extend_from_slice(&chunk[..read]);
  };
  let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
  let mut lines = head.split("\r\n");
  let mut request_line = lines.next()?.split(' ');
  let method = request_line.next()?.to_string();
  let target = request_line.next()?.to_string();
  let (path, query) = match target.split_once('?') {
    Some((path, query)) => (path.to_string(), query.to_string()),
    None => (target, String::new()),
  };
  let mut headers = Vec::new();
  for line in lines {
    if let Some((name, value)) = line.split_once(':') {
      headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
  }
  let header_value =
    |name: &str| headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone());
  let content_length =
    header_value("content-length").and_then(|value| value.parse::<usize>().ok()).unwrap_or(0);
  let body_start = header_end + 4;
  while buffer.len() < body_start + content_length {
    let read = stream.read(&mut chunk).ok()?;
    if read == 0 {
      break;
    }
    buffer.extend_from_slice(&chunk[..read]);
  }
  let body_end = (body_start + content_length).min(buffer.len());
  let body = if body_end > body_start {
    serde_json::from_slice(&buffer[body_start..body_end]).unwrap_or(Value::Null)
  } else {
    Value::Null
  };
  Some(RecordedRequest {
    method,
    path,
    query,
    authorization: header_value("authorization"),
    caller_session: header_value("x-charliebot-caller-session"),
    body,
  })
}

fn write_response(stream: &mut TcpStream, status: u16, body: &Value) {
  let body_bytes = serde_json::to_vec(body).expect("the scripted body serializes");
  let response = format!(
    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
    status,
    reason_phrase(status),
    body_bytes.len()
  );
  let _ = stream.write_all(response.as_bytes());
  let _ = stream.write_all(&body_bytes);
  let _ = stream.flush();
}

fn reason_phrase(status: u16) -> &'static str {
  match status {
    200 => "OK",
    400 => "Bad Request",
    401 => "Unauthorized",
    403 => "Forbidden",
    404 => "Not Found",
    409 => "Conflict",
    422 => "Unprocessable Entity",
    500 => "Internal Server Error",
    _ => "Status",
  }
}
