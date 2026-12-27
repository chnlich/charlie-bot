//! The server's `/token-usage` page reads the seeded ledger of the current data version. The page computes its weeks
//! from the server's clock, and the seeded calls are dated in November 2026, so the check moves them by whole weeks
//! into the calendar week before the one the clock is in. In that week a version 17 home's calls hold a model with no
//! list price: the page answers, lists that model on its not-counted line, and leaves it out of the USD total.

#[allow(dead_code)] // Each check uses part of the shared server module.
mod support;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

use charliebot_mock_home::check::{CheckOutcome, check};
use charliebot_mock_home::usage_ledger::{weeks_to_last_calendar_week, write_shifted_to};
use charliebot_mock_home::{
  DATA_VERSION, DEFAULT_SEED, DataVersion, Language, Shape, generate::generate,
};
use support::Server;
use tempfile::Builder;

const SESSIONS: usize = 3;
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// A GET of `path` on the server, as HTTP/1.0 so the answer carries no chunked framing. Returns the status and body.
fn get(server: &Server, path: &str) -> (u16, String) {
  let mut stream =
    TcpStream::connect(("127.0.0.1", server.port())).expect("the server accepts a connection");
  stream.set_read_timeout(Some(READ_TIMEOUT)).expect("the read timeout is set");
  write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").expect("the request is sent");
  let mut response = String::new();
  stream.read_to_string(&mut response).expect("the response is read");
  let (head, body) = response.split_once("\r\n\r\n").expect("the response has a head");
  let status = head.split_whitespace().nth(1).expect("the status line has a code");
  (status.parse().expect("the status code is a number"), body.to_owned())
}

// The check starts a server and waits for its readiness, so it runs in the integration tier with the minified check.
#[test]
#[ignore = "integration"]
fn the_token_usage_page_lists_a_last_week_model_with_no_list_price_as_not_counted() {
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  assert!(server_bin.is_file(), "the server binary is missing: {}", server_bin.display());
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let root = Builder::new()
    .prefix("token-usage-ledger-")
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");
  let home = root.path().join("home");
  generate(
    &home.join("sessions"),
    SESSIONS,
    DEFAULT_SEED,
    Shape::Default,
    Language::English,
    DATA_VERSION,
  )
  .expect("the current mock home is generated");

  // The server reads its ledger at `usage/ledger.sqlite3`. The generated home's ledger is at its root; this check
  // writes the same calls, moved into the last calendar week, where the server reads them.
  let usage = home.join("usage");
  fs::create_dir_all(&usage).expect("the usage directory is created");
  write_shifted_to(
    &usage.join("ledger.sqlite3"),
    weeks_to_last_calendar_week().expect("the last calendar week"),
    DATA_VERSION,
  )
  .expect("the ledger is written");

  let log = root.path().join("server.log");
  let server = Server::start(root.path(), &home, &log, &server_bin, &repo_root, &[]);
  let (status, body) = get(&server, "/token-usage");
  assert_eq!(status, 200, "the page answers a last week that holds a model with no list price");
  assert!(
    body.contains("no list price, synthetic-model-unpriced:"),
    "the page names the unpriced model on its not-counted line"
  );
}

/// A version 19 serve home answers `/token-usage` with 200 and its Claude Code rows, and `mock-home check` reads the
/// served home back against its manifest: the sessions it lists, its declared files and their sizes, and its total byte
/// count. The server's HOME holds no Claude login directory, so the usage poller reads no credential and calls no
/// endpoint.
#[test]
#[ignore = "integration"]
fn the_token_usage_page_answers_a_version_19_serve_home_and_the_check_reads_it_back() {
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  assert!(server_bin.is_file(), "the server binary is missing: {}", server_bin.display());
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let root = Builder::new()
    .prefix("token-usage-v19-")
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");
  let home = root.path().join("home");
  let sessions = home.join("sessions");
  // Seed 6 at 43 sessions is the smallest serve plan whose roots and children the fixture row needs, the plan that the
  // version 18 fixture test generates.
  generate(&sessions, 43, 6, Shape::ServeTaskTree, Language::English, DataVersion::V19)
    .expect("the version 19 serve home is generated");

  let usage = home.join("usage");
  fs::create_dir_all(&usage).expect("the usage directory is created");
  write_shifted_to(
    &usage.join("ledger.sqlite3"),
    weeks_to_last_calendar_week().expect("the last calendar week"),
    DataVersion::V19,
  )
  .expect("the ledger is written");

  // The server reads its scheduled tasks from `config.d/cron.d` of its home, the directory that a trial fills from the
  // seed's `.cron.d`.
  let cron = home.join("config.d").join("cron.d");
  fs::create_dir_all(&cron).expect("the cron directory is created");
  for entry in fs::read_dir(sessions.join(".cron.d")).expect("the seed's task files are listed") {
    let entry = entry.expect("a task file is listed");
    fs::copy(entry.path(), cron.join(entry.file_name())).expect("the task file is copied");
  }
  // The server seeds the repo's default cron tasks into `config.d/cron.d` at its start, and its startup reconcile binds
  // each unbound default task under the CharlieBot Manager. Those sessions are not in the manifest, so the seeded
  // defaults are bound here first and disabled, as the trial binds them: the reconcile leaves a disabled bound task alone.
  // The sessions directory also holds files and directories that are not sessions, and its listing order depends on the
  // file system.
  let bound = fs::read_dir(&sessions)
    .expect("the sessions are listed")
    .map(|entry| entry.expect("a sessions directory entry is read"))
    .filter(|entry| entry.path().join("metadata.json").is_file())
    .map(|entry| entry.file_name().into_string().expect("a session id is UTF-8"))
    .min()
    .expect("the home holds a session");
  let defaults = [
    ("memory-curator", "handler: disk_sweep"),
    ("usage-ledger", "handler: usage_ledger"),
    ("run_log_compaction", "handler: run_log_compaction"),
    ("taste-extract", "prompt_file: prompts/cron/taste_extract/prompt.md"),
    ("disk-cleanup", "handler: disk_sweep"),
    ("project-wake", "handler: project_wake"),
  ];
  for (name, source) in defaults {
    let body = format!(
      "cron: \"0 0 * * *\"\ntimezone: local\n{source}\nenabled: false\nsession_id: {bound}\n"
    );
    fs::write(cron.join(format!("{name}.yaml")), body).expect("the default task file is written");
  }

  let log = root.path().join("server.log");
  let server = Server::start(root.path(), &home, &log, &server_bin, &repo_root, &[]);
  let (status, body) = get(&server, "/token-usage");
  assert_eq!(status, 200, "the page answers a version 19 home's last week");
  assert!(
    body.contains("claude-sonnet-5-5"),
    "the page shows the Claude Code rows of the last week"
  );

  let outcome = check(&sessions, &server.base()).expect("the check reads the served home");
  assert!(
    matches!(outcome, CheckOutcome::Matches),
    "the served version 19 home matches its manifest"
  );
}
