//! The server's `/token-usage` page reads the seeded version 16 ledger. The page computes its weeks from the server's clock,
//! and the seeded calls are dated in November 2026, so the check moves them by whole weeks into the Pacific week before
//! the one the clock is in. In that week the page's payload holds a USD value for the priced model and the reason code,
//! and no value, for the model with no list price.

#[allow(dead_code)] // Each check uses part of the shared server module.
mod support;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

use charliebot_mock_home::usage_ledger::write_shifted_to;
use charliebot_mock_home::{DATA_VERSION, DEFAULT_SEED, Language, Shape, generate::generate};
use chrono::{Datelike, Days, NaiveDate, Utc};
use serde_json::{Deserializer, Value};
use support::Server;

const SESSIONS: usize = 3;
const PRICED_MODEL: &str = "claude-sonnet-5-5";
const UNPRICED_MODEL: &str = "synthetic-model-unpriced";
const NO_PRICE_REASON: &str = "no_published_price";
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// The Monday of the week the seeded calls start in: they are dated 17 November to 1 December 2026.
fn seeded_monday() -> NaiveDate {
  NaiveDate::from_ymd_opt(2026, 11, 23).expect("a valid date")
}

/// The whole weeks from the seeded Monday to the Pacific Monday before the one the clock is in.
fn weeks_to_last_pacific_week() -> i64 {
  let today = Utc::now().with_timezone(&chrono_tz::America::Los_Angeles).date_naive();
  let this_monday = today - Days::new(u64::from(today.weekday().num_days_from_monday()));
  let last_monday = this_monday - Days::new(7);
  (last_monday - seeded_monday()).num_days() / 7
}

/// A GET of `path` on the server, as HTTP/1.0 so the answer carries no chunked framing. Returns the status and body.
fn get(server: &Server, path: &str) -> (u16, String) {
  let mut stream = TcpStream::connect(("127.0.0.1", server.port())).expect("the server accepts a connection");
  stream.set_read_timeout(Some(READ_TIMEOUT)).expect("the read timeout is set");
  write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").expect("the request is sent");
  let mut response = String::new();
  stream.read_to_string(&mut response).expect("the response is read");
  let (head, body) = response.split_once("\r\n\r\n").expect("the response has a head");
  let status = head.split_whitespace().nth(1).expect("the status line has a code");
  (status.parse().expect("the status code is a number"), body.to_owned())
}

/// The `DATA` object that the page embeds for its script: the payload the page renders its tables from. The
/// minified inline scripts drop the spaces around the `=`, so the declaration is matched without them.
fn embedded_payload(body: &str) -> Value {
  let declared = body.find("const DATA").unwrap_or_else(|| {
    panic!("the page embeds no DATA declaration; its body starts: {}", &body[..body.len().min(400)])
  });
  let rest = &body[declared + "const DATA".len()..];
  let object = rest.trim_start().strip_prefix('=').expect("the DATA declaration has an assignment").trim_start();
  Deserializer::from_str(object)
    .into_iter::<Value>()
    .next()
    .expect("the embedded data is present")
    .expect("the embedded data is JSON")
}

/// The row of the week payload for `model`.
fn row<'a>(week: &'a [Value], model: &str) -> &'a Value {
  week.iter().find(|row| row["model"] == model).unwrap_or_else(|| panic!("the week has no row for {model}"))
}

// The check starts a server and waits for its readiness, so it runs in the integration tier with the minified check.
#[test]
#[ignore = "integration"]
fn the_token_usage_page_prices_the_seeded_ledger_through_the_server() {
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  assert!(server_bin.is_file(), "the server binary is missing: {}", server_bin.display());
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let root = tempfile::Builder::new()
    .prefix("token-usage-ledger-")
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");
  let home = root.path().join("home");
  generate(&home.join("sessions"), SESSIONS, DEFAULT_SEED, Shape::Default, Language::English, DATA_VERSION)
    .expect("the version 16 mock home is generated");

  // The server reads its ledger at `usage/ledger.sqlite3`. The generated home's ledger is at its root; this check
  // writes the same calls, moved into the last Pacific week, where the server reads them.
  let usage = home.join("usage");
  fs::create_dir_all(&usage).expect("the usage directory is created");
  write_shifted_to(&usage.join("ledger.sqlite3"), weeks_to_last_pacific_week()).expect("the ledger is written");

  let log = root.path().join("server.log");
  let server = Server::start(root.path(), &home, &log, &server_bin, &repo_root, &[]);
  let (status, body) = get(&server, "/token-usage");
  assert_eq!(status, 200, "the token usage page is served");

  let payload = embedded_payload(&body);
  let week = payload["week"].as_array().expect("the page's last-week rows are an array");
  let priced = row(week, PRICED_MODEL);
  let unpriced = row(week, UNPRICED_MODEL);
  assert!(priced["usd"].as_f64().is_some_and(|usd| usd > 0.0), "the priced row carries a USD value: {priced}");
  assert!(priced["usd_reason"].is_null(), "the priced row carries no reason: {priced}");
  assert!(unpriced["usd"].is_null(), "the unpriced row carries no USD value: {unpriced}");
  assert_eq!(unpriced["usd_reason"], NO_PRICE_REASON, "the unpriced row carries the no-price reason");
}
