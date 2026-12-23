use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use charliebot_compat::file_urls::mount_url;
use serde_json::json;
use tempfile::TempDir;

use super::*;

/// 2026-11-10 12:00 UTC, the same day in every zone.
const DAY: u64 = 1_794_312_000;

struct Home(TempDir);

impl Home {
  fn new() -> Self {
    Self(tempfile::tempdir().expect("a temporary directory is available"))
  }

  fn session_dir(&self, session: &str) -> PathBuf {
    let dir = self.0.path().join(session);
    fs::create_dir_all(dir.join("data")).expect("the session is created");
    fs::create_dir_all(dir.join("artifacts")).expect("the artifacts directory is created");
    fs::write(dir.join("metadata.json"), json!({"name": format!("name of {session}")}).to_string())
      .expect("the metadata is written");
    dir
  }

  /// A page modified `seconds` after `DAY`.
  fn page(&self, session: &str, file: &str, body: &str, seconds: u64) {
    let path = self.session_dir(session).join("artifacts").join(file);
    fs::write(
      &path,
      format!("<html><head><title>template</title></head><body>{body}</body></html>"),
    )
    .expect("the page is written");
    let modified: SystemTime = UNIX_EPOCH + Duration::from_secs(DAY + seconds);
    File::options()
      .write(true)
      .open(&path)
      .and_then(|open| open.set_modified(modified))
      .expect("the time is set");
  }

  /// Appends one event of `kind` to `log_session`'s log that links `file` of `owner`.
  fn link(&self, log_session: &str, kind: &str, owner: &str, file: &str) {
    let url = mount_url(&self.0.path().join(owner).join("artifacts").join(file));
    let text = format!("[page](https://host.example{url}#top)，已交付");
    let event = match kind {
      "web_status" => json!({"type": kind, "web_status": {"waiting": [{"link": text}]}}),
      _ => json!({"type": kind, "content": text}),
    };
    let log = self.session_dir(log_session).join("data").join("chat_events.jsonl");
    let mut log = File::options().create(true).append(true).open(log).expect("the log opens");
    writeln!(log, "{event}").expect("the event is appended");
  }

  fn deliver(&self, session: &str, file: &str) {
    self.link(session, "web_reply", session, file);
  }

  fn titles(&self, search: &PageSearch, query: &str) -> Vec<String> {
    let rows = search.run(self.0.path(), query).expect("the search runs");
    rows.into_iter().map(|row| row.title).collect()
  }
}

#[test]
fn only_a_page_its_own_session_linked_is_listed() {
  let home = Home::new();
  let search = PageSearch::default();
  home.page("one", "a.html", "<h1>Replied</h1>", 3);
  home.page("one", "b.html", "<h1>Status</h1>", 2);
  home.page("one", "c.html", "<h1>Disk only</h1>", 1);
  home.page("two", "d.html", "<h1>Linked elsewhere</h1>", 0);
  home.deliver("one", "a.html");
  home.link("one", "web_status", "one", "b.html");
  home.link("one", "web_reply", "two", "d.html");
  home.link("one", "assistant", "one", "c.html");
  assert_eq!(home.titles(&search, ""), ["Replied", "Status"]);

  // The memo reads what the log gained, and the archived log counts too.
  home.deliver("one", "c.html");
  let data = home.session_dir("two").join("data");
  home.deliver("two", "d.html");
  fs::create_dir_all(data.join("archives")).expect("the archive directory is created");
  fs::rename(data.join("chat_events.jsonl"), data.join("archives/chat_events.0001.jsonl"))
    .expect("the log is archived");
  assert_eq!(home.titles(&search, ""), ["Replied", "Status", "Disk only", "Linked elsewhere"]);
}

#[test]
fn a_delivered_newer_version_marks_the_old_one_and_a_language_variant_does_not() {
  let home = Home::new();
  home.page("one", "report_v1.html", "<h1>First</h1>", 2);
  home.page("one", "report_v2.html", "<h1>Second</h1>", 1);
  home.page("one", "report_zh_v3.html", "<h1>Variant</h1>", 0);
  home.deliver("one", "report_v1.html");
  home.deliver("one", "report_zh_v3.html");
  let older = |search: &PageSearch| -> Vec<(String, bool)> {
    let rows = search.run(home.0.path(), "").expect("the search runs");
    rows.into_iter().map(|row| (row.title, row.older)).collect()
  };
  let search = PageSearch::default();
  assert_eq!(older(&search), [("First".into(), false), ("Variant".into(), false)]);
  home.deliver("one", "report_v2.html");
  assert_eq!(
    older(&search),
    [("Second".into(), false), ("Variant".into(), false), ("First".into(), true)]
  );
}

#[test]
fn rows_order_by_version_then_where_the_terms_match_then_newest() {
  let home = Home::new();
  home.page("kernel", "x.html", "<h1>Nothing here</h1>", 9);
  home.page("s", "kernel.html", "<h1>Other</h1>", 8);
  home.page("s", "old_v1.html", "<h1>Kernel old</h1>", 7);
  home.page("s", "old_v2.html", "<h1>Kernel redone</h1>", 1);
  home.page("s", "y.html", "<h1>Kernel newest</h1>", 6);
  for file in ["kernel.html", "old_v1.html", "old_v2.html", "y.html"] {
    home.deliver("s", file);
  }
  home.deliver("kernel", "x.html");
  let search = PageSearch::default();
  assert_eq!(
    home.titles(&search, "KERNEL"),
    ["Kernel newest", "Kernel redone", "Other", "Nothing here", "Kernel old"]
  );
  assert_eq!(home.titles(&search, "kernel 2026-11-10 newest"), ["Kernel newest"]);
  assert_eq!(home.titles(&search, "kernel absent"), Vec::<String>::new());
}

#[test]
fn a_full_answer_holds_thirty_delivered_pages() {
  let home = Home::new();
  for index in 0..40 {
    let file = format!("p{index}.html");
    home.page("s", &file, "<h1>Page</h1>", index);
    if index % 8 != 0 {
      home.deliver("s", &file);
    }
  }
  assert_eq!(home.titles(&PageSearch::default(), "page").len(), ROW_LIMIT);
}

#[test]
fn a_title_is_the_heading_without_its_badge_or_the_file_name() {
  let title = |body: &str| heading(body.as_bytes(), Path::new("/a/plain.html"));
  assert_eq!(
    title(
      "<body><h1 class=\"t\">A &amp; B\n  &lt;fast&gt; <span class=\"status\">EXPLAIN</span></h1>"
    ),
    "A & B <fast>"
  );
  assert_eq!(title("<style>/* <h1>no</h1> */</style><body><p>none</p>"), "plain.html");
}
