//! The `charliebot screenshots` process tests. Each runs the built `charliebot` on a synthetic evidence directory and
//! feeds the changed paths on stdin.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use charliebot_tasks::web_screenshots::window_sizes;
use serde_json::json;
use tempfile::TempDir;

#[path = "common/stand_in.rs"]
mod stand_in;

/// Writes a PNG whose IHDR chunk carries `width` and `height`, which is all the check reads.
fn write_png(dir: &Path, name: &str, width: u32, height: u32) {
  let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
  bytes.extend_from_slice(&13u32.to_be_bytes());
  bytes.extend_from_slice(b"IHDR");
  bytes.extend_from_slice(&width.to_be_bytes());
  bytes.extend_from_slice(&height.to_be_bytes());
  fs::write(dir.join(name), bytes).expect("the screenshot is written");
}

/// One directory holding `count` PNGs at each window size.
fn evidence_dir(count: usize) -> TempDir {
  let dir = tempfile::tempdir().expect("a temporary directory");
  let indexed_sizes = window_sizes().iter().enumerate();
  for (index, size) in indexed_sizes {
    for copy in 0..count {
      write_png(dir.path(), &format!("shot-{index}-{copy}.png"), size.width, size.height);
    }
  }
  dir
}

/// The names `evidence_dir(count)` writes, in its order.
fn shot_names(count: usize) -> Vec<String> {
  (0..window_sizes().len()).flat_map(|index| (0..count).map(move |copy| format!("shot-{index}-{copy}.png"))).collect()
}

/// A review directory that holds a PR body naming each of `named` and a review record whose review read each of
/// `reads`. The record's reads are the `Read` calls that the check counts.
fn review_of(named: &[String], reads: &[String]) -> TempDir {
  let dir = tempfile::tempdir().expect("a temporary directory");
  let body: String = named.iter().map(|name| format!("- {name}\n")).collect();
  fs::write(dir.path().join("pr-body.md"), body).expect("the PR body is written");
  let mut lines = Vec::new();
  let indexed_reads = reads.iter().enumerate();
  for (index, name) in indexed_reads {
    let id = format!("toolu_{index}");
    let call = json!({"type": "assistant", "message": {"content": [
      {"type": "tool_use", "id": id.clone(), "name": "Read", "input": {"file_path": format!("/evidence/{name}")}}
    ]}});
    let result = json!({"type": "user", "message": {"content": [
      {"type": "tool_result", "tool_use_id": id, "is_error": false, "content": "ok"}
    ]}});
    lines.push(call.to_string());
    lines.push(result.to_string());
  }
  fs::write(dir.path().join("events.ndjson"), lines.join("\n") + "\n").expect("the review record is written");
  dir
}

/// Runs `screenshots check` on the changed paths; with `review`, it names that directory's PR body and review record.
fn check(dir: &Path, changed: &str, review: Option<&Path>) -> Output {
  let mut command = Command::new(env!("CARGO_BIN_EXE_charliebot"));
  command.args(["screenshots", "check", "--dir"]).arg(dir);
  if let Some(review) = review {
    command.arg("--pr-body").arg(review.join("pr-body.md")).arg("--review-record").arg(review.join("events.ndjson"));
  }
  feed(command, changed)
}

/// Runs `command` with the changed paths on its standard input, and returns its output.
fn feed(mut command: Command, changed: &str) -> Output {
  let mut child = command
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .expect("charliebot screenshots check runs");
  std::io::Write::write_all(child.stdin.as_mut().expect("piped stdin"), changed.as_bytes())
    .expect("the changed paths are written");
  child.wait_with_output().expect("the check finishes")
}

fn text(output: &Output) -> String {
  format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
}

/// A listed Rust page source: a served function, then a test module that checks it.
const PAGE: &str = "pub fn served() -> u8 {\n  1\n}\n\n#[cfg(test)]\nmod tests {\n  #[test]\n  fn checks() {\n    \
                    assert_eq!(super::served(), 1);\n  }\n}\n";
const PAGE_PATH: &str = "rust/crates/features/files/src/error_page.rs";

/// Runs `git` in `repo` under a fixed identity and returns its trimmed output. A failed command fails the test.
fn git(repo: &Path, args: &[&str]) -> String {
  let output = Command::new("git")
    .arg("-C")
    .arg(repo)
    .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgSign=false"])
    .args(args)
    .output()
    .expect("git runs");
  assert!(output.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&output.stderr));
  String::from_utf8(output.stdout).expect("git prints UTF-8").trim().to_string()
}

/// A repository whose base commit holds the page source `PAGE`, and the base commit's id.
fn page_repository() -> (TempDir, String) {
  let dir = tempfile::tempdir().expect("a temporary directory");
  git(dir.path(), &["init", "-q"]);
  let file = dir.path().join(PAGE_PATH);
  fs::create_dir_all(file.parent().expect("a file has a parent")).expect("the directory is created");
  fs::write(&file, PAGE).expect("the page source is written");
  git(dir.path(), &["add", "."]);
  git(dir.path(), &["commit", "-q", "-m", "base"]);
  let base = git(dir.path(), &["rev-parse", "HEAD"]);
  (dir, base)
}

/// Commits `text` as the page source on top of HEAD.
fn commit_page(repo: &Path, text: &str) {
  fs::write(repo.join(PAGE_PATH), text).expect("the page source is written");
  git(repo, &["commit", "-q", "-am", "edit"]);
}

/// Runs `screenshots check` in `repo` on its page source, with `--base` naming `base` when it is given.
fn check_repo(repo: &Path, base: Option<&str>) -> Output {
  let mut command = Command::new(env!("CARGO_BIN_EXE_charliebot"));
  command.current_dir(repo).args(["screenshots", "check", "--head", "HEAD"]);
  if let Some(base) = base {
    command.args(["--base", base]);
  }
  feed(command, &format!("{PAGE_PATH}\n"))
}

#[test]
#[ignore = "integration"]
fn a_change_that_touches_no_web_page_passes_without_a_directory() {
  let missing = PathBuf::from("/nonexistent/evidence");
  let output =
    check(&missing, "rust/crates/x/src/lib.rs\nprompts/master.md\nweb/tests/a.test.js\nweb/package.json\n", None);

  assert_eq!(output.status.code(), Some(0), "{}", text(&output));
  assert!(String::from_utf8_lossy(&output.stdout).is_empty());
}

#[test]
#[ignore = "integration"]
fn a_web_page_change_whose_review_read_every_named_screenshot_passes_and_names_the_change() {
  let dir = evidence_dir(2);
  let names = shot_names(2);
  let review = review_of(&names, &names);
  let output = check(dir.path(), "web/static/app.js\n", Some(review.path()));

  assert_eq!(output.status.code(), Some(0), "{}", text(&output));
  assert!(String::from_utf8_lossy(&output.stdout).contains("web page change: 1 path(s)"), "{}", text(&output));
}

#[test]
#[ignore = "integration"]
fn a_rust_page_source_without_a_base_is_a_web_page_change_that_names_itself() {
  let dir = evidence_dir(2);
  let names = shot_names(2);
  let review = review_of(&names, &names);
  let output = check(dir.path(), "rust/crates/features/files/src/error_page.rs\n", Some(review.path()));

  assert_eq!(output.status.code(), Some(0), "{}", text(&output));
  assert!(String::from_utf8_lossy(&output.stdout).contains("web page change: 1 path(s)"), "{}", text(&output));
  assert!(text(&output).contains("no base revision was given"), "{}", text(&output));
}

#[test]
#[ignore = "integration"]
fn an_edit_inside_the_test_module_of_a_rust_page_source_passes_without_evidence() {
  let (repo, base) = page_repository();
  commit_page(repo.path(), &PAGE.replace("assert_eq!(super::served(), 1);", "assert_eq!(super::served(), 2);"));

  let output = check_repo(repo.path(), Some(base.as_str()));

  assert_eq!(output.status.code(), Some(0), "{}", text(&output));
  assert!(output.stdout.is_empty(), "{}", text(&output));
}

#[test]
#[ignore = "integration"]
fn an_edit_to_served_code_of_a_rust_page_source_needs_evidence() {
  let (repo, base) = page_repository();
  commit_page(repo.path(), &PAGE.replace("  1\n}", "  2\n}"));

  let output = check_repo(repo.path(), Some(base.as_str()));

  assert_eq!(output.status.code(), Some(1), "{}", text(&output));
  assert!(text(&output).contains("alter a web page"), "{}", text(&output));
}

#[test]
#[ignore = "integration"]
fn a_test_gate_above_served_code_of_a_rust_page_source_needs_evidence() {
  let (repo, base) = page_repository();
  commit_page(repo.path(), &format!("#[cfg(test)]\n{PAGE}"));

  let output = check_repo(repo.path(), Some(base.as_str()));

  assert_eq!(output.status.code(), Some(1), "{}", text(&output));
  assert!(text(&output).contains("alter a web page"), "{}", text(&output));
}

#[test]
#[ignore = "integration"]
fn a_rust_page_edit_without_a_base_needs_evidence_and_names_the_reason() {
  let (repo, _base) = page_repository();
  commit_page(repo.path(), &PAGE.replace("assert_eq!(super::served(), 1);", "assert_eq!(super::served(), 2);"));

  let output = check_repo(repo.path(), None);

  assert_eq!(output.status.code(), Some(1), "{}", text(&output));
  assert!(text(&output).contains("no base revision was given"), "{}", text(&output));
}

#[test]
#[ignore = "integration"]
fn a_web_page_change_whose_review_missed_a_named_screenshot_exits_1() {
  let dir = evidence_dir(2);
  let names = shot_names(2);
  let review = review_of(&names, &names[1..]);
  let output = check(dir.path(), "web/static/app.js\n", Some(review.path()));

  assert_eq!(output.status.code(), Some(1), "{}", text(&output));
  assert!(text(&output).contains("shows no read of shot-0-0.png"), "{}", text(&output));
}

#[test]
#[ignore = "integration"]
fn a_web_page_change_with_one_screenshot_of_each_size_exits_1() {
  let dir = evidence_dir(1);
  let output = check(dir.path(), "web/static/app.js\n", None);

  assert_eq!(output.status.code(), Some(1), "{}", text(&output));
  assert!(text(&output).contains(&window_sizes()[0].to_string()), "{}", text(&output));
}

#[test]
#[ignore = "integration"]
fn a_web_page_change_with_a_screenshot_of_the_wrong_height_exits_1() {
  let dir = evidence_dir(2);
  let index = window_sizes().iter().position(|size| size.touch).expect("the list names a touch size");
  let size = window_sizes()[index];
  write_png(dir.path(), "wrong.png", size.width, size.height * 2);
  fs::remove_file(dir.path().join(format!("shot-{index}-0.png"))).expect("one real touch-size screenshot is removed");
  let output = check(dir.path(), "prompts/plan_template.html\n", None);

  assert_eq!(output.status.code(), Some(1), "{}", text(&output));
  let printed = text(&output);
  assert!(printed.contains(&format!("{}x{}", size.width, size.height * 2)), "{printed}");
  assert!(printed.contains(&size.to_string()), "{printed}");
}

#[test]
#[ignore = "integration"]
fn resolve_asks_the_live_server_with_its_credential_for_each_session_view() {
  let home = tempfile::tempdir().expect("a temporary profile home");
  // The stand-in knows session `known` only, and returns each request's header lines, which carry the credential.
  let (port, server) = stand_in::serve(4, |path| if path == "/api/sessions/known" { 200 } else { 404 });
  fs::write(home.path().join("config.yaml"), format!("server:\n  port: {port}\n")).expect("the config is written");
  fs::write(home.path().join("credentials.yaml"), "charliebot:\n  access_key: test-key\n")
    .expect("the credentials are written");
  let resolve = |view: &str| {
    Command::new(env!("CARGO_BIN_EXE_charliebot"))
      .env("CHARLIEBOT_HOME", home.path())
      .env_remove("CHARLIEBOT_RUN_TOKEN")
      .env_remove("IMPROVE_LAUNCH_DIR")
      .args(["screenshots", "resolve", view])
      .output()
      .expect("charliebot screenshots resolve runs")
  };

  let known = resolve("View: /?session=known");
  let unknown = resolve("View: /?session=unknown");
  let marked_unknown = resolve("View (not-found): /?session=unknown");
  let marked_known = resolve("View (not-found): /?session=known");

  assert_eq!(known.status.code(), Some(0), "{}", text(&known));
  assert_eq!(unknown.status.code(), Some(1), "{}", text(&unknown));
  assert!(text(&unknown).contains("session unknown is not one"), "{}", text(&unknown));
  assert_eq!(marked_unknown.status.code(), Some(0), "{}", text(&marked_unknown));
  assert_eq!(marked_known.status.code(), Some(1), "{}", text(&marked_known));
  assert!(text(&marked_known).contains("View (not-found)"), "{}", text(&marked_known));
  for request in server.join().expect("the stand-in server finishes") {
    assert!(request.iter().any(|line| line.eq_ignore_ascii_case("authorization: Bearer test-key")), "{request:?}");
  }
}

#[test]
#[ignore = "integration"]
fn sizes_prints_every_window_size() {
  let output = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args(["screenshots", "sizes"])
    .output()
    .expect("charliebot screenshots sizes runs");

  assert_eq!(output.status.code(), Some(0));
  let expected: Vec<String> = window_sizes().iter().map(ToString::to_string).collect();
  assert_eq!(String::from_utf8_lossy(&output.stdout), format!("{}\n", expected.join("\n")));
}
