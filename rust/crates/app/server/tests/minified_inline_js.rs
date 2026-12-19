//! The minified inline script check. The server runs twice on one mock home, once with USE_MINIFIED_INLINE_JS unset and
//! once with 0, and headless Chrome loads the chat, events, diff and token-usage pages on each. A pair must log
//! the same error classes and page errors, and show the same DOM and text once the clocks, the spinners' animation
//! delays and the inline script bodies are left out. A class attribute counts as its set of names, and the empty style
//! attribute of #messages counts as none (support/dom.rs), since a toast that a load shows and hides leaves that one.
//! The scripts with a `src` load the same sources as a set: the page's loader appends them in the order their fetches
//! finish, so their order in the DOM is not the switch's. Each page's inline scripts must also differ between the two
//! servers, which shows that the switch changed what the server served.
//!
//! Chrome is driven through the pipe transport of `support::chrome`. The test is `#[ignore = "integration"]`, so the
//! rust-integration job runs it with CHARLIEBOT_TEST_CHROME_BIN set to the Chrome CI finds. It panics when that variable
//! or the server binary is missing, and it never skips.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant};

use charliebot_mock_home::generate::generate;
use charliebot_mock_home::{DATA_VERSION, DEFAULT_SEED, Language, Shape};
use regex::Regex;
use serde_json::Value;

#[allow(dead_code)] // Each check uses part of the shared server and browser modules.
mod support;
use support::Server;
use support::chrome::{Browser, chrome_binary};
use support::dom::comparable_dom;

const ACCESS_KEY: &str = "minified-inline-js-check-key";
/// The sessions of each server's home. The check reads the first one in directory order.
const SESSIONS: usize = 6;
/// The cron tasks that a home seeds unbound. Each server binds them to sessions on its first scheduler tick.
const SEEDED_TASKS: [&str; 2] = ["memory-curator", "storage-cool"];
/// How long a server has to bind its seeded tasks after it logs `server_ready`. The scheduler starts before that line,
/// and its first tick wakes on the minute grid up to 61 seconds after the start, so the wait must cover that wake.
const SEEDED_TASK_TIMEOUT: Duration = Duration::from_secs(90);

static UUID: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
    .expect("the UUID pattern compiles")
});
static DIGITS: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\d+").expect("the digit pattern compiles"));
static ANIMATION_DELAY: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r#"animation-delay:[^;"]*;?"#).expect("the animation-delay pattern compiles")
});
/// The token page's read time, in the DOM and in the page text. The template writes a thin space before the unit, so
/// the pattern takes any one space; the optional bold tags keep the DOM's form.
static READ_TIME: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"Read from the ledger in (<b>)?[0-9.]+\ss(</b>)?")
    .expect("the read-time pattern compiles")
});
/// The token page's generation time, which moves when two loads straddle a minute.
static GENERATED_AT: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"generated · [0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2} [A-Z]+")
    .expect("the generation-time pattern compiles")
});

/// A message with its numbers and UUIDs replaced, so a class names the message and not one run's ids or timings.
fn normalize(text: &str) -> String {
  DIGITS.replace_all(&UUID.replace_all(text, "<uuid>"), "<n>").into_owned()
}

/// A page's text or DOM with the token page's clocks replaced, so two loads a few seconds apart compare equal.
fn without_clocks(page: &str) -> String {
  let read = READ_TIME.replace_all(page, "Read from the ledger in ${1}T s${2}");
  GENERATED_AT.replace_all(&read, "generated · T").into_owned()
}

/// The first session of a generated home, in directory order: its id and its name, from its metadata.
struct Session {
  id: String,
  name: String,
}

fn first_session(sessions: &Path) -> Session {
  let mut dirs: Vec<PathBuf> = fs::read_dir(sessions)
    .expect("the sessions directory is read")
    .map(|entry| entry.expect("a sessions directory entry is read").path())
    .filter(|path| path.join("metadata.json").is_file())
    .collect();
  dirs.sort();
  let first = dirs.first().expect("the generated home holds a session");
  let text = fs::read_to_string(first.join("metadata.json")).expect("the session metadata is read");
  let metadata: Value = serde_json::from_str(&text).expect("the session metadata is JSON");
  Session {
    id: metadata["id"].as_str().expect("the session id is a string").to_owned(),
    name: metadata["name"].as_str().expect("the session name is a string").to_owned(),
  }
}

/// Starts the server on `root/<mode>`, a home generated with the sessions and the access key this check uses.
/// `minified_switch` sets USE_MINIFIED_INLINE_JS when given. Returns once the seeded tasks have sessions.
fn start_server(
  root: &Path,
  mode: &str,
  server_bin: &Path,
  repo_root: &Path,
  minified_switch: Option<&str>,
) -> Server {
  let home = root.join(mode);
  fs::create_dir_all(&home).expect("the server home is created");
  generate(
    &home.join("sessions"),
    SESSIONS,
    DEFAULT_SEED,
    Shape::Default,
    Language::English,
    DATA_VERSION,
  )
  .expect("the mock home is generated");
  fs::write(home.join("credentials.yaml"), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))
    .expect("the credentials are written");
  let log = root.join(format!("{mode}-server.log"));
  let env: Vec<(&str, &str)> =
    minified_switch.map(|value| ("USE_MINIFIED_INLINE_JS", value)).into_iter().collect();
  let server = Server::start(root, &home, &log, server_bin, repo_root, &env);
  wait_for_seeded_task_sessions(&home);
  server
}

/// Returns once each seeded task of `home` has its session on disk. A home seeds these tasks unbound, and the server's
/// first scheduler tick binds each one to a new session, stamped with that server's own clock and logged nowhere. A page
/// loaded before the tick lists a different set of sessions from the other server's page, so each server waits here.
fn wait_for_seeded_task_sessions(home: &Path) {
  let deadline = Instant::now() + SEEDED_TASK_TIMEOUT;
  loop {
    let names = session_names(&home.join("sessions"));
    if SEEDED_TASKS.iter().all(|task| names.contains(*task)) {
      return;
    }
    assert!(
      Instant::now() < deadline,
      "the seeded tasks {SEEDED_TASKS:?} have no session within {SEEDED_TASK_TIMEOUT:?}; the sessions are {names:?}"
    );
    thread::sleep(Duration::from_millis(50));
  }
}

/// The names in the metadata of the session directories under `sessions`. A session directory without metadata yet is
/// skipped, and the metadata is written atomically, so a file that exists parses whole.
fn session_names(sessions: &Path) -> BTreeSet<String> {
  let mut names = BTreeSet::new();
  for entry in fs::read_dir(sessions).expect("the sessions directory is read") {
    let path = entry.expect("a sessions directory entry is read").path().join("metadata.json");
    if let Ok(text) = fs::read_to_string(&path) {
      let metadata: Value = serde_json::from_str(&text).expect("the session metadata is JSON");
      if let Some(name) = metadata["name"].as_str() {
        names.insert(name.to_owned());
      }
    }
  }
  names
}

/// Loads one page of a server in the browser, and reads what the page showed: its events, and its state after it settles.
fn load_page(browser: &mut Browser, base: &str, path: &str) -> PageView {
  browser.open(base, path, ACCESS_KEY);
  let text = browser.evaluate(PAGE_STATE_SCRIPT);
  let state: Value = serde_json::from_str(text.as_str().expect("the page state is a string"))
    .expect("the page state is JSON");
  PageView::new(browser.events(), browser.session(), base, state)
}

/// The page's document with each inline script's text removed, the sorted sources of the scripts with a `src`, the text
/// of the inline scripts, the title and the body text. The scripts with a `src` leave the document, and their sources
/// are reported as a sorted list.
const PAGE_STATE_SCRIPT: &str = r#"(() => {
  const copy = document.documentElement.cloneNode(true);
  const scripts = [];
  document.querySelectorAll('script').forEach((script) => scripts.push(script.textContent));
  const sources = [];
  copy.querySelectorAll('script[src]').forEach((script) => {
    sources.push(script.getAttribute('src'));
    script.remove();
  });
  copy.querySelectorAll('script').forEach((script) => {
    script.textContent = '';
  });
  return JSON.stringify({
    dom: copy.outerHTML,
    sources: sources.sort().join('\n'),
    scripts: scripts.join('\n'),
    title: document.title,
    text: document.body ? document.body.innerText : '',
  });
})()"#;

/// What one page load showed: its error classes and page errors, and its DOM with the parts that differ between two
/// loads of the same page left out.
#[derive(Debug)]
struct PageView {
  error_classes: BTreeSet<String>,
  page_errors: BTreeSet<String>,
  inline_scripts: String,
  sources: String,
  title: String,
  text: String,
  dom: String,
}

impl PageView {
  fn new(events: &VecDeque<Value>, session: &str, base: &str, state: Value) -> Self {
    let mut error_classes = BTreeSet::new();
    let mut page_errors = BTreeSet::new();
    let favicon_url = format!("{base}/favicon.ico");
    let session_events =
      events.iter().filter(|value| value.get("sessionId").and_then(Value::as_str) == Some(session));
    for event in session_events {
      let params = &event["params"];
      match event["method"].as_str() {
        Some("Runtime.consoleAPICalled") => {
          let kind = params["type"].as_str().unwrap_or_default();
          if matches!(kind, "error" | "warning" | "assert") {
            let text = params["args"]
              .as_array()
              .into_iter()
              .flatten()
              .map(argument_text)
              .collect::<Vec<_>>()
              .join(" ");
            error_classes.insert(normalize(&format!("console.{kind}: {text}")));
          }
        }
        Some("Runtime.exceptionThrown") => {
          let details = &params["exceptionDetails"];
          let text =
            details["exception"]["description"].as_str().or_else(|| details["text"].as_str());
          let first_line = text.unwrap_or_default().lines().next().unwrap_or_default();
          page_errors.insert(normalize(first_line));
        }
        Some("Log.entryAdded") => {
          let entry = &params["entry"];
          let level = entry["level"].as_str().unwrap_or_default();
          // Chrome requests `/favicon.ico` on its own when a page names no icon, and the server answers that request
          // with a 404. Whether the 404 lands inside the settle window depends on timing, and no page script makes the
          // request, so this origin's network entry for it is left out of both sides.
          let favicon = entry["source"].as_str() == Some("network")
            && entry["url"].as_str() == Some(&favicon_url);
          if matches!(level, "error" | "warning") && !favicon {
            let text = entry["text"].as_str().unwrap_or_default();
            let url = entry["url"].as_str().unwrap_or_default();
            error_classes.insert(normalize(&format!("log.{level}: {text} {url}")));
          }
        }
        _ => {}
      }
    }
    let dom = ANIMATION_DELAY.replace_all(state["dom"].as_str().expect("the DOM is a string"), "");
    let dom = comparable_dom(&without_clocks(&dom));
    let text = without_clocks(state["text"].as_str().unwrap_or_default());
    Self {
      error_classes,
      page_errors,
      inline_scripts: state["scripts"]
        .as_str()
        .expect("the inline scripts are a string")
        .to_owned(),
      sources: state["sources"].as_str().expect("the script sources are a string").to_owned(),
      title: state["title"].as_str().unwrap_or_default().to_owned(),
      text,
      dom,
    }
  }
}

/// A console argument as text: its value when it has one, else its description.
fn argument_text(argument: &Value) -> String {
  match argument.get("value") {
    Some(Value::String(text)) => text.clone(),
    Some(value) => value.to_string(),
    None => argument["description"].as_str().unwrap_or_default().to_owned(),
  }
}

/// The first byte where two strings part, with the text around it from each.
fn first_difference(on: &str, off: &str) -> String {
  let at = on.bytes().zip(off.bytes()).position(|(a, b)| a != b).unwrap_or(on.len().min(off.len()));
  let excerpt = |text: &str| {
    let start = at.saturating_sub(120);
    let end = (at + 120).min(text.len());
    String::from_utf8_lossy(&text.as_bytes()[start..end]).into_owned()
  };
  format!("at byte {at}\n  on:  {}\n  off: {}", excerpt(on), excerpt(off))
}

/// The scripts with a server's home path replaced, so two servers' scripts compare by their text alone.
fn without_home(scripts: &str, home: &Path) -> String {
  let home = home.to_str().expect("the test home path is UTF-8");
  scripts.replace(home, "<home>")
}

#[test]
#[ignore = "integration"]
fn the_minified_inline_scripts_render_each_page_as_the_source_scripts_do() {
  let chrome = chrome_binary();
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  assert!(server_bin.is_file(), "the server binary is missing: {}", server_bin.display());
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let root = tempfile::Builder::new()
    .prefix("minified-inline-js-")
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");

  let on = start_server(root.path(), "on", &server_bin, &repo_root, None);
  let off = start_server(root.path(), "off", &server_bin, &repo_root, Some("0"));
  let session = first_session(&root.path().join("on").join("sessions"));
  // The page's window is the first desktop size of the screenshot list, a window that takes no touch input.
  let desktop = charliebot_tasks::web_screenshots::window_sizes()
    .iter()
    .find(|size| !size.touch)
    .expect("dev/window-sizes.json lists a desktop size");
  let mut browser = Browser::launch(&chrome, root.path(), desktop.width, desktop.height, false);

  let pages = [
    ("chat", format!("/?session={}", session.id)),
    ("events", format!("/sessions/{}/events", session.id)),
    ("diff", "/diff".to_owned()),
    ("token-usage", "/token-usage".to_owned()),
  ];
  let (on_home, off_home) = (root.path().join("on"), root.path().join("off"));
  for (name, path) in pages {
    let on_view = load_page(&mut browser, &on.base(), &path);
    let off_view = load_page(&mut browser, &off.base(), &path);
    // Each server's home path is in its page's scripts, and the two paths differ, so the paths are replaced before the
    // scripts are compared. Only the switch can then make them differ.
    let on_scripts = without_home(&on_view.inline_scripts, &on_home);
    let off_scripts = without_home(&off_view.inline_scripts, &off_home);
    assert!(
      on_scripts != off_scripts,
      "{name}: the switch changed no inline script ({} bytes on each side)",
      on_scripts.len()
    );
    assert_eq!(
      on_view.error_classes, off_view.error_classes,
      "{name}: console error classes differ"
    );
    assert_eq!(on_view.page_errors, off_view.page_errors, "{name}: page errors differ");
    assert_eq!(
      on_view.sources, off_view.sources,
      "{name}: the scripts with a src load different sources"
    );
    assert!(
      on_view.dom == off_view.dom,
      "{name}: the DOM differs {}",
      first_difference(&on_view.dom, &off_view.dom)
    );
    assert!(
      on_view.text == off_view.text,
      "{name}: the page text differs {}",
      first_difference(&on_view.text, &off_view.text)
    );
    assert_page_shows_its_content(name, &on_view, &session);
  }
}

/// A class attribute compares as its set of names, so a notice that moved `hidden` to the end of the attribute still
/// leaves the page equal to the one that never showed the notice. A changed, added or removed name still differs.
#[test]
fn a_class_attribute_compares_as_its_set_of_names() {
  let shown_then_hidden = r#"<p id="catch-up-line" class="px-4 py-2 flex hidden">Catching up</p>"#;
  let never_shown = r#"<p id="catch-up-line" class="hidden px-4 py-2 flex">Catching up</p>"#;
  assert_eq!(comparable_dom(shown_then_hidden), comparable_dom(never_shown));
  for changed in [
    r#"<p id="catch-up-line" class="px-4 py-2 flex">Catching up</p>"#,
    r#"<p id="catch-up-line" class="px-4 py-2 flex hidden shown">Catching up</p>"#,
    r#"<p id="catch-up-line" class="px-4 py-2 flex shown">Catching up</p>"#,
  ] {
    assert_ne!(comparable_dom(shown_then_hidden), comparable_dom(changed), "{changed}");
  }
}

/// An empty class attribute names nothing, so it compares as none. showToast leaves an empty style on #messages when it
/// restores the padding it set, and that one compares as none too. An empty style on any other element, and a style that
/// still sets a value, differ.
#[test]
fn an_empty_class_or_messages_style_compares_as_none() {
  assert_eq!(comparable_dom(r#"<div class="">x</div>"#), comparable_dom("<div>x</div>"));
  assert_eq!(
    comparable_dom(r#"<div id="messages" style="">x</div>"#),
    comparable_dom(r#"<div id="messages">x</div>"#)
  );
  assert_ne!(comparable_dom(r#"<div style="">x</div>"#), comparable_dom("<div>x</div>"));
  assert_ne!(
    comparable_dom(r#"<div style="padding-bottom: 80px">x</div>"#),
    comparable_dom("<div>x</div>")
  );
}

/// Every other attribute and all text compare exactly, so the comparison still catches a real difference.
#[test]
fn other_attributes_and_text_compare_exactly() {
  assert_ne!(
    comparable_dom(r#"<div data-n="1">x</div>"#),
    comparable_dom(r#"<div data-n="2">x</div>"#)
  );
  assert_ne!(comparable_dom("<p>one</p>"), comparable_dom("<p>two</p>"));
}

/// Each page shows its own content, so a pair that matches because both pages failed to load does not pass.
fn assert_page_shows_its_content(name: &str, view: &PageView, session: &Session) {
  let checkpoint = format!("Checkpoint {}", session.id);
  let (title, marker) = match name {
    "chat" => (session.name.as_str(), checkpoint.as_str()),
    "events" => ("Events", checkpoint.as_str()),
    "diff" => ("Diff Viewer", "Compare lists every file that changed"),
    "token-usage" => ("Token usage", "Read from the ledger"),
    other => panic!("no content check is set for {other}"),
  };
  assert!(view.title.contains(title), "{name}: the title {:?} does not name {title:?}", view.title);
  assert!(view.dom.contains(marker), "{name}: the DOM does not carry {marker:?}");
}
