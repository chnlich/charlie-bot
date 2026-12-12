//! The stand-in server of the own-listener test. It keeps the listener that the release helper handed it on stdin and
//! answers every request with 200, as a server that serves its listener does: the scheduled task list lists each cron
//! task file of the trial home as disabled, and any other route gets an empty run page (as term_ignoring_server does).
//! It logs `server_ready` 1.5 s after it starts, so the trial's first polls see a server that is still starting.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::FromRawFd;
use std::path::Path;
use std::thread;
use std::time::Duration;

use charliebot_core::config::{CONFIG_D_DIR_NAME, CRON_D_DIR_NAME};
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::paging;
use serde_json::json;

const CRON_TASKS_REQUEST: &[u8] = b"GET /api/cron/tasks ";

fn main() {
  let home = std::env::var(CHARLIEBOT_HOME_ENV).expect("the trial's home");
  // SAFETY: stdin is the listener that the release helper handed to this process; nothing else owns that descriptor.
  let listener = unsafe { TcpListener::from_raw_fd(0) };
  thread::sleep(Duration::from_millis(1500));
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

/// The trial home's cron tasks as the started server lists them: one disabled entry per task file.
fn cron_tasks(home: &Path) -> String {
  let mut tasks = Vec::new();
  for entry in fs::read_dir(home.join(CONFIG_D_DIR_NAME).join(CRON_D_DIR_NAME))
    .expect("the cron task directory")
  {
    let path = entry.expect("a cron task entry").path();
    let name = path.file_stem().expect("a task name").to_string_lossy().into_owned();
    tasks.push(json!({"name": name, "enabled": false}));
  }
  serde_json::to_string(&tasks).expect("the task list")
}
