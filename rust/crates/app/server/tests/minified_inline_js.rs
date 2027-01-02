//! The minified inline script check. The server runs twice on one mock home, once with USE_MINIFIED_INLINE_JS unset and
//! once with 0, and headless Chrome loads the chat, events, diff and token-usage pages on each. A pair must log
//! the same error classes and page errors, and show the same DOM and text once the clocks, the spinners' animation
//! delays and the inline script bodies are left out. A class attribute counts as its set of names, and the empty style
//! attribute of #messages counts as none (support/dom.rs), since a toast that a load shows and hides leaves that one.
//! The scripts with a `src` compare as a sorted list: the page's loader appends them in the order their fetches
//! finish, so their order in the DOM is not the switch's. The loader runs a feature script from a `blob:` address that
//! differs on every load, so such an address compares only as `blob:`, and the paths of the script files that the page
//! fetched compare beside the list. Each page's inline scripts must also differ between the two servers, which shows
//! that the switch changed what the server served.
//!
//! A task that fires between a pair's two loads puts a `Last:` line on one row only, so each home holds the seeded cron
//! tasks on a schedule that has no fire during the run (`seed_unfired_tasks`).
//!
//! Chrome is driven through the pipe transport of `support::chrome`. The test is `#[ignore = "integration"]`, so the
//! rust-integration job runs it with CHARLIEBOT_TEST_CHROME_BIN set to the Chrome CI finds. It panics when that variable
//! or the server binary is missing, and it never skips.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use charliebot_core::config::BackendOption;
use charliebot_core::instance_zone;
use charliebot_core::repo_root::RepoRoot;
use charliebot_core::timefmt;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_mock_home::generate::generate;
use charliebot_mock_home::{DATA_VERSION, DEFAULT_SEED, Language, Shape};
use regex::{Captures, Regex};
use serde_json::Value;
use tempfile::Builder;

#[allow(dead_code)] // Each check uses part of the shared server and browser modules.
mod support;
use support::Server;
use support::chrome::{Browser, chrome_binary};
use support::dom::comparable_dom;

const ACCESS_KEY: &str = "minified-inline-js-check-key";
/// The sessions of each server's home. The check reads the first one in directory order.
const SESSIONS: usize = 6;
/// The cron tasks that a home seeds unbound. Each server binds them to sessions on its first scheduler tick. The
/// login check stays out: the home's config names no browser login, so the seed skips it.
const SEEDED_TASKS: [&str; 6] = [
  "memory-curator",
  "usage-ledger",
  "run_log_compaction",
  "taste-extract",
  "disk-cleanup",
  "project-wake",
];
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
/// A `.session-time` row's element: its `data-time` instant and its rendered label, which the session-date and
/// session-clock spans split into the date and the clock. Groups: the open tag through `data-time="`, the instant, the
/// rest of the open tag, the label HTML, and the close tag.
static SESSION_TIME: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(
    r#"(<span class="session-time[^"]*" data-time=")([^"]+)("[^>]*>)(<span class="session-date">[^<]*</span>(?:<span class="session-clock">[^<]*</span>)?)(</span>)"#,
  )
  .expect("the session-time pattern compiles")
});
/// A pending-trigger row's `.tray-reltime` element, in the same group layout as SESSION_TIME.
static TRAY_RELTIME: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r#"(<span class="tray-reltime[^"]*" data-time=")([^"]+)("[^>]*>)([^<]*)(</span>)"#)
    .expect("the tray-reltime pattern compiles")
});
/// The whole content of a `.tray-reltime` element is its relative-time label, one of `relativeFireIn`'s forms:
/// "(due now)", "(in <1m)", "(in Nm)" or "(in Hh Mm)". The serialized DOM escapes the "<" of the second form.
static TRAY_LABEL: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^\((?:due now|in (?:&lt;|<)1m|in [0-9]+m|in [0-9]+h [0-9]+m)\)$")
    .expect("the tray-label pattern compiles")
});
/// Any other `data-time` attribute, for the instants the element patterns above do not reach.
static DATA_TIME: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r#"data-time="([^"]+)""#).expect("the data-time pattern compiles"));
/// A rendered `formatTimeLabel` label: "Dec 19, 1:52 PM", with the year named only outside the current one. Groups:
/// the month, the day, and the optional year.
static TIME_LABEL: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"\b(Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) (\d{1,2})\n?, (?:(\d{4})\n?, )?\d{1,2}:\d{2} [AP]M\b")
    .expect("the time-label pattern compiles")
});
/// What a wall-clock time label normalizes to: each text node of a `.session-time` row's label and a bare
/// `Mon D, H:MM AM` label in the page text. Every field of the label — the month, the day, the year, the clock
/// and the AM/PM mark — is the server's own wall clock, so the whole label becomes this marker while the
/// element's tags stay.
const WALL_CLOCK_LABEL: &str = "<time>";

/// How far an instant or a rendered date can sit from the comparison's own clock and still be a value the two servers
/// stamped from wall time rather than the generated fixture's fixed dates, which are months away.
const WALL_CLOCK_WINDOW_SECS: i64 = 60 * 60;
/// The seconds in the day the label-date window adds on each side of today.
const DAY_SECS: u64 = 86_400;
const MONTH_NAMES: [&str; 12] =
  ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// A message with its numbers and UUIDs replaced, so a class names the message and not one run's ids or timings.
fn normalize(text: &str) -> String {
  DIGITS.replace_all(&UUID.replace_all(text, "<uuid>"), "<n>").into_owned()
}

/// A page's text or DOM with the token page's clocks and the servers' own wall-clock times replaced, so two loads a
/// few seconds apart compare equal.
fn without_clocks(page: &str) -> String {
  without_clocks_at(page, SystemTime::now())
}

/// [`without_clocks`] with `now` as the comparison's own clock, so a focused case can inject the reference instant
/// its wall-clock instants and label dates derive from.
fn without_clocks_at(page: &str, now: SystemTime) -> String {
  let read = READ_TIME.replace_all(page, "Read from the ledger in ${1}T s${2}");
  let generated = GENERATED_AT.replace_all(&read, "generated · T");
  mask_wall_clock_times_at(&generated, now)
}

/// Whether `iso` names an instant within WALL_CLOCK_WINDOW_SECS of `now_unix`: a stamp a server writes from its own
/// clock, not one the generated fixture writes.
fn wall_clock_instant(iso: &str, now_unix: i64) -> bool {
  UtcDateTime::parse(iso)
    .map(|instant| {
      (instant.into_inner().unix_timestamp() - now_unix).abs() <= WALL_CLOCK_WINDOW_SECS
    })
    .unwrap_or(false)
}

/// The instance-zone dates a wall-clock label can carry around `now`: yesterday, today and tomorrow, so two binds
/// that straddle midnight still mask. The instance zone is the zone headless Chrome renders the labels in.
fn wall_clock_dates_of(now: SystemTime) -> [String; 3] {
  [now - Duration::from_secs(DAY_SECS), now, now + Duration::from_secs(DAY_SECS)].map(|instant| {
    instance_zone::day_text_of_stamp(&timefmt::iso_from_system_time(instant))
      .expect("the instance zone resolves")
  })
}

/// The instance-zone dates a wall-clock label can carry around the real now: [`wall_clock_dates_of`] at
/// `SystemTime::now()`.
fn wall_clock_dates() -> [String; 3] {
  wall_clock_dates_of(SystemTime::now())
}

/// Whether a TIME_LABEL match names one of `dates`. The label shows its year only outside the browser's current year,
/// and that year is the one at render: a label rendered just before a New Year has no year while the comparison already
/// reads the next year. So a label without a year matches the month and day of a date, and a label with a year must
/// match the whole date.
fn label_names_a_date(caps: &Captures, dates: &[String; 3]) -> bool {
  let month = caps.get(1).expect("the pattern captures the month").as_str();
  let month = MONTH_NAMES
    .iter()
    .position(|name| *name == month)
    .expect("the label pattern admits only month names")
    + 1;
  let day: u32 =
    caps.get(2).expect("the pattern captures the day").as_str().parse().expect("the day is digits");
  let year = caps.get(3).map(|year| year.as_str());
  dates.iter().any(|date| {
    let (date_year, month_day) = date.split_at(4);
    month_day == format!("-{month:02}-{day:02}") && year.is_none_or(|year| year == date_year)
  })
}

/// The wall-clock fields of a page at the comparison's own clock `now`. Each server binds the seeded cron tasks on
/// its own first scheduler tick, and the sessions it creates carry that server's clock: a `.session-time` or
/// `.tray-reltime` element's `data-time` instant and the label it renders can differ between the two loads by a
/// minute, by the AM/PM mark at noon or midnight, by the day at midnight, or by the month and year at a boundary.
/// The masks fire only on instants within WALL_CLOCK_WINDOW_SECS of `now` and on labels dated yesterday, today or
/// tomorrow of `now` in the instance zone, so the generated home's fixed fixture dates and every other value stay
/// exact. A `.tray-reltime` label is masked inside its element only: the page text carries the same countdown
/// with no `data-time` to gate it, and masking the bare form would reach message text, so it stays exact — the
/// fixture's pending triggers fire in 2030, outside the window, so no page this check loads renders a
/// wall-clock one.
fn mask_wall_clock_times_at(page: &str, now: SystemTime) -> String {
  let now_unix = timefmt::unix_seconds(now);
  let session_times = SESSION_TIME.replace_all(page, |caps: &Captures| {
    if !wall_clock_instant(&caps[2], now_unix) {
      return caps[0].to_string();
    }
    // The label's text nodes are the whole rendered date/time label; its only markup is the `.session-date` and
    // `.session-clock` spans, which stay while each text node becomes the marker.
    let date = format!("<span class=\"session-date\">{WALL_CLOCK_LABEL}</span>");
    let label = if caps[4].contains(r#"<span class="session-clock">"#) {
      format!("{date}<span class=\"session-clock\">{WALL_CLOCK_LABEL}</span>")
    } else {
      date
    };
    format!("{}T{}{}{}", &caps[1], &caps[3], label, &caps[5])
  });
  let tray_times = TRAY_RELTIME.replace_all(&session_times, |caps: &Captures| {
    // The element's whole content is its relative-time label, so a wall-clock instant lets the label's own form
    // change between the loads — "(in 59m)" reads "(in 1h 0m)", "(in 1m)" reads "(due now)" — and still compare
    // equal. Content outside the `relativeFireIn` forms is not a relative-time label and stays exact.
    if wall_clock_instant(&caps[2], now_unix) && TRAY_LABEL.is_match(&caps[4]) {
      format!("{}T{}{WALL_CLOCK_LABEL}{}", &caps[1], &caps[3], &caps[5])
    } else {
      caps[0].to_string()
    }
  });
  let attrs = DATA_TIME.replace_all(&tray_times, |caps: &Captures| {
    if wall_clock_instant(&caps[1], now_unix) {
      "data-time=\"T\"".to_string()
    } else {
      caps[0].to_string()
    }
  });
  let dates = wall_clock_dates_of(now);
  TIME_LABEL
    .replace_all(&attrs, |caps: &Captures| {
      if label_names_a_date(caps, &dates) {
        WALL_CLOCK_LABEL.to_string()
      } else {
        caps[0].to_string()
      }
    })
    .into_owned()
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

/// Writes the default cron files of `home`, then moves each task to 00:00 on the first day of the month six months after
/// `now`, so no run that starts at `now` reaches a fire. The server leaves an existing cron file as it is. The tasks stay
/// enabled, so their sidebar rows show the next run. The seed skips a task whose step backend ids the config lacks, so the
/// config it gets here names the memory curator's two; only their ids are read.
fn seed_unfired_tasks(home: &Path, repo_root: &Path, now: SystemTime) {
  let mut cfg = charliebot_core::config::load_config(home, &Default::default())
    .expect("the empty config loads");
  for id in ["claude-opus", "claude-fable"] {
    cfg.backends.options.push(BackendOption {
      id: id.to_owned(),
      label: id.to_owned(),
      prompt_overlay: None,
      billing: None,
      model: format!("{id}-model"),
      backend_type: "synthetic".to_owned(),
      type_fields: Default::default(),
      visible: true,
      manager_turns_only: false,
    });
  }
  let repo = RepoRoot::new(Some(repo_root.as_os_str().to_owned())).expect("the checkout is a repo");
  charliebot_cron::seed::seed_default_cron_tasks(&cfg, &repo, false)
    .expect("the default cron tasks are seeded");
  let month: u32 =
    timefmt::iso_from_system_time(now)[5..7].parse().expect("the instant's month is digits");
  let schedule = format!("0 0 1 {} *", (month + 5) % 12 + 1);
  for task in SEEDED_TASKS {
    let path = cron_file(home, task);
    let mut body = read_cron_file(&path);
    body["cron"] = schedule.as_str().into();
    let text = serde_yaml::to_string(&body).expect("the cron file is YAML");
    fs::write(&path, text).expect("the cron file is written");
  }
}

fn cron_file(home: &Path, task: &str) -> PathBuf {
  home.join("config.d/cron.d").join(format!("{task}.yaml"))
}

fn read_cron_file(path: &Path) -> serde_yaml::Value {
  let text =
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{} is read: {error}", path.display()));
  serde_yaml::from_str(&text).expect("the cron file is YAML")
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
  seed_unfired_tasks(&home, repo_root, SystemTime::now());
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
  // The events page fills its count once its event fetch is answered.
  if path.ends_with("/events") {
    browser.wait_for("document.getElementById('event-count').textContent !== ''");
  }
  let text = browser.evaluate(PAGE_STATE_SCRIPT);
  let state: Value = serde_json::from_str(text.as_str().expect("the page state is a string"))
    .expect("the page state is JSON");
  PageView::new(browser.events(), browser.session(), base, state)
}

/// The page's document with each inline script's text removed, the sources of the scripts with a `src`, the text of the
/// inline scripts, the title and the body text. The scripts with a `src` leave the document, and their sources are
/// reported as one sorted list: each `blob:` address as `blob:` alone, so the list still counts those scripts, and each
/// address as written otherwise. The list also names the path of each `.js` file that the page fetched, from its
/// resource timing entries, which says which files the `blob:` scripts ran. Chrome keeps 250 such entries by default,
/// so the script fails on a full buffer rather than report a partial list.
const PAGE_STATE_SCRIPT: &str = r#"(() => {
  const copy = document.documentElement.cloneNode(true);
  const scripts = [];
  document.querySelectorAll('script').forEach((script) => scripts.push(script.textContent));
  const sources = [];
  copy.querySelectorAll('script[src]').forEach((script) => {
    const src = script.getAttribute('src');
    sources.push(src.startsWith('blob:') ? 'blob:' : src);
    script.remove();
  });
  const resources = performance.getEntriesByType('resource');
  if (resources.length >= 250) throw new Error('the resource timing buffer is full');
  resources.forEach((entry) => {
    const path = new URL(entry.name).pathname;
    if (entry.initiatorType === 'fetch' && path.endsWith('.js')) sources.push('fetched ' + path);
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
  let root = Builder::new()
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

/// Whether the five fields of `cron` match the minute of `instant`, read in UTC. It knows the field forms of the seeded
/// schedules, `*` and one number, and fails on any other.
fn fires_at(cron: &str, instant: SystemTime) -> bool {
  let iso = timefmt::iso_from_system_time(instant);
  let part =
    |range: Range<usize>| -> u32 { iso[range].parse().expect("the instant's fields are digits") };
  let fields: Vec<&str> = cron.split_whitespace().collect();
  let [minute, hour, day, month, weekday] = fields[..] else {
    panic!("{cron:?} does not have five fields");
  };
  assert_eq!(weekday, "*", "{cron:?} restricts the weekday, which this check does not read");
  [(minute, part(14..16)), (hour, part(11..13)), (day, part(8..10)), (month, part(5..7))]
    .into_iter()
    .all(|(field, value)| {
      field == "*" || field.parse::<u32>().expect("a cron field is * or one number") == value
    })
}

/// No seeded task of a test home has a fire time inside a run that starts just before a full hour. The run is taken as
/// one hour, and it starts a minute early because a first tick also fires what came due in the minute before it.
#[test]
fn no_seeded_task_of_a_test_home_fires_during_a_run() {
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let home = tempfile::tempdir().expect("a test home");
  let now = instant_at("2026-06-15T18:59:30Z");
  seed_unfired_tasks(home.path(), &repo_root, now);
  for task in SEEDED_TASKS {
    let body = read_cron_file(&cron_file(home.path(), task));
    let cron = body["cron"].as_str().expect("the task names its schedule");
    for minute in 0..=61u64 {
      let instant = now - Duration::from_secs(60) + Duration::from_secs(60 * minute);
      assert!(!fires_at(cron, instant), "{task}: {cron:?} fires {minute} minutes into the window");
    }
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

/// The `SystemTime` of a `YYYY-MM-DDTHH:MM:SSZ` instant, for the reference times the focused cases inject.
fn instant_at(text: &str) -> SystemTime {
  let unix =
    UtcDateTime::parse(text).expect("the reference instant parses").into_inner().unix_timestamp();
  UNIX_EPOCH
    + Duration::from_secs(u64::try_from(unix).expect("the reference instant is after 1970"))
}

/// The first whole-hour instant at or after `from` whose instance-zone day is `date` (`YYYY-MM-DD`): the
/// reference a boundary case injects so its labels read as the boundary's two loads rendered them.
fn instant_on(date: &str, from: SystemTime) -> SystemTime {
  (0u64..40)
    .map(|hour| from + Duration::from_secs(hour * 3600))
    .find(|instant| wall_clock_dates_of(*instant)[1].as_str() == date)
    .unwrap_or_else(|| panic!("no instant within 40 hours lands on {date} in the instance zone"))
}

/// "Mon D" — the date part of a `formatTimeLabel` label for an instance-zone `YYYY-MM-DD` date text.
fn month_day_label(date_text: &str) -> String {
  let month = MONTH_NAMES[date_text[5..7].parse::<usize>().expect("the date text's month") - 1];
  let day: u32 = date_text[8..10].parse().expect("the date text's day");
  format!("{month} {day}")
}

/// The date part of a `formatTimeLabel` label for an instance-zone `YYYY-MM-DD` date: "Mon D", with ", YYYY"
/// appended when the date's year is not `current_year`, the year `wall_clock_dates_of` names at [1].
fn time_label_date(date_text: &str, current_year: &str) -> String {
  let base = month_day_label(date_text);
  if &date_text[..4] == current_year { base } else { format!("{base}, {}", &date_text[..4]) }
}

/// The `Mon D` date part of a label for an instant today in the instance zone.
fn today_date_label() -> String {
  month_day_label(&wall_clock_dates()[1])
}

/// A `.session-time` element as the sidebar serializes it: the date and the clock, each in its own span.
fn session_time_row(iso: &str, date: &str, clock: &str) -> String {
  format!(
    r#"<span class="session-time block" data-time="{iso}"><span class="session-date">{date}</span><span class="session-clock">, {clock}</span></span>"#
  )
}

/// Two captures whose wall-clock session times differ by one minute compare equal once normalized, on the DOM and
/// on the page text, while the unnormalized captures really do differ.
#[test]
fn wall_clock_session_times_compare_equal() {
  let now = SystemTime::now();
  let (later, earlier) = (
    timefmt::iso_from_system_time(now),
    timefmt::iso_from_system_time(now - Duration::from_secs(60)),
  );
  let date = today_date_label();
  let on_dom = format!("<div>{}</div>", session_time_row(&later, &date, "1:52 PM"));
  let off_dom = format!("<div>{}</div>", session_time_row(&earlier, &date, "1:53 PM"));
  assert_ne!(on_dom, off_dom);
  assert_eq!(without_clocks(&on_dom), without_clocks(&off_dom));

  let on_text = format!("rows\nmanager {date}, 1:52 PM\nend");
  let off_text = format!("rows\nmanager {date}, 1:53 PM\nend");
  assert_ne!(on_text, off_text);
  assert_eq!(without_clocks(&on_text), without_clocks(&off_text));

  // A row too narrow for one line breaks before the clock's comma.
  let on_wrapped = format!("{date}\n, 1:52 PM");
  assert_eq!(without_clocks(&on_wrapped), without_clocks(&format!("{date}\n, 1:53 PM")));
}

/// Two captures whose `.session-time` wall-clock labels differ only in the rendered fields — the minute, the
/// AM/PM mark at noon, the day at midnight — compare equal once normalized, on the DOM and on the page text.
/// The reference instant is injected, so the case holds at any wall-clock time: the `data-time` instants sit
/// within WALL_CLOCK_WINDOW_SECS of it and the label dates are the instance-zone days around it.
#[test]
fn wall_clock_session_time_turnovers_compare_equal() {
  let reference = instant_at("2026-06-15T18:30:00Z");
  let [yesterday, today, tomorrow] = wall_clock_dates_of(reference);
  let (on_iso, off_iso) = (
    timefmt::iso_from_system_time(reference + Duration::from_secs(30)),
    timefmt::iso_from_system_time(reference - Duration::from_secs(30)),
  );
  let yesterday_label = time_label_date(&yesterday, &today[..4]);
  let today_label = time_label_date(&today, &today[..4]);
  let tomorrow_label = time_label_date(&tomorrow, &today[..4]);
  let cases = [
    // An ordinary minute turnover.
    (today_label.as_str(), "1:52 PM", today_label.as_str(), "1:53 PM"),
    // The AM/PM mark flips at noon while the day holds.
    (today_label.as_str(), "11:59 AM", today_label.as_str(), "12:00 PM"),
    // The day and the AM/PM mark flip together at midnight, in both directions.
    (yesterday_label.as_str(), "11:59 PM", today_label.as_str(), "12:01 AM"),
    (today_label.as_str(), "11:59 PM", tomorrow_label.as_str(), "12:01 AM"),
  ];
  for (on_date, on_clock, off_date, off_clock) in cases {
    let on_dom = format!("<div>{}</div>", session_time_row(&on_iso, on_date, on_clock));
    let off_dom = format!("<div>{}</div>", session_time_row(&off_iso, off_date, off_clock));
    assert_ne!(on_dom, off_dom);
    assert_eq!(
      without_clocks_at(&on_dom, reference),
      without_clocks_at(&off_dom, reference),
      "DOM: {on_date} {on_clock} vs {off_date} {off_clock}"
    );
    let on_text = format!("rows\nmanager {on_date}, {on_clock}\nend");
    let off_text = format!("rows\nmanager {off_date}, {off_clock}\nend");
    assert_ne!(on_text, off_text);
    assert_eq!(
      without_clocks_at(&on_text, reference),
      without_clocks_at(&off_text, reference),
      "text: {on_date} {on_clock} vs {off_date} {off_clock}"
    );
  }
}

/// The same turnovers at the month and year boundaries. Each reference is an instance-zone day inside the
/// boundary's two sides, found by `instant_on`, so the labels read as the boundary's two loads rendered them
/// in any instance zone.
#[test]
fn wall_clock_session_time_month_and_year_turnovers_compare_equal() {
  // "Nov 30" to "Dec 1": the month name changes while the year holds.
  let month = instant_on("2026-12-01", instant_at("2026-11-30T10:00:00Z"));
  let [month_eve, month_day, ..] = wall_clock_dates_of(month);
  let current_year = &month_day[..4];
  let on_date = time_label_date(&month_eve, current_year);
  let off_date = time_label_date(&month_day, current_year);
  let (on_iso, off_iso) = (
    timefmt::iso_from_system_time(month + Duration::from_secs(30)),
    timefmt::iso_from_system_time(month - Duration::from_secs(30)),
  );
  let on_dom = format!("<div>{}</div>", session_time_row(&on_iso, &on_date, "11:59 PM"));
  let off_dom = format!("<div>{}</div>", session_time_row(&off_iso, &off_date, "12:01 AM"));
  assert_ne!(on_dom, off_dom);
  assert_eq!(without_clocks_at(&on_dom, month), without_clocks_at(&off_dom, month));
  let on_text = format!("rows\nmanager {on_date}, 11:59 PM\nend");
  let off_text = format!("rows\nmanager {off_date}, 12:01 AM\nend");
  assert_ne!(on_text, off_text);
  assert_eq!(without_clocks_at(&on_text, month), without_clocks_at(&off_text, month));

  // "Dec 31, 2026" to "Jan 1": the month, the day, the year and the AM/PM mark all change. The eve's label
  // names its year because the instant falls outside the current one; the boundary day's does not.
  let year = instant_on("2027-01-01", instant_at("2026-12-31T10:00:00Z"));
  let [year_eve, year_day, ..] = wall_clock_dates_of(year);
  let current_year = &year_day[..4];
  let on_date = time_label_date(&year_eve, current_year);
  let off_date = time_label_date(&year_day, current_year);
  assert_eq!(on_date, "Dec 31, 2026");
  assert_eq!(off_date, "Jan 1");
  let (on_iso, off_iso) = (
    timefmt::iso_from_system_time(year - Duration::from_secs(30)),
    timefmt::iso_from_system_time(year + Duration::from_secs(30)),
  );
  let on_dom = format!("<div>{}</div>", session_time_row(&on_iso, &on_date, "11:59 PM"));
  let off_dom = format!("<div>{}</div>", session_time_row(&off_iso, &off_date, "12:01 AM"));
  assert_ne!(on_dom, off_dom);
  assert_eq!(without_clocks_at(&on_dom, year), without_clocks_at(&off_dom, year));
  let on_text = format!("rows\nmanager {on_date}, 11:59 PM\nend");
  let off_text = format!("rows\nmanager {off_date}, 12:01 AM\nend");
  assert_ne!(on_text, off_text);
  assert_eq!(without_clocks_at(&on_text, year), without_clocks_at(&off_text, year));
}

/// A label rendered just before a New Year has no year, and one rendered after the turnover names the year before. The
/// comparison reads the new year, so the two page texts compare equal on the month and day the label names. A label
/// dated outside the window's days, or with a year that is not the window's, stays exact.
#[test]
fn wall_clock_session_time_new_year_render_compares_equal() {
  let turnover = instant_on("2027-01-01", instant_at("2026-12-31T10:00:00Z"));
  let eve = month_day_label(&wall_clock_dates_of(turnover)[0]);
  let before = format!("rows\nmanager {eve}, 11:59 PM\nend");
  let after = format!("rows\nmanager {eve}, 2026, 11:59 PM\nend");
  assert_ne!(before, after);
  assert_eq!(without_clocks_at(&before, turnover), without_clocks_at(&after, turnover));
  assert_ne!(
    without_clocks_at("rows\nmanager Dec 30, 11:59 PM\nend", turnover),
    without_clocks_at("rows\nmanager Dec 29, 11:59 PM\nend", turnover)
  );
  assert_ne!(
    without_clocks_at("rows\nmanager Dec 31, 2025, 11:59 PM\nend", turnover),
    without_clocks_at("rows\nmanager Dec 31, 2026, 11:59 PM\nend", turnover)
  );
}

/// The mask keeps a wall-clock `.session-time` row's structure and the non-time content around it exact: the
/// class set, a non-time attribute, the `.session-clock` span's presence and the words beside the label all
/// still compare.
#[test]
fn wall_clock_session_time_non_time_content_compares_exactly() {
  let reference = instant_at("2026-06-15T18:30:00Z");
  let today = month_day_label(&wall_clock_dates_of(reference)[1]);
  let iso = timefmt::iso_from_system_time(reference);
  let row = session_time_row(&iso, &today, "1:52 PM");
  let base = format!("<div>{row}<p>manager</p></div>");
  for changed in [
    // A different class set on the element itself.
    format!(
      r#"<div><span class="session-time block extra" data-time="{iso}"><span class="session-date">{today}</span><span class="session-clock">, 1:52 PM</span></span><p>manager</p></div>"#
    ),
    // A non-time attribute on the element.
    format!(
      r#"<div><span class="session-time block" data-time="{iso}" data-n="1"><span class="session-date">{today}</span><span class="session-clock">, 1:52 PM</span></span><p>manager</p></div>"#
    ),
    // The `.session-clock` span missing: the label is one text node, not the split form.
    format!(
      r#"<div><span class="session-time block" data-time="{iso}"><span class="session-date">{today}, 1:52 PM</span></span><p>manager</p></div>"#
    ),
    // A different tag around the row.
    format!("<section>{row}<p>manager</p></section>"),
  ] {
    assert_ne!(
      without_clocks_at(&base, reference),
      without_clocks_at(&changed, reference),
      "{changed}"
    );
  }

  // On the page text the label is one string: the mask takes the label and keeps the words around it.
  assert_eq!(
    without_clocks_at(&format!("at {today}, 1:52 PM sharp"), reference),
    without_clocks_at(&format!("at {today}, 1:53 PM sharp"), reference)
  );
  assert_ne!(
    without_clocks_at(&format!("at {today}, 1:52 PM sharp"), reference),
    without_clocks_at(&format!("at {today}, 1:52 PM dull"), reference)
  );
}

/// The same one-minute difference on a `.tray-reltime` element and on a bare `data-time` attribute compares equal.
#[test]
fn wall_clock_tray_and_attribute_times_compare_equal() {
  let now = SystemTime::now();
  let (later, earlier) = (
    timefmt::iso_from_system_time(now),
    timefmt::iso_from_system_time(now - Duration::from_secs(60)),
  );
  let on = format!(r#"<span class="tray-reltime" data-time="{later}">(in 3h 52m)</span>"#);
  let off = format!(r#"<span class="tray-reltime" data-time="{earlier}">(in 3h 51m)</span>"#);
  assert_eq!(without_clocks(&on), without_clocks(&off));

  let on = format!(r#"<div data-time="{later}">x</div>"#);
  let off = format!(r#"<div data-time="{earlier}">x</div>"#);
  assert_eq!(without_clocks(&on), without_clocks(&off));
}

/// A `.tray-reltime` row's relative-time label changes form as the remaining time crosses an hour, a minute or
/// the fire moment itself; under the same wall-clock narrowing each `relativeFireIn` form compares equal,
/// while content that is not one of its forms stays exact.
#[test]
fn wall_clock_tray_reltime_label_forms_compare_equal() {
  let iso = timefmt::iso_from_system_time(SystemTime::now());
  let row =
    |content: &str| format!(r#"<span class="tray-reltime" data-time="{iso}">{content}</span>"#);
  for (on, off) in [
    ("(in 3h 52m)", "(in 3h 51m)"),
    ("(in 59m)", "(in 1h 0m)"),
    ("(in &lt;1m)", "(in 1m)"),
    ("(due now)", "(in 2h 0m)"),
  ] {
    assert_ne!(row(on), row(off));
    assert_eq!(without_clocks(&row(on)), without_clocks(&row(off)), "{on} vs {off}");
  }
  for content in ["(in 3h 52m) extra", "(soon)", ""] {
    assert_ne!(without_clocks(&row(content)), without_clocks(&row("(in 3h 51m)")), "{content}");
  }
}

/// The mask stays narrow: fixture-dated session times, a fixture label, another attribute and another tag all still
/// compare unequal, so a real rendering difference cannot hide behind it.
#[test]
fn fixture_times_and_other_content_compare_exactly() {
  // A `.session-time` row on a fixture date keeps its instant and its label: the generated home's dates are months
  // from the comparison's clock.
  let on = session_time_row("2025-11-06T03:16:26.000Z", "Nov 6, 2025", "3:16 AM");
  let off = session_time_row("2025-11-06T03:17:26.000Z", "Nov 6, 2025", "3:17 AM");
  assert_ne!(without_clocks(&on), without_clocks(&off));

  // A fixture label in the page text keeps its digits too.
  assert_ne!(
    without_clocks("before Nov 6, 2025, 3:16 AM after"),
    without_clocks("before Nov 6, 2025, 3:17 AM after")
  );

  // A wall-clock row still differs on its name, another attribute and its tag.
  let date = today_date_label();
  let now = SystemTime::now();
  let iso = timefmt::iso_from_system_time(now);
  let base = format!("<div>{}<p>manager</p></div>", session_time_row(&iso, &date, "1:52 PM"));
  for changed in [
    format!("<div>{}<p>worker</p></div>", session_time_row(&iso, &date, "1:52 PM")),
    format!(
      r#"<div data-n="1">{}{}</div>"#,
      session_time_row(&iso, &date, "1:52 PM"),
      "<p>manager</p>"
    ),
    format!("<section>{}<p>manager</p></section>", session_time_row(&iso, &date, "1:52 PM")),
  ] {
    assert_ne!(without_clocks(&base), without_clocks(&changed));
  }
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
