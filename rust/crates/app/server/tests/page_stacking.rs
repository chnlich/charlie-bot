//! The stacked tables of the token-usage and voice-recordings pages at the Fold 8 Ultra's inner-screen widths. The server
//! runs on a mock home with usage ledger rows and voice recordings. Headless Chrome loads each page at 859x826 and at
//! 954x730, both touch sizes of dev/window-sizes.json. A page passes when its tables are stacked, it has no sideways
//! scroll, and each of its links, buttons and audio players lies inside the window's width.
//!
//! The test is `#[ignore = "integration"]`, so the rust-integration job runs it with CHARLIEBOT_TEST_CHROME_BIN set to the
//! Chrome CI finds. It panics when that variable or the server binary is missing, and it never skips.

use std::fs;
use std::path::{Path, PathBuf};

use charliebot_mock_home::generate::generate;
use charliebot_mock_home::usage_ledger::copy_seed_ledger;
use charliebot_mock_home::{DATA_VERSION, Language, Shape};
use serde_json::Value;

#[allow(dead_code)] // Each check uses part of the shared server and browser modules.
mod support;
use support::Server;
use support::chrome::{Browser, chrome_binary};

const ACCESS_KEY: &str = "page-stacking-check-key";
/// The serve shape seeds the voice recordings and the usage ledger. Its fixture needs two open tasks, which at 43 sessions
/// depends on the seed; seed 6 is the one the improve tests generate their serve home with.
const SESSIONS: usize = 43;
const SEED: u64 = 6;
/// The audio players of the live recordings page at the device recheck, which the mock home must match. The generator
/// seeds fewer recordings, so `add_recordings_to_reach` copies them up to this count.
const RECORDINGS: usize = 49;
/// The Fold 8 Ultra's inner-screen sizes, as dev/window-sizes.json names them.
const FOLD_SIZES: [(u32, u32); 2] = [(859, 826), (954, 730)];
/// The pages whose tables stack at these widths, with their paths.
const PAGES: [(&str, &str); 2] =
  [("token-usage", "/token-usage"), ("voice-recordings", "/voice-recordings")];
/// The title of each session that holds voice recordings. The recordings page shows a session's name on one unwrapped
/// line, which sets the minimum width of the table's first column, and a live session's title runs longer than the
/// generator's names.
const RECORDING_TITLE: &str =
  "Voice input on the Fold 8 Ultra: recordings, transcripts and playback check";

/// The page's sideways scroll, its window's width, its table rows and audio players, the number of its tables that still
/// show their header (a stacked table hides it), and each visible link, button and audio player that lies past the
/// window's left or right edge.
const MEASURE: &str = r#"(() => {
  const root = document.documentElement;
  const width = root.clientWidth;
  const controls = [...document.querySelectorAll('a[href], button, audio')]
    .map((el) => ({tag: el.tagName.toLowerCase(), text: el.textContent.trim().slice(0, 40), box: el.getBoundingClientRect()}))
    .filter(({box}) => box.width > 0 && box.height > 0);
  const unstacked = [...document.querySelectorAll('table.data')]
    .filter((table) => table.offsetParent !== null && table.tHead && table.tHead.getBoundingClientRect().height > 0);
  return {
    overflow: root.scrollWidth - root.clientWidth,
    width,
    rows: document.querySelectorAll('table.data tbody tr').length,
    audio: document.querySelectorAll('audio').length,
    unstacked: unstacked.length,
    controls: controls.length,
    outside: controls
      .filter(({box}) => box.left < 0 || box.right > width)
      .map(({tag, text, box}) => `${tag} "${text}" from ${Math.round(box.left)} to ${Math.round(box.right)}`),
  };
})()"#;

/// Gives each session that holds voice recordings the recording title. See `RECORDING_TITLE`.
fn give_recording_sessions_titles(sessions: &Path) {
  for entry in fs::read_dir(sessions).expect("the sessions directory is read") {
    let dir = entry.expect("a sessions directory entry is read").path();
    if !dir.join("voice").is_dir() {
      continue;
    }
    let metadata_path = dir.join("metadata.json");
    let text = fs::read_to_string(&metadata_path).expect("the session metadata is read");
    let mut metadata: Value = serde_json::from_str(&text).expect("the session metadata is JSON");
    metadata["name"] = Value::String(RECORDING_TITLE.to_owned());
    fs::write(&metadata_path, metadata.to_string()).expect("the session metadata is written");
  }
}

/// Copies the recordings the generator seeded until the home holds `count`. A copy keeps its WAV, transcript and `.json`
/// parts, takes a new run id and carries that id in its parts, so the page lists each copy as its own recording.
fn add_recordings_to_reach(sessions: &Path, count: usize) {
  let mut parts = Vec::new();
  for session in fs::read_dir(sessions).expect("the sessions directory is read") {
    let voice = session.expect("a sessions directory entry is read").path().join("voice");
    if !voice.is_dir() {
      continue;
    }
    for file in fs::read_dir(&voice).expect("the voice directory is read") {
      let path = file.expect("a voice directory entry is read").path();
      if path.extension().is_some_and(|ext| ext == "json") {
        parts.push(path);
      }
    }
  }
  parts.sort();
  assert!(!parts.is_empty(), "the mock home seeds no recordings to copy");
  for (copy, source) in (parts.len()..count).zip(parts.iter().cycle()) {
    let dir = source.parent().expect("a recording's parts have a directory");
    let stem =
      source.file_stem().and_then(|stem| stem.to_str()).expect("a recording's stem is UTF-8");
    let stamp = stem.rsplit_once('_').expect("a recording's stem ends in its run id").0;
    let run_id = format!("{:08x}", 0xf000_0000_u32 + copy as u32);
    let copy_stem = format!("{stamp}_{run_id}");
    for kind in ["wav", "txt"] {
      let from = dir.join(format!("{stem}.{kind}"));
      if from.is_file() {
        fs::copy(&from, dir.join(format!("{copy_stem}.{kind}")))
          .expect("the recording's file is copied");
      }
    }
    let text = fs::read_to_string(source).expect("the recording's parts are read");
    let mut recording: Value = serde_json::from_str(&text).expect("the recording's parts are JSON");
    recording["run_id"] = Value::String(run_id);
    fs::write(dir.join(format!("{copy_stem}.json")), recording.to_string())
      .expect("the recording's parts are written");
  }
}

#[test]
#[ignore = "integration"]
fn the_usage_and_recordings_tables_stack_within_the_window_at_the_fold_inner_screen() {
  let chrome = chrome_binary();
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  assert!(server_bin.is_file(), "the server binary is missing: {}", server_bin.display());
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let root = tempfile::Builder::new()
    .prefix("page-stacking-")
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the server home is created");
  generate(
    &home.join("sessions"),
    SESSIONS,
    SEED,
    Shape::ServeTaskTree,
    Language::English,
    DATA_VERSION,
  )
  .expect("the mock home is generated");
  give_recording_sessions_titles(&home.join("sessions"));
  add_recordings_to_reach(&home.join("sessions"), RECORDINGS);
  // The usage page reads the ledger under the home, where a trial copies the seed's ledger, moved into the last week.
  let ledger = home.join("usage").join("ledger.sqlite3");
  fs::create_dir_all(ledger.parent().expect("the ledger has a directory"))
    .expect("the usage directory is created");
  copy_seed_ledger(&home.join("sessions"), &ledger).expect("the usage ledger is copied");
  fs::write(home.join("credentials.yaml"), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))
    .expect("the credentials are written");
  let server = Server::start(
    root.path(),
    &home,
    &root.path().join("server.log"),
    &server_bin,
    &repo_root,
    &[],
  );

  for (width, height) in FOLD_SIZES {
    // Each window has its own Chrome profile, so a window's profile never carries another window's state.
    let dir = root.path().join(format!("{width}x{height}"));
    fs::create_dir_all(&dir).expect("the window's directory is created");
    let mut browser = Browser::launch(&chrome, &dir, width, height, true);
    for (name, path) in PAGES {
      browser.open(&server.base(), path, ACCESS_KEY);
      // The usage page's tables lie in a closed section; a closed table has no layout to measure.
      browser.evaluate("document.querySelectorAll('details').forEach((d) => { d.open = true; })");
      let measured = browser.evaluate(MEASURE);
      let at = format!("{name} at {width}x{height}");
      assert!(measured["rows"].as_u64() > Some(0), "{at} shows no table rows: {measured}");
      if name == "voice-recordings" {
        assert_eq!(
          measured["audio"].as_u64(),
          Some(RECORDINGS as u64),
          "{at} does not show the live page's audio players: {measured}"
        );
      }
      assert_eq!(
        measured["unstacked"], 0,
        "{at} keeps a table's columns, so the stacking breakpoint does not apply: {measured}"
      );
      assert_eq!(measured["overflow"], 0, "{at} scrolls sideways: {measured}");
      assert!(
        measured["outside"].as_array().is_some_and(Vec::is_empty),
        "{at} has controls past the window's edge: {measured}"
      );
    }
  }
}
