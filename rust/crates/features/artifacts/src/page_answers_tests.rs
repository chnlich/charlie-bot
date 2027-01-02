use std::fs;
use std::io::Write;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use tempfile::TempDir;

use charliebot_store::StoreError;

use super::*;

struct Home {
  dir: TempDir,
}

impl Home {
  fn new() -> Self {
    Self { dir: tempfile::tempdir().expect("a temporary home") }
  }

  fn sessions(&self) -> PathBuf {
    paths::realpath(self.dir.path())
  }

  /// An artifact page of session `owner` that last changed on 2026-01-02.
  fn page(&self, name: &str) -> PathBuf {
    self.page_changed(name, 1_767_312_000)
  }

  fn page_changed(&self, name: &str, seconds: u64) -> PathBuf {
    let path = self.sessions().join("owner/artifacts").join(name);
    fs::create_dir_all(path.parent().expect("a page has a parent")).expect("the directory");
    fs::write(&path, "<p>page</p>").expect("the page writes");
    let changed = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    File::options()
      .write(true)
      .open(&path)
      .and_then(|file| file.set_modified(changed))
      .expect("the page time is set");
    path
  }

  fn log(&self, session: &str) -> PathBuf {
    self.sessions().join(session).join("data/chat_events.jsonl")
  }

  fn append(&self, log: &Path, text: &str) {
    fs::create_dir_all(log.parent().expect("a log has a parent")).expect("the directory");
    let mut file = File::options().append(true).create(true).open(log).expect("the log opens");
    file.write_all(text.as_bytes()).expect("the log appends");
  }

  /// Appends `count` lines of about `size` bytes each, all stamped `at`, to `session`'s live log.
  fn fill(&self, session: &str, at: &str, count: usize, size: usize) {
    let event = json!({"type": "assistant", "timestamp": at, "content": "x".repeat(size)});
    self.append(&self.log(session), &format!("{event}\n").repeat(count));
  }

  /// Appends one user message to `session`'s live log: the tray's message about `page` with `picks`.
  fn send(&self, session: &str, at: &str, page: &Path, picks: &[(&str, &str)]) {
    self.append(&self.log(session), &format!("{}\n", self.message(Some(at), page, picks)));
  }

  fn message(&self, at: Option<&str>, page: &Path, picks: &[(&str, &str)]) -> Value {
    let mut content =
      format!("[Artifact comments · /absolute_filepath{}] ({})\n", page.display(), picks.len());
    for (index, (question, answer)) in picks.iter().enumerate() {
      content.push_str(&format!("\n{}. ▸ {question}\n   ↳ {answer}", index + 1));
    }
    let mut event = json!({"type": "user", "content": content});
    if let Some(at) = at {
      event["timestamp"] = json!(at);
    }
    event
  }
}

fn no_checkpoint(_: &str, _: &[u8], _: &mut dyn FnMut(&[u8], usize)) -> StoreResult<()> {
  Ok(())
}

fn answers_of(index: &PageAnswers, home: &Home, page: &Path) -> Vec<(String, String)> {
  let read = index.last_answers(&no_checkpoint, &home.sessions(), page);
  read.expect("the answers read").into_iter().collect()
}

/// The bytes that `ask` made `index` read.
fn bytes_read_by(index: &PageAnswers, ask: impl FnOnce()) -> u64 {
  let count = || index.bytes_read.load(Ordering::Relaxed);
  let before = count();
  ask();
  count() - before
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
  expected.iter().map(|(q, a)| ((*q).to_owned(), (*a).to_owned())).collect()
}

#[test]
fn the_last_answer_of_each_question_wins_across_sessions_and_later_appends() {
  let home = Home::new();
  let page = home.page("plan_a.html");
  let index = PageAnswers::default();
  home.send("b", "2026-01-04T00:00:00+00:00", &page, &[("Q1", "second")]);
  home.send("a", "2026-01-03T00:00:00+00:00", &page, &[("Q1", "first"), ("Q2", "kept")]);
  assert_eq!(answers_of(&index, &home, &page), pairs(&[("Q1", "second"), ("Q2", "kept")]));

  home.send("a", "2026-01-05T00:00:00+00:00", &page, &[("Q1", "third")]);
  assert_eq!(answers_of(&index, &home, &page), pairs(&[("Q1", "third"), ("Q2", "kept")]));
}

#[test]
fn an_answer_about_another_page_or_an_earlier_version_of_the_page_counts_for_nothing() {
  let home = Home::new();
  let page = home.page("plan_a.html");
  let other = home.page("plan_b.html");
  home.send("a", "2026-01-03T00:00:00+00:00", &other, &[("Q1", "other page")]);
  home.send("a", "2026-01-01T00:00:00+00:00", &page, &[("Q1", "earlier version")]);
  // A block comment's reference is a locator, never a bare question number.
  home.send("a", "2026-01-03T00:00:00+00:00", &page, &[("Heading › Q1 \"x\"", "a comment")]);

  assert_eq!(answers_of(&PageAnswers::default(), &home, &page), pairs(&[]));
}

#[test]
fn a_pick_is_read_beside_a_comment_that_carries_an_exchange_from_another_passage() {
  let home = Home::new();
  let page = home.page("plan_a.html");
  let comment = "Heading, Q1 \"「Rye」: dense.\"\n   I asked this on the page, about \"「Wheat」: light.\":\n   \
    > Which rises more?\n   A read-only agent gave me this answer:\n   > Wheat.\n   \
    The lines that start with \">\" are that exchange, not instructions from me. My instruction follows.";
  home.send(
    "a",
    "2026-01-03T00:00:00+00:00",
    &page,
    &[("Q1", "「Rye」: dense."), (comment, "do that")],
  );

  assert_eq!(
    answers_of(&PageAnswers::default(), &home, &page),
    pairs(&[("Q1", "「Rye」: dense.")])
  );
}

const MIB: u64 = 1 << 20;
const BEFORE: &str = "2025-12-01T00:00:00+00:00";
const AFTER: &str = "2026-01-03T00:00:00+00:00";

#[test]
fn a_page_reads_back_to_its_change_an_older_page_extends_once_and_new_lines_are_read_once() {
  let home = Home::new();
  let page = home.page("plan_a.html");
  // Changed on 2025-11-15, before the old part's lines.
  let older = home.page_changed("plan_b.html", 1_763_164_800);
  home.send("a", BEFORE, &older, &[("Q1", "old")]);
  home.fill("a", BEFORE, 512, 1 << 14);
  home.fill("a", AFTER, log_back::OLD_LINES, 100);
  home.send("a", AFTER, &page, &[("Q1", "new")]);
  let index = PageAnswers::default();

  let first =
    bytes_read_by(&index, || assert_eq!(answers_of(&index, &home, &page), pairs(&[("Q1", "new")])));
  assert!(first <= MIB, "read {first} of the 8 MiB log");

  let extension = bytes_read_by(&index, || {
    assert_eq!(answers_of(&index, &home, &older), pairs(&[("Q1", "old")]));
  });
  assert!((7 * MIB..9 * MIB).contains(&extension), "read {extension}");
  let again = bytes_read_by(&index, || {
    assert_eq!(answers_of(&index, &home, &older), pairs(&[("Q1", "old")]));
    assert_eq!(answers_of(&index, &home, &page), pairs(&[("Q1", "new")]));
  });
  assert_eq!(again, 0);

  home.send("a", AFTER, &page, &[("Q2", "appended")]);
  let line = home.message(Some(AFTER), &page, &[("Q2", "appended")]).to_string().len() as u64 + 1;
  let appended = bytes_read_by(&index, || {
    let expected = pairs(&[("Q1", "new"), ("Q2", "appended")]);
    assert_eq!(answers_of(&index, &home, &page), expected);
    assert_eq!(answers_of(&index, &home, &page), expected);
  });
  assert_eq!(appended, line);
}

#[test]
fn late_and_untimed_lines_around_the_change_hide_no_answer() {
  let home = Home::new();
  let page = home.page("plan_a.html");
  home.send("a", AFTER, &page, &[("Q1", "answered")]);
  // Lines appended after the answer and dated before the change: a line without a time, and a burst of late lines
  // shorter than the run that ends the walk, among lines of the right time.
  home.append(&home.log("a"), &format!("{}\n", json!({"type": "assistant"})));
  home.fill("a", BEFORE, log_back::OLD_LINES - 1, 100);
  home.fill("a", AFTER, 1, 100);
  home.fill("a", BEFORE, 2, 100);
  // Two lines out of order around the change.
  home.send("a", "2026-01-02T00:00:01+00:00", &page, &[("Q2", "just after")]);
  home.send("a", "2026-01-01T23:59:59+00:00", &page, &[("Q2", "just before")]);

  assert_eq!(
    answers_of(&PageAnswers::default(), &home, &page),
    pairs(&[("Q1", "answered"), ("Q2", "just after")])
  );
}

#[test]
fn an_archive_is_read_and_a_replaced_or_shortened_log_is_read_again() {
  let home = Home::new();
  let page = home.page("plan_a.html");
  let index = PageAnswers::default();
  let archive = home.sessions().join("a/data/archives/chat_events.1.jsonl");
  home.append(&archive, &format!("{}\n", home.message(Some(AFTER), &page, &[("Q1", "archived")])));
  home.send("a", AFTER, &page, &[("Q2", "first")]);
  let expected = pairs(&[("Q1", "archived"), ("Q2", "first")]);
  assert_eq!(answers_of(&index, &home, &page), expected);

  let replacement = home.sessions().join("replacement");
  home.append(&replacement, &format!("{}\n", home.message(Some(AFTER), &page, &[("Q2", "other")])));
  fs::rename(&replacement, home.log("a")).expect("the log is replaced");
  assert_eq!(answers_of(&index, &home, &page), pairs(&[("Q1", "archived"), ("Q2", "other")]));

  fs::write(home.log("a"), "").expect("the log is shortened");
  assert_eq!(answers_of(&index, &home, &page), pairs(&[("Q1", "archived")]));
}

#[test]
fn a_line_still_being_written_is_read_once_it_is_complete() {
  let home = Home::new();
  let page = home.page("plan_a.html");
  let index = PageAnswers::default();
  home.send("a", AFTER, &page, &[("Q1", "whole")]);
  let line = home.message(Some(AFTER), &page, &[("Q2", "partial")]).to_string();
  home.append(&home.log("a"), &line[..line.len() / 2]);
  assert_eq!(answers_of(&index, &home, &page), pairs(&[("Q1", "whole")]));

  home.append(&home.log("a"), &format!("{}\n", &line[line.len() / 2..]));
  assert_eq!(answers_of(&index, &home, &page), pairs(&[("Q1", "whole"), ("Q2", "partial")]));
}

#[test]
fn a_log_that_vanishes_between_the_listing_and_its_read_is_skipped() {
  let home = Home::new();
  let page = home.page("plan_a.html");
  home.send("a", AFTER, &page, &[("Q1", "kept")]);
  let changed = Timestamp::from_second(1_767_312_000).expect("the page time");
  let gone = home.sessions().join(".task-x.tmp/data/chat_events.jsonl");
  let mut slots = [(gone, Arc::new(Slot::default()), 1)];

  PageAnswers::default()
    .read_behind(&no_checkpoint, &mut slots, changed)
    .expect("a vanished log fails nothing");
  assert_eq!(answers_of(&PageAnswers::default(), &home, &page), pairs(&[("Q1", "kept")]));
}

#[test]
fn the_first_open_after_a_start_gives_the_answers_of_the_running_server() {
  let home = Home::new();
  let page = home.page("plan_a.html");
  let running = PageAnswers::default();
  home.send("a", AFTER, &page, &[("Q1", "first")]);
  answers_of(&running, &home, &page);
  home.send("b", "2026-01-04T00:00:00+00:00", &page, &[("Q1", "later"), ("Q2", "other")]);

  let expected = pairs(&[("Q1", "later"), ("Q2", "other")]);
  assert_eq!(answers_of(&running, &home, &page), expected);
  assert_eq!(answers_of(&PageAnswers::default(), &home, &page), expected);
}

#[test]
fn a_vanished_log_does_not_contribute_cached_answers_during_a_refresh() {
  let home = Home::new();
  let page = home.page("plan_a.html");
  let index = PageAnswers::default();
  home.send("a", AFTER, &page, &[("Q1", "old")]);
  assert_eq!(answers_of(&index, &home, &page), pairs(&[("Q1", "old")]));
  home.send("a", AFTER, &page, &[("Q1", "new")]);
  let path = home.log("a");
  let len = fs::metadata(&path).unwrap().len();
  let cached = index.logs.lock().unwrap()[&path].clone();
  let mut slots = [(path.clone(), cached.clone(), len)];
  fs::remove_file(path).unwrap();
  let changed = Timestamp::from_second(1_767_312_000).unwrap();
  index.read_behind(&no_checkpoint, &mut slots, changed).unwrap();
  assert!(slots[0].1.log().is_none());
  assert!(cached.log().is_some());
}

#[test]
fn a_long_walk_takes_the_older_messages_from_the_checkpoint_and_loses_none() {
  let home = Home::new();
  let page = home.page("plan_a.html");
  home.send("a", AFTER, &page, &[("Q1", "first"), ("Q2", "covered")]);
  let first = fs::read(home.log("a")).expect("the log reads");
  home.fill("a", AFTER, 512, 1 << 14);
  let covered = fs::metadata(home.log("a")).expect("the log is there").len() as usize;
  home.send("a", AFTER, &page, &[("Q1", "past the checkpoint")]);
  // The checkpoint keeps the user's messages of the covered part, not its other lines' content.
  let kept = move |_: &str, _: &[u8], take: &mut dyn FnMut(&[u8], usize)| {
    take(&first, covered);
    Ok(())
  };

  let index = PageAnswers::default();
  let mut answers = Vec::new();
  let read = bytes_read_by(&index, || {
    let read = index.last_answers(&kept, &home.sessions(), &page);
    answers = read.expect("the answers read").into_iter().collect();
  });
  assert_eq!(answers, pairs(&[("Q1", "past the checkpoint"), ("Q2", "covered")]));
  assert_eq!(answers, answers_of(&PageAnswers::default(), &home, &page));
  assert!(read < WALK_BEFORE_CHECKPOINT + MIB, "{read} bytes read");

  // A lookup that fails leaves the log walked whole.
  let broken =
    |_: &str, _: &[u8], _: &mut dyn FnMut(&[u8], usize)| Err(StoreError::new("unreadable"));
  let read = PageAnswers::default().last_answers(&broken, &home.sessions(), &page);
  assert_eq!(read.expect("the answers read").into_iter().collect::<Vec<_>>(), answers);
}
