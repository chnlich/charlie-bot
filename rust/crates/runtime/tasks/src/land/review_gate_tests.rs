//! The caller check of a web page landing: only the task's review run lands a web page change, with its own token.

use std::fs;
use std::path::Path;
use std::process::Command;

use charliebot_core::config::sessions_dir_in;
use charliebot_core::run_token::{self, RunTokenClaims};
use charliebot_services::RuntimeHooks;
use charliebot_shell_harness::write_executable;
use charliebot_store::run_logs::RAW_LOG_NAME;
use charliebot_store::{layout, run_records};

use super::review_gate::SCREENSHOTS_LANDING_ENV;
use super::status_post;
use super::write_credential::{StatusRoute, TokenCommands, route_for, status_route};
use crate::land_queue::{Change, Pushed, Site};
use crate::landing_caller::require_review_caller;

const ACCESS_KEY: &str = "synthetic-key";

/// A home whose operator key verifies tokens, and one session with one run of `kind`, with the token that names it.
fn home_with_run(kind: &str) -> (tempfile::TempDir, String) {
  let home = tempfile::tempdir().unwrap();
  fs::write(
    home.path().join("credentials.yaml"),
    format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
  )
  .unwrap();
  let session_dir = sessions_dir_in(home.path()).join("synthetic-session");
  fs::create_dir_all(&session_dir).unwrap();
  fs::write(
    layout::metadata_path(&session_dir),
    r#"{"schema_version":2,"id":"synthetic-session","name":"synthetic","profile":"worker"}"#,
  )
  .unwrap();
  let run_dir = layout::runs_dir(&session_dir).join("synthetic-run");
  fs::create_dir_all(&run_dir).unwrap();
  let record =
    format!(r#"{{"id":"synthetic-run","session_id":"synthetic-session","kind":"{kind}"}}"#);
  fs::write(run_dir.join(run_records::RUN_METADATA_NAME), record).unwrap();
  let claims = RunTokenClaims {
    session_id: "synthetic-session".to_string(),
    run_id: "synthetic-run".to_string(),
    agent: "worker".to_string(),
  };
  let token = run_token::sign_run_token(&claims, ACCESS_KEY).unwrap();
  (home, token)
}

#[test]
fn a_web_page_landing_without_a_token_is_refused() {
  let home = tempfile::tempdir().unwrap();
  let error =
    require_review_caller(home.path(), None).expect_err("a call with no token is refused");
  assert!(format!("{error:#}").contains("carries no token"), "{error:#}");
}

/// An implement task's work run lands nothing that changes a web page: only its review run does.
#[test]
fn a_web_page_landing_from_a_work_run_is_refused() {
  let (home, token) = home_with_run("work");
  let error = require_review_caller(home.path(), Some(&token)).expect_err("a work run is refused");
  assert!(format!("{error:#}").contains("only the task's review run lands one"), "{error:#}");
}

/// The review run lands a web page change, and the check reads its raw event stream for the screenshot reads.
#[test]
fn a_web_page_landing_from_the_review_run_names_its_event_stream() {
  let (home, token) = home_with_run("review");
  let stream = require_review_caller(home.path(), Some(&token)).expect("the review run may land");
  let session_dir = sessions_dir_in(home.path()).join("synthetic-session");
  assert_eq!(stream, layout::runs_dir(&session_dir).join("synthetic-run").join(RAW_LOG_NAME));
}

/// Runs git in `dir` with a synthetic identity, and returns its trimmed stdout; a failing git call fails the test.
pub(super) fn git_in(dir: &Path, args: &[&str]) -> String {
  let output = Command::new("git")
    .args([
      "-c",
      "user.name=synthetic",
      "-c",
      "user.email=synthetic@example.invalid",
      "-c",
      "commit.gpgsign=false",
    ])
    .args(args)
    .current_dir(dir)
    .output()
    .expect("git runs");
  assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
  String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// The queued push hands git the landing record in its environment: the push hook reads CHARLIEBOT_SCREENSHOTS_LANDING
/// from the process git runs in.
#[tokio::test]
async fn the_queued_push_gives_the_push_hook_the_landing_record() {
  let root = tempfile::tempdir().unwrap();
  let origin = root.path().join("origin.git");
  let work = root.path().join("work");
  git_in(root.path(), &["init", "--bare", "-q", origin.to_str().unwrap()]);
  git_in(root.path(), &["init", "-q", work.to_str().unwrap()]);
  git_in(&work, &["remote", "add", "origin", origin.to_str().unwrap()]);
  fs::write(work.join("seed.txt"), "seed\n").unwrap();
  git_in(&work, &["add", "seed.txt"]);
  git_in(&work, &["commit", "-q", "-m", "seed"]);
  let seen = root.path().join("hook-landing.txt");
  write_executable(
    &work.join(".git/hooks/pre-push"),
    format!("#!/bin/sh\nprintf '%s' \"$CHARLIEBOT_SCREENSHOTS_LANDING\" > '{}'\n", seen.display()),
  );
  let head = git_in(&work, &["rev-parse", "HEAD"]);

  let pushed = Site::new(work.clone())
    .push(
      &[Change::Create { refname: "refs/heads/topic".to_string(), new: head }],
      &[(SCREENSHOTS_LANDING_ENV, "/synthetic/landing.json")],
    )
    .await
    .expect("the queued push runs");

  assert_eq!(pushed, Pushed::Done);
  assert_eq!(fs::read_to_string(&seen).unwrap(), "/synthetic/landing.json");
}

const STATUS_BASE_ENV: &str = "CHARLIEBOT_TEST_STATUS_BASE";
const STATUS_TOKEN_COMMAND_ENV: &str = "CHARLIEBOT_TEST_STATUS_TOKEN_COMMAND";
const STATUS_SHA_ENV: &str = "CHARLIEBOT_TEST_STATUS_SHA";

/// The status is written with no `gh` on PATH. This test starts its child under a PATH whose only `gh` refuses every
/// call and records it; the child posts the status to a stand-in GitHub, which must receive the POST.
#[test]
#[ignore = "integration"]
fn the_screenshots_status_is_written_with_no_gh_on_path() {
  let root = tempfile::tempdir().unwrap();
  let refusing = root.path().join("refusing-gh");
  fs::create_dir(&refusing).unwrap();
  let gh_calls = root.path().join("gh-calls.txt");
  write_executable(
    &refusing.join("gh"),
    format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 1\n", gh_calls.display()),
  );
  let token_command = root.path().join("token-command");
  write_executable(&token_command, "#!/bin/sh\nprintf 'synthetic-token\\n'\n");
  let sha = "c".repeat(40);
  let (base, request) = status_post::serve_once(
    "HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
  );

  let child = Command::new(std::env::current_exe().unwrap())
    .args(["--exact", "land::review_gate_tests::screenshots_status_child"])
    .env(STATUS_BASE_ENV, &base)
    .env(STATUS_TOKEN_COMMAND_ENV, &token_command)
    .env(STATUS_SHA_ENV, &sha)
    .env("PATH", format!("{}:/usr/bin:/bin", refusing.display()))
    .output()
    .expect("the status child runs");
  assert!(
    child.status.success(),
    "{}{}",
    String::from_utf8_lossy(&child.stdout),
    String::from_utf8_lossy(&child.stderr)
  );

  let request = request.join().expect("the stand-in GitHub finishes");
  assert!(request.starts_with(&format!("POST /repos/owner/repo/statuses/{sha} ")), "{request}");
  assert!(request.contains("\"state\":\"success\""), "{request}");
  assert!(
    !gh_calls.exists(),
    "gh was called on the status path: {}",
    fs::read_to_string(&gh_calls).unwrap_or_default()
  );
}

/// The child of `the_screenshots_status_is_written_with_no_gh_on_path`. It writes the status only under that test's
/// environment and passes as a plain test otherwise.
#[tokio::test]
async fn screenshots_status_child() {
  let Some(base) = std::env::var_os(STATUS_BASE_ENV) else {
    return;
  };
  let base = base.into_string().expect("the stand-in base is text");
  let app = std::env::var(STATUS_TOKEN_COMMAND_ENV).expect("the token command is named");
  let sha = std::env::var(STATUS_SHA_ENV).expect("the head sha is named");
  let commands = TokenCommands { app, host: None };
  status_post::write_success(&base, &commands, "owner/repo", &sha)
    .await
    .expect("the status is written");
}

/// A stand-in token command that prints `token` on stdout and exits `status`. Returns its path.
fn token_script(root: &Path, name: &str, status: i32, token: &str) -> String {
  let path = root.join(name);
  write_executable(&path, format!("#!/bin/sh\nprintf '%s\\n' '{token}'\nexit {status}\n"));
  path.display().to_string()
}

const SUCCESS_RESPONSE: &str =
  "HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// The App is installed on the repository: the status goes out under the App token, not the host identity.
#[tokio::test]
async fn a_status_with_the_app_installed_posts_with_the_app_token() {
  let root = tempfile::tempdir().unwrap();
  let commands = TokenCommands {
    app: token_script(root.path(), "app-token", 0, "synthetic-app-token"),
    host: Some(token_script(root.path(), "host-token", 0, "synthetic-host-token")),
  };
  let (base, request) = status_post::serve_once(SUCCESS_RESPONSE);
  let sha = "d".repeat(40);

  status_post::write_success(&base, &commands, "owner/repo", &sha)
    .await
    .expect("the status is written");

  let request = request.join().expect("the stand-in GitHub finishes");
  assert!(request.contains("Bearer synthetic-app-token"), "{request}");
  assert!(!request.contains("synthetic-host-token"), "{request}");
}

/// The App is not installed on the repository (exit 3): the status goes out under the host identity, and is written.
#[tokio::test]
async fn a_status_without_the_app_installed_posts_with_the_host_identity() {
  let root = tempfile::tempdir().unwrap();
  let commands = TokenCommands {
    app: token_script(root.path(), "app-token", 3, "synthetic-app-token"),
    host: Some(token_script(root.path(), "host-token", 0, "synthetic-host-token")),
  };
  let (base, request) = status_post::serve_once(SUCCESS_RESPONSE);
  let sha = "e".repeat(40);

  status_post::write_success(&base, &commands, "owner/repo", &sha)
    .await
    .expect("the status is written");

  let request = request.join().expect("the stand-in GitHub finishes");
  assert!(request.contains("Bearer synthetic-host-token"), "{request}");
  assert!(!request.contains("synthetic-app-token"), "{request}");
}

/// The App is installed but its token command fails: the write stops with that error, and the host identity is never
/// asked, so no write falls back to the operator's login.
#[tokio::test]
async fn a_status_whose_app_token_fails_stops_before_any_write() {
  let root = tempfile::tempdir().unwrap();
  let host_ran = root.path().join("host-ran");
  let host = root.path().join("host-token");
  write_executable(
    &host,
    format!("#!/bin/sh\n: > '{}'\nprintf 'synthetic-host-token\\n'\n", host_ran.display()),
  );
  let commands = TokenCommands {
    app: token_script(root.path(), "app-token", 1, "synthetic-app-token"),
    host: Some(host.display().to_string()),
  };
  let sha = "f".repeat(40);

  let refusal = status_post::write_success("http://127.0.0.1:1/", &commands, "owner/repo", &sha)
    .await
    .expect_err("the status write stops");

  let message = format!("{refusal:#}");
  assert!(
    message.contains("--write owner/repo") && message.contains("exit status: 1"),
    "{message}"
  );
  assert!(!host_ran.exists(), "the host identity was asked after the App token failed");
}

/// A home whose `config.yaml` names `command` as the App token command, or a home with no config for `None`.
fn home_with_app_token_command(command: Option<&str>) -> tempfile::TempDir {
  let home = tempfile::tempdir().unwrap();
  if let Some(command) = command {
    fs::write(
      home.path().join("config.yaml"),
      format!("github:\n  app_token_command: {command}\n"),
    )
    .unwrap();
  }
  home
}

/// The CharlieBot repository on a host that sets the App token command writes the status with that command, and the
/// host identity's token rides along for a repository the App is not installed on.
#[test]
fn a_reader_origin_with_the_token_command_writes_the_status() {
  let app = "/synthetic/app-token".to_string();
  let route = route_for(true, Some(app.clone()), None);
  assert_eq!(route, StatusRoute::Write(TokenCommands { app, host: None }));
}

/// The CharlieBot repository on a host without the App token command writes no status, and the landing prints the line
/// that names the setting.
#[test]
fn a_reader_origin_without_the_token_command_prints_the_unset_line() {
  assert_eq!(route_for(true, None, None), StatusRoute::Unset);
  let line = status_post::unset_line(&"d".repeat(40));
  assert!(line.contains("github.app_token_command"), "{line}");
}

/// A GitHub repository that no gate reads writes no status even where the App token command is set, so a refused write
/// cannot stop its landing.
#[test]
fn a_github_origin_no_gate_reads_writes_no_status() {
  let app = "/synthetic/app-token".to_string();
  assert_eq!(route_for(false, Some(app), None), StatusRoute::NoReader);
  assert_eq!(route_for(false, None, None), StatusRoute::NoReader);
}

/// A landing whose origin is not GitHub names no commit status, so it prints no line, set or unset.
#[test]
fn a_non_github_origin_writes_no_status_and_prints_no_line() {
  let home = home_with_app_token_command(Some("/synthetic/app-token"));
  let route = status_route(false, None, "owner/repo", &RuntimeHooks::new(), home.path())
    .expect("the route resolves");
  assert_eq!(route, StatusRoute::NoGithub);
}
