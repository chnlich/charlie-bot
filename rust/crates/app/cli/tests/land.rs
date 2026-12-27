//! The `charliebot land` process tests. Each runs the built `charliebot land` on a synthetic task whose origin is a bare
//! repository on disk, with the GitHub stand-in `fixtures/land/gh` first on `PATH`, and reads back the PR the landing
//! leaves on the task branch.

use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use charliebot_core::release_start::RELEASES_DIR_ENV;
use charliebot_core::run_token::{
  self, RUN_IDENTITY_UNKNOWN_DETAIL, RUN_TOKEN_ENV, RunTokenClaims,
};
use charliebot_store::layout;
use charliebot_store::metadata::{
  SessionMetadata, TaskProfile, TaskSpec, TaskType, read_session_metadata,
};
use charliebot_tasks::push_guard_env::{HOOKS_DIR, HOOKS_PATH_KEY, write_hooks};
use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "common/stand_in.rs"]
mod stand_in;

const GH_STUB: &str = include_str!("fixtures/land/gh");
/// The URL a GitHub venue's repository names for origin. Its pushes go to the venue's bare origin through an
/// `insteadOf` rewrite, so the host the landing reads is GitHub while the bare repository stays local.
const GITHUB_ORIGIN: &str = "https://github.com/owner/repo.git";
/// The URL of a venue whose origin is a repository on a host other than GitHub.
const GITEE_ORIGIN: &str = "git@gitee.com:owner/repo.git";
/// A `gh` stand-in that records each call in the venue's state and fails it.
const FAILING_GH_STUB: &str = r#"#!/bin/sh
printf '%s\n' "$*" >>"$GH_STUB_STATE/calls"
exit 1
"#;
/// A `git` stand-in for the landing's push to main. While the marker file LOSE_MARKER exists, the first push to main
/// takes effect and then the call reports the dropped connection GitHub answers with, so the push's answer is lost.
/// Each push to main is appended to PUSH_LOG.
const LOSING_MAIN_PUSH_GIT_STUB: &str = r#"#!/bin/sh
case "$*" in
  *:refs/heads/main*)
    echo push >>'PUSH_LOG'
    if [ -f 'LOSE_MARKER' ]; then
      rm -f 'LOSE_MARKER'
      'REAL_GIT' "$@" || exit $?
      echo 'error: RPC failed; the remote end hung up unexpectedly' >&2
      exit 1
    fi
    ;;
esac
exec 'REAL_GIT' "$@"
"#;
/// A `git` stand-in for the calls on the task branch. Each fetch, push and ls-remote of the task branch is appended to
/// CALLS. While the marker FAIL_MARKER exists, the first INJECTED call of the task branch runs for real and then
/// reports a timed-out connection; the marker is removed when it is used.
const TASK_BRANCH_GIT_STUB: &str = r#"#!/bin/sh
verb=
case "$*" in
  *'TASK_BRANCH'*)
    for word in "$@"; do
      case "$word" in
        fetch | push | ls-remote) verb="$word"; break ;;
      esac
    done
    ;;
esac
if [ -n "$verb" ]; then echo "$verb" >>'CALLS'; fi
if [ "$verb" = 'INJECTED' ] && [ -f 'FAIL_MARKER' ]; then
  rm -f 'FAIL_MARKER'
  'REAL_GIT' "$@" || exit $?
  echo "fatal: unable to access 'origin': Connection timed out" >&2
  exit 128
fi
exec 'REAL_GIT' "$@"
"#;
/// The `charliebot` stand-in on the venue's `PATH`. A landing registers its wake with `charliebot session trigger`, and
/// the venue has no server: the stand-in appends that call's arguments to the trigger log and exits 0. Every other verb
/// runs the built binary, which the registered command reaches.
const TRIGGER_STUB: &str = r#"#!/bin/sh
if [ "$1" = session ] && [ "$2" = trigger ]; then
  for arg in "$@"; do printf '%s\n' "$arg"; done >> 'TRIGGER_LOG'
  printf '%s\n' '--end--' >> 'TRIGGER_LOG'
  exit 0
fi
exec 'BUILT_BINARY' "$@"
"#;
const TASK_SESSION: &str = "5f0c2a8e-1b2c-4d3e-8f40-516273849500";
const TASK_RUN: &str = "9a8b7c6d-1b2c-4d3e-8f40-516273849500";
const TASK_BRANCH: &str = "charliebot/task-1794400000-9a8b7c6d";
/// The review run of the task's work run, whose record a test adds with `Venue::review_run`.
const REVIEW_RUN: &str = "b1c2d3e4-1b2c-4d3e-8f40-516273849500";
/// The fix-round limit of a chain, as the tasks crate's `MAX_FIX_ROUNDS` sets it.
const FIX_ROUND_LIMIT: i64 = 2;
/// The configured review backend that the review run names in its metadata. A landing reads the record's format from
/// the backend type this option declares (`cc-claude` reads images through its Read tool).
const REVIEW_OPTION: &str = "review-claude";
const REVIEW_BACKENDS_CONFIG: &str = "backends:\n  options:\n    - {id: review-claude, label: Review, type: cc-claude, model: review-model}\n";
/// The operator access key the credentials hold; it signs the run token the review run's land calls carry.
const ACCESS_KEY: &str = "test-key";

/// Git isolated from the host's global and system configuration, so a host's hooks or signing never reach the test.
fn git_command(dir: &Path) -> Command {
  let mut command = Command::new("git");
  command.arg("-C").arg(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
  command
}

fn git(dir: &Path, args: &[&str]) -> String {
  let output = git_command(dir).args(args).output().expect("git runs");
  assert!(
    output.status.success(),
    "git {args:?} failed in {}: {}",
    dir.display(),
    String::from_utf8_lossy(&output.stderr)
  );
  String::from_utf8(output.stdout).expect("git prints UTF-8").trim().to_string()
}

fn commit(dir: &Path, file: &str) -> String {
  commit_with_message(dir, file, file, "")
}

fn commit_with_message(dir: &Path, file: &str, subject: &str, body: &str) -> String {
  let path = dir.join(file);
  fs::create_dir_all(path.parent().expect("a committed file has a parent directory"))
    .expect("the file's directory is created");
  fs::write(path, format!("{file}\n")).expect("the file is written");
  git(dir, &["add", file]);
  let mut args = vec!["commit", "-q", "-m", subject];
  if !body.is_empty() {
    args.extend(["-m", body]);
  }
  git(dir, &args);
  git(dir, &["rev-parse", "HEAD"])
}

/// Writes a file that carries a PNG signature and an IHDR chunk of `width` and `height`, which is all the
/// screenshot gate reads, and returns its file name, which the PR body names it by.
fn write_screenshot(dir: &Path, name: &str, width: u32, height: u32) -> String {
  let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
  bytes.extend_from_slice(&13u32.to_be_bytes());
  bytes.extend_from_slice(b"IHDR");
  bytes.extend_from_slice(&width.to_be_bytes());
  bytes.extend_from_slice(&height.to_be_bytes());
  fs::write(dir.join(name), bytes).expect("the screenshot is written");
  name.to_string()
}

/// Writes one PNG per window size and returns their file names, in the order the set lists them.
fn write_window_screenshots(dir: &Path) -> Vec<String> {
  charliebot_tasks::web_screenshots::window_sizes()
    .iter()
    .map(|size| write_screenshot(dir, &format!("shot-{size}.png"), size.width, size.height))
    .collect()
}

/// The `--evidence-dir` argument that names the directory `shots`.
fn evidence_arg(shots: &Path) -> String {
  shots.display().to_string()
}

/// A served-page change on the task branch, committed with an empty message, so a test supplies the PR body.
fn web_change(venue: &Venue) -> PathBuf {
  let shots = venue.home.join("shots");
  fs::create_dir(&shots).expect("the screenshot directory is created");
  commit_with_message(&venue.worktree, "web/static/js/tray.js", "Open the choice tray", "");
  shots
}

/// The `git` this test run resolves, found before the venue's stand-ins come first on `PATH`.
fn real_git() -> PathBuf {
  std::env::split_paths(&std::env::var_os("PATH").expect("PATH is set"))
    .map(|dir| dir.join("git"))
    .find(|path| path.is_file())
    .expect("git is on PATH")
}

/// What main declares for the CI gate: nothing, a pull_request workflow alone, or that workflow with the
/// required-checks list. The gate holds a landing only when the head holds the list.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GateDeclaration {
  None,
  WorkflowOnly,
  WorkflowAndList,
}

/// One landing venue: a bare origin, the main checkout, and a task worktree with one commit on the task branch.
/// The venue also holds the task's session in a synthetic profile home and the gh stand-in's state. Each `charliebot`
/// process of the venue names the main checkout as `CHARLIEBOT_REPO_ROOT`, whose GitHub origin is the venue's own
/// repository, so a GitHub landing reads that repository as the CharlieBot repository.
struct Venue {
  _root: TempDir,
  origin: PathBuf,
  repo: PathBuf,
  worktree: PathBuf,
  home: PathBuf,
  stub_bin: PathBuf,
  gh_state: PathBuf,
  trigger_log: PathBuf,
  /// The run token of the calling run, which `charliebot land` carries in its environment when set.
  caller_token: Option<String>,
  /// Whether the calls name the work run's wrapper hooks, so each push they make passes through the push guard.
  push_guard: bool,
}

impl Venue {
  /// *with_ci* commits a `pull_request` workflow to main, which puts the landing under the CI gate.
  fn new(with_ci: bool) -> Venue {
    Self::with_feature_message(with_ci, "feature.txt", "feature.txt", "")
  }

  /// *file* is the one file the task branch's commit changes, so a test sets the diff the landing gates.
  fn with_feature_message(with_ci: bool, file: &str, subject: &str, body: &str) -> Venue {
    Self::with_origin(GITHUB_ORIGIN, with_ci, file, subject, body)
  }

  /// *origin_url* is the URL the repository names for origin; the bare origin stands in for its host.
  fn with_origin(origin_url: &str, with_ci: bool, file: &str, subject: &str, body: &str) -> Venue {
    let declaration =
      if with_ci { GateDeclaration::WorkflowAndList } else { GateDeclaration::None };
    Self::with_declaration(origin_url, declaration, file, subject, body)
  }

  /// *declaration* is what the base commit declares for the CI gate, with the repository's origin at *origin_url*.
  fn with_declaration(
    origin_url: &str,
    declaration: GateDeclaration,
    file: &str,
    subject: &str,
    body: &str,
  ) -> Venue {
    let root = tempfile::tempdir().expect("a temporary directory");
    let origin = root.path().join("owner").join("repo.git");
    fs::create_dir_all(&origin).expect("the origin directory is created");
    git(&origin, &["init", "-q", "--bare", "--initial-branch=main"]);

    let repo = root.path().join("repo");
    fs::create_dir(&repo).expect("the repository directory is created");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Synthetic"]);
    git(&repo, &["config", "user.email", "synthetic@example.test"]);
    if declaration != GateDeclaration::None {
      fs::create_dir_all(repo.join(".github/workflows"))
        .expect("the workflows directory is created");
      fs::write(
        repo.join(".github/workflows/ci.yml"),
        "on:\n  pull_request:\njobs:\n  rust-test: {}\n",
      )
      .expect("the workflow is written");
      git(&repo, &["add", ".github"]);
    }
    if declaration == GateDeclaration::WorkflowAndList {
      fs::create_dir(repo.join("dev")).expect("the dev directory is created");
      fs::write(repo.join("dev/required-checks.txt"), "rust-test\n")
        .expect("the required checks are written");
      git(&repo, &["add", "dev"]);
    }
    commit(&repo, "base.txt");
    git(&repo, &["remote", "add", "origin", origin_url]);
    git(&repo, &["config", &format!("url.file://{}.insteadOf", origin.display()), origin_url]);
    git(&repo, &["push", "-q", "origin", "main"]);

    let worktree = root.path().join("worktree");
    git(
      &repo,
      &[
        "worktree",
        "add",
        "-q",
        "-b",
        TASK_BRANCH,
        worktree.to_str().expect("the path is UTF-8"),
        "main",
      ],
    );
    commit_with_message(&worktree, file, subject, body);

    let home = root.path().join("home");
    let session_dir = home.join("sessions").join(TASK_SESSION);
    let run_dir = session_dir.join("data").join("runs").join(TASK_RUN);
    fs::create_dir_all(&run_dir).expect("the run directory is created");
    let mut metadata =
      SessionMetadata::new(TASK_SESSION, "land a synthetic task", TaskProfile::Worker);
    metadata.task = Some(TaskSpec {
      goal: "land a synthetic task".to_string(),
      repo_path: Some(repo.display().to_string()),
      base_branch: Some("main".to_string()),
      ..TaskSpec::default()
    });
    fs::write(session_dir.join("metadata.json"), metadata.to_json_string(&[], false))
      .expect("the metadata is written");
    let run = json!({
      "id": TASK_RUN,
      "session_id": TASK_SESSION,
      "kind": "work",
      "repo_path": repo.display().to_string(),
      "base_branch": "main",
      "branch_name": TASK_BRANCH,
      "worktree_path": worktree.display().to_string(),
    });
    fs::write(run_dir.join("metadata.json"), run.to_string()).expect("the run record is written");
    fs::write(home.join("config.yaml"), REVIEW_BACKENDS_CONFIG).expect("the config is written");

    let stub_bin = root.path().join("stub-bin");
    fs::create_dir(&stub_bin).expect("the stub directory is created");
    charliebot_shell_harness::write_executable(&stub_bin.join("gh"), GH_STUB);
    let trigger_log = root.path().join("trigger-log");
    let charliebot_stub = TRIGGER_STUB
      .replace("TRIGGER_LOG", &trigger_log.display().to_string())
      .replace("BUILT_BINARY", env!("CARGO_BIN_EXE_charliebot"));
    charliebot_shell_harness::write_executable(&stub_bin.join("charliebot"), charliebot_stub);
    let gh_state = root.path().join("gh-state");
    fs::create_dir(&gh_state).expect("the gh state directory is created");

    Venue {
      _root: root,
      origin,
      repo,
      worktree,
      home,
      stub_bin,
      gh_state,
      trigger_log,
      caller_token: None,
      push_guard: false,
    }
  }

  fn path_with_stub(&self) -> String {
    format!("{}:{}", self.stub_bin.display(), std::env::var("PATH").expect("PATH is set"))
  }

  fn gh(&self, args: &[&str]) -> String {
    let output = Command::new(self.stub_bin.join("gh"))
      .args(args)
      .env("PATH", self.path_with_stub())
      .env("GH_STUB_STATE", &self.gh_state)
      .env("GH_STUB_ORIGIN", &self.origin)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_NOSYSTEM", "1")
      .output()
      .expect("the gh stand-in runs");
    assert!(
      output.status.success(),
      "gh {args:?} failed: {}",
      String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("gh prints UTF-8").trim().to_string()
  }

  /// The worker's own landing request: the task branch pushed and a PR opened on it.
  fn open_worker_pr(&self) -> String {
    self.open_worker_pr_with_text("feature", "")
  }

  fn open_worker_pr_with_text(&self, title: &str, body: &str) -> String {
    git(&self.worktree, &["push", "-q", "origin", TASK_BRANCH]);
    self.gh(&[
      "api",
      "repos/owner/repo/pulls",
      "-X",
      "POST",
      "-f",
      &format!("head={TASK_BRANCH}"),
      "-f",
      &format!("title={title}"),
      "-f",
      &format!("body={body}"),
    ]);
    self.origin_tip(TASK_BRANCH)
  }

  fn origin_tip(&self, branch: &str) -> String {
    git(&self.origin, &["rev-parse", &format!("refs/heads/{branch}")])
  }

  /// The state of the task's first PR: `OPEN`, `CLOSED` or `MERGED`.
  fn pr_state(&self) -> String {
    let pr: Value = serde_json::from_str(&self.gh(&["api", "repos/owner/repo/pulls/1"]))
      .expect("the gh stand-in prints JSON");
    if pr["merged"] == true {
      return "MERGED".to_string();
    }
    pr["state"].as_str().expect("the PR has a state").to_uppercase()
  }

  fn pr_text(&self) -> (String, String) {
    (
      fs::read_to_string(self.gh_state.join("prs/1/title")).expect("the PR title is stored"),
      fs::read_to_string(self.gh_state.join("prs/1/body")).expect("the PR body is stored"),
    )
  }

  fn origin_has_task_branch(&self) -> bool {
    Command::new("git")
      .args(["--git-dir"])
      .arg(&self.origin)
      .args(["show-ref", "--verify", "--quiet"])
      .arg(format!("refs/heads/{TASK_BRANCH}"))
      .status()
      .expect("git checks the origin ref")
      .success()
  }

  fn gh_calls(&self) -> String {
    fs::read_to_string(self.gh_state.join("calls")).unwrap_or_default()
  }

  /// Makes the landing's next push to main take effect and then lose its answer; see `LOSING_MAIN_PUSH_GIT_STUB`.
  fn lose_the_next_main_push_answer(&self) {
    let marker = self.gh_state.join("lose-main-push");
    fs::write(&marker, "").expect("the lost-answer marker is staged");
    let stub = LOSING_MAIN_PUSH_GIT_STUB
      .replace("LOSE_MARKER", &marker.display().to_string())
      .replace("PUSH_LOG", &self.gh_state.join("main-pushes").display().to_string())
      .replace("REAL_GIT", &real_git().display().to_string());
    charliebot_shell_harness::write_executable(&self.stub_bin.join("git"), stub);
  }

  /// Makes the first `call` of the task branch, `fetch` or `push`, time out after it runs; see `TASK_BRANCH_GIT_STUB`.
  fn inject_task_branch_timeout(&self, call: &str) {
    let marker = self.gh_state.join("fail-task-branch-call");
    fs::write(&marker, "").expect("the injected timeout is staged");
    let stub = TASK_BRANCH_GIT_STUB
      .replace("INJECTED", call)
      .replace("TASK_BRANCH", TASK_BRANCH)
      .replace("FAIL_MARKER", &marker.display().to_string())
      .replace("CALLS", &self.gh_state.join("task-branch-calls").display().to_string())
      .replace("REAL_GIT", &real_git().display().to_string());
    charliebot_shell_harness::write_executable(&self.stub_bin.join("git"), stub);
  }

  /// The task-branch calls the stand-in logged, one verb per line.
  fn task_branch_calls(&self) -> String {
    fs::read_to_string(self.gh_state.join("task-branch-calls"))
      .expect("the task-branch calls are logged")
  }

  /// Run `charliebot land --task` from the task worktree; returns the process output.
  fn land_output(&self) -> Output {
    self.land_output_with_args(&[])
  }

  /// Starts a stand-in live server that knows `sessions`, and points the home's config and credential at it, so the
  /// landing's session check reads that server. A landing makes one session check per `/?session=` View line at its
  /// first call.
  fn live_server_knows(&self, sessions: &[&str]) {
    let routes: Vec<String> =
      sessions.iter().map(|session| format!("/api/sessions/{session}")).collect();
    let (port, _server) =
      stand_in::serve(
        2,
        move |path| if routes.iter().any(|route| route == path) { 200 } else { 404 },
      );
    fs::write(
      self.home.join("config.yaml"),
      format!("server:\n  port: {port}\n{REVIEW_BACKENDS_CONFIG}"),
    )
    .expect("the config is written");
    fs::write(self.home.join("credentials.yaml"), "charliebot:\n  access_key: test-key\n")
      .expect("the credentials are written");
  }

  /// Writes the review run's raw event stream, which shows a successful read of each screenshot in the home's `shots`
  /// directory, as a review run reads them before it lands a web page change. Writes nothing unless both the directory and
  /// a review run exist.
  fn write_review_reads(&self) {
    let shots = self.home.join("shots");
    let run_dir =
      self.home.join("sessions").join(TASK_SESSION).join("data").join("runs").join(REVIEW_RUN);
    if !shots.is_dir() || !run_dir.is_dir() {
      return;
    }
    let mut pngs: Vec<PathBuf> = fs::read_dir(&shots)
      .expect("the screenshot directory reads")
      .map(|entry| entry.expect("the screenshot entry reads").path())
      .filter(|path| path.extension().is_some_and(|extension| extension == "png"))
      .collect();
    pngs.sort();
    let mut lines = Vec::new();
    for (index, png) in pngs.iter().enumerate() {
      let id = format!("toolu_{index}");
      lines.push(
        json!({"type": "assistant", "message": {"content": [
          {"type": "tool_use", "id": id.clone(), "name": "Read", "input": {"file_path": png.display().to_string()}}
        ]}})
        .to_string(),
      );
      lines.push(
        json!({"type": "user", "message": {"content": [
          {"type": "tool_result", "tool_use_id": id, "is_error": false, "content": "ok"}
        ]}})
        .to_string(),
      );
    }
    fs::write(run_dir.join("agent.raw.ndjson"), lines.join("\n") + "\n")
      .expect("the review reads are written");
  }

  /// Runs `charliebot land --task`. A landing that registers its wake returns `waiting`; the wake then runs the
  /// registered command, as the trigger does, and its output is the landing's result.
  fn land_output_with_args(&self, extra_args: &[&str]) -> Output {
    self.write_review_reads();
    let mut command = Command::new(env!("CARGO_BIN_EXE_charliebot"));
    command
      .args(["land", "--task", TASK_SESSION])
      .args(extra_args)
      .current_dir(&self.worktree)
      .env("CHARLIEBOT_HOME", &self.home)
      .env_remove("CHARLIEBOT_SESSION_ID")
      .env("CHARLIEBOT_REPO_ROOT", &self.repo)
      .env("PATH", self.path_with_stub())
      .env("GH_STUB_STATE", &self.gh_state)
      .env("GH_STUB_ORIGIN", &self.origin)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_NOSYSTEM", "1")
      .env_remove(RUN_TOKEN_ENV);
    if let Some(token) = &self.caller_token {
      command.env(RUN_TOKEN_ENV, token);
    }
    let output = command.output().expect("charliebot land runs");
    let waiting = serde_json::from_slice::<Value>(&output.stdout)
      .is_ok_and(|record| record["state"] == "waiting");
    if !waiting {
      return output;
    }
    self.run_wake()
  }

  /// Adds the review run of the task, whose record holds *work_commits* as its review started (`None` leaves the field
  /// out) and the worktree head its first review saw as `review_start_sha`, and makes the land calls that follow run
  /// as that review run: its run token rides in their environment.
  fn review_run(&mut self, work_commits: Option<u64>) {
    self.review_run_record(work_commits, true);
  }

  /// `review_run` whose record leaves `review_start_sha` out, as a record written before the field existed does.
  fn review_run_without_start(&mut self, work_commits: Option<u64>) {
    self.review_run_record(work_commits, false);
  }

  fn review_run_record(&mut self, work_commits: Option<u64>, review_start: bool) {
    let run_dir =
      self.home.join("sessions").join(TASK_SESSION).join("data").join("runs").join(REVIEW_RUN);
    fs::create_dir_all(&run_dir).expect("the review run directory is created");
    let mut run = json!({
      "id": REVIEW_RUN,
      "session_id": TASK_SESSION,
      "kind": "review",
      "review_of_run_id": TASK_RUN,
      "backend": REVIEW_OPTION,
      "repo_path": self.repo.display().to_string(),
      "base_branch": "main",
      "branch_name": TASK_BRANCH,
      "worktree_path": self.worktree.display().to_string(),
    });
    if let Some(count) = work_commits {
      run["work_commits"] = json!(count);
    }
    if review_start {
      run["review_start_sha"] = json!(git(&self.worktree, &["rev-parse", "HEAD"]));
    }
    fs::write(run_dir.join("metadata.json"), run.to_string())
      .expect("the review run record is written");
    self.act_as(REVIEW_RUN);
  }

  /// Writes the chain's landing record as an earlier landing left it: its state, its head *sha* and its fix rounds.
  fn seed_landing_record(&self, state: &str, sha: &str, fix_rounds: i64) {
    let record = json!({
      "state": state,
      "repo": self.repo.display().to_string(),
      "base": "main",
      "sha": sha,
      "pr_url": null,
      "checks": [],
      "head_pushed_at": null,
      "pushed_at": null,
      "rebase_retries": 0,
      "queue_ref": null,
      "fix_rounds": fix_rounds,
    });
    fs::write(
      self.home.join("sessions").join(TASK_SESSION).join("landing.json"),
      record.to_string(),
    )
    .expect("the landing record is written");
  }

  /// Makes the land calls that follow run as the task's work run: its run token rides in their environment.
  fn work_run(&mut self) {
    self.act_as(TASK_RUN);
  }

  /// Appends the `run_finished` fact of *run_id* to the task session's chat events, as the server writes it when the run
  /// ends. The run record keeps no `ended_at`, so the fact alone marks the run ended.
  fn record_run_finished(&self, run_id: &str) {
    let fact = json!({
      "id": format!("finished-{run_id}"),
      "type": "run_finished",
      "run_id": run_id,
      "outcome": "success",
      "input_event_ids": [],
    });
    let events = layout::chat_events_path(&self.home.join("sessions").join(TASK_SESSION));
    let mut log = OpenOptions::new()
      .create(true)
      .append(true)
      .open(&events)
      .expect("the task session's chat events open for append");
    writeln!(log, "{fact}").expect("the run_finished fact is appended");
  }

  /// Makes the calls that follow run as *run_id* of the task. The token is signed with the access key the credentials
  /// hold, as the server signs a run's token.
  fn act_as(&mut self, run_id: &str) {
    fs::write(
      self.home.join("credentials.yaml"),
      format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
    )
    .expect("the credentials are written");
    let claims = RunTokenClaims {
      session_id: TASK_SESSION.to_string(),
      run_id: run_id.to_string(),
      agent: "worker".to_string(),
    };
    self.caller_token =
      Some(run_token::sign_run_token(&claims, ACCESS_KEY).expect("the run token signs"));
  }

  /// Sets the task type of the task's record, which the caller check reads.
  fn set_task_type(&self, task_type: TaskType) {
    let path = self.home.join("sessions").join(TASK_SESSION).join("metadata.json");
    let mut metadata =
      read_session_metadata(&path).expect("the metadata reads").expect("the metadata exists");
    metadata.task.as_mut().expect("the task records its spec").task_type = Some(task_type);
    fs::write(&path, metadata.to_json_string(&[], false)).expect("the metadata is written");
  }

  /// The land-queue refs of the origin, which a queued landing pushes; empty when none is pushed.
  fn origin_land_queue_refs(&self) -> String {
    git(&self.origin, &["for-each-ref", "refs/land-queue"])
  }

  /// Asserts that a refused call changed nothing: main still names *main_tip*, no task branch or land-queue ref reached
  /// origin, no GitHub request went out, and no trigger was registered.
  fn assert_nothing_landed(&self, main_tip: &str) {
    assert_eq!(self.origin_tip("main"), main_tip, "the refused call moves no base branch");
    assert!(!self.origin_has_task_branch(), "the refused call pushes no task branch");
    assert_eq!(self.origin_land_queue_refs(), "", "the refused call pushes no land-queue ref");
    assert!(
      self.gh_calls().is_empty(),
      "the refused call makes no GitHub request: {}",
      self.gh_calls()
    );
    assert!(!self.trigger_log.exists(), "the refused call registers no trigger");
  }

  /// Runs `charliebot` with *args* in the task worktree as the calling run, and returns the output. The call is not
  /// followed by a wake: a refused call registers none.
  fn run_as_caller(&self, args: &[&str]) -> Output {
    self.caller_command(args).output().expect("charliebot runs")
  }

  /// Installs the wrapper hooks of a work run in the venue's home. The calls that follow name them in their environment
  /// as the agent environment does, so each push they make passes through the real push guard.
  fn install_push_guard(&mut self) {
    write_hooks(&self.home.join(HOOKS_DIR), Path::new(env!("CARGO_BIN_EXE_charliebot")))
      .expect("the wrapper hooks are written");
    self.push_guard = true;
  }

  fn caller_command(&self, args: &[&str]) -> Command {
    self.command_for(Path::new(env!("CARGO_BIN_EXE_charliebot")), args)
  }

  /// The calling run's command to *program* with *args* in the task worktree, under the venue's environment.
  fn command_for(&self, program: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(program);
    command
      .args(args)
      .current_dir(&self.worktree)
      .env("CHARLIEBOT_HOME", &self.home)
      .env("CHARLIEBOT_REPO_ROOT", &self.repo)
      .env("CHARLIEBOT_SESSION_ID", TASK_SESSION)
      .env("PATH", self.path_with_stub())
      .env("GH_STUB_STATE", &self.gh_state)
      .env("GH_STUB_ORIGIN", &self.origin)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_NOSYSTEM", "1");
    if let Some(token) = &self.caller_token {
      command.env(RUN_TOKEN_ENV, token);
    }
    if self.push_guard {
      command
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", HOOKS_PATH_KEY)
        .env("GIT_CONFIG_VALUE_0", self.home.join(HOOKS_DIR));
    }
    command
  }

  /// Runs the command the waiting landing registered, in the task worktree under the run's session id, as the trigger
  /// runs it. The trigger log holds the registrations of that one call; the call registers exactly one command.
  fn run_wake(&self) -> Output {
    let log = fs::read_to_string(&self.trigger_log).expect("the landing registered its wake");
    fs::remove_file(&self.trigger_log).expect("the trigger log is cleared for the next call");
    let commands: Vec<&str> = log
      .split("--end--\n")
      .filter_map(|record| {
        let args: Vec<&str> = record.lines().collect();
        args.iter().position(|arg| *arg == "--cmd").map(|at| args[at + 1])
      })
      .collect();
    assert_eq!(commands.len(), 1, "the landing registers one wake command: {log}");
    let mut command = Command::new("sh");
    command
      .arg("-c")
      .arg(commands[0])
      .current_dir(&self.worktree)
      .env("CHARLIEBOT_HOME", &self.home)
      .env("CHARLIEBOT_REPO_ROOT", &self.repo)
      .env("CHARLIEBOT_SESSION_ID", TASK_SESSION)
      .env("PATH", self.path_with_stub())
      .env("GH_STUB_STATE", &self.gh_state)
      .env("GH_STUB_ORIGIN", &self.origin)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_NOSYSTEM", "1");
    // The trigger launches the command from the registering call's environment, so the wake carries that run's token.
    if let Some(token) = &self.caller_token {
      command.env(RUN_TOKEN_ENV, token);
    }
    command.output().expect("the registered wake runs")
  }

  /// Run `charliebot land --task` from the task worktree; returns the exit code and the printed landing record.
  fn land(&self) -> (i32, Value) {
    self.land_with_args(&[])
  }

  fn land_with_args(&self, args: &[&str]) -> (i32, Value) {
    let output = self.land_output_with_args(args);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let record = serde_json::from_str(&stdout).unwrap_or_else(|error| {
      panic!(
        "charliebot land printed no landing record ({error}); stdout: {stdout}; stderr: {}; gh calls:\n{}",
        String::from_utf8_lossy(&output.stderr),
        self.gh_calls()
      )
    });
    (output.status.code().expect("charliebot land exits with a code"), record)
  }
}

#[test]
#[ignore = "integration"]
fn landing_marks_its_draft_pr_ready_before_main_merges_it() {
  let venue = Venue::with_feature_message(
    true,
    "feature.txt",
    "Add routing support",
    "Keep callers on a stable path.",
  );

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed");
  assert_eq!(
    venue.pr_text(),
    ("Add routing support".to_string(), "Keep callers on a stable path.".to_string())
  );
  let calls = venue.gh_calls();
  let create = calls
    .lines()
    .find(|call| call.starts_with("api repos/owner/repo/pulls -X POST "))
    .unwrap_or_else(|| panic!("the landing creates a PR: {calls}"));
  assert!(create.contains("-F draft=true"), "the created PR is a draft: {create}");
  assert_eq!(venue.pr_state(), "MERGED");
  assert_eq!(
    fs::read_to_string(venue.gh_state.join("prs/1/draft")).expect("the PR draft state reads"),
    "false"
  );
  assert!(
    calls.lines().any(|call| call == "pr ready 1 --repo owner/repo"),
    "the PR is marked ready: {calls}"
  );
}

/// GitHub answers the first two `gh pr ready` calls with its GraphQL server error. The queued landing tries the call again
/// inside its own turn, so the change lands once and the record reads `landed`; the failed tries write nothing else.
#[test]
#[ignore = "integration"]
fn a_server_error_on_marking_the_pr_ready_is_tried_again_and_the_change_lands_once() {
  let venue = Venue::with_feature_message(
    true,
    "feature.txt",
    "Add routing support",
    "Keep callers on a stable path.",
  );
  fs::write(venue.gh_state.join("fail-pr-ready"), "2").expect("the injected failures are staged");

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed");
  assert_eq!(
    fs::read_to_string(venue.gh_state.join("fail-pr-ready")).expect("the failure count reads"),
    "0"
  );
  let calls = venue.gh_calls();
  let ready = calls.lines().filter(|call| call.starts_with("pr ready ")).count();
  assert_eq!(ready, 3, "two failed tries and the one that sets the draft state:\n{calls}");
  assert_eq!(venue.pr_state(), "MERGED");
  assert_eq!(
    venue.origin_tip("main"),
    record["sha"].as_str().expect("the record names the landed sha")
  );
}

/// GitHub answers the first two pull listings with a 502. The landing's draft-PR step tries the
/// listing again, so the change lands once and exactly one PR is created.
#[test]
#[ignore = "integration"]
fn a_server_error_on_listing_the_task_prs_is_tried_again_and_the_change_lands_once() {
  let venue = Venue::with_feature_message(
    true,
    "feature.txt",
    "Add routing support",
    "Keep callers on a stable path.",
  );
  fs::write(venue.gh_state.join("fail-pr-list"), "2").expect("the injected failures are staged");

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed");
  assert_eq!(
    fs::read_to_string(venue.gh_state.join("fail-pr-list")).expect("the failure count reads"),
    "0"
  );
  let calls = venue.gh_calls();
  let creates =
    calls.lines().filter(|call| call.starts_with("api repos/owner/repo/pulls -X POST ")).count();
  assert_eq!(creates, 1, "one PR is created:\n{calls}");
  assert_eq!(venue.pr_state(), "MERGED");
  assert_eq!(
    venue.origin_tip("main"),
    record["sha"].as_str().expect("the record names the landed sha")
  );
}

/// The landing's push to main takes effect, and its answer is lost to a dropped connection. The landing reads main back,
/// finds its change there, and records it `landed` without a second push to main.
#[test]
#[ignore = "integration"]
fn a_main_push_whose_answer_was_lost_is_not_written_again() {
  let venue = Venue::with_feature_message(
    true,
    "feature.txt",
    "Add routing support",
    "Keep callers on a stable path.",
  );
  venue.lose_the_next_main_push_answer();

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed");
  assert!(!venue.gh_state.join("lose-main-push").exists(), "the lost answer was injected");
  let pushes =
    fs::read_to_string(venue.gh_state.join("main-pushes")).expect("the pushes to main are logged");
  assert_eq!(pushes.lines().count(), 1, "one push to main:\n{pushes}");
  assert_eq!(
    venue.origin_tip("main"),
    record["sha"].as_str().expect("the record names the landed sha")
  );
  assert_eq!(venue.pr_state(), "MERGED");
}

/// Origin holds the worker's earlier head, so the landing fetches the task branch to lease against it. That fetch
/// times out once on a dropped connection; the landing tries the fetch again and lands the amended head.
#[test]
#[ignore = "integration"]
fn a_timed_out_fetch_of_the_task_branch_is_tried_again_and_the_change_lands() {
  let venue = Venue::with_feature_message(
    true,
    "feature.txt",
    "Add routing support",
    "Keep callers on a stable path.",
  );
  venue.open_worker_pr_with_text("Add routing support", "Keep callers on a stable path.");
  git(
    &venue.worktree,
    &["commit", "-q", "--amend", "-m", "Add routing support.\n\nKeep callers on a stable path."],
  );
  venue.inject_task_branch_timeout("fetch");

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed");
  assert!(
    !venue.gh_state.join("fail-task-branch-call").exists(),
    "the timed-out fetch was injected"
  );
  let calls = venue.task_branch_calls();
  assert!(calls.starts_with("ls-remote\nfetch\nls-remote\nfetch\npush\n"), "{calls}");
  assert_eq!(
    venue.origin_tip("main"),
    record["sha"].as_str().expect("the record names the landed sha")
  );
  assert_eq!(venue.pr_state(), "MERGED");
}

/// The landing's first push of the task branch reaches origin and then reports a timed-out connection. The landing
/// reads the branch back, finds its head there, and goes on without pushing that head again.
#[test]
#[ignore = "integration"]
fn a_timed_out_task_branch_push_that_reached_origin_is_not_pushed_again() {
  let venue = Venue::with_feature_message(
    true,
    "feature.txt",
    "Add routing support",
    "Keep callers on a stable path.",
  );
  venue.inject_task_branch_timeout("push");

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed");
  assert!(
    !venue.gh_state.join("fail-task-branch-call").exists(),
    "the timed-out push was injected"
  );
  let calls = venue.task_branch_calls();
  assert!(calls.starts_with("ls-remote\npush\nls-remote\n"), "{calls}");
  assert_eq!(
    venue.origin_tip("main"),
    record["sha"].as_str().expect("the record names the landed sha")
  );
  assert_eq!(venue.pr_state(), "MERGED");
}

#[test]
#[ignore = "integration"]
fn explicit_title_and_body_file_override_the_commit_defaults() {
  let venue = Venue::new(true);
  let body_file = venue.home.join("description.md");
  fs::write(&body_file, "The reviewed change keeps the routing contract stable.\n")
    .expect("the PR description is written");
  let body_file = body_file.display().to_string();

  let (code, record) =
    venue.land_with_args(&["--title", "Reviewed routing change", "--body-file", &body_file]);

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(
    venue.pr_text(),
    (
      "Reviewed routing change".to_string(),
      "The reviewed change keeps the routing contract stable.\n".to_string()
    )
  );
}

#[test]
#[ignore = "integration"]
fn several_commits_without_explicit_pr_text_are_refused_before_any_push() {
  let venue = Venue::new(true);
  commit_with_message(&venue.worktree, "second.txt", "Second change", "");

  let output = venue.land_output();

  assert_ne!(output.status.code(), Some(0));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("2 commits"), "stderr: {stderr}");
  assert!(stderr.contains("--title"), "stderr: {stderr}");
  assert!(stderr.contains("skill writing-style, genre commits-and-prs"), "stderr: {stderr}");
  assert!(!venue.origin_has_task_branch());
  assert!(venue.gh_calls().is_empty(), "gh calls:\n{}", venue.gh_calls());
}

#[test]
#[ignore = "integration"]
fn several_commits_land_with_explicit_title_and_body_file() {
  let venue = Venue::new(true);
  commit_with_message(&venue.worktree, "second.txt", "Second change", "");
  let body_file = venue.home.join("several-commits.md");
  fs::write(&body_file, "Both commits make one routing change.\n")
    .expect("the PR description is written");
  let body_file = body_file.display().to_string();

  let (code, record) =
    venue.land_with_args(&["--title", "Routing change", "--body-file", &body_file]);

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed");
  assert_eq!(
    venue.pr_text(),
    ("Routing change".to_string(), "Both commits make one routing change.\n".to_string())
  );
}

#[test]
#[ignore = "integration"]
fn an_ended_run_token_is_refused_before_any_write() {
  let mut venue = Venue::new(true);
  venue.work_run();
  venue.record_run_finished(TASK_RUN);
  let main_tip = venue.origin_tip("main");

  let output = venue.land_output();

  assert_eq!(output.status.code(), Some(1), "stdout: {}", String::from_utf8_lossy(&output.stdout));
  let body: Value =
    serde_json::from_slice(&output.stderr).expect("the refusal is one JSON object on stderr");
  assert_eq!(body["error"], RUN_IDENTITY_UNKNOWN_DETAIL, "body: {body}");
  assert!(
    body["hint"].as_str().is_some_and(|hint| !hint.is_empty()),
    "the refusal carries the hint: {body}"
  );
  venue.assert_nothing_landed(&main_tip);
}

#[test]
#[ignore = "integration"]
fn several_commits_on_an_ungated_landing_without_explicit_pr_text_are_refused_before_any_push() {
  let venue = Venue::new(false);
  commit_with_message(&venue.worktree, "second.txt", "Second change", "");
  let base = git(&venue.origin, &["rev-parse", "refs/heads/main"]);

  let output = venue.land_output();

  assert_ne!(output.status.code(), Some(0));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("2 commits"), "stderr: {stderr}");
  assert!(stderr.contains("--title"), "stderr: {stderr}");
  assert_eq!(git(&venue.origin, &["rev-parse", "refs/heads/main"]), base, "main holds");
}

#[test]
#[ignore = "integration"]
fn several_commits_land_as_one_commit_whose_tree_is_the_branch_head() {
  let venue = Venue::new(false);
  commit_with_message(&venue.worktree, "second.txt", "Second change", "");
  let base = git(&venue.origin, &["rev-parse", "refs/heads/main"]);
  let head_tree = git(&venue.worktree, &["rev-parse", "HEAD^{tree}"]);
  let body_file = venue.home.join("several-commits.md");
  fs::write(&body_file, "Both commits make one routing change.\n")
    .expect("the PR description is written");
  let body_file = body_file.display().to_string();

  let (code, record) =
    venue.land_with_args(&["--title", "Routing change", "--body-file", &body_file]);

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed-no-ci");
  let main = git(&venue.origin, &["rev-parse", "refs/heads/main"]);
  assert_eq!(record["sha"].as_str(), Some(main.as_str()), "the record names the commit main holds");
  assert_eq!(
    git(&venue.origin, &["rev-parse", "refs/heads/main^"]),
    base,
    "main gains one commit over its base"
  );
  assert_eq!(
    git(&venue.origin, &["rev-parse", "refs/heads/main^{tree}"]),
    head_tree,
    "the commit holds the head's tree"
  );
  assert_eq!(
    git(&venue.origin, &["log", "-1", "--format=%B", "refs/heads/main"]),
    "Routing change\n\nBoth commits make one routing change.\n\n- feature.txt\n- Second change",
    "the title, the body, then the squashed subjects"
  );
}

fn merge_dev(venue: &Venue) -> String {
  git(&venue.repo, &["switch", "-q", "-c", "dev"]);
  commit(&venue.repo, "dev-one.txt");
  let dev = commit(&venue.repo, "dev-two.txt");
  git(&venue.repo, &["push", "-q", "origin", "dev"]);
  git(&venue.worktree, &["fetch", "-q", "origin", "dev"]);
  git(&venue.worktree, &["merge", "-q", "--no-ff", "origin/dev", "-m", "Merge dev"]);
  dev
}

#[test]
#[ignore = "integration"]
fn a_single_merge_lands_with_both_parents() {
  let venue = Venue::new(false);
  git(&venue.worktree, &["reset", "--hard", "origin/main"]);
  let first_parent = git(&venue.worktree, &["rev-parse", "HEAD"]);
  let dev = merge_dev(&venue);
  let merge = git(&venue.worktree, &["rev-parse", "HEAD"]);

  let (code, record) = venue.land_with_args(&[]);

  assert_eq!(code, 0, "{record}");
  assert_eq!(record["sha"], merge);
  assert_eq!(git(&venue.origin, &["rev-parse", "main^1"]), first_parent);
  assert_eq!(git(&venue.origin, &["rev-parse", "main^2"]), dev);
}

#[test]
#[ignore = "integration"]
fn a_multi_commit_merge_lands_without_rewriting_history() {
  let venue = Venue::new(false);
  let dev = merge_dev(&venue);
  commit(&venue.worktree, "after-merge.txt");
  let head = git(&venue.worktree, &["rev-parse", "HEAD"]);

  // The base has not moved, so the branch keeps its merge and writes no squash message: it needs no title.
  let (code, record) = venue.land();

  assert_eq!(code, 0, "{record}");
  assert_eq!(record["sha"], head);
  git(&venue.origin, &["merge-base", "--is-ancestor", &dev, "main"]);
}

/// The tree `git merge --squash` gives for the task's HEAD merged into `base`, in a scratch clone of the venue's origin
/// that fetches the HEAD from the worktree, since the ungated landing never pushes the task branch.
fn merge_squash_tree(venue: &Venue, base: &str) -> String {
  let parent = venue.origin.parent().expect("the origin has a parent directory");
  let scratch = parent.join("oracle");
  let origin = venue.origin.to_str().expect("the origin path is UTF-8");
  let worktree = venue.worktree.to_str().expect("the worktree path is UTF-8");
  git(parent, &["clone", "-q", origin, "oracle"]);
  git(&scratch, &["config", "user.name", "Synthetic"]);
  git(&scratch, &["config", "user.email", "synthetic@example.test"]);
  git(&scratch, &["fetch", "-q", worktree, "HEAD"]);
  git(&scratch, &["switch", "-q", "--detach", base]);
  git(&scratch, &["merge", "-q", "--squash", "FETCH_HEAD"]);
  git(&scratch, &["write-tree"])
}

#[test]
#[ignore = "integration"]
fn a_merge_branch_whose_base_moved_lands_as_one_commit_on_the_base() {
  let venue = Venue::new(false);
  merge_dev(&venue);
  git(&venue.repo, &["switch", "-q", "main"]);
  let base = commit(&venue.repo, "moved.txt");
  git(&venue.repo, &["push", "-q", "origin", "main"]);
  let expected_tree = merge_squash_tree(&venue, "origin/main");

  let (code, record) = venue.land_with_args(&["--title", "Change", "--body", "Description"]);

  assert_eq!(code, 0, "{record}");
  let main = git(&venue.origin, &["rev-parse", "main"]);
  assert_eq!(record["sha"], main);
  assert_eq!(git(&venue.origin, &["rev-parse", "main^"]), base);
  assert_eq!(git(&venue.origin, &["rev-parse", "main^{tree}"]), expected_tree);
  assert_eq!(git(&venue.origin, &["rev-list", "--count", "main^..main"]), "1");
}

#[test]
#[ignore = "integration"]
fn a_merge_branch_whose_base_moved_onto_its_file_is_refused_naming_the_file() {
  let venue = Venue::new(false);
  merge_dev(&venue);
  let head = git(&venue.worktree, &["rev-parse", "HEAD"]);
  git(&venue.repo, &["switch", "-q", "main"]);
  fs::write(venue.repo.join("dev-one.txt"), "main side\n").expect("the file is written");
  git(&venue.repo, &["add", "dev-one.txt"]);
  git(&venue.repo, &["commit", "-q", "-m", "main side"]);
  let base = git(&venue.repo, &["rev-parse", "HEAD"]);
  git(&venue.repo, &["push", "-q", "origin", "main"]);

  let output = venue.land_output_with_args(&["--title", "Change", "--body", "Description"]);

  assert!(!output.status.success());
  let error = String::from_utf8_lossy(&output.stderr);
  assert!(error.contains("dev-one.txt"), "{error}");
  assert_eq!(git(&venue.worktree, &["rev-parse", "HEAD"]), head);
  assert_eq!(git(&venue.origin, &["rev-parse", "main"]), base);
}

#[test]
#[ignore = "integration"]
fn a_squashed_web_change_with_supplementary_sizes_keeps_the_view_trailer_of_its_first_commit_once()
{
  let mut venue = Venue::with_feature_message(
    false,
    "web/static/js/tray.js",
    "Open the choice tray",
    "View: /diff?repo=charlie-bot&head=tray",
  );
  commit_with_message(&venue.worktree, "second.txt", "Second change", "");
  venue.review_run(Some(1));
  let shots = venue.home.join("shots");
  fs::create_dir(&shots).expect("the screenshot directory is created");
  let demo = demo_file(&shots);
  venue.live_server_knows(&["tray"]);
  let mut named = write_window_screenshots(&shots);
  named.push(write_screenshot(&shots, "shot-5120x1440.png", 5120, 1440));
  named.push(write_screenshot(&shots, "shot-3840x1080.png", 3840, 1080));
  let body = format!("Demo: {demo}\nView: /?session=tray\n{}", named.join(" "));

  let (code, record) = venue.land_with_args(&[
    "--title",
    "Open the choice tray",
    "--body",
    &body,
    "--evidence-dir",
    &evidence_arg(&shots),
  ]);

  assert_eq!(code, 0, "record: {record}");
  let landed = git(&venue.origin, &["log", "-1", "--format=%B", "refs/heads/main"]);
  for view in ["View: /diff?repo=charlie-bot&head=tray", "View: /?session=tray"] {
    assert_eq!(
      landed.lines().filter(|line| *line == view).count(),
      1,
      "{view} appears once in: {landed}"
    );
  }
}

/// The landing closes and rewrites PRs of its own branch alone, even when the pull list holds another branch's PR.
#[test]
#[ignore = "integration"]
fn a_landing_leaves_another_branchs_pr_alone_when_the_list_ignores_the_head_filter() {
  let venue = Venue::new(true);
  fs::write(venue.gh_state.join("ignore-head-filter"), "").expect("the flag is staged");
  // A branch at main's tip reads as merged, so the unrelated PR's branch gets a commit of its own first.
  let tree = git(&venue.origin, &["rev-parse", "main^{tree}"]);
  let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
  let commit = git(
    &venue.origin,
    &[&identity[..], &["commit-tree", &tree, "-p", "main", "-m", "other work"]].concat(),
  );
  git(&venue.origin, &["update-ref", "refs/heads/other", &commit]);
  venue.gh(&[
    "api",
    "repos/owner/repo/pulls",
    "-X",
    "POST",
    "-f",
    "head=other",
    "-f",
    "title=Unrelated",
    "-f",
    "body=",
  ]);
  let other = venue.gh_state.join("prs/1");

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(fs::read_to_string(other.join("state")).expect("the state reads").trim(), "OPEN");
  assert_eq!(fs::read_to_string(other.join("title")).expect("the title reads"), "Unrelated");
  assert!(!other.join("comment").exists(), "the unrelated PR gets no comment");
}

#[test]
#[ignore = "integration"]
fn a_stale_open_pr_is_updated_to_the_resolved_title_and_body() {
  let venue = Venue::new(true);
  venue.open_worker_pr_with_text("Previous commit title", "Description from an earlier commit.");

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(venue.pr_text(), ("feature.txt".to_string(), String::new()));
  let calls = venue.gh_calls();
  assert!(
    calls.lines().any(|call| call.starts_with("api repos/") && call.contains("/pulls/1 -X PATCH ")),
    "the stale PR is patched through the REST pull endpoint: {calls}"
  );
}

#[test]
#[ignore = "integration"]
fn an_unreadable_body_file_fails_before_push_or_pr_creation() {
  let venue = Venue::new(true);
  let missing_file = venue.home.join("missing-description.md").display().to_string();

  let output = venue.land_output_with_args(&["--body-file", &missing_file]);

  assert_ne!(output.status.code(), Some(0));
  assert!(!venue.origin_has_task_branch());
  assert!(venue.gh_calls().is_empty());
}

#[test]
#[ignore = "integration"]
fn an_empty_body_file_fails_before_push_or_pr_creation() {
  let venue = Venue::new(true);
  let body_file = venue.home.join("empty-description.md");
  fs::write(&body_file, " \n\t").expect("the empty description is written");
  let body_file = body_file.display().to_string();

  let output = venue.land_output_with_args(&["--body-file", &body_file]);

  assert_ne!(output.status.code(), Some(0));
  assert!(!venue.origin_has_task_branch());
  assert!(venue.gh_calls().is_empty());
}

#[test]
#[ignore = "integration"]
fn an_empty_title_fails_before_push_or_pr_creation() {
  let venue = Venue::new(true);

  let output = venue.land_output_with_args(&["--title", " \t\n"]);

  assert_ne!(output.status.code(), Some(0));
  assert!(!venue.origin_has_task_branch());
  assert!(venue.gh_calls().is_empty());
}

#[test]
#[ignore = "integration"]
fn ungated_landing_accepts_but_does_not_use_explicit_pr_text() {
  let venue = Venue::new(false);

  let (code, record) = venue.land_with_args(&["--title", "Unused title", "--body", "Unused body"]);

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed-no-ci");
  assert!(!venue.gh_calls().contains("pulls -X POST"));
}

/// A main that declares a pull_request workflow and no required-checks list is not held by the CI gate: the landing
/// records `landed-no-ci` and reads no check run.
#[test]
#[ignore = "integration"]
fn a_landing_in_a_repo_with_a_workflow_and_no_required_list_reads_no_check_run() {
  let venue = Venue::with_declaration(
    GITHUB_ORIGIN,
    GateDeclaration::WorkflowOnly,
    "feature.txt",
    "feature.txt",
    "",
  );

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed-no-ci");
  assert!(!venue.gh_calls().contains("check-runs"), "no check run is read: {}", venue.gh_calls());
}

/// The same repository's PR merges with no check wait: the merge reads no check run, and the merge command runs.
#[test]
#[ignore = "integration"]
fn a_pr_merge_in_a_repo_with_a_workflow_and_no_required_list_reads_no_check_run() {
  let venue = Venue::with_declaration(
    GITHUB_ORIGIN,
    GateDeclaration::WorkflowOnly,
    "feature.txt",
    "feature.txt",
    "",
  );
  let head = venue.open_worker_pr();
  let marker = venue.home.join("merged");
  let merge_cmd = format!("touch {}", marker.display());

  let merged = venue.run_as_caller(&[
    "land",
    "queue",
    "pr-merge",
    "--pr",
    "1",
    "--sha",
    &head,
    "--merge-cmd",
    &merge_cmd,
  ]);

  assert_eq!(
    merged.status.code(),
    Some(0),
    "the PR merges: {}",
    String::from_utf8_lossy(&merged.stderr)
  );
  assert!(marker.exists(), "the merge command ran");
  assert!(!venue.gh_calls().contains("check-runs"), "no check run is read: {}", venue.gh_calls());
}

/// Writes the demo file a passing body names into the evidence directory `shots`, and returns its file name.
fn demo_file(shots: &Path) -> String {
  fs::write(shots.join("demo.html"), "<html>the approved tray demo</html>")
    .expect("the demo is written");
  "demo.html".to_string()
}

#[test]
#[ignore = "integration"]
fn a_web_page_change_without_a_demo_line_is_refused() {
  let mut venue = Venue::new(false);
  let shots = web_change(&venue);
  venue.review_run(Some(1));
  let body = format!("View: /?session=tray\n{}", write_window_screenshots(&shots).join(" "));

  let output =
    venue.land_output_with_args(&["--body", &body, "--evidence-dir", &evidence_arg(&shots)]);

  assert_ne!(output.status.code(), Some(0));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("Demo"), "stderr: {stderr}");
  for size in charliebot_tasks::web_screenshots::window_sizes() {
    assert!(
      stderr.contains(&size.to_string()),
      "the refusal names the window size {size}: {stderr}"
    );
  }
  assert!(!venue.origin_has_task_branch());
  assert!(venue.gh_calls().is_empty(), "gh calls:\n{}", venue.gh_calls());
}

#[test]
#[ignore = "integration"]
fn a_web_page_change_without_a_view_line_is_refused() {
  let mut venue = Venue::new(false);
  let shots = web_change(&venue);
  venue.review_run(Some(1));
  let demo = demo_file(&shots);
  let body = format!("Demo: {demo}\n{}", write_window_screenshots(&shots).join(" "));

  let output =
    venue.land_output_with_args(&["--body", &body, "--evidence-dir", &evidence_arg(&shots)]);

  assert_ne!(output.status.code(), Some(0));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("View"), "stderr: {stderr}");
  assert!(!venue.origin_has_task_branch());
  assert!(venue.gh_calls().is_empty(), "gh calls:\n{}", venue.gh_calls());
}

#[test]
#[ignore = "integration"]
fn a_web_page_change_with_a_missing_required_size_is_refused_even_with_supplementary_sizes() {
  let mut venue = Venue::new(false);
  let shots = web_change(&venue);
  venue.review_run(Some(1));
  let demo = demo_file(&shots);
  let mut named = write_window_screenshots(&shots);
  // Supplementary captures are allowed, but they cannot replace the missing first window size's view.
  named.remove(0);
  named.push(write_screenshot(&shots, "review-5120x1440.png", 5120, 1440));
  named.push(write_screenshot(&shots, "review-3840x1080.png", 3840, 1080));
  let body = format!("Demo: {demo}\nView: /?session=tray\n{}", named.join(" "));

  let output =
    venue.land_output_with_args(&["--body", &body, "--evidence-dir", &evidence_arg(&shots)]);

  assert_ne!(output.status.code(), Some(0));
  let stderr = String::from_utf8_lossy(&output.stderr);
  let missing = charliebot_tasks::web_screenshots::window_sizes()[0];
  assert!(
    stderr.contains(&format!("needs 1 at {missing}")),
    "the refusal names the missing required size: {stderr}"
  );
  assert!(!stderr.contains("sizes outside the set"), "supplementary sizes are accepted: {stderr}");
  assert!(!venue.origin_has_task_branch());
  assert!(venue.gh_calls().is_empty(), "gh calls:\n{}", venue.gh_calls());
}

#[test]
#[ignore = "integration"]
fn a_web_page_change_lands_with_demo_view_and_each_window_size_and_carries_the_view_trailer() {
  let mut venue = Venue::new(false);
  let shots = web_change(&venue);
  venue.review_run(Some(1));
  let demo = demo_file(&shots);
  venue.live_server_knows(&["tray"]);
  let body =
    format!("Demo: {demo}\nView: /?session=tray\n{}", write_window_screenshots(&shots).join(" "));

  // The branch holds two commits, so the landing needs the title its one squash commit takes.
  let (code, record) = venue.land_with_args(&[
    "--title",
    "Open the choice tray",
    "--body",
    &body,
    "--evidence-dir",
    &evidence_arg(&shots),
  ]);

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed-no-ci");
  let landed = git(&venue.origin, &["log", "-1", "--format=%B", "refs/heads/main"]);
  assert!(
    landed.lines().any(|line| line == "View: /?session=tray"),
    "the landed commit carries the View trailer: {landed}"
  );
}

#[test]
#[ignore = "integration"]
fn a_web_page_change_naming_a_session_the_live_server_does_not_know_is_refused_before_the_merge() {
  let mut venue = Venue::new(false);
  let shots = web_change(&venue);
  venue.review_run(Some(1));
  let demo = demo_file(&shots);
  venue.live_server_knows(&["tray"]);
  let body = format!(
    "Demo: {demo}\nView: /?session=unknown\n{}",
    write_window_screenshots(&shots).join(" ")
  );

  let output =
    venue.land_output_with_args(&["--body", &body, "--evidence-dir", &evidence_arg(&shots)]);

  assert_ne!(output.status.code(), Some(0));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("must name a session that the live server knows"), "stderr: {stderr}");
  assert!(stderr.contains("session unknown is not one"), "stderr: {stderr}");
  assert!(!venue.origin_has_task_branch());
  assert!(venue.gh_calls().is_empty(), "gh calls:\n{}", venue.gh_calls());
}

#[test]
#[ignore = "integration"]
fn a_commit_message_view_with_an_empty_session_id_is_refused_before_the_push() {
  let venue =
    Venue::with_feature_message(false, "feature.txt", "Open the tray", "View: /?session=");

  let output = venue.land_output();

  assert_ne!(output.status.code(), Some(0));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("is not a session id"), "stderr: {stderr}");
  assert!(!venue.origin_has_task_branch());
  assert!(venue.gh_calls().is_empty(), "gh calls:\n{}", venue.gh_calls());
}

#[test]
#[ignore = "integration"]
fn a_commit_message_view_naming_a_session_the_live_server_does_not_know_is_refused_before_the_push()
{
  let venue =
    Venue::with_feature_message(false, "feature.txt", "Open the tray", "View: /?session=unknown");
  venue.live_server_knows(&["tray"]);

  let output = venue.land_output();

  assert_ne!(output.status.code(), Some(0));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("must name a session that the live server knows"), "stderr: {stderr}");
  assert!(stderr.contains("session unknown is not one"), "stderr: {stderr}");
  assert!(!venue.origin_has_task_branch());
  assert!(venue.gh_calls().is_empty(), "gh calls:\n{}", venue.gh_calls());
}

#[test]
#[ignore = "integration"]
fn a_commit_message_marked_view_naming_a_session_the_live_server_does_not_know_lands_with_its_marker()
 {
  let venue = Venue::with_feature_message(
    false,
    "feature.txt",
    "Open the tray",
    "View (not-found): /?session=unknown",
  );
  venue.live_server_knows(&["tray"]);

  let output = venue.land_output();

  assert_eq!(output.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&output.stderr));
  let landed = git(&venue.origin, &["log", "-1", "--format=%B", "refs/heads/main"]);
  assert!(
    landed.lines().any(|line| line == "View (not-found): /?session=unknown"),
    "the landed commit carries the marked View trailer: {landed}"
  );
}

#[test]
#[ignore = "integration"]
fn a_commit_message_marked_view_naming_a_session_the_live_server_knows_is_refused_before_the_push()
{
  let venue = Venue::with_feature_message(
    false,
    "feature.txt",
    "Open the tray",
    "View (not-found): /?session=tray",
  );
  venue.live_server_knows(&["tray"]);

  let output = venue.land_output();

  assert_ne!(output.status.code(), Some(0));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("View (not-found)"), "stderr: {stderr}");
  assert!(!venue.origin_has_task_branch());
}

#[test]
#[ignore = "integration"]
fn a_commit_message_events_view_naming_a_session_the_live_server_knows_lands_with_its_trailer() {
  let venue = Venue::with_feature_message(
    false,
    "feature.txt",
    "Open the tray",
    "View: /sessions/tray/events?tab=status",
  );
  venue.live_server_knows(&["tray"]);

  let output = venue.land_output();

  assert_eq!(output.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&output.stderr));
  let landed = git(&venue.origin, &["log", "-1", "--format=%B", "refs/heads/main"]);
  assert!(
    landed.lines().any(|line| line == "View: /sessions/tray/events?tab=status"),
    "the landed commit carries the events View trailer: {landed}"
  );
}

#[test]
#[ignore = "integration"]
fn a_commit_message_events_view_naming_a_session_the_live_server_does_not_know_is_refused_before_the_push()
 {
  let venue = Venue::with_feature_message(
    false,
    "feature.txt",
    "Open the tray",
    "View: /sessions/unknown/events",
  );
  venue.live_server_knows(&["tray"]);

  let output = venue.land_output();

  assert_ne!(output.status.code(), Some(0));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("must name a session that the live server knows"), "stderr: {stderr}");
  assert!(stderr.contains("session unknown is not one"), "stderr: {stderr}");
  assert!(!venue.origin_has_task_branch());
  assert!(venue.gh_calls().is_empty(), "gh calls:\n{}", venue.gh_calls());
}

#[test]
#[ignore = "integration"]
fn a_commit_message_marked_events_view_naming_a_session_the_live_server_does_not_know_lands_with_its_marker()
 {
  let venue = Venue::with_feature_message(
    false,
    "feature.txt",
    "Open the tray",
    "View (not-found): /sessions/unknown/events",
  );
  venue.live_server_knows(&["tray"]);

  let output = venue.land_output();

  assert_eq!(output.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&output.stderr));
  let landed = git(&venue.origin, &["log", "-1", "--format=%B", "refs/heads/main"]);
  assert!(
    landed.lines().any(|line| line == "View (not-found): /sessions/unknown/events"),
    "the landed commit carries the marked events View trailer: {landed}"
  );
}

#[test]
#[ignore = "integration"]
fn a_commit_message_events_view_naming_two_sessions_is_refused_before_the_push() {
  let venue = Venue::with_feature_message(
    false,
    "feature.txt",
    "Open the tray",
    "View: /sessions/tray/events?session=other",
  );
  venue.live_server_knows(&["tray", "other"]);

  let output = venue.land_output();

  assert_ne!(output.status.code(), Some(0));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("names 2 sessions"), "stderr: {stderr}");
  assert!(!venue.origin_has_task_branch());
  assert!(venue.gh_calls().is_empty(), "gh calls:\n{}", venue.gh_calls());
}

#[test]
#[ignore = "integration"]
fn a_web_page_change_with_an_events_view_lands_and_carries_the_view_trailer() {
  let mut venue = Venue::new(false);
  let shots = web_change(&venue);
  venue.review_run(Some(1));
  let demo = demo_file(&shots);
  venue.live_server_knows(&["tray"]);
  let body = format!(
    "Demo: {demo}\nView: /sessions/tray/events\n{}",
    write_window_screenshots(&shots).join(" ")
  );

  let (code, record) = venue.land_with_args(&[
    "--title",
    "Open the choice tray",
    "--body",
    &body,
    "--evidence-dir",
    &evidence_arg(&shots),
  ]);

  assert_eq!(code, 0, "record: {record}");
  let landed = git(&venue.origin, &["log", "-1", "--format=%B", "refs/heads/main"]);
  assert!(
    landed.lines().any(|line| line == "View: /sessions/tray/events"),
    "the landed commit carries the events View trailer: {landed}"
  );
}

#[test]
#[ignore = "integration"]
fn a_web_page_change_naming_a_file_the_evidence_directory_lacks_is_refused_before_the_push() {
  let mut venue = Venue::new(false);
  let shots = web_change(&venue);
  venue.review_run(Some(1));
  let demo = demo_file(&shots);
  let mut named = write_window_screenshots(&shots);
  named.push("missing-review.png".to_string());
  let body = format!("Demo: {demo}\nView: /?session=tray\n{}", named.join(" "));

  let output =
    venue.land_output_with_args(&["--body", &body, "--evidence-dir", &evidence_arg(&shots)]);

  assert_ne!(output.status.code(), Some(0));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("missing-review.png"), "stderr: {stderr}");
  assert!(!venue.origin_has_task_branch());
  assert!(venue.gh_calls().is_empty(), "gh calls:\n{}", venue.gh_calls());
}

#[test]
#[ignore = "integration"]
fn a_web_page_change_without_an_evidence_directory_is_refused_before_the_push() {
  let mut venue = Venue::new(false);
  let shots = web_change(&venue);
  venue.review_run(Some(1));
  let demo = demo_file(&shots);
  let body =
    format!("Demo: {demo}\nView: /?session=tray\n{}", write_window_screenshots(&shots).join(" "));

  let output = venue.land_output_with_args(&["--body", &body]);

  assert_ne!(output.status.code(), Some(0));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("--evidence-dir"), "stderr: {stderr}");
  assert!(!venue.origin_has_task_branch());
  assert!(venue.gh_calls().is_empty(), "gh calls:\n{}", venue.gh_calls());
}

/// A task whose spec declares branch delivery: the review run's land call publishes the task branch and leaves main.
#[test]
#[ignore = "integration"]
fn a_branch_delivery_publishes_the_task_branch_and_leaves_the_base_unmoved() {
  let mut venue = Venue::new(true);
  let path = venue.home.join("sessions").join(TASK_SESSION).join("metadata.json");
  let mut metadata =
    read_session_metadata(&path).expect("the metadata reads").expect("the metadata exists");
  let task = metadata.task.as_mut().expect("the task records its spec");
  (task.task_type, task.goal) =
    (Some(TaskType::Implement), "## Goal\nShip.\n\n## Delivery\n- branch\n".to_string());
  fs::write(&path, metadata.to_json_string(&[], false)).expect("the metadata is written");
  venue.review_run(Some(1));
  let main_tip = venue.origin_tip("main");

  let (code, record) = venue.land();

  assert_eq!(
    (code, record["state"].as_str()),
    (0, Some("approved-not-landed")),
    "record: {record}"
  );
  assert_eq!(venue.origin_tip("main"), main_tip, "the base branch does not move");
  assert_eq!(Some(venue.origin_tip(TASK_BRANCH).as_str()), record["sha"].as_str());
  assert!(venue.gh_calls().is_empty(), "a branch delivery opens no PR: {}", venue.gh_calls());
}

/// A web test file is no served page, so its landing carries no Demo, View or screenshot and lands.
#[test]
#[ignore = "integration"]
fn a_change_to_web_tests_lands_without_demo_view_or_screenshots() {
  let venue = Venue::with_feature_message(
    false,
    "web/tests/websocket_reconnect_poke.test.js",
    "Cover the reconnect poke",
    "",
  );

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed-no-ci");
  let landed = record["sha"].as_str().expect("the record names the landed sha").to_string();
  assert_eq!(venue.origin_tip("main"), landed);
}

/// The path that left rebase-landed PRs open: a worker pushes the task branch and opens a PR, then main moves
/// before the base push. The landing rebases and pushes a patch-equivalent copy under a new sha. GitHub never
/// marks that PR merged, so the landing closes it.
#[test]
#[ignore = "integration"]
fn a_rebased_landing_closes_the_pr_whose_head_it_never_pushed() {
  let venue = Venue::new(false);
  let pr_head = venue.open_worker_pr();
  commit(&venue.repo, "moved-main.txt");
  git(&venue.repo, &["push", "-q", "origin", "main"]);

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed-no-ci");
  let landed = record["sha"].as_str().expect("the record names the landed sha").to_string();
  assert_eq!(venue.origin_tip("main"), landed);
  assert_ne!(pr_head, landed, "the landing rebased onto the moved main");
  assert_eq!(
    venue.origin_tip(TASK_BRANCH),
    pr_head,
    "the ungated landing leaves the task branch where the worker left it"
  );
  assert_eq!(venue.pr_state(), "CLOSED");
  let comment =
    fs::read_to_string(venue.gh_state.join("prs/1/comment")).expect("the close leaves a comment");
  assert!(comment.contains(&landed), "the closing comment names the landed sha: {comment}");
}

/// A Gitee origin that holds the task branch has no PR to close: the landing lands, and the `gh` stand-in, which fails
/// every call, is never reached.
#[test]
#[ignore = "integration"]
fn a_landing_on_a_non_github_origin_lands_and_calls_no_gh() {
  let venue = Venue::with_origin(GITEE_ORIGIN, false, "feature.txt", "feature.txt", "");
  fs::write(venue.stub_bin.join("gh"), FAILING_GH_STUB)
    .expect("the failing gh stand-in is written");
  git(&venue.worktree, &["push", "-q", "origin", TASK_BRANCH]);

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed-no-ci");
  let landed = record["sha"].as_str().expect("the record names the landed sha");
  assert_eq!(venue.origin_tip("main"), landed);
  assert_eq!(venue.gh_calls(), "", "a non-GitHub origin has no PR cleanup, so no gh runs");
}

/// Under the gate, main moves between the task-branch push and the base push. The landing rebases onto the moved
/// main and never pushes the task branch again, so GitHub cannot mark the PR merged: the landing closes it.
#[test]
#[ignore = "integration"]
fn a_gated_landing_that_main_overtakes_ends_with_its_pr_closed() {
  let venue = Venue::new(true);
  let pr_head = venue.open_worker_pr();
  let moved_main = commit(&venue.repo, "moved-main.txt");
  git(&venue.repo, &["push", "-q", "origin", "main:refs/heads/moved-main"]);
  fs::write(venue.gh_state.join("advance-main"), &moved_main).expect("the main move is staged");

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed");
  assert_eq!(
    record["rebase_retries"], 1,
    "main moved once between the branch push and the base push"
  );
  let landed = record["sha"].as_str().expect("the record names the landed sha").to_string();
  assert_eq!(venue.origin_tip("main"), landed);
  assert_eq!(
    venue.origin_tip(TASK_BRANCH),
    pr_head,
    "the rebased write leaves the task branch where the first push left it"
  );
  assert_eq!(venue.pr_state(), "CLOSED");
  let comment =
    fs::read_to_string(venue.gh_state.join("prs/1/comment")).expect("the close leaves a comment");
  assert!(comment.contains(&landed), "the closing comment names the landed sha: {comment}");
}

/// A local pre-push hook that refuses pushes to the base branch — the worktree shares the main
/// checkout's hooks directory, as a task worktree does. The refusal is not a moved base, so the
/// landing ends on the first round with the hook's own message.
#[test]
#[ignore = "integration"]
fn a_hook_refused_base_push_fails_on_the_first_round_with_the_hooks_message() {
  let venue = Venue::new(false);
  let hook_calls = venue.home.join("pre-push-calls");
  let hook = venue.repo.join(".git/hooks/pre-push");
  let script = [
    "#!/usr/bin/env bash",
    "while read -r _local_ref _local_sha remote_ref _remote_sha; do",
    &format!("  echo \"$remote_ref\" >>{}", hook_calls.display()),
    "  if [ \"$remote_ref\" = refs/heads/main ]; then",
    "    echo 'pre-push: push to main is restricted; use merge_to_main.sh <branch>' >&2",
    "    exit 1",
    "  fi",
    "done",
  ]
  .join("\n");
  charliebot_shell_harness::write_executable(&hook, script);

  let output = venue.land_output();

  assert_eq!(output.status.code(), Some(1));
  let stderr = String::from_utf8_lossy(&output.stderr);
  let json_error = stderr.lines().last().expect("the failure prints a JSON error");
  let parsed = serde_json::from_str::<Value>(json_error)
    .expect("the failure's last stderr line is a JSON error");
  let error = parsed["error"].as_str().expect("the error is a string").to_string();
  assert!(error.contains("push to main is restricted"), "error: {error}");
  assert!(!error.contains("kept moving"), "error: {error}");
  // The queue pushes its turn and entry refs through the same hook; the refusal is for main, which is pushed once.
  let calls = fs::read_to_string(&hook_calls).expect("the hook recorded the pushes");
  let main_pushes = calls.lines().filter(|remote_ref| *remote_ref == "refs/heads/main").count();
  assert_eq!(
    main_pushes, 1,
    "the landing pushes main once, and the refusal is not retried: {calls}"
  );
}

#[test]
#[ignore = "integration"]
fn the_help_names_every_window_size() {
  let output = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args(["land", "--help"])
    .output()
    .expect("charliebot land --help runs");

  assert_eq!(output.status.code(), Some(0));
  let help = String::from_utf8_lossy(&output.stdout);
  for size in charliebot_tasks::web_screenshots::window_sizes() {
    assert!(help.contains(&size.to_string()), "the help names {size}: {help}");
  }
}

#[test]
#[ignore = "integration"]
fn the_help_says_which_base_the_ci_gate_covers() {
  let output = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args(["land", "--help"])
    .output()
    .expect("charliebot land --help runs");

  assert_eq!(output.status.code(), Some(0));
  // clap wraps the summary at the terminal width, so the phrases are matched on one line.
  let help =
    String::from_utf8_lossy(&output.stdout).split_whitespace().collect::<Vec<_>>().join(" ");
  assert!(help.contains("the default branch"), "the help names the gated base: {help}");
  assert!(help.contains("open no PR"), "the help says an ungated base opens no PR: {help}");
  assert!(help.contains("landed-no-ci"), "the help names the ungated record state: {help}");
}

#[test]
#[ignore = "integration"]
fn the_help_names_every_protected_web_change_path() {
  let output = Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args(["land", "--help"])
    .output()
    .expect("charliebot land --help runs");

  assert_eq!(output.status.code(), Some(0));
  // clap wraps the summary at the terminal width; a path holds no space, so it stays whole on one line.
  let help =
    String::from_utf8_lossy(&output.stdout).split_whitespace().collect::<Vec<_>>().join(" ");
  let entries = charliebot_tasks::web_screenshots::protected::PROTECTED_PATHS;
  for entry in entries.iter().filter(|entry| entry.counts_as_web) {
    assert!(help.contains(entry.path), "the help names the web change path {}: {help}", entry.path);
  }
}

/// A review run whose work run delivered no commit only verifies: its land call is refused, and the refusal lands
/// nothing on origin.
fn assert_refused_before_push(venue: &Venue) -> String {
  let output = venue.land_output();
  assert_ne!(
    output.status.code(),
    Some(0),
    "the land call is refused: {}",
    String::from_utf8_lossy(&output.stdout)
  );
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains(TASK_RUN), "the refusal names the work run it refuses for: {stderr}");
  assert!(!venue.origin_has_task_branch(), "the refused call pushes no task branch");
  assert!(
    venue.gh_calls().is_empty(),
    "the refused call makes no GitHub request: {}",
    venue.gh_calls()
  );
  stderr.into_owned()
}

#[test]
#[ignore = "integration"]
fn a_review_run_whose_work_run_delivered_no_commit_is_refused_before_any_push() {
  let mut venue = Venue::new(false);
  venue.review_run(Some(0));

  let stderr = assert_refused_before_push(&venue);
  assert!(
    stderr.contains("delivered no commit"),
    "the refusal names the missing work commit: {stderr}"
  );
  assert!(stderr.contains("re-dispatch"), "the refusal names the next step: {stderr}");
}

#[test]
#[ignore = "integration"]
fn a_review_run_whose_work_run_delivered_a_commit_lands() {
  let mut venue = Venue::new(false);
  venue.review_run(Some(1));

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed-no-ci");
}

#[test]
#[ignore = "integration"]
fn a_review_run_record_without_a_commit_count_is_refused_before_any_push() {
  let mut venue = Venue::new(false);
  venue.review_run(None);

  let stderr = assert_refused_before_push(&venue);
  assert!(stderr.contains("no commit count"), "the refusal names the missing count: {stderr}");
  assert!(stderr.contains("re-dispatch"), "the refusal names the next step: {stderr}");
}

#[test]
#[ignore = "integration"]
fn a_review_run_record_without_a_review_start_is_refused_before_any_push() {
  let mut venue = Venue::new(false);
  venue.review_run_without_start(Some(1));

  let stderr = assert_refused_before_push(&venue);
  assert!(stderr.contains("no review start sha"), "the refusal names the missing start: {stderr}");
  assert!(stderr.contains("re-dispatch"), "the refusal names the next step: {stderr}");
}

/// The landing of a head that moved after its review started exits 10 and writes the record of *state* to stdout.
/// The record names the moved head and the review start, and the server queues the review that the state names.
fn assert_moved_head(output: &Output, state: &str, start: &str, moved: &str) {
  assert_eq!(
    output.status.code(),
    Some(10),
    "the moved head is recorded for a review: {}",
    String::from_utf8_lossy(&output.stderr)
  );
  let record: Value =
    serde_json::from_slice(&output.stdout).expect("the landing record is on stdout");
  assert_eq!(record["state"], state, "{record}");
  assert_eq!(record["sha"], moved, "the record names the moved head");
  assert!(
    record["error"].as_str().is_some_and(|text| text.contains(start)),
    "the record names the review start: {record}"
  );
}

/// A commit the task branch gained after the review run's first review started moves the head past the recorded
/// start. The landing records the head for a new review and arms nothing.
#[test]
#[ignore = "integration"]
fn a_review_run_records_a_commit_made_after_the_review_started_for_review() {
  let mut venue = Venue::new(false);
  venue.review_run(Some(1));
  let start = git(&venue.worktree, &["rev-parse", "HEAD"]);
  let moved = commit_with_message(&venue.worktree, "second.txt", "Second change", "");
  let main_tip = venue.origin_tip("main");

  let output = venue.land_output();

  assert_moved_head(&output, "review-needed", &start, &moved);
  venue.assert_nothing_landed(&main_tip);
}

/// An amend after the review started rewrites the head while the commit count stays: the landing records it for a new
/// review the same way, because the check compares the head sha, not the count.
#[test]
#[ignore = "integration"]
fn a_review_run_records_a_head_amended_after_the_review_started_for_review() {
  let mut venue = Venue::new(false);
  venue.review_run(Some(1));
  let start = git(&venue.worktree, &["rev-parse", "HEAD"]);
  fs::write(venue.worktree.join("feature.txt"), "amended\n").expect("the file is written");
  git(&venue.worktree, &["add", "feature.txt"]);
  git(&venue.worktree, &["commit", "-q", "--amend", "--no-edit"]);
  let moved = git(&venue.worktree, &["rev-parse", "HEAD"]);
  assert_ne!(moved, start, "the amend moved the head");
  let main_tip = venue.origin_tip("main");

  let output = venue.land_output();

  assert_moved_head(&output, "review-needed", &start, &moved);
  venue.assert_nothing_landed(&main_tip);
}

/// The branch delivery path holds the same check: a head that moved after the review started is recorded for review
/// before the task branch reaches origin.
#[test]
#[ignore = "integration"]
fn a_branch_delivery_records_a_head_that_moved_after_the_review_started_before_the_push() {
  let mut venue = Venue::new(false);
  let path = venue.home.join("sessions").join(TASK_SESSION).join("metadata.json");
  let mut metadata =
    read_session_metadata(&path).expect("the metadata reads").expect("the metadata exists");
  let task = metadata.task.as_mut().expect("the task records its spec");
  (task.task_type, task.goal) =
    (Some(TaskType::Implement), "## Goal\nShip.\n\n## Delivery\n- branch\n".to_string());
  fs::write(&path, metadata.to_json_string(&[], false)).expect("the metadata is written");
  venue.review_run(Some(1));
  let start = git(&venue.worktree, &["rev-parse", "HEAD"]);
  let moved = commit_with_message(&venue.worktree, "second.txt", "Second change", "");
  let main_tip = venue.origin_tip("main");

  let output = venue.land_output();

  assert_moved_head(&output, "review-needed", &start, &moved);
  assert_eq!(venue.origin_tip("main"), main_tip, "the base branch does not move");
  assert!(!venue.origin_has_task_branch(), "the recorded head pushes no task branch");
  assert!(
    venue.gh_calls().is_empty(),
    "the recorded head makes no GitHub request: {}",
    venue.gh_calls()
  );
  assert!(!venue.trigger_log.exists(), "the recorded head registers no trigger");
}

/// The last review of a chain, with no fix round left, repairs a blocking defect and moves the head. The landing
/// takes that head as usual: the fix-round limit bounds the reviews a chain queues, not the commit the last review
/// leaves, so no third review is recorded.
#[test]
#[ignore = "integration"]
fn a_repair_past_the_last_fix_round_lands_as_usual() {
  let mut venue = Venue::new(false);
  let reviewed = git(&venue.worktree, &["rev-parse", "HEAD"]);
  venue.seed_landing_record("review-needed", &reviewed, FIX_ROUND_LIMIT);
  venue.review_run(Some(1));
  commit_with_message(&venue.worktree, "repair.txt", "Repair the blocking defect", "");
  let main_tip = venue.origin_tip("main");

  let (code, record) = venue.land_with_args(&[
    "--title",
    "Land the change and its repair",
    "--body",
    "Both commits make one change.",
  ]);

  assert_eq!(code, 0, "the moved head lands as usual: {record}");
  assert_eq!(record["state"], "landed-no-ci");
  assert_ne!(venue.origin_tip("main"), main_tip, "the change reaches main");
}

/// A record a release before this one wrote for the chain's third review still reads, and the head the review moves
/// lands as usual: the retired state is no bar to the landing.
#[test]
#[ignore = "integration"]
fn a_moved_head_on_a_retired_review_record_lands_as_usual() {
  let mut venue = Venue::new(false);
  let head = git(&venue.worktree, &["rev-parse", "HEAD"]);
  venue.seed_landing_record(concat!("final-", "review", "-needed"), &head, FIX_ROUND_LIMIT);
  venue.review_run(Some(1));
  commit_with_message(&venue.worktree, "repair.txt", "Repair in the last review", "");
  let main_tip = venue.origin_tip("main");

  let (code, record) = venue.land_with_args(&[
    "--title",
    "Land the change and its repair",
    "--body",
    "Both commits make one change.",
  ]);

  assert_eq!(code, 0, "the moved head lands as usual: {record}");
  assert_eq!(record["state"], "landed-no-ci");
  assert_ne!(venue.origin_tip("main"), main_tip, "the change reaches main");
}

/// `land queue run --sha` lands only the head the landing record names: a sha that names any other commit is
/// refused before a scratch worktree exists.
#[test]
#[ignore = "integration"]
fn a_queued_landing_run_for_a_sha_the_record_does_not_name_is_refused() {
  let mut venue = Venue::new(false);
  venue.review_run(Some(1));
  let waiting = venue.run_as_caller(&["land"]);
  let record: Value = serde_json::from_slice(&waiting.stdout).unwrap_or_else(|error| {
    panic!(
      "the land call prints its waiting record: {error}; stderr: {}",
      String::from_utf8_lossy(&waiting.stderr)
    )
  });
  assert_eq!(record["state"], "waiting", "the land call queues its wake: {record}");
  let recorded = record["sha"].as_str().expect("the record names the queued head").to_string();
  let other = venue.origin_tip("main");
  assert_ne!(other, recorded, "the called sha is not the recorded head");

  let output = venue.run_as_caller(&["land", "queue", "run", "--sha", &other]);

  assert_ne!(
    output.status.code(),
    Some(0),
    "the queue run is refused: {}",
    String::from_utf8_lossy(&output.stdout)
  );
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains(&recorded), "the refusal names the recorded head: {stderr}");
  assert!(stderr.contains(&other), "the refusal names the called sha: {stderr}");
  assert!(!venue.origin_has_task_branch(), "the refused call pushes no task branch");
  let stored = land_record_of(&venue);
  assert_eq!(stored["state"], "waiting", "the waiting record is untouched: {stored}");
  assert_eq!(stored["sha"], json!(recorded), "the record still names the queued head: {stored}");
}

/// The landing record of the venue's task session, as `landing.json` holds it.
fn land_record_of(venue: &Venue) -> Value {
  let path = venue.home.join("sessions").join(TASK_SESSION).join("landing.json");
  serde_json::from_str(&fs::read_to_string(path).expect("the landing record is written"))
    .expect("the record parses")
}

#[test]
#[ignore = "integration"]
fn an_implement_work_run_is_refused_before_any_push_queue_ref_merge_or_trigger() {
  let mut venue = Venue::new(false);
  venue.set_task_type(TaskType::Implement);
  venue.work_run();
  let main_tip = venue.origin_tip("main");

  let output = venue.land_output();

  assert_ne!(
    output.status.code(),
    Some(0),
    "the work run's land call is refused: {}",
    String::from_utf8_lossy(&output.stdout)
  );
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains(TASK_RUN), "the refusal names the work run: {stderr}");
  assert!(stderr.contains("review run lands"), "the refusal names the rule: {stderr}");
  venue.assert_nothing_landed(&main_tip);
}

#[test]
#[ignore = "integration"]
fn an_implement_work_run_cannot_run_a_queued_landing_or_a_queued_merge() {
  let mut venue = Venue::new(false);
  venue.set_task_type(TaskType::Implement);
  venue.work_run();
  let main_tip = venue.origin_tip("main");
  let head = git(&venue.worktree, &["rev-parse", "HEAD"]);
  let marker = venue.home.join("merged");
  let merge_cmd = format!("touch {}", marker.display());

  let outputs = [
    venue.run_as_caller(&["land", "queue", "run", "--sha", &head]),
    venue.run_as_caller(&[
      "land",
      "queue",
      "pr-merge",
      "--pr",
      "1",
      "--sha",
      &head,
      "--merge-cmd",
      &merge_cmd,
    ]),
    venue.run_as_caller(&[
      "land",
      "queue",
      "run",
      "--pr-merge",
      "1",
      "--repo",
      "owner/repo",
      "--merge-cmd",
      &merge_cmd,
    ]),
  ];

  for output in outputs {
    assert_ne!(
      output.status.code(),
      Some(0),
      "the queue verb is refused: {}",
      String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(TASK_RUN), "the refusal names the work run: {stderr}");
  }
  assert!(!marker.exists(), "no merge command ran");
  venue.assert_nothing_landed(&main_tip);
}

#[test]
#[ignore = "integration"]
fn a_pr_merge_of_a_draft_pr_is_refused_and_a_ready_pr_merges() {
  let venue = Venue::new(false);
  let head = venue.open_worker_pr();
  let draft = venue.gh_state.join("prs/1/draft");
  fs::write(&draft, "true").expect("the draft state is written");
  let marker = venue.home.join("merged");
  let merge_cmd = format!("touch {}", marker.display());
  let merge_args =
    ["land", "queue", "pr-merge", "--pr", "1", "--sha", &head, "--merge-cmd", &merge_cmd];

  let refused = venue.run_as_caller(&merge_args);

  assert_ne!(
    refused.status.code(),
    Some(0),
    "the draft merge is refused: {}",
    String::from_utf8_lossy(&refused.stdout)
  );
  let stderr = String::from_utf8_lossy(&refused.stderr);
  assert!(stderr.contains("PR 1 is a draft"), "the refusal names the draft: {stderr}");
  assert!(!marker.exists(), "no merge command ran");
  assert_eq!(venue.pr_state(), "OPEN", "the draft PR stays open");
  assert_eq!(
    venue.origin_land_queue_refs(),
    "",
    "the refused call takes no turn and queues nothing"
  );

  fs::write(&draft, "false").expect("the ready state is written");
  let merged = venue.run_as_caller(&merge_args);

  assert_eq!(
    merged.status.code(),
    Some(0),
    "the ready PR merges: {}",
    String::from_utf8_lossy(&merged.stderr)
  );
  assert!(marker.exists(), "the merge command ran for the ready PR");
}

#[test]
#[ignore = "integration"]
fn a_pr_that_turns_draft_while_queued_is_refused_by_its_wake() {
  let venue = Venue::new(false);
  let head = venue.open_worker_pr();
  venue.open_worker_pr();
  let holder_started = venue.home.join("holder-started");
  let release_holder = venue.home.join("release-holder");
  let holder_finished = venue.home.join("holder-finished");
  let holder_command = format!(
    "touch {}; i=0; while [ ! -e {} ] && [ \"$i\" -lt 1000 ]; do i=$((i + 1)); sleep 0.01; done; [ -e {} ] || exit 1; touch {}",
    holder_started.display(),
    release_holder.display(),
    release_holder.display(),
    holder_finished.display()
  );
  let holder_args =
    ["land", "queue", "pr-merge", "--pr", "1", "--sha", &head, "--merge-cmd", &holder_command];
  let mut holder = venue.caller_command(&holder_args).spawn().expect("the holder command starts");
  let started_by = Instant::now() + Duration::from_secs(10);
  while !holder_started.exists() {
    if let Some(status) = holder.try_wait().expect("the holder status reads") {
      panic!("the turn holder exited before its command started: {status}");
    }
    assert!(Instant::now() < started_by, "the holder command starts under the turn");
    std::thread::sleep(Duration::from_millis(10));
  }

  let queued_command = format!("touch {}", venue.home.join("draft-merge-ran").display());
  let queued_args =
    ["land", "queue", "pr-merge", "--pr", "2", "--sha", &head, "--merge-cmd", &queued_command];
  let queued = venue.run_as_caller(&queued_args);
  assert_eq!(
    queued.status.code(),
    Some(75),
    "the second PR waits for its turn: {}",
    String::from_utf8_lossy(&queued.stderr)
  );
  fs::write(venue.gh_state.join("prs/2/draft"), "true").expect("the queued PR becomes a draft");
  fs::write(&release_holder, "release").expect("the turn holder is released");
  assert!(
    holder.wait().expect("the holder exits").success(),
    "the earlier merge command completes"
  );

  let wake = venue.run_wake();
  assert_ne!(
    wake.status.code(),
    Some(0),
    "the queued wake refuses the draft: {}",
    String::from_utf8_lossy(&wake.stderr)
  );
  let stderr = String::from_utf8_lossy(&wake.stderr);
  assert!(stderr.contains("PR 2 is a draft"), "the wake reports the current draft state: {stderr}");
  assert!(holder_finished.exists(), "the earlier merge released its turn");
  assert!(!venue.home.join("draft-merge-ran").exists(), "the queued merge command does not run");
  assert_eq!(venue.pr_state(), "OPEN", "the draft PR stays open");
  assert_eq!(venue.origin_land_queue_refs(), "", "the refused wake releases the queued entry");
  let calls = venue.gh_calls();
  let draft_reads = calls
    .lines()
    .filter(|call| call.starts_with("api -i repos/") && call.ends_with("/pulls/2"))
    .count();
  assert!(draft_reads >= 2, "the draft state is read at queue entry and wake: {calls}");
}

#[test]
#[ignore = "integration"]
fn a_queued_merge_run_that_outlives_a_switch_re_executes_on_the_release_that_current_names() {
  let venue = Venue::new(false);
  let head = venue.open_worker_pr();
  venue.open_worker_pr();
  // Two releases, each a binary file of its own as a release directory holds one. `current` names the first when the
  // queued run starts, and a switch then moves it to the second while the run waits for the turn.
  let releases = venue.home.join("releases");
  let first = install_release(&releases, "first");
  let second = install_release(&releases, "second");
  let first_exe = first.canonicalize().expect("the first release binary resolves");
  let second_exe = second.canonicalize().expect("the second release binary resolves");
  let current = releases.join("current");
  symlink("first", &current).expect("current names the first release");

  let holder_started = venue.home.join("holder-started");
  let release_holder = venue.home.join("release-holder");
  let holder_finished = venue.home.join("holder-finished");
  // The holder keeps its turn until the test releases it, for longer than the switch wait below, so a run that does not
  // re-execute fails at that wait and not when the holder gives up.
  let holder_command = format!(
    "touch {}; i=0; while [ ! -e {} ] && [ \"$i\" -lt 15000 ]; do i=$((i + 1)); sleep 0.01; done; [ -e {} ] || exit 1; touch {}",
    holder_started.display(),
    release_holder.display(),
    release_holder.display(),
    holder_finished.display()
  );
  let holder_args =
    ["land", "queue", "pr-merge", "--pr", "1", "--sha", &head, "--merge-cmd", &holder_command];
  let mut holder = venue.caller_command(&holder_args).spawn().expect("the holder command starts");
  let started_by = Instant::now() + Duration::from_secs(10);
  while !holder_started.exists() {
    if let Some(status) = holder.try_wait().expect("the holder status reads") {
      panic!("the turn holder exited before its command started: {status}");
    }
    assert!(Instant::now() < started_by, "the holder command starts under the turn");
    std::thread::sleep(Duration::from_millis(10));
  }

  let queued_command = format!("touch {}", venue.home.join("queued-merge-ran").display());
  let queued_args =
    ["land", "queue", "pr-merge", "--pr", "2", "--sha", &head, "--merge-cmd", &queued_command];
  let queued = venue.run_as_caller(&queued_args);
  assert_eq!(
    queued.status.code(),
    Some(75),
    "the second PR waits for its turn: {}",
    String::from_utf8_lossy(&queued.stderr)
  );

  // The run that the queue's wake starts, launched from the release that `current` names.
  let wait_args = [
    "land",
    "queue",
    "run",
    "--pr-merge",
    "2",
    "--repo",
    "owner/repo",
    "--merge-cmd",
    &queued_command,
  ];
  let mut waiter = venue
    .command_for(&current.join("charliebot"), &wait_args)
    .env(RELEASES_DIR_ENV, &releases)
    .spawn()
    .expect("the queued run starts");
  let pid = waiter.id();
  assert_eq!(exe_of(pid), first_exe, "the queued run starts on the first release");

  // The switch: the new link is staged and renamed over `current`, as `set_current` does, while the run waits.
  let staged = releases.join("current.next");
  symlink("second", &staged).expect("the new link is staged");
  fs::rename(&staged, &current).expect("current moves to the second release");
  let switched_by = Instant::now() + Duration::from_secs(120);
  while exe_of(pid) != second_exe {
    assert!(
      waiter.try_wait().expect("the queued run's status reads").is_none(),
      "the queued run is still alive"
    );
    assert!(
      Instant::now() < switched_by,
      "the queued run re-executes on the second release: {:?}",
      exe_of(pid)
    );
    std::thread::sleep(Duration::from_millis(100));
  }
  assert_eq!(pid, waiter.id(), "the re-execution keeps the pid that the wake's timeout bounds");

  fs::write(&release_holder, "release").expect("the turn holder is released");
  assert!(holder.wait().expect("the holder exits").success(), "the earlier merge completes");
  let finished_by = Instant::now() + Duration::from_secs(120);
  let status = loop {
    if let Some(status) = waiter.try_wait().expect("the queued run's status reads") {
      break status;
    }
    assert!(Instant::now() < finished_by, "the queued run takes the turn and ends");
    std::thread::sleep(Duration::from_millis(100));
  };

  assert!(status.success(), "the queued run completes after the switch: {status}");
  assert!(holder_finished.exists(), "the earlier merge released its turn");
  assert!(
    venue.home.join("queued-merge-ran").exists(),
    "the queued merge command runs on the second release"
  );
  assert_eq!(venue.origin_land_queue_refs(), "", "the completed merge releases its queued entry");
}

/// Installs a copy of the built binary as the release *name* under *releases*, a binary file of its own as each release
/// directory holds one. Returns the path of that binary.
fn install_release(releases: &Path, name: &str) -> PathBuf {
  let directory = releases.join(name);
  fs::create_dir_all(&directory).expect("the release directory is created");
  let binary = directory.join("charliebot");
  fs::copy(env!("CARGO_BIN_EXE_charliebot"), &binary).expect("the release binary is copied");
  binary
}

/// The executable that the process *pid* runs, as the kernel names it.
fn exe_of(pid: u32) -> PathBuf {
  fs::read_link(format!("/proc/{pid}/exe")).expect("the process's executable reads")
}

#[test]
#[ignore = "integration"]
fn the_review_run_of_an_implement_task_lands_its_work_commit() {
  let mut venue = Venue::new(false);
  venue.set_task_type(TaskType::Implement);
  venue.review_run(Some(1));

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed-no-ci");
}

#[test]
#[ignore = "integration"]
fn the_queued_landing_of_an_implement_review_run_lands_through_its_wake() {
  let mut venue = Venue::new(true);
  venue.set_task_type(TaskType::Implement);
  venue.review_run(Some(1));

  let (code, record) = venue.land();

  assert_eq!(code, 0, "record: {record}");
  assert_eq!(record["state"], "landed");
}

#[test]
#[ignore = "integration"]
fn the_work_run_of_a_quick_edit_task_is_refused_before_any_push() {
  let mut venue = Venue::new(false);
  venue.set_task_type(TaskType::QuickEdit);
  venue.work_run();
  let main_tip = venue.origin_tip("main");

  let output = venue.land_output();

  assert_ne!(
    output.status.code(),
    Some(0),
    "the work run's land call is refused: {}",
    String::from_utf8_lossy(&output.stdout)
  );
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains(TASK_RUN), "the refusal names the work run: {stderr}");
  assert!(stderr.contains("only allows review runs"), "the refusal names the rule: {stderr}");
  venue.assert_nothing_landed(&main_tip);
}

#[test]
#[ignore = "integration"]
fn a_quick_edit_run_merges_its_pr_through_the_push_guard() {
  let mut venue = Venue::new(false);
  venue.set_task_type(TaskType::QuickEdit);
  venue.install_push_guard();
  venue.work_run();
  let head = venue.open_worker_pr();
  let marker = venue.home.join("merged");
  let merge_cmd = format!("touch {}", marker.display());

  let output = venue.run_as_caller(&[
    "land",
    "queue",
    "pr-merge",
    "--pr",
    "1",
    "--sha",
    &head,
    "--merge-cmd",
    &merge_cmd,
  ]);

  assert_eq!(
    output.status.code(),
    Some(0),
    "the quick-edit merge runs: {}",
    String::from_utf8_lossy(&output.stderr)
  );
  assert!(marker.exists(), "the merge command ran");
  assert_eq!(
    venue.origin_land_queue_refs(),
    "",
    "the merge leaves no turn or queue entry on origin"
  );
}

#[test]
#[ignore = "integration"]
fn a_quick_edit_merge_whose_command_fails_leaves_no_queue_ref() {
  let mut venue = Venue::new(false);
  venue.set_task_type(TaskType::QuickEdit);
  venue.install_push_guard();
  venue.work_run();
  let head = venue.open_worker_pr();
  let main_tip = venue.origin_tip("main");
  let marker = venue.home.join("merged");
  // The command pushes main by hand after the merge took the turn. The push guard refuses that push, so the command
  // fails after the turn is on origin, and the merge must release the turn.
  let merge_cmd = format!("git push -q origin HEAD:refs/heads/main && touch {}", marker.display());

  let output = venue.run_as_caller(&[
    "land",
    "queue",
    "pr-merge",
    "--pr",
    "1",
    "--sha",
    &head,
    "--merge-cmd",
    &merge_cmd,
  ]);

  assert_ne!(output.status.code(), Some(0), "the failed merge command fails the merge");
  assert!(!marker.exists(), "the merge command did not finish");
  assert_eq!(venue.origin_tip("main"), main_tip, "the refused push moves no base branch");
  assert_eq!(
    venue.origin_land_queue_refs(),
    "",
    "the failed merge leaves no turn or queue entry on origin"
  );
}
