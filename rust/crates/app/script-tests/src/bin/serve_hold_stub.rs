//! The stand-in server of the own-listener test. It keeps the listener that the release helper handed it on stdin and
//! answers every request with 200, as a server that serves its listener does: the scheduled task list lists each cron
//! task file of the trial home as disabled, and any other route gets an empty run page (as term_ignoring_server does).
//! With `SERVE_HOLD_READY_FILE` set, it logs `server_ready` once that file exists, so a test decides which of the
//! trial's polls see a server that is still starting. Without it, the stand-in is ready at once.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::FromRawFd;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::paging;
use serde_json::json;

#[path = "../trial_cron.rs"]
mod trial_cron;
use trial_cron::cron_tasks;

const READY_FILE_ENV: &str = "SERVE_HOLD_READY_FILE";
const READY_FILE_WAIT: Duration = Duration::from_secs(60);
const CRON_TASKS_REQUEST: &[u8] = b"GET /api/cron/tasks ";

fn main() {
  let home = std::env::var(CHARLIEBOT_HOME_ENV).expect("the trial's home");
  // SAFETY: stdin is the listener that the release helper handed to this process; nothing else owns that descriptor.
  let listener = unsafe { TcpListener::from_raw_fd(0) };
  if let Some(ready_file) = std::env::var_os(READY_FILE_ENV) {
    wait_for_file(Path::new(&ready_file));
  }
  println!(
    "2026-11-22 11:31:05.017Z [info     ] server/main.rs:340             server_ready                   ready_in_ms=1500"
  );
  let run_page = json!({"items": [], (paging::NEXT_CURSOR): null}).to_string();
  for stream in listener.incoming() {
    let mut stream = stream.expect("a probe connection");
    let mut request = [0u8; 1024];
    let read = stream.read(&mut request).expect("the probe request");
    assert!(read > 0, "the probe closed before it sent a request");
    let body = if request[..read].starts_with(CRON_TASKS_REQUEST) {
      cron_tasks(Path::new(&home))
    } else {
      run_page.to_owned()
    };
    write!(
      stream,
      "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
      body.len()
    )
    .expect("the probe answer");
  }
}

/// Waits until `path` exists. It panics when the file does not appear within READY_FILE_WAIT.
fn wait_for_file(path: &Path) {
  let deadline = Instant::now() + READY_FILE_WAIT;
  while !path.exists() {
    assert!(Instant::now() < deadline, "{} never appeared", path.display());
    thread::sleep(Duration::from_millis(10));
  }
}
