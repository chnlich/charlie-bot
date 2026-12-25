//! The third submission of a reply posts within the server limit on a chat log of about 773 MB. The ordinary tests use
//! small logs, where a cold aggregator build is too quick to show a post that waits for one. Each test writes the large
//! log, makes two submissions that get no verdict, and times the third. The third starts on a session without cached
//! events or an aggregator, and must return before an aggregator is built: the build alone ends inside the limit, so the
//! time alone would not show a post that waits for it. Both tests are `integration` tests.
//!
//! The `loaded` test runs four busy threads per core during the submissions; the `idle` test runs none.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::timeouts::WEB_REPLY_SERVER_LIMIT;
use serde_json::{Value, json};

use crate::reply_probe::ReplyRead;
use crate::reply_verb::test_calls::InProcess;
use crate::reply_verb::{Outcome, run};
use crate::test_support::Home;

/// The events of the generated log. With the text below, each event is about 6.4 KB and the file about 773 MB.
const LOG_EVENTS: usize = 120_700;
const EVENT_TEXT: &str =
  "The reply covers the migration plan and its open checks, with the next step named. ";
const EVENT_TEXT_REPEATS: usize = 75;

/// Writes the generated chat log to `path`. Its last event ends the turn, as a session's history does, so the unread
/// check reads an empty current turn and not the whole log as one turn.
fn write_chat_log(path: &Path) {
  fs::create_dir_all(path.parent().expect("the chat log has a directory"))
    .expect("the session directory exists");
  // Every line carries the same text, so it is serialized once.
  let text = json!(EVENT_TEXT.repeat(EVENT_TEXT_REPEATS)).to_string();
  let mut out = BufWriter::new(File::create(path).expect("the chat log file is created"));
  for index in 0..LOG_EVENTS {
    let kind = if index == LOG_EVENTS - 1 {
      "master_done"
    } else if index % 50 == 0 {
      "user"
    } else {
      "agent_message"
    };
    writeln!(
      out,
      r#"{{"id":"evt-{index:08}","type":"{kind}","content":{text},"timestamp":"2026-12-15T10:00:00Z","event_index":{index}}}"#
    )
    .expect("the chat log line writes");
  }
  out.flush().expect("the chat log flushes");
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

/// Two submissions whose read gives no verdict, then the third, through the verb on the large log. The third submission
/// must post on its first call within the server limit.
async fn third_submission_after_two_unanswered_reads(load: bool) {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  write_chat_log(&home.features.store.chat_events_path(&sid));
  let _burners = load.then(Burners::start);
  let calls = InProcess { home: &home, fail_on: None };
  let mut read = |_: &Value| -> Result<ReplyRead, CliExit> {
    Ok(ReplyRead::NoVerdict("did not answer in time: large log".to_string()))
  };
  for submission in 1..=3 {
    if submission == 3 {
      // The prime first ends any build that the earlier submissions started, so none publishes after the drop.
      let store = &home.features.store;
      store.prime_aggregator(&sid).await.expect("the aggregator builds");
      store.drop_session_runtime_state(&sid);
    }
    let started = Instant::now();
    let outcome = run(&calls, &mut read, &mut |_| false, &sid, "the answer", None);
    if submission < 3 {
      assert!(outcome.is_err(), "submission {submission} counts a round and exits with an error");
    } else {
      assert!(matches!(outcome, Ok(Outcome::Posted(_))), "the third submission posts");
      assert!(
        started.elapsed() < WEB_REPLY_SERVER_LIMIT,
        "the third submission posts within the server limit"
      );
      assert!(
        home.features.store.live_aggregator_epoch(&sid).is_none(),
        "the third submission waits for no cold aggregator build"
      );
    }
  }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn third_submission_after_two_unanswered_reads_idle() {
  third_submission_after_two_unanswered_reads(false).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn third_submission_after_two_unanswered_reads_loaded() {
  third_submission_after_two_unanswered_reads(true).await;
}
