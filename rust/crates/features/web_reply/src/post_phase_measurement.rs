//! Measures the phase times of a web reply post on a synthetic home whose manager chat log holds about 773 MB. Each
//! test is ignored by default; a build host runs them one at a time with
//! `--ignored --nocapture --test-threads=1`, and each `PHASE` line is one post's phase times. The log is generated
//! from uniform text events, so the times show what the log's size costs, not what its content costs.
//!
//! The `loaded` tests run four busy threads per core during the measured posts; the `idle` tests run none.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::timeouts::WEB_REPLY_SERVER_LIMIT;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::{Layer, Registry};

use crate::reply_post::post_web_reply_with_identity;
use crate::reply_probe::ReplyRead;
use crate::reply_verb::test_calls::InProcess;
use crate::reply_verb::{Outcome, run};
use crate::route_paths::REPLY_PATH;
use crate::test_support::Home;

/// The events of the generated log. With the text below, each event is about 6.4 KB and the file about 773 MB.
const LOG_EVENTS: usize = 120_700;
const EVENT_TEXT: &str = "The reply covers the migration plan and its open checks, with the next step named. ";
const EVENT_TEXT_REPEATS: usize = 75;
const PHASE_MESSAGE: &str = "web_reply_post_phases";

static PHASE_LINES: LazyLock<Mutex<Vec<String>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static SUBSCRIBER: Once = Once::new();

/// Keeps the phase lines of every post that logs one, in the order they are written.
struct PhaseLines;

struct Fields(String);

impl Visit for Fields {
  fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
    write!(self.0, " {}={:?}", field.name(), value).expect("writing to a string does not fail");
  }
}

impl<S: Subscriber> Layer<S> for PhaseLines {
  fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
    let mut fields = Fields(String::new());
    event.record(&mut fields);
    if fields.0.contains(PHASE_MESSAGE) {
      PHASE_LINES.lock().expect("the phase lines are not poisoned").push(fields.0);
    }
  }
}

fn capture_phase_lines() {
  SUBSCRIBER.call_once(|| {
    tracing::subscriber::set_global_default(Registry::default().with(PhaseLines))
      .expect("no other global subscriber is set in this test binary");
  });
}

fn phase_line_count() -> usize {
  PHASE_LINES.lock().expect("the phase lines are not poisoned").len()
}

/// Prints the phase lines captured since the last print, and clears them, so each test prints only its own posts.
fn print_phase_lines() {
  let lines = std::mem::take(&mut *PHASE_LINES.lock().expect("the phase lines are not poisoned"));
  for line in lines {
    println!("PHASE{line}");
  }
}

/// Writes the generated chat log to `path` and returns its size in bytes.
fn write_chat_log(path: &Path) -> u64 {
  fs::create_dir_all(path.parent().expect("the chat log has a directory")).expect("the session directory exists");
  let text = EVENT_TEXT.repeat(EVENT_TEXT_REPEATS);
  let mut out = BufWriter::new(File::create(path).expect("the chat log file is created"));
  for index in 0..LOG_EVENTS {
    let kind = if index % 50 == 0 { "user" } else { "agent_message" };
    let event = json!({
      "id": format!("evt-{index:08}"),
      "type": kind,
      "content": text,
      "timestamp": "2026-12-15T10:00:00Z",
      "event_index": index,
    });
    serde_json::to_writer(&mut out, &event).expect("the event serializes");
    out.write_all(b"\n").expect("the chat log line writes");
  }
  out.flush().expect("the chat log flushes");
  fs::metadata(path).expect("the chat log exists").len()
}

/// Busy threads that hold the host near four times its core count until dropped.
struct Burners {
  stop: Arc<AtomicBool>,
  threads: Vec<JoinHandle<()>>,
}

impl Burners {
  fn start() -> Self {
    let stop = Arc::new(AtomicBool::new(false));
    let count = 4 * thread::available_parallelism().expect("the core count reads").get();
    let threads = (0..count)
      .map(|_| {
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
          let mut x = 1u64;
          while !stop.load(Ordering::Relaxed) {
            x = std::hint::black_box(x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1));
          }
        })
      })
      .collect();
    Self { stop, threads }
  }
}

impl Drop for Burners {
  fn drop(&mut self) {
    self.stop.store(true, Ordering::Relaxed);
    for thread in self.threads.drain(..) {
      thread.join().expect("a burner thread ends");
    }
  }
}

fn elapsed_ms(since: Instant) -> f64 {
  since.elapsed().as_secs_f64() * 1000.0
}

/// A cold post, then a warm post on the same home: the first builds the manager's aggregator, the second finds it.
async fn cold_then_warm(load: bool) {
  capture_phase_lines();
  let home = Home::new();
  let sid = home.manager("phase-measure", None).await;
  let bytes = write_chat_log(&home.features.store.chat_events_path(&sid));
  println!("LOG bytes={bytes} events={LOG_EVENTS} load={load}");
  let _burners = load.then(Burners::start);
  for (label, text) in [("cold", "the answer"), ("warm", "the second answer")] {
    let started = Instant::now();
    post_web_reply_with_identity(&home.features, &sid, text, None, None, None).await.expect("the reply posts");
    println!("RESULT {label} wall_ms={:.1}", elapsed_ms(started));
  }
  print_phase_lines();
}

/// Sends one reply request over a loopback socket. With `cut_after`, the client writes the request, waits, and closes
/// the socket without reading the answer; otherwise it reads the whole answer.
async fn post_over_socket(addr: SocketAddr, body: &str, cut_after: Option<Duration>) -> String {
  let mut stream = TcpStream::connect(addr).await.expect("the loopback connects");
  let request = format!(
    "POST {REPLY_PATH} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
    body.len()
  );
  stream.write_all(request.as_bytes()).await.expect("the request writes");
  match cut_after {
    Some(after) => {
      tokio::time::sleep(after).await;
      drop(stream);
      String::new()
    }
    None => {
      let mut answer = String::new();
      stream.read_to_string(&mut answer).await.expect("the answer reads");
      answer
    }
  }
}

/// A client that disconnects during a cold post, then submits the same text again. The phase lines show whether the
/// second submission's aggregator build starts from zero. The cut comes `cut_after_ms` after the first byte: 1.5 s on
/// an idle host, which is inside the cold aggregator build (the build starts after the round records, about 0.5 s);
/// 15 s under load, which is inside the build there (the round records take about 7 s).
async fn disconnect_then_retry(load: bool, cut_after_ms: u64) {
  capture_phase_lines();
  let home = Home::new();
  let sid = home.manager("phase-measure", None).await;
  let bytes = write_chat_log(&home.features.store.chat_events_path(&sid));
  println!("LOG bytes={bytes} events={LOG_EVENTS} load={load} cut_after_ms={cut_after_ms}");
  let _burners = load.then(Burners::start);
  let cut_after = Duration::from_millis(cut_after_ms);
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("the loopback port binds");
  let addr = listener.local_addr().expect("the loopback address reads");
  let router = crate::entry::routes(&home.features);
  tokio::spawn(async move { axum::serve(listener, router).await.expect("the server runs") });
  let body = json!({"session_id": sid, "text": "the answer"}).to_string();

  let started = Instant::now();
  post_over_socket(addr, &body, Some(cut_after)).await;
  println!("RESULT cut wall_ms={:.1}", elapsed_ms(started));

  let started = Instant::now();
  let answer = post_over_socket(addr, &body, None).await;
  let status = answer.lines().next().unwrap_or("no status line");
  println!("RESULT retry wall_ms={:.1} status={status:?}", elapsed_ms(started));

  // The first submission's line appears when its future ends, which can come after the retry has answered.
  let waited = Instant::now();
  while phase_line_count() < 2 && elapsed_ms(waited) < 600_000.0 {
    tokio::time::sleep(Duration::from_millis(500)).await;
  }
  print_phase_lines();
}

/// Two submissions whose read gives no verdict, then the third, through the verb and the server's routes on the
/// generated log. Each submission's wall time is printed. The third submission must post on its first call within the
/// server limit.
async fn third_submission_after_two_unanswered_reads(load: bool) {
  capture_phase_lines();
  let home = Home::new();
  let sid = home.manager("phase-measure", None).await;
  let bytes = write_chat_log(&home.features.store.chat_events_path(&sid));
  println!("LOG bytes={bytes} events={LOG_EVENTS} load={load}");
  let _burners = load.then(Burners::start);
  let calls = InProcess { home: &home, fail_on: None };
  let mut read = |_: &Value| -> Result<ReplyRead, CliExit> {
    Ok(ReplyRead::NoVerdict("did not answer in time: measured".to_string()))
  };
  for submission in 1..=3 {
    let started = Instant::now();
    let outcome = run(&calls, &mut read, &sid, "the answer", None);
    let state = match &outcome {
      Ok(Outcome::Posted(_)) => "posted".to_string(),
      Ok(Outcome::Held(findings)) => format!("held {findings:?}"),
      Err(error) => format!("exit {} {}", error.code, error.body),
    };
    println!("RESULT submission={submission} wall_ms={:.1} {state}", elapsed_ms(started));
    if submission < 3 {
      assert!(outcome.is_err(), "submission {submission} counts a round and exits with an error");
    } else {
      assert!(matches!(outcome, Ok(Outcome::Posted(_))), "the third submission posts: {state}");
      assert!(started.elapsed() < WEB_REPLY_SERVER_LIMIT, "the third submission posts within the server limit");
    }
  }
  print_phase_lines();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement: run on a build host with --ignored --nocapture"]
async fn cold_then_warm_post_idle() {
  cold_then_warm(false).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement: run on a build host with --ignored --nocapture"]
async fn cold_then_warm_post_loaded() {
  cold_then_warm(true).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement: run on a build host with --ignored --nocapture"]
async fn disconnect_then_retry_idle() {
  disconnect_then_retry(false, 100).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement: run on a build host with --ignored --nocapture"]
async fn disconnect_then_retry_loaded() {
  disconnect_then_retry(true, 300).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement: run on a build host with --ignored --nocapture"]
async fn third_submission_idle() {
  third_submission_after_two_unanswered_reads(false).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement: run on a build host with --ignored --nocapture"]
async fn third_submission_loaded() {
  third_submission_after_two_unanswered_reads(true).await;
}
