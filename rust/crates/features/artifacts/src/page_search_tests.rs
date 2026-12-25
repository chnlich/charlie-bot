use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use charliebot_compat::file_urls::mount_url;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::test_support::features;

/// 2026-11-10 12:00 UTC, the same day in every zone.
const DAY: u64 = 1_794_312_000;

struct Home {
  _home: TempDir,
  features: Arc<FeatureContext>,
}

impl Home {
  fn new() -> Self {
    let (_home, features) = features();
    Self { _home, features }
  }

  fn session_dir(&self, session: &str) -> PathBuf {
    let dir = self.bare_session_dir(session);
    fs::create_dir_all(dir.join("artifacts")).expect("the artifacts directory is created");
    dir
  }

  /// A session directory with its metadata but no `artifacts` directory.
  fn bare_session_dir(&self, session: &str) -> PathBuf {
    let dir = self.features.store.session_dir(session);
    fs::create_dir_all(dir.join("data")).expect("the session is created");
    let meta = SessionMetadata::new(session, format!("name of {session}"), TaskProfile::Manager);
    let slots = self.features.hooks.metadata_slots();
    fs::write(self.features.store.metadata_path(session), meta.to_json_string(&slots, true))
      .expect("the metadata is written");
    dir
  }

  /// A page modified `seconds` after `DAY`.
  fn page(&self, session: &str, file: &str, body: &str, seconds: u64) {
    let path = self.session_dir(session).join("artifacts").join(file);
    fs::create_dir_all(path.parent().expect("a page has a directory"))
      .expect("the page's directory is created");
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
    let url = mount_url(&self.features.store.session_dir(owner).join("artifacts").join(file));
    let text = format!("[page](https://host.example{url}#top)，已交付");
    let mut event = match kind {
      "web_status" => json!({"type": kind, "web_status": {"waiting": [{"link": text}]}}),
      _ => json!({"type": kind, "content": text}),
    };
    event["timestamp"] = json!("2026-11-10T12:00:00+00:00");
    let log = self.session_dir(log_session).join("data").join("chat_events.jsonl");
    let mut log = File::options().create(true).append(true).open(log).expect("the log opens");
    writeln!(log, "{event}").expect("the event is appended");
  }

  /// [`Home::link`] through the store's append path, as a running server writes it.
  async fn deliver_appended(&self, session: &str, kind: &str, owner: &str, file: &str) {
    let url = mount_url(&self.features.store.session_dir(owner).join("artifacts").join(file));
    let text = format!("[page](https://host.example{url}#top)，已交付");
    let event = match kind {
      "web_status" => json!({"type": kind, "web_status": {"waiting": [{"link": text}]}}),
      _ => json!({"type": kind, "content": text}),
    };
    self.features.store.append_chat_event(session, event).await.expect("the event is appended");
  }

  fn deliver(&self, session: &str, file: &str) {
    self.link(session, "web_reply", session, file);
  }

  fn titles(&self, search: &PageSearch, query: &str) -> Vec<String> {
    let rows = search.run(&self.features.store, query).expect("the search runs");
    rows.into_iter().map(|row| row.title).collect()
  }
}

#[tokio::test]
async fn only_a_page_its_own_session_linked_is_listed() {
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
  home.link("one", "user", "one", "c.html");
  home.link("one", "tool_result", "one", "c.html");
  assert_eq!(home.titles(&search, ""), ["Replied", "Status"]);

  // A link appended after the checkpoint was written is found, and the archived log counts too.
  home.deliver("one", "c.html");
  home.deliver("two", "d.html");
  let cutoff = UtcDateTime::parse("2100-01-01T00:00:00Z").expect("the cutoff parses");
  let archive = home.features.store.archive_events_before("two", cutoff).await;
  assert!(archive.expect("the log is archived").is_some());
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
    let rows = search.run(&home.features.store, "").expect("the search runs");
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

#[tokio::test]
async fn a_page_delivered_after_the_walk_is_found_at_once() {
  let home = Home::new();
  let search = PageSearch::default();
  home.page("old", "a.html", "<h1>Old page</h1>", 3);
  home.deliver("old", "a.html");
  home.bare_session_dir("bare");
  // The first search runs the walk of the sessions directory.
  assert_eq!(home.titles(&search, ""), ["Old page"]);

  // A session created after the walk delivers its first page through a web reply.
  home.page("fresh", "b.html", "<h1>Fresh page</h1>", 2);
  home.deliver_appended("fresh", "web_reply", "fresh", "b.html").await;
  // An existing session without artifacts gains one, then a web status links its page.
  home.page("bare", "c.html", "<h1>Status page</h1>", 1);
  home.deliver_appended("bare", "web_status", "bare", "c.html").await;

  assert_eq!(home.titles(&search, ""), ["Old page", "Fresh page", "Status page"]);
}

#[tokio::test]
async fn after_the_read_ahead_the_list_before_typing_reads_no_fact_checkpoint() {
  let home = Home::new();
  let search = PageSearch::default();
  let store = &home.features.store;
  home.page("one", "a.html", "<h1>Kept</h1>", 1);
  home.deliver("one", "a.html");
  search.read_ahead(store).expect("the read-ahead runs");
  home.deliver_appended("one", "web_reply", "one", "a.html").await;
  let parses = store.history_work().checkpoint_parses;
  assert!(store.fact_checkpoint_path("one").exists(), "the read-ahead seals a checkpoint");
  assert_eq!(home.titles(&search, ""), ["Kept"]);
  assert_eq!(store.history_work().checkpoint_parses, parses);
}

#[test]
fn a_page_deleted_from_disk_leaves_the_answer() {
  let home = Home::new();
  let search = PageSearch::default();
  home.page("one", "a.html", "<h1>Kept</h1>", 2);
  home.page("one", "b.html", "<h1>Gone</h1>", 1);
  home.deliver("one", "a.html");
  home.deliver("one", "b.html");
  assert_eq!(home.titles(&search, ""), ["Kept", "Gone"]);
  fs::remove_file(home.session_dir("one").join("artifacts").join("b.html"))
    .expect("the page is deleted");
  assert_eq!(home.titles(&search, ""), ["Kept"]);
}

#[tokio::test]
async fn a_deleted_session_leaves_the_search_index() {
  let home = Home::new();
  let store = &home.features.store;
  let id = uuid::Uuid::new_v4().to_string();
  home.session_dir(&id);
  assert_eq!(store.artifact_page_sessions().unwrap().len(), 1);
  assert!(store.delete_session_permanently(&id).await.unwrap());
  assert!(store.artifact_page_sessions().unwrap().is_empty());
}

#[test]
fn a_search_racing_the_walk_answers_completely() {
  let home = Home::new();
  let search = PageSearch::default();
  for index in 0..64 {
    let session = format!("s{index:02}");
    home.page(&session, "p.html", &format!("<h1>Page {index}</h1>"), index);
    home.deliver(&session, "p.html");
  }
  let store = Arc::clone(&home.features.store);
  let walker = std::thread::spawn(move || store.artifact_page_sessions());
  let titles = home.titles(&search, "page");
  walker.join().expect("the walk thread").expect("the walk runs");
  assert_eq!(titles.len(), ROW_LIMIT);
}

/// Every artifact page on disk, by session, listed the way the search listed them before the store named the
/// sessions: each directory of the sessions directory is asked for its pages.
fn list_every_page(sessions_dir: &Path) -> Vec<Vec<Page>> {
  let mut sessions = Vec::new();
  for entry in fs::read_dir(sessions_dir).expect("the sessions directory reads") {
    if let Ok(name) = entry.expect("the entry reads").file_name().into_string() {
      sessions.push(Arc::<str>::from(name));
    }
  }
  in_parallel(&sessions, SCAN_THREADS, |session| {
    let mut pages = Vec::new();
    let root = sessions_dir.join(&**session).join(ARTIFACTS_DIR);
    collect(session, &root, &root, &mut pages)?;
    Ok(pages)
  })
  .expect("the pages list")
}

/// The answer over the store's session index equals the answer over the full listing, row for row, for every query.
fn same_answer(home: &Home, search: &PageSearch, queries: &[&str]) {
  let store = &home.features.store;
  let sessions_dir = store.config().sessions_dir();
  for query in queries {
    let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let old = list_every_page(&sessions_dir);
    let new = search.pages(store, &sessions_dir, SCAN_THREADS).expect("the index lists");
    let expected = search
      .rows(store, &sessions_dir, old, &terms, SCAN_THREADS)
      .expect("the full listing answers");
    let actual =
      search.rows(store, &sessions_dir, new, &terms, SCAN_THREADS).expect("the index answers");
    assert_eq!(actual, expected, "query {query:?}");
  }
}

#[tokio::test]
async fn the_store_index_lists_the_same_answer_as_the_full_walk() {
  let home = Home::new();
  let search = PageSearch::default();
  // Sessions of every shape the walk can meet, all delivered before it runs.
  home.page("alpha", "kernel_tuning.html", "<h1>Kernel Tuning</h1>", 40);
  home.page("alpha", "nested/deep/report.html", "<h1>Deep Report</h1>", 39);
  home.page("alpha", "notes.txt", "not a page", 38);
  home.deliver("alpha", "kernel_tuning.html");
  home.deliver("alpha", "nested/deep/report.html");
  home.page("beta", "hidden.html", "<h1>Hidden Page</h1>", 37);
  let gamma = home.session_dir("gamma").join("artifacts");
  fs::write(gamma.join("notes.txt"), "no pages").expect("the file is written");
  home.page("delta", "report_v1.html", "<h1>Delta First</h1>", 36);
  home.page("delta", "report_v2.html", "<h1>Delta Second</h1>", 35);
  home.page("delta", "report_zh_v1.html", "<h1>Delta Variant</h1>", 34);
  home.deliver("delta", "report_v1.html");
  home.deliver("delta", "report_zh_v1.html");
  home.page("epsilon", "tomorrow.html", "<h1>Tomorrow Page</h1>", 86_400 + 33);
  home.deliver("epsilon", "tomorrow.html");
  home.bare_session_dir("zeta");
  home.bare_session_dir("pi");

  let queries = [
    "",
    "kernel",
    "tuning",
    "kernel_tuning",
    "kernel tuning",
    "deep",
    "report",
    "deep report",
    "hidden",
    "delta",
    "first",
    "second",
    "variant",
    "delta first",
    "tomorrow",
    "2026-11-10",
    "2026-11-11",
    "2026",
    "alpha",
    "beta",
    "epsilon",
    "omega",
    "pi",
    "zeta",
    "name",
    "omega_page",
    "pi_page",
    "report_v1",
    "report_v2",
    "report_zh",
    "page",
    "absent",
    "zzz-no-match",
    "kernel 2026-11-10",
    "alpha deep",
    "tomorrow 2026-11-11",
  ];
  // The walk runs first, so the deliveries below land after it: a session created after the start, and one that
  // gains artifacts.
  home.features.store.artifact_page_sessions().expect("the walk runs");
  home.page("omega", "omega_page.html", "<h1>Omega Page</h1>", 32);
  home.deliver_appended("omega", "web_reply", "omega", "omega_page.html").await;
  home.page("pi", "pi_page.html", "<h1>Pi Page</h1>", 31);
  home.deliver_appended("pi", "web_status", "pi", "pi_page.html").await;

  same_answer(&home, &search, &queries);
}

fn service_context(features: &Arc<FeatureContext>) -> ServiceContext {
  let recovery_done = futures_util::FutureExt::boxed(std::future::ready(()));
  ServiceContext {
    features: Arc::clone(features),
    recovery_done: futures_util::FutureExt::shared(recovery_done),
  }
}

fn headings_read(search: &PageSearch) -> usize {
  search.headings.0.lock().unwrap().len()
}

#[tokio::test]
async fn the_read_ahead_runs_once_after_the_first_session_list() {
  let home = Home::new();
  home.page("s1", "first.html", "<h1>First</h1>", 0);
  let search = Arc::<PageSearch>::default();
  let service = ReadAhead::new(Arc::clone(&search));
  service.start(service_context(&home.features)).await.unwrap();
  let wait_ended = || service.waiting.lock().unwrap().as_ref().unwrap().is_finished();
  // The one yield runs the waiting task up to its wait. The task starts the reads only as it ends.
  tokio::task::yield_now().await;
  assert!(!wait_ended(), "the read-ahead waits for the list");
  assert_eq!(headings_read(&search), 0, "nothing is read before the list is answered");

  home.features.services.note_session_list_answered();
  tokio::time::timeout(Duration::from_secs(30), async {
    while !wait_ended() || Arc::strong_count(&search) > 2 {
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
  })
  .await
  .expect("the read-ahead runs to its end");
  assert_eq!(headings_read(&search), 1, "the read-ahead fills the memory");

  home.page("s1", "second.html", "<h1>Second</h1>", 1);
  home.features.services.note_session_list_answered();
  tokio::task::yield_now().await;
  assert_eq!(Arc::strong_count(&search), 2, "a later list starts no second read-ahead");
  assert_eq!(headings_read(&search), 1);
  service.stop().await.unwrap();
}

#[tokio::test]
async fn a_stop_before_the_first_session_list_ends_the_wait() {
  let home = Home::new();
  let search = Arc::<PageSearch>::default();
  let service = ReadAhead::new(Arc::clone(&search));
  service.start(service_context(&home.features)).await.unwrap();
  assert_eq!(Arc::strong_count(&search), 3, "the waiting task holds the search");

  tokio::time::timeout(Duration::from_secs(30), service.stop()).await.unwrap().unwrap();

  assert_eq!(Arc::strong_count(&search), 2, "no task holds the search after the stop");
}
