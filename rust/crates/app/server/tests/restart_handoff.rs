//! A server replaced on one port: a connection made at any moment from the old server's SIGTERM to the new one's
//! readiness is answered, because a shared socket listens through the gap. The same replacement with no such socket
//! refuses connections.

#[allow(dead_code)]
mod support;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_core::inherited_listener::{USE_INHERITED_LISTENER_ENV, listen_shared};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

const WAIT: Duration = Duration::from_secs(60);

struct Server(Child);

impl Drop for Server {
  fn drop(&mut self) {
    let _ = self.0.kill();
    let _ = self.0.wait();
  }
}

/// Starts a server on `home` and returns once its log holds `server_ready`. With `socket`, it serves that socket.
fn start(home: &Path, log: &Path, socket: Option<TcpListener>) -> Server {
  let log_file = File::create(log).expect("the server log");
  let mut command = Command::new(env!("CARGO_BIN_EXE_charliebot-server"));
  command
    .current_dir(charliebot_shell_harness::repo_root())
    .env_clear()
    .env("PATH", "/usr/bin:/bin")
    .env("HOME", home)
    .env("CHARLIEBOT_HOME", home)
    .env("CHARLIEBOT_REPO_ROOT", charliebot_shell_harness::repo_root())
    .stdin(Stdio::null())
    .stdout(Stdio::from(log_file.try_clone().expect("the log handle")))
    .stderr(Stdio::from(log_file));
  if let Some(socket) = socket {
    command.env(USE_INHERITED_LISTENER_ENV, "1").stdin(Stdio::from(OwnedFd::from(socket)));
  }
  let mut server = Server(command.spawn().expect("the server starts"));
  let deadline = Instant::now() + WAIT;
  while !fs::read_to_string(log).unwrap_or_default().contains("server_ready") {
    let exited = server.0.try_wait().expect("the server status");
    assert!(
      exited.is_none() && Instant::now() < deadline,
      "the server is not ready: {}",
      fs::read_to_string(log).unwrap_or_default()
    );
    thread::sleep(Duration::from_millis(20));
  }
  server
}

const REQUEST: &[u8] =
  b"GET /api/internal/version HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n";

/// One request on a new connection: the error that kept it from an answer.
fn request(address: SocketAddr) -> Result<(), String> {
  let mut stream = TcpStream::connect(address).map_err(|error| format!("connect: {error}"))?;
  stream.write_all(REQUEST).map_err(|error| format!("write: {error}"))?;
  answer(stream)
}

/// The answer to the request sent on `stream`, or the error that kept it away.
fn answer(mut stream: TcpStream) -> Result<(), String> {
  stream.set_read_timeout(Some(WAIT)).expect("a read timeout");
  let mut answer = Vec::new();
  stream.read_to_end(&mut answer).map_err(|error| format!("read: {error}"))?;
  if answer.starts_with(b"HTTP/1.1 ") { Ok(()) } else { Err("no answer".to_string()) }
}

/// A home whose server listens on a free loopback port.
fn home_with_port() -> (tempfile::TempDir, SocketAddr) {
  let root = tempfile::tempdir().expect("a root");
  let port =
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a port").local_addr().expect("addr").port();
  fs::write(
    root.path().join("config.yaml"),
    format!(
      "server:\n  host: 127.0.0.1\n  port: {port}\n  session_memory_max_mb: 0\n  session_swap_max_mb: 0\n  \
       session_tasks_max: 0\n  min_free_disk_gib: 0\n  enable_local_work_guard: false\n{}",
      support::DEFAULT_BACKENDS
    ),
  )
  .expect("the config");
  (root, SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

fn signal(server: &Server, signal: Signal) {
  kill(Pid::from_raw(server.0.id() as i32), signal).expect("the signal");
}

/// Where the connections of a forced replacement stand when the old server gets its SIGTERM.
#[derive(Clone, Copy)]
enum AtStop {
  /// In the accept queue, their requests sent: the server is suspended while they connect.
  Queued,
  /// Accepted, their requests not yet sent.
  Unread,
}

/// Replaces a server beside a shared socket with `count` connections in the window, and returns the requests that
/// failed. The new server then stops too, and its successor serves the socket it leaves.
fn replace_under_connections(at_stop: AtStop, count: usize) -> Vec<String> {
  let (root, address) = home_with_port();
  let log = root.path().join("server.log");
  let mut old = start(root.path(), &log, None);
  let socket = listen_shared(address, 4096).expect("the holder's socket");
  let connect = || TcpStream::connect(address).expect("a connection");
  // A failed write shows in the answer.
  let send = |stream: &mut TcpStream| drop(stream.write_all(REQUEST));
  let streams: Vec<TcpStream> = match at_stop {
    AtStop::Queued => {
      signal(&old, Signal::SIGSTOP);
      let mut streams: Vec<TcpStream> = (0..count).map(|_| connect()).collect();
      streams.iter_mut().for_each(send);
      signal(&old, Signal::SIGTERM);
      signal(&old, Signal::SIGCONT);
      streams
    }
    AtStop::Unread => {
      let mut streams: Vec<TcpStream> = (0..count).map(|_| connect()).collect();
      thread::sleep(Duration::from_millis(10));
      signal(&old, Signal::SIGTERM);
      thread::sleep(Duration::from_millis(5));
      streams.iter_mut().for_each(send);
      streams
    }
  };
  old.0.wait().expect("the old server ends");
  let clone = || Some(socket.try_clone().expect("the socket"));
  let mut new = start(root.path(), &log, clone());
  let mut failed: Vec<String> = streams.into_iter().filter_map(|one| answer(one).err()).collect();
  signal(&new, Signal::SIGTERM);
  new.0.wait().expect("the new server ends");
  let _last = start(root.path(), &log, clone());
  failed.extend(request(address).err());
  failed
}

#[test]
#[ignore = "integration"]
fn a_stopping_server_answers_the_connections_in_its_queue() {
  assert_eq!(replace_under_connections(AtStop::Queued, 500), Vec::<String>::new());
}

#[test]
#[ignore = "integration"]
fn a_stopping_server_answers_the_connections_it_has_not_read() {
  assert_eq!(replace_under_connections(AtStop::Unread, 500), Vec::<String>::new());
}

/// Replaces a server `replacements` times, each beside a new shared socket, while four clients open connections as fast
/// as they are answered. Returns the requests that failed.
fn replace_under_load(replacements: usize) -> Vec<String> {
  let (root, address) = home_with_port();
  let log = root.path().join("server.log");
  let mut server = start(root.path(), &log, None);
  let stop = Arc::new(AtomicBool::new(false));
  let clients: Vec<_> = (0..4)
    .map(|_| {
      let stop = Arc::clone(&stop);
      thread::spawn(move || {
        let mut failed = Vec::new();
        while !stop.load(Ordering::SeqCst) {
          failed.extend(request(address).err());
          thread::sleep(Duration::from_millis(3));
        }
        failed
      })
    })
    .collect();
  for _ in 0..replacements {
    let socket = listen_shared(address, 4096).expect("the holder's socket");
    thread::sleep(Duration::from_millis(50));
    signal(&server, Signal::SIGTERM);
    server.0.wait().expect("the old server ends");
    server = start(root.path(), &log, Some(socket));
  }
  stop.store(true, Ordering::SeqCst);
  clients.into_iter().flat_map(|client| client.join().expect("a client")).collect()
}

#[test]
#[ignore = "integration"]
fn a_server_replaced_under_load_resets_no_connection() {
  assert_eq!(replace_under_load(20), Vec::<String>::new());
}

/// Replaces a server twice while a client opens a connection every 50 ms, and returns the requests that failed. The
/// first replacement stops a server that bound the port itself, the second one that serves a handed socket.
fn replace_twice(use_shared_socket: bool) -> Vec<String> {
  let (root, address) = home_with_port();
  let log = root.path().join("server.log");
  let mut server = start(root.path(), &log, None);

  let stop = Arc::new(AtomicBool::new(false));
  let client = thread::spawn({
    let stop = Arc::clone(&stop);
    move || {
      let mut requests = Vec::new();
      while !stop.load(Ordering::SeqCst) {
        requests.push(thread::spawn(move || request(address)));
        thread::sleep(Duration::from_millis(50));
      }
      requests.into_iter().filter_map(|one| one.join().expect("a request").err()).collect()
    }
  });
  thread::sleep(Duration::from_millis(500));
  for _ in 0..2 {
    let socket =
      use_shared_socket.then(|| listen_shared(address, 4096).expect("the holder's socket"));
    signal(&server, Signal::SIGTERM);
    server.0.wait().expect("the old server ends");
    // The gap a release's launcher takes before the new server runs.
    thread::sleep(Duration::from_millis(500));
    server = start(root.path(), &log, socket);
    thread::sleep(Duration::from_millis(500));
  }
  stop.store(true, Ordering::SeqCst);
  client.join().expect("the client")
}

#[test]
#[ignore = "integration"]
fn a_replaced_server_answers_every_connection_through_a_shared_socket() {
  assert_eq!(replace_twice(true), Vec::<String>::new());
}

#[test]
#[ignore = "integration"]
fn a_replaced_server_refuses_connections_without_a_shared_socket() {
  let failed = replace_twice(false);
  assert!(failed.iter().any(|error| error.contains("Connection refused")), "{failed:?}");
}
