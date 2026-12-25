use std::fs;
use std::io::Write;
use std::time::{Duration, SystemTime};

use serde_json::json;

use super::*;

struct Home {
  dir: tempfile::TempDir,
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
    let path = self.sessions().join("owner/artifacts").join(name);
    fs::create_dir_all(path.parent().expect("a page has a parent")).expect("the directory");
    fs::write(&path, "<p>page</p>").expect("the page writes");
    let changed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_312_000);
    File::options()
      .write(true)
      .open(&path)
      .and_then(|file| file.set_modified(changed))
      .expect("the page time is set");
    path
  }

  /// Appends one user message to `session`'s live log: the tray's message about `page` with `picks`.
  fn send(&self, session: &str, at: &str, page: &Path, picks: &[(&str, &str)]) {
    let mut content =
      format!("[Artifact comments · /absolute_filepath{}] ({})\n", page.display(), picks.len());
    for (index, (question, answer)) in picks.iter().enumerate() {
      content.push_str(&format!("\n{}. ▸ {question}\n   ↳ {answer}", index + 1));
    }
    let log = self.sessions().join(session).join("data/chat_events.jsonl");
    fs::create_dir_all(log.parent().expect("a log has a parent")).expect("the directory");
    let event = json!({"type": "user", "timestamp": at, "content": content});
    let mut file = File::options().append(true).create(true).open(log).expect("the log opens");
    writeln!(file, "{event}").expect("the log appends");
  }
}

fn answers_of(index: &PageAnswers, home: &Home, page: &Path) -> Vec<(String, String)> {
  index.last_answers(&home.sessions(), page).expect("the answers read").into_iter().collect()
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
