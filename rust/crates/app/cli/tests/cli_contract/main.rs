//! The CLI contract: focused tests of what each command sends and returns, run as a real process against a stub
//! server that scripts each response in order.
//!
//! The process tests live in `cli_contract/`: `stub` is the scripted server, `support` is the sandbox and the process
//! runner, and each other module covers one command group. A test checks the exit code, the requests the stub received
//! (method, path, and the fields that matter), and that a refusal or a dry run sent or deleted nothing. Output text is
//! not compared in full, so a wording change does not break a test.

mod artifact;
mod client;
mod compaction_context;
mod config;
mod delegate;
mod discord;
mod dispatcher;
mod gc_trash;
mod google;
mod improve;
mod memory;
mod plan;
mod publish;
mod real_server;
mod session;
mod slack;
mod stub;
mod support;
mod web;

use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};
use stub::{StubServer, start_stub};
use support::{Sandbox, run};

#[test]
#[ignore = "integration"]
fn delegate_relativizes_repository_sources_before_posting() {
  use std::fs;
  use std::os::unix::fs::symlink;

  fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
      .arg("-C")
      .arg(dir)
      .args(args)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_NOSYSTEM", "1")
      .output()
      .unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
  }

  let tmp = tempfile::tempdir().unwrap();
  let home = tmp.path().join("home");
  fs::create_dir(&home).unwrap();
  let repo = home.join("repo");
  fs::create_dir(&repo).unwrap();
  git(&repo, &["init", "-q", "-b", "main"]);
  git(&repo, &["config", "user.name", "Test"]);
  git(&repo, &["config", "user.email", "test@example.test"]);
  fs::write(repo.join("code.rs"), "code").unwrap();
  git(&repo, &["add", "."]);
  git(&repo, &["commit", "-qm", "initial"]);
  git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
  let clone = home.join("clone");
  git(tmp.path(), &["clone", "-q", repo.to_str().unwrap(), clone.to_str().unwrap()]);
  git(&repo, &["remote", "add", "origin", "git@example.test:owner/repo.git"]);
  let rewrite = format!("url.{}.insteadOf", repo.display());
  git(&repo, &["config", &rewrite, "git@example.test:owner/repo.git"]);
  git(&clone, &["remote", "set-url", "origin", "https://example.test/owner/repo.git"]);
  let tree = home.join("tree");
  git(&repo, &["worktree", "add", "-q", "--detach", tree.to_str().unwrap()]);
  let link = home.join("link");
  symlink(&clone, &link).unwrap();
  let before_trees = git(&repo, &["worktree", "list", "--porcelain"]);
  let before_branches = git(&repo, &["branch", "--list"]);
  let responses: [Value; 6] = std::array::from_fn(
    |_| json!({"status": 200, "body": {"session_id": "child", "run_id": "run"}}),
  );
  let stub = start_stub(&responses);
  fs::write(home.join("config.yaml"), format!("server:\n  port: {}\n", stub.port)).unwrap();
  let spec = home.join("task.md");
  for source in [tree.join("code.rs"), clone.join("code.rs"), link.join("code.rs")] {
    fs::write(&spec, format!("## Goal\nTest\n## Source Files\n- {}\n## Required Behavior\nTest\n## Expected Outputs\n- (none)\n## Acceptance Tests\nTest\n## Reviewer Checklist\nTest\n## Out of Scope\nNone\n", source.display())).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_charliebot"))
      .args([
        "delegate",
        "--session",
        "test",
        "--repo",
        repo.to_str().unwrap(),
        "--base-branch",
        "main",
        "--task-spec-file",
        spec.to_str().unwrap(),
      ])
      .env("CHARLIEBOT_HOME", &home)
      .env_remove("CHARLIEBOT_SESSION_ID")
      .output()
      .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let sent = stub.sent();
    let request = &sent.last().unwrap().body;
    assert_eq!(request["keep_worktree"], false);
    assert!(request["description"].as_str().unwrap().contains("## Source Files\n- code.rs\n"));
  }
  assert_eq!(git(&repo, &["worktree", "list", "--porcelain"]), before_trees);
  assert_eq!(git(&repo, &["branch", "--list"]), before_branches);

  let host_file = home.join("LESSONS.md");
  fs::write(&host_file, "host reference").unwrap();
  for (source, body, with_repo) in [
    (host_file.display().to_string(), String::new(), true),
    ("(none)".to_string(), clone.join("code.rs").display().to_string(), true),
    (clone.join("code.rs").display().to_string(), String::new(), false),
  ] {
    fs::write(&spec, format!("## Goal\nTest\n## Source Files\n- {source}\n## Required Behavior\n{body}\n## Expected Outputs\n- (none)\n## Acceptance Tests\nTest\n## Reviewer Checklist\nTest\n## Out of Scope\nNone\n")).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_charliebot"));
    command.args([
      "delegate",
      "--session",
      "test",
      "--task-spec-file",
      spec.to_str().unwrap(),
      "--keep-worktree",
      "0",
    ]);
    if with_repo {
      command.args(["--repo", repo.to_str().unwrap(), "--base-branch", "main"]);
    }
    let output =
      command.env("CHARLIEBOT_HOME", &home).env_remove("CHARLIEBOT_SESSION_ID").output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  }
  assert_eq!(stub.requests.lock().unwrap().len(), 6);
  stub.stop();
}

#[test]
#[ignore = "integration"]
fn delegate_refuses_repo_less_implement_that_names_a_workspace_checkout() {
  use std::fs;

  fn git_init(dir: &Path) {
    let output = Command::new("git").arg("-C").arg(dir).args(["init", "-q"]).output().unwrap();
    assert!(output.status.success(), "git init: {}", String::from_utf8_lossy(&output.stderr));
  }

  let tmp = tempfile::tempdir().unwrap();
  let home = tmp.path().join("home");
  fs::create_dir(&home).unwrap();
  let workspace = home.join("workspace");
  let repo = workspace.join("repo");
  fs::create_dir_all(repo.join("src")).unwrap();
  git_init(&repo);
  fs::write(repo.join("code.rs"), "code").unwrap();
  fs::write(repo.join("src/code.rs"), "code").unwrap();
  let repo_root = repo.canonicalize().unwrap().display().to_string();
  let session_dir = home.join("sessions/s1/artifacts");
  fs::create_dir_all(&session_dir).unwrap();
  let host_file = home.join("LESSONS.md");
  fs::write(&host_file, "host reference").unwrap();
  let stub =
    start_stub(&[json!({"status": 200, "body": {"session_id": "child", "run_id": "run"}})]);
  fs::write(
    home.join("config.yaml"),
    format!(
      "server:\n  port: {}\npaths:\n  workspace_dirs:\n  - {}\n",
      stub.port,
      workspace.display()
    ),
  )
  .unwrap();
  let spec = home.join("task.md");
  let delegate = |sections: &str| {
    fs::write(
      &spec,
      format!(
        "## Goal\nTest\n{sections}\n## Acceptance Tests\nTest\n## Reviewer Checklist\nTest\n## Out of Scope\nNone\n"
      ),
    )
    .unwrap();
    Command::new(env!("CARGO_BIN_EXE_charliebot"))
      .args([
        "delegate",
        "--session",
        "test",
        "--task-spec-file",
        spec.to_str().unwrap(),
        "--keep-worktree",
        "0",
      ])
      .env("CHARLIEBOT_HOME", &home)
      .env_remove("CHARLIEBOT_SESSION_ID")
      .output()
      .unwrap()
  };

  // A named repository file, in Source Files, Expected Outputs, and a repo-relative body token, is refused.
  let refused = [
    (
      format!(
        "## Source Files\n- {}\n## Required Behavior\nTest\n## Expected Outputs\n- (none)\n",
        repo.join("code.rs").display()
      ),
      "code.rs",
    ),
    (
      format!(
        "## Source Files\n- (none)\n## Required Behavior\nTest\n## Expected Outputs\n- {}\n",
        repo.join("report.md").display()
      ),
      "report.md",
    ),
    (
      "## Source Files\n- (none)\n## Required Behavior\nEdit src/code.rs for the fix.\n## Expected Outputs\n- (none)\n"
        .to_string(),
      "src/code.rs",
    ),
    (
      "## Source Files\n- (none)\n## Required Behavior\nEdit ./src/code.rs.\n## Expected Outputs\n- (none)\n"
        .to_string(),
      "src/code.rs",
    ),
    (
      "## Source Files\n- (none)\n## Required Behavior\nSee origin/main:src/code.rs.\n## Expected Outputs\n- (none)\n"
        .to_string(),
      "src/code.rs",
    ),
  ];
  for (sections, named) in refused {
    let output = delegate(&sections);
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("--repo") && error.contains("--base-branch"), "{error}");
    assert!(error.contains(named) && error.contains(&repo_root), "{error}");
  }
  assert!(stub.requests.lock().unwrap().is_empty());

  // Host and session paths, and a body word that names no file of the checkout, are accepted.
  let accepted = delegate(&format!(
    "## Source Files\n- {}\n## Required Behavior\nRead artifacts/notes.md for the draft.\n## Expected Outputs\n- {}\n",
    host_file.display(),
    session_dir.join("out.md").display()
  ));
  assert!(accepted.status.success(), "{}", String::from_utf8_lossy(&accepted.stderr));
  assert_eq!(stub.requests.lock().unwrap().len(), 1);
  stub.stop();
}

#[test]
#[ignore = "integration"]
fn delegate_refuses_remote_and_repository_expected_outputs_before_posting() {
  use std::fs;

  fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
  }
  fn spec(output: &str) -> String {
    format!(
      "## Goal\nTest\n## Source Files\n- (none)\n## Required Behavior\nTest\n## Expected Outputs\n- {output}\n## Acceptance Tests\nTest\n## Reviewer Checklist\nTest\n## Out of Scope\nNone\n"
    )
  }

  let tmp = tempfile::tempdir().unwrap();
  let home = tmp.path().join("home");
  fs::create_dir(&home).unwrap();
  let repo = home.join("repo");
  fs::create_dir(&repo).unwrap();
  git(&repo, &["init", "-q", "-b", "main"]);
  fs::create_dir_all(repo.join("rust/src")).unwrap();
  fs::write(repo.join("rust/src/lib.rs"), "pub fn library() {}\n").unwrap();
  git(&repo, &["add", "."]);
  git(
    &repo,
    &["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "base"],
  );
  let responses: [Value; 3] = std::array::from_fn(
    |_| json!({"status": 200, "body": {"session_id": "child", "run_id": "run"}}),
  );
  let stub = start_stub(&responses);
  fs::write(home.join("config.yaml"), format!("server:\n  port: {}\n", stub.port)).unwrap();
  let spec_file = home.join("task.md");
  let run_delegate = |output_path: &str, with_repo: bool| {
    fs::write(&spec_file, spec(output_path)).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_charliebot"));
    command.args([
      "delegate",
      "--session",
      "test",
      "--task-spec-file",
      spec_file.to_str().unwrap(),
      "--keep-worktree",
      "0",
    ]);
    if with_repo {
      command.args(["--repo", repo.to_str().unwrap(), "--base-branch", "main"]);
    }
    command.env("CHARLIEBOT_HOME", &home).env_remove("CHARLIEBOT_SESSION_ID").output().unwrap()
  };

  let accepted_forms = charliebot_tasks::expected_outputs::ACCEPTED_FORMS;
  let refused = [
    ("examplehost:~/scripts/out.txt", false, accepted_forms),
    ("rust/src/lib.rs", true, "it is not an absolute path"),
  ];
  for (output_path, with_repo, reason) in refused {
    let output = run_delegate(output_path, with_repo);
    assert_eq!(output.status.code(), Some(2), "{}", String::from_utf8_lossy(&output.stderr));
    let stderr = String::from_utf8(output.stderr).unwrap();
    for needle in [output_path, reason] {
      assert!(stderr.contains(needle), "missing {needle}: {stderr}");
    }
  }
  assert!(stub.requests.lock().unwrap().is_empty());

  let report = home.join("report.md");
  fs::write(&report, "X\n").unwrap();
  for with_repo in [false, true] {
    let output = run_delegate(&report.display().to_string(), with_repo);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  }
  assert_eq!(stub.requests.lock().unwrap().len(), 2);
  // A note after the path is accepted: the request declares the plain path and keeps the note in the spec text.
  let annotated = format!("{} (first line: X). Extra sentence.", report.display());
  let output = run_delegate(&annotated, false);
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  let sent = stub.sent();
  let description = sent.last().unwrap().body["description"].as_str().unwrap();
  assert_eq!(
    charliebot_tasks::expected_outputs::parse(description).unwrap().unwrap(),
    [report.to_str().unwrap()]
  );
  assert!(description.contains("(first line: X). Extra sentence."), "{description}");
  stub.stop();
}

#[test]
#[ignore = "integration"]
fn delegate_origin_reading_entry_push_ban_replays_page_check_and_pass_cases() {
  use std::fs;

  let tmp = tempfile::tempdir().unwrap();
  let home = tmp.path().join("home");
  fs::create_dir(&home).unwrap();
  let repo = home.join("repo");
  fs::create_dir(&repo).unwrap();
  let responses: [Value; 3] = std::array::from_fn(
    |_| json!({"status": 200, "body": {"session_id": "child", "run_id": "run"}}),
  );
  let stub = start_stub(&responses);
  let configured = format!(
    "server:\n  port: {}\ndelegate:\n  origin_reading_entries: [page-check run]\n",
    stub.port
  );
  fs::write(home.join("config.yaml"), &configured).unwrap();

  let page_check = home.join("page-check.md");
  fs::write(&page_check, include_str!("../fixtures/delegate_origin/page_load_check_task_spec.md"))
    .unwrap();
  // The task spec names no host path, so a repo-less dispatch is refused. This copy adds one and is the repo-less case;
  // the origin-reading ban applies only to a dispatch that names a repository.
  let page_check_with_result_path = home.join("page-check-with-result-path.md");
  fs::write(
    &page_check_with_result_path,
    format!(
      "{}\nRecord the result in `$CHARLIEBOT_HOME/results/page-check.md`.\n",
      include_str!("../fixtures/delegate_origin/page_load_check_task_spec.md")
    ),
  )
  .unwrap();
  let positive = home.join("positive.md");
  fs::write(
    &positive,
    "## Goal\nRun the page-load check.\n\n## Source Files\n- (none)\n\n## Required Behavior\nRun the page-load check through `page-check run` and report the check id.\n\n## Expected Outputs\n- (none)\n\n## Acceptance Tests\nThe check id is reported.\n\n## Reviewer Checklist\nThe check was submitted.\n\n## Out of Scope\nRepeated checks.\n",
  )
  .unwrap();

  let run_delegate = |spec: &Path, with_repo: bool| {
    let mut command = Command::new(env!("CARGO_BIN_EXE_charliebot"));
    command.args([
      "delegate",
      "--session",
      "test",
      "--task-spec-file",
      spec.to_str().unwrap(),
      "--keep-worktree",
      "0",
    ]);
    if with_repo {
      command.args(["--repo", repo.to_str().unwrap(), "--base-branch", "main"]);
    }
    command.env("CHARLIEBOT_HOME", &home).env_remove("CHARLIEBOT_SESSION_ID").output().unwrap()
  };

  let output = run_delegate(&page_check, true);
  assert_eq!(output.status.code(), Some(2), "{}", String::from_utf8_lossy(&output.stderr));
  let stderr = String::from_utf8(output.stderr).unwrap();
  for needle in [
    "page-check run",
    "Do not change any repository content and do not push.",
    "delegate.origin_reading_entries",
    "remove the prohibition sentence",
    "workflow_origin_push",
  ] {
    assert!(stderr.contains(needle), "missing {needle}: {stderr}");
  }
  assert!(stub.requests.lock().unwrap().is_empty());

  let output = run_delegate(&positive, true);
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

  fs::write(home.join("config.yaml"), format!("server:\n  port: {}\n", stub.port)).unwrap();
  let output = run_delegate(&page_check, true);
  assert!(output.status.success(), "empty config: {}", String::from_utf8_lossy(&output.stderr));

  fs::write(home.join("config.yaml"), configured).unwrap();
  let output = run_delegate(&page_check_with_result_path, false);
  assert!(output.status.success(), "repo-less: {}", String::from_utf8_lossy(&output.stderr));

  assert_eq!(stub.requests.lock().unwrap().len(), 3);
  stub.stop();
}

/// A process that reads its config from the sandbox runs against each stub in turn: a changed server port takes
/// effect on the next call.
#[test]
#[ignore = "integration"]
fn changed_server_port_takes_effect_on_the_next_call() {
  let sandbox = Sandbox::new();
  let run_once = |stub: &StubServer| {
    sandbox.configure(stub.port, "");
    let finished = run(&mut sandbox.charliebot(&["session", "tree"]));
    assert_eq!(finished.code, 0, "stderr: {}", finished.stderr);
    assert_eq!(stub.sent().len(), 1);
  };

  let first = start_stub(&[json!({ "status": 200, "body": { "name": "first" } })]);
  run_once(&first);
  first.stop();
  drop(first);

  let second = start_stub(&[json!({ "status": 200, "body": { "name": "second" } })]);
  run_once(&second);
  second.stop();
}

/// A server verb whose profile home has no config.yaml exits 1 with an error naming that file. The error comes from the
/// port read, which runs before any request is built, so the verb fails before it could reach a guessed port.
#[test]
#[ignore = "integration"]
fn a_server_verb_in_a_home_without_a_config_names_the_file_before_any_request() {
  let sandbox = Sandbox::new();
  let finished =
    run(sandbox.charliebot(&["web", "status", "confirm"]).env("CHARLIEBOT_SESSION_ID", "abc"));
  assert_eq!(finished.code, 1, "stderr: {}", finished.stderr);
  let config = sandbox.home().join("config.yaml");
  assert!(finished.stderr.contains(&config.display().to_string()), "stderr: {}", finished.stderr);
}

/// `memory query` with neither `--topic` nor `--index` exits 1, and its error names both forms. The assertion checks
/// the flags the error names, not its wording.
#[test]
#[ignore = "integration"]
fn a_memory_query_without_topic_or_index_names_both_forms() {
  let sandbox = Sandbox::new();
  let finished = run(&mut sandbox.charliebot(&["memory", "query"]));
  assert_eq!(finished.code, 1, "stderr: {}", finished.stderr);
  assert!(finished.stderr.contains("--topic"), "stderr: {}", finished.stderr);
  assert!(finished.stderr.contains("--index"), "stderr: {}", finished.stderr);
}

mod authenticated_commands {
  use super::*;
  use charliebot_core::run_token::RunTokenClaims;
  use charliebot_core::test_support::HeldPort;
  use std::io::{Read, Write};
  use std::net::{TcpListener, TcpStream};
  use std::process::Output;
  use std::sync::mpsc::{self, Receiver};
  use std::thread;
  use std::thread::JoinHandle;
  use std::time::Duration;
  use tempfile::TempDir;

  const ACCESS_KEY: &str = "synthetic-file-access-key";
  const LINEAR_API_KEY: &str = "synthetic-linear-api-key";

  fn home_for_port(port: u16) -> TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), format!("server:\n  port: {port}\n")).unwrap();
    std::fs::write(
      home.path().join("credentials.yaml"),
      format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
    )
    .unwrap();
    home
  }

  fn home_for_linear() -> TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
      home.path().join("credentials.yaml"),
      format!("charliebot:\n  access_key: {ACCESS_KEY}\nlinear:\n  api_key: {LINEAR_API_KEY}\n"),
    )
    .unwrap();
    std::fs::write(home.path().join("request.json"), r#"{"query":"query { viewer { id } }"}"#)
      .unwrap();
    home
  }

  fn invoke_files(home: &TempDir, link: &str, run_token: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_charliebot"));
    command
      .env_clear()
      .env("CHARLIEBOT_HOME", home.path())
      .env("HTTP_PROXY", "http://127.0.0.1:1")
      .args(["files", "probe", link]);
    if let Some(run_token) = run_token {
      command.env("CHARLIEBOT_RUN_TOKEN", run_token);
    }
    command.output().unwrap()
  }

  fn invoke_linear(home: &TempDir, proxy_port: u16) -> Output {
    let proxy = format!("http://127.0.0.1:{proxy_port}");
    Command::new(env!("CARGO_BIN_EXE_charliebot"))
      .env_clear()
      .env("CHARLIEBOT_HOME", home.path())
      .env("HOME", home.path().join("user-home"))
      .env("HTTPS_PROXY", &proxy)
      .env("HTTP_PROXY", &proxy)
      .args(["linear", "request", "--file"])
      .arg(home.path().join("request.json"))
      .output()
      .unwrap()
  }

  fn start_stub(
    status: u16,
    response_body: &[u8],
    location: Option<&str>,
  ) -> (u16, Receiver<Vec<u8>>, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let body = response_body.to_vec();
    let location = location.map(str::to_string);
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
      let (mut stream, _) = listener.accept().unwrap();
      let request = read_request_head(&mut stream);
      sender.send(request).unwrap();
      let reason = match status {
        200 => "OK",
        302 => "Found",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Response",
      };
      let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
      );
      if let Some(location) = location {
        response.push_str(&format!("Location: {location}\r\n"));
      }
      response.push_str("\r\n");
      stream.write_all(response.as_bytes()).unwrap();
      stream.write_all(&body).unwrap();
    });
    (port, receiver, handle)
  }

  fn read_request_head(stream: &mut TcpStream) -> Vec<u8> {
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
      let read = stream.read(&mut buffer).unwrap();
      if read == 0 {
        return request;
      }
      request.extend_from_slice(&buffer[..read]);
      if request.windows(4).any(|window| window == b"\r\n\r\n") {
        return request;
      }
    }
  }

  fn assert_clean(output: &Output, forbidden: &[&str]) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for value in forbidden {
      assert!(!stdout.contains(value), "stdout contains a synthetic credential");
      assert!(!stderr.contains(value), "stderr contains a synthetic credential");
    }
  }

  #[test]
  #[ignore = "integration"]
  fn files_probe_uses_the_access_key_and_reports_status_without_response_bodies() {
    for status in [200, 401, 404, 302] {
      let (port, request_receiver, server) =
        start_stub(status, ACCESS_KEY.as_bytes(), (status == 302).then_some("/redirect"));
      let home = home_for_port(port);
      let output = invoke_files(&home, "/absolute_filepath/synthetic/file.txt?download=1", None);
      let request = request_receiver.recv_timeout(Duration::from_secs(2)).unwrap();
      server.join().unwrap();
      let request_text = String::from_utf8(request).unwrap();
      let lowered = request_text.to_ascii_lowercase();

      assert!(lowered.contains(&format!("authorization: bearer {ACCESS_KEY}")));
      assert!(
        request_text
          .starts_with("GET /absolute_filepath/synthetic/file.txt?download=1 HTTP/1.1\r\n")
      );
      assert_clean(&output, &[ACCESS_KEY]);
      if status == 200 {
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(
          String::from_utf8(output.stdout).unwrap(),
          "200 /absolute_filepath/synthetic/file.txt?download=1\n"
        );
      } else {
        assert_eq!(output.status.code(), Some(1));
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["status"], status);
        assert_eq!(error["path"], "/absolute_filepath/synthetic/file.txt?download=1");
        assert!(error.get("error").is_none());
      }
    }
  }

  #[test]
  #[ignore = "integration"]
  fn files_probe_prefers_a_run_token_and_encodes_links_like_a_browser() {
    let run_token = charliebot_core::run_token::sign_run_token(
      &RunTokenClaims {
        session_id: "synthetic-session".to_string(),
        run_id: "synthetic-run".to_string(),
        agent: "synthetic-agent".to_string(),
      },
      ACCESS_KEY,
    )
    .unwrap();
    let (port, request_receiver, server) = start_stub(200, &[], None);
    let home = home_for_port(port);
    let output = invoke_files(
      &home,
      "https://unrelated.example/a b/雪?encoded=%2F#fragment",
      Some(&run_token),
    );
    let request = request_receiver.recv_timeout(Duration::from_secs(2)).unwrap();
    server.join().unwrap();
    let request_text = String::from_utf8(request).unwrap();
    let authorization = request_text
      .lines()
      .find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization").then_some(value.trim())
      })
      .unwrap();

    assert!(
      authorization == format!("Bearer {run_token}"),
      "the run token was not sent as the authorization header"
    );
    assert!(
      authorization != format!("Bearer {ACCESS_KEY}"),
      "the access key replaced the run token"
    );
    assert!(request_text.starts_with("GET /a%20b/%E9%9B%AA?encoded=%2F HTTP/1.1\r\n"));
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "200 /a%20b/%E9%9B%AA?encoded=%2F\n");
    assert_clean(&output, &[ACCESS_KEY, &run_token]);
  }

  #[test]
  #[ignore = "integration"]
  fn files_probe_handles_each_link_component_and_rejects_relative_paths() {
    let links = [
      ("/bare/path", "/bare/path"),
      ("/path/file?query=value", "/path/file?query=value"),
      ("/path/file#fragment", "/path/file"),
      ("/path/file name", "/path/file%20name"),
      ("/path/雪", "/path/%E9%9B%AA"),
      ("/path/%2f", "/path/%2f"),
    ];
    for (link, expected) in links {
      let (port, request_receiver, server) = start_stub(200, &[], None);
      let home = home_for_port(port);
      let output = invoke_files(&home, link, None);
      let request = request_receiver.recv_timeout(Duration::from_secs(2)).unwrap();
      server.join().unwrap();
      let request_text = String::from_utf8(request).unwrap();

      assert!(request_text.starts_with(&format!("GET {expected} HTTP/1.1\r\n")));
      assert!(
        request_text.to_ascii_lowercase().contains(&format!("authorization: bearer {ACCESS_KEY}"))
      );
      assert_eq!(output.status.code(), Some(0));
      assert_clean(&output, &[ACCESS_KEY]);
    }

    let home = home_for_port(1);
    let output = invoke_files(&home, "relative/path", None);
    assert_eq!(output.status.code(), Some(2));
    assert_clean(&output, &[ACCESS_KEY]);
  }

  #[test]
  #[ignore = "integration"]
  fn files_probe_connection_failures_have_no_status_or_credential() {
    // A port nothing listens on, held so a parallel test cannot take it.
    let held = HeldPort::bind();
    let home = home_for_port(held.port());
    let output = invoke_files(&home, "/unreachable", None);

    assert_eq!(output.status.code(), Some(1));
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert!(error["status"].is_null());
    assert_eq!(error["path"], "/unreachable");
    assert!(error["error"].as_str().is_some_and(|cause| !cause.is_empty()));
    assert!(output.stdout.is_empty());
    assert_clean(&output, &[ACCESS_KEY]);
  }

  #[test]
  #[ignore = "integration"]
  fn files_probe_credential_load_failure_names_only_the_file() {
    let home = home_for_port(1);
    std::fs::write(home.path().join("credentials.yaml"), format!("charliebot: [{ACCESS_KEY}]\n"))
      .unwrap();
    let output = invoke_files(&home, "/unreachable", None);

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert!(error["status"].is_null());
    assert_eq!(error["path"], "/unreachable");
    assert!(
      error["error"].as_str().is_some_and(|cause| cause.contains("credentials.yaml")),
      "{error}"
    );
    assert_clean(&output, &[ACCESS_KEY]);
  }

  #[test]
  #[ignore = "integration"]
  fn linear_graphql_connection_failures_report_a_cause_without_credentials() {
    // A port nothing listens on, held so a parallel test cannot take it.
    let held = HeldPort::bind();
    let home = home_for_linear();
    let output = invoke_linear(&home, held.port());

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert!(error["status"].is_null());
    assert_eq!(error["response"], "request failed");
    assert!(error["error"].as_str().is_some_and(|cause| !cause.is_empty()));
    assert_clean(&output, &[ACCESS_KEY, LINEAR_API_KEY]);
  }

  #[test]
  #[ignore = "integration"]
  fn files_probe_returns_after_the_status_line_without_reading_the_body() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (sender, receiver) = mpsc::channel();
    let server = thread::spawn(move || {
      let (mut stream, _) = listener.accept().unwrap();
      let request = read_request_head(&mut stream);
      sender.send(request).unwrap();
      stream
        .write_all(
          b"HTTP/1.1 200 OK\r\nContent-Length: 1000000000\r\nConnection: keep-alive\r\n\r\n",
        )
        .unwrap();
      stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
      let mut byte = [0_u8; 1];
      let _ = stream.read(&mut byte);
    });
    let home = home_for_port(port);
    let output = invoke_files(&home, "/large-trace", None);
    let request = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
    server.join().unwrap();

    assert!(
      String::from_utf8_lossy(&request)
        .to_ascii_lowercase()
        .contains(&format!("authorization: bearer {ACCESS_KEY}"))
    );
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "200 /large-trace\n");
    assert_clean(&output, &[ACCESS_KEY]);
  }
}
