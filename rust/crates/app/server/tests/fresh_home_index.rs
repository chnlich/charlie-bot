//! `GET /` on a fresh profile home renders the page with HTTP 200, and a usage ledger that cannot be read hides the
//! usage strip without failing the page. A release serves its pages from its own web tree, and a release without one
//! serves them from the runtime clone.

use std::fs;
use std::fs::Permissions;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_core::utc_datetime::UtcDateTime;
use serde_json::json;
use serde_yaml::Value;
use tempfile::{Builder, TempDir};

#[allow(dead_code)] // Each check uses part of the shared server module.
mod support;
use support::Server;

const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// One Claude login, Codex and OpenCode: the three providers the usage panel reads on a fresh home.
const FRESH_BACKENDS: &str = "backends:\n  options:\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      model: claude-fable-5-1\n    - id: claude-opus\n      label: Synthetic Opus\n      type: cc-claude\n      model: claude-opus-5\n    - id: claude-fable\n      label: Synthetic Fable\n      type: cc-claude\n      model: claude-fable-5-1\n    - id: codex-luna\n      label: Codex Luna\n      type: codex\n      model: gpt-6-luna\n    - id: opencode-x\n      label: OpenCode\n      type: opencode\n      model: org/model\n  calls:\n    new_session: claude-synthetic\n";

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

fn write_session(home: &Path, id: &str) {
  let dir = home.join("sessions").join(id);
  fs::create_dir_all(dir.join("data")).expect("the session directory is created");
  fs::write(
    dir.join(METADATA_FILE_NAME),
    json!({"id": id, "name": id, "profile": "worker"}).to_string(),
  )
  .expect("the session metadata is written");
  fs::write(dir.join("data/chat_events.jsonl"), "").expect("the session event log is created");
}

/// A server over a new home, with one session when `with_session` holds and the usage ledger `ledger` when given.
/// The returned directory holds the server log and stays alive with the server.
fn start(with_session: bool, ledger: Option<&str>) -> (TempDir, PathBuf, Server) {
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let root = Builder::new()
    .prefix("fresh-home-index-")
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the fresh home is created");
  if with_session {
    write_session(&home, "sess-fresh");
  }
  if let Some(text) = ledger {
    fs::create_dir_all(home.join("state")).expect("the state directory is created");
    fs::write(home.join("state/quota_ledger.json"), text).expect("the usage ledger is written");
  }
  let log = root.path().join("server.log");
  let server = Server::start_with_backends(
    root.path(),
    &home,
    &log,
    &server_bin,
    &repo_root,
    &[],
    FRESH_BACKENDS,
  );
  (root, log, server)
}

/// The server log's lines that mention `needle`.
fn log_lines(log: &Path, needle: &str) -> Vec<String> {
  fs::read_to_string(log)
    .unwrap_or_default()
    .lines()
    .filter(|line| line.contains(needle))
    .map(str::to_owned)
    .collect()
}

#[test]
#[ignore = "integration"]
fn a_fresh_profile_home_renders_the_index_page_with_200() {
  for with_session in [false, true] {
    let (_root, log, server) = start(with_session, None);
    for gap in [Duration::ZERO, Duration::from_secs(3)] {
      thread::sleep(gap);
      let (status, body) = get(&server, "/");
      assert_eq!(
        status,
        200,
        "with_session={with_session}: GET / body: {:?}",
        body.get(..body.len().min(300))
      );
      if with_session {
        assert!(
          body.contains("id=\"ext-usage-initial\""),
          "a session's page shows the usage strip"
        );
      }
    }
    assert!(
      log_lines(&log, "status=500").is_empty(),
      "no request failed: {:?}",
      log_lines(&log, "status=500")
    );
    assert!(
      log_lines(&log, "ext_usage_initial_failed").is_empty(),
      "the strip read succeeds on a fresh home"
    );
    assert!(
      log_lines(&log, "Exception in ASGI application").is_empty(),
      "no page raised an exception"
    );
    drop(server);
  }
}

#[test]
#[ignore = "integration"]
fn an_unreadable_usage_ledger_hides_the_strip_and_the_page_still_renders() {
  for with_session in [false, true] {
    let (_root, log, server) = start(with_session, Some("{"));
    let (status, body) = get(&server, "/");
    assert_eq!(
      status,
      200,
      "with_session={with_session}: GET / body: {:?}",
      body.get(..body.len().min(300))
    );
    assert!(!body.contains("id=\"ext-usage-initial\""), "a failed read omits the inline payload");
    // The welcome page, which a home without a session shows, carries no strip element to hide.
    if with_session {
      assert!(
        body.contains("id='ext-usage-strip' class='hidden "),
        "a failed read hides the strip"
      );
    }

    let failed = log_lines(&log, "ext_usage_initial_failed");
    assert!(!failed.is_empty(), "the failed read is logged");
    assert!(
      failed
        .iter()
        .any(|line| line.contains("quota_ledger.json") && line.contains("EOF while parsing")),
      "the log names the real error, not a bare variant: {failed:?}"
    );
    assert!(log_lines(&log, "status=500").is_empty(), "the page does not fail");
    drop(server);
  }
}

#[test]
#[ignore = "integration"]
fn stored_quota_readings_are_on_the_first_page_and_the_first_api_answer() {
  let (root, home, log) = new_home("stored-readings");
  write_session(&home, "sess-stored");
  let now = UtcDateTime::now().to_str();
  let reading = |provider: &str| {
    json!({"provider": provider, "account": "main", "fetched_at": now, "windows": [
      {"window_minutes": 300, "utilization": 11.0, "resets_at": "2999-01-01T00:00:00Z"},
      {"window_minutes": 10080, "utilization": 0.0, "resets_at": "2999-01-01T00:00:00Z"},
    ]})
  };
  fs::create_dir_all(home.join("state")).expect("the state directory is created");
  fs::write(
    home.join("state/quota_readings.json"),
    json!({"claude:main": reading("claude"), "codex:main": reading("codex")}).to_string(),
  )
  .expect("the stored readings are written");
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let server = Server::start_with_backends(
    root.path(),
    &home,
    &log,
    &server_bin,
    &repo_root,
    &[],
    FRESH_BACKENDS,
  );

  let (status, page) = get(&server, "/");
  assert_eq!(status, 200);
  let (status, body) = get(&server, "/api/ext-usage");
  assert_eq!(status, 200);
  let body: serde_json::Value = serde_json::from_str(&body).expect("the body is JSON");
  for key in ["claude:main", "codex:main"] {
    assert_eq!(body["providers"][key]["windows"][0]["utilization"], 11.0, "{body}");
  }
  assert_eq!(body["quota"]["percent"], 89, "{body}");
  assert!(page.contains("\"utilization\":11.0"), "the first page carries the stored reading");
}

/// Copies the tree at `from` to `to`, creating each directory on the way.
fn copy_tree(from: &Path, to: &Path) {
  fs::create_dir_all(to).expect("the copied directory is created");
  for entry in fs::read_dir(from).expect("the source directory is read") {
    let entry = entry.expect("the source entry is read");
    let target = to.join(entry.file_name());
    if entry.file_type().expect("the entry type is read").is_dir() {
      copy_tree(&entry.path(), &target);
    } else {
      fs::copy(entry.path(), &target).expect("the file is copied");
    }
  }
}

/// A runtime clone at `clone`: its web tree is a copy that a test may change, and each other top-level entry of the
/// checkout is a link to the checkout's entry, which the server reads and the test never changes. `.git` stays out, so
/// the clone is not a repository.
fn runtime_clone(checkout: &Path, clone: &Path) {
  fs::create_dir_all(clone).expect("the clone directory is created");
  copy_tree(&checkout.join("web"), &clone.join("web"));
  for entry in fs::read_dir(checkout).expect("the checkout is read") {
    let name = entry.expect("the checkout entry is read").file_name();
    if name == "web" || name == ".git" {
      continue;
    }
    std::os::unix::fs::symlink(checkout.join(&name), clone.join(&name))
      .expect("the checkout entry is linked");
  }
}

/// A release directory with a copy of the server binary and the agent CLI it requires beside it. The CLI is a stub:
/// these tests start no agent. Returns the binary's path.
fn install_release_binary(release: &Path) -> PathBuf {
  fs::create_dir_all(release).expect("the release directory is created");
  let binary = release.join("charliebot-server");
  fs::copy(env!("CARGO_BIN_EXE_charliebot-server"), &binary).expect("the release binary is copied");
  let cli = release.join("charliebot");
  fs::write(&cli, "#!/bin/sh\nexit 0\n").expect("the agent CLI stub is written");
  fs::set_permissions(&cli, Permissions::from_mode(0o755))
    .expect("the agent CLI stub is made executable");
  binary
}

/// A released server reads its web files from its release, so the runtime clone can move to a newer main without
/// changing the page. The release is a directory with a copy of the server binary and the web tree of its commit, as
/// scripts/release.sh installs them. The clone holds the same web tree, then changes one file that the inline script
/// table covers, as a checkout of a newer main does.
#[test]
#[ignore = "integration"]
fn a_released_server_keeps_the_index_page_when_the_runtime_clone_moves() {
  let checkout = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let root = Builder::new()
    .prefix("served-web-release-")
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");
  let release = root.path().join("release");
  let clone = root.path().join("clone");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  let binary = install_release_binary(&release);
  copy_tree(&checkout.join("web"), &release.join("web"));
  runtime_clone(&checkout, &clone);
  let log = root.path().join("server.log");
  let server = Server::start(root.path(), &home, &log, &binary, &clone, &[]);
  let (status, body) = get(&server, "/");
  assert_eq!(
    status,
    200,
    "before the clone moves: GET / body: {:?}",
    body.get(..body.len().min(300))
  );

  let covered = clone.join("web/static/js/chat/pending-send.js");
  let source = fs::read_to_string(&covered).expect("the clone's covered script is read");
  fs::write(&covered, format!("{source}\n// an edit of a newer main\n"))
    .expect("the clone's covered script is written");

  let (status, body) = get(&server, "/");
  assert_eq!(
    status,
    200,
    "after the clone moves: GET / body: {:?}",
    body.get(..body.len().min(300))
  );
  assert!(
    log_lines(&log, "changed after the minified inline script table").is_empty(),
    "the page reads no web file from the clone"
  );
  drop(server);
}

/// A release installed without a web tree, as a release from before the tree shipped, serves the runtime clone's pages:
/// the server reads the web tree beside its binary only when one is there. The startup log names the root it serves.
#[test]
#[ignore = "integration"]
fn a_release_without_a_web_tree_serves_the_runtime_clone() {
  let checkout = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let root = Builder::new()
    .prefix("served-web-no-tree-")
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");
  let release = root.path().join("release");
  let clone = root.path().join("clone");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the home is created");
  let binary = install_release_binary(&release);
  runtime_clone(&checkout, &clone);
  let log = root.path().join("server.log");
  let server = Server::start(root.path(), &home, &log, &binary, &clone, &[]);
  let (status, body) = get(&server, "/");
  assert_eq!(status, 200, "GET / body: {:?}", body.get(..body.len().min(300)));
  let served = log_lines(&log, "web_root_served");
  assert!(
    served.iter().any(|line| line.contains(&clone.display().to_string())),
    "the startup log names the clone as the web root: {served:?}"
  );
  drop(server);
}

/// The one backend option a minimal home names: the server refuses to start with an empty `backends` list.
const ONE_BACKEND: &str = "backends:\n  options:\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      model: claude-fable-5-1\n  calls:\n    new_session: claude-synthetic\n";

/// The config a fresh install ships, relative to the repository root.
const EXAMPLE_CONFIG: &str = "configs/config.example.yaml";

/// The pages that a minimal instance serves. Each one shows only what the instance configured.
const MINIMAL_PAGES: [&str; 6] =
  ["/", "/home", "/host-auth", "/token-usage", "/voice-recordings", "/api/cron/tasks"];

/// The zone names that the product shipped as its default.
const PACIFIC_NAMES: [&str; 4] = ["America/Los_Angeles", "Pacific", "PST", "PDT"];

/// The message a voice backend without a config entry prints, in the startup log and on the voice menu.
const UNCONFIGURED: &str = "is not configured in config.yaml";

/// A new home under a new root. The root holds the server log.
fn new_home(name: &str) -> (TempDir, PathBuf, PathBuf) {
  let root = Builder::new()
    .prefix(name)
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the fresh home is created");
  let log = root.path().join("server.log");
  (root, home, log)
}

/// Whether `text` holds `needle` as a whole word, so that a token which only contains its letters does not count.
fn has_word(text: &str, needle: &str) -> bool {
  let is_word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
  text.match_indices(needle).any(|(at, _)| {
    let before = text[..at].chars().next_back();
    let after = text[at + needle.len()..].chars().next();
    !is_word(before) && !is_word(after)
  })
}

/// Whether `text` names an unconfigured voice backend by id: `voice.backends.<id> is not configured in config.yaml`.
/// The page script holds the same sentence with the id joined in at run time. That names no backend, so only a
/// sentence that carries an id counts.
fn names_unconfigured_backend(text: &str) -> bool {
  const PREFIX: &str = "voice.backends.";
  let sentence = format!(" {UNCONFIGURED}");
  text.match_indices(PREFIX).any(|(at, _)| {
    let rest = &text[at + PREFIX.len()..];
    let id_len = rest
      .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
      .unwrap_or(rest.len());
    id_len > 0 && rest[id_len..].starts_with(sentence.as_str())
  })
}

/// The first `needs <section>.<key>` phrase in `text`, the form that a missing voice credential prints.
fn needs_phrase(text: &str) -> Option<&str> {
  text.match_indices("needs ").find_map(|(at, _)| {
    let rest = &text[at + "needs ".len()..];
    let token = rest.split(|c: char| !(c.is_ascii_lowercase() || c == '_' || c == '.')).next()?;
    let (section, key) = token.split_once('.')?;
    (!section.is_empty() && !key.is_empty()).then_some(token)
  })
}

/// Rules 2 to 4 on one home: the startup log, and each page in `MINIMAL_PAGES`. Rule 1 holds when the server starts.
fn check_minimal_home(server: &Server, log: &Path, zone_names: &[&str], home_name: &str) {
  let startup = fs::read_to_string(log).unwrap_or_default();
  let errors = log_lines(log, "[error");
  assert!(errors.is_empty(), "{home_name}: the startup log has an error line: {errors:?}");
  assert!(
    !startup.contains(UNCONFIGURED),
    "{home_name}: the startup log names an unconfigured option"
  );
  assert_eq!(needs_phrase(&startup), None, "{home_name}: the startup log names a missing key");
  for path in MINIMAL_PAGES {
    let (status, body) = get(server, path);
    assert_eq!(status, 200, "{home_name}: GET {path}");
    assert!(
      !names_unconfigured_backend(&body),
      "{home_name}: GET {path} names an unconfigured option"
    );
    assert_eq!(needs_phrase(&body), None, "{home_name}: GET {path} names a missing key");
    // A template global is a function: printing it without a call puts its Rust type name in the page.
    assert!(
      !body.contains("{{closure}}"),
      "{home_name}: GET {path} prints an uncalled template global"
    );
    for name in zone_names {
      assert!(
        !has_word(&body, name),
        "{home_name}: GET {path} names the zone {name:?}, which it did not configure"
      );
    }
  }
}

/// `example` with its server port set to `port`. The example names its port on one line.
fn with_port(example: &str, port: u16) -> String {
  let line = "\n  port: 18498\n";
  assert_eq!(example.matches(line).count(), 1, "the example names its server port once");
  example.replacen(line, &format!("\n  port: {port}\n"), 1)
}

#[test]
#[ignore = "integration"]
fn a_minimal_home_names_no_unconfigured_option() {
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  // The zone that the host itself runs in is shown legitimately, so the other zones' names are checked on hosts
  // outside Los Angeles, where the Pacific default would show.
  let host_zone = charliebot_core::instance_zone::zone_of_localtime(Path::new("/etc/localtime"))
    .expect("the host zone resolves");
  let zone_names: &[&str] = if host_zone == "America/Los_Angeles" { &[] } else { &PACIFIC_NAMES };

  let (root, home, log) = new_home("minimal");
  let server = Server::start_with_backends(
    root.path(),
    &home,
    &log,
    &server_bin,
    &repo_root,
    &[],
    ONE_BACKEND,
  );
  check_minimal_home(&server, &log, zone_names, "minimal");
  drop(server);

  let example =
    fs::read_to_string(repo_root.join(EXAMPLE_CONFIG)).expect("the example config is read");
  let (root, home, log) = new_home("example");
  let server =
    Server::start_with_config(root.path(), &home, &log, &server_bin, &repo_root, &[], |port| {
      with_port(&example, port)
    });
  check_minimal_home(&server, &log, zone_names, "example");
  drop(server);
}

/// The ids under `voice.backends` in a config's text, in the order the config lists them.
fn voice_backend_ids(config: &str) -> Vec<String> {
  let parsed: Value = serde_yaml::from_str(config).expect("the config parses as YAML");
  let backends = parsed.get("voice").and_then(|voice| voice.get("backends"));
  backends
    .and_then(Value::as_mapping)
    .into_iter()
    .flatten()
    .map(|(id, _)| id.as_str().expect("a backend id is a string").to_owned())
    .collect()
}

/// The shipped config names no voice backend, and a config that lists one under `voice.backends` names it.
#[test]
fn the_example_config_names_no_voice_backend() {
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let example =
    fs::read_to_string(repo_root.join(EXAMPLE_CONFIG)).expect("the example config is read");
  assert_eq!(
    voice_backend_ids(&example),
    Vec::<String>::new(),
    "a fresh install names no voice backend"
  );
  let empty = "\n  backends: {}\n";
  assert_eq!(example.matches(empty).count(), 1, "the example lists no backend under voice");
  let with_gemini = example.replacen(
    empty,
    "\n  backends:\n    gemini:\n      label: Gemini\n      model: models/synthetic\n      credential: gemini.api_key\n",
    1,
  );
  assert_eq!(voice_backend_ids(&with_gemini), ["gemini"], "an instance that lists gemini names it");
}

#[test]
#[ignore = "integration"]
fn switch_opens_common_pages_at_three_sizes() {
  use charliebot_shell_harness as harness;
  use harness::Sandbox;
  let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
  let server_bin = root.path().join("charliebot-server");
  fs::hard_link(env!("CARGO_BIN_EXE_charliebot-server"), &server_bin).unwrap();
  harness::write_executable(&root.path().join("charliebot"), "#!/bin/sh\nexit 1\n");
  let home = root.path().join("home");
  write_session(&home, "sess-fresh");
  let key = "synthetic-page-key";
  fs::write(home.join("credentials.yaml"), format!("charliebot:\n  access_key: {key}\n")).unwrap();
  let repo = harness::repo_root();
  let server =
    Server::start(root.path(), &home, &root.path().join("server.log"), &server_bin, &repo, &[]);
  let shots = root.path().join("shots");
  let sandbox = Sandbox::new();
  let mut command = harness::command(repo.join("scripts/live-capture.sh"), &sandbox.env());
  command
    .env("CHARLIEBOT_HOME", &home)
    .env("CHARLIEBOT_REPO_ROOT", &repo)
    .env("CHARLIEBOT_ACCESS_KEY", key)
    .arg(server.port().to_string())
    .arg(&shots);
  let start = Instant::now();
  let run = harness::run(&mut command);
  eprintln!("live pages in {:?}: {}", start.elapsed(), run.describe());
  assert_eq!(run.code, 0, "{}", run.describe());
  for name in
    ["index", "session", "token-usage", "voice-recordings", "host-auth", "home", "diff", "explain"]
  {
    for size in ["1920x955", "859x826", "411x830"] {
      assert!(shots.join(format!("{name}-{size}.png")).is_file());
    }
  }
}
