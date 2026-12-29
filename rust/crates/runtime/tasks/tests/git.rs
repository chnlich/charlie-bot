//! Tests of the git helpers: worktree base resolution and worktree removal.
//!
//! The repositories and their `origin` remotes are built in temporary directories with the
//! real `git`. A test that needs a hung or failing git writes a
//! `/bin/sh` script (no execute bit) that intercepts one verb and delegates every other
//! command to `/usr/bin/git`, and routes the module's subprocesses through it via the
//! crate's `test-hooks` program override. The hook limits of a remote attempt and of a write are
//! 10 s, so a loaded machine does not cut a correct call. A test that hangs a call sets
//! [`HUNG_LIMIT`] for that call, so it stays fast.
//!
//! Tests of one binary run concurrently, and the program override is process-global, so
//! every test holds [`GIT_TEST_LOCK`] for its whole body.

use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use charliebot_tasks::git::{
  BaseBranchResolutionError, BaseResolution, git_attach_worktree, git_create_worktree,
  git_current_branch, git_remote_default_branch_and_tip, git_verify_commit_landed,
  git_worktree_dir_name, git_worktree_remove, resolve_base_branch, test_worktree_add_is_locked,
};
use charliebot_tasks::land_queue::merge::claim_of_entry;
use charliebot_tasks::land_queue::{Change, EntryName, Pushed, Site};

static GIT_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The limit of a call that a test hangs on purpose.
const HUNG_LIMIT: Duration = Duration::from_millis(300);
/// The limit of a call that must succeed in a test that also hangs one.
const SUCCESS_LIMIT: Duration = Duration::from_secs(10);

use charliebot_core::test_support::LogCapture;

/// Emits one event at this call site; the capture test below reaches it from two threads.
fn emit_probe() {
  tracing::warn!("capture probe");
}

/// A capture keeps an event whose call site another thread reached first. The uncaptured thread registers the call site
/// while the capture is installed, and the capturing thread emits it afterwards.
#[test]
fn a_capture_keeps_an_event_whose_call_site_another_thread_reached_first() {
  let logs = LogCapture::default();
  let (installed_tx, installed_rx) = std::sync::mpsc::channel();
  let (reached_tx, reached_rx) = std::sync::mpsc::channel();
  let capturing = {
    let logs = logs.clone();
    std::thread::spawn(move || {
      let _guard = logs.install();
      installed_tx.send(()).expect("the main thread waits for the install");
      reached_rx.recv().expect("the main thread sends the reach signal");
      emit_probe();
    })
  };
  installed_rx.recv().expect("the capturing thread installs");
  std::thread::spawn(emit_probe).join().expect("the uncaptured thread emits");
  reached_tx.send(()).expect("the capturing thread waits for the reach signal");
  capturing.join().expect("the capturing thread finishes");
  assert!(logs.text().contains("capture probe"), "the capture lost the event: {}", logs.text());
}

/// The per-repository and per-test git fixture: a bare `origin`, a `seed` clone that authors
/// commits, and the `main_checkout` working clone. Both clones start on branch `feature` at
/// one shared commit.
struct RepoFixture {
  _dir: tempfile::TempDir,
  seed: PathBuf,
  main_checkout: PathBuf,
}

fn run_git(dir: &Path, args: &[&str]) -> std::process::Output {
  Command::new("git").arg("-C").arg(dir).args(args).output().expect("git is installed")
}

fn git(dir: &Path, args: &[&str]) {
  let output = run_git(dir, args);
  assert!(
    output.status.success(),
    "git {args:?} failed in {}: {}",
    dir.display(),
    String::from_utf8_lossy(&output.stderr)
  );
}

fn git_out(dir: &Path, args: &[&str]) -> String {
  String::from_utf8(run_git(dir, args).stdout).expect("git stdout is UTF-8").trim().to_string()
}

/// Write a file, commit it, and return the new commit's SHA.
fn commit(cwd: &Path, filename: &str, content: &str, message: &str) -> String {
  fs::write(cwd.join(filename), content).expect("synthetic file is written");
  git(cwd, &["add", filename]);
  git(cwd, &["commit", "-m", message]);
  git_out(cwd, &["rev-parse", "HEAD"])
}

impl RepoFixture {
  fn create() -> Self {
    let dir = tempfile::tempdir().expect("temporary directory is available");
    let origin = dir.path().join("origin.git");
    let seed = dir.path().join("seed");
    let main_checkout = dir.path().join("main_checkout");
    git(dir.path(), &["init", "--bare", &origin.display().to_string()]);
    git(dir.path(), &["clone", &origin.display().to_string(), &seed.display().to_string()]);
    git(&seed, &["config", "user.email", "test@example.com"]);
    git(&seed, &["config", "user.name", "Test"]);
    git(&seed, &["checkout", "-b", "feature"]);
    commit(&seed, "README.md", "seed\n", "seed");
    git(&seed, &["push", "-u", "origin", "feature"]);
    git(
      dir.path(),
      &[
        "clone",
        "--branch",
        "feature",
        &origin.display().to_string(),
        &main_checkout.display().to_string(),
      ],
    );
    git(&main_checkout, &["config", "user.email", "test@example.com"]);
    git(&main_checkout, &["config", "user.name", "Test"]);
    Self { _dir: dir, seed, main_checkout }
  }

  fn tmp(&self) -> &Path {
    self._dir.path()
  }
}

/// The origin fixture for the base-less launch: bare origin whose HEAD points at `main`,
/// plus a clone of it (`remote_default_repo`).
struct RemoteDefaultRepo {
  _dir: tempfile::TempDir,
  seed: PathBuf,
  clone: PathBuf,
}

impl RemoteDefaultRepo {
  fn create() -> Self {
    let dir = tempfile::tempdir().expect("temporary directory is available");
    let origin = dir.path().join("origin.git");
    let seed = dir.path().join("seed");
    let clone = dir.path().join("clone");
    git(dir.path(), &["init", "--bare", &origin.display().to_string()]);
    git(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(dir.path(), &["clone", &origin.display().to_string(), &seed.display().to_string()]);
    git(&seed, &["config", "user.email", "test@example.com"]);
    git(&seed, &["config", "user.name", "Test"]);
    git(&seed, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    commit(&seed, "README.md", "seed\n", "seed main");
    git(&seed, &["push", "-u", "origin", "main"]);
    git(dir.path(), &["clone", &origin.display().to_string(), &clone.display().to_string()]);
    git(&clone, &["config", "user.email", "test@example.com"]);
    git(&clone, &["config", "user.name", "Test"]);
    Self { _dir: dir, seed, clone }
  }

  fn tmp(&self) -> &Path {
    self._dir.path()
  }
}

/// The interception options a fake git script bakes in.
struct FakeGitOptions {
  verb: &'static str,
  hangs: usize,
  fails: usize,
  code: i32,
  lock_err: &'static str,
  lock_times: usize,
  merge_base_code: Option<i32>,
  overlap_dir: Option<PathBuf>,
  delegate: bool,
  stdout: String,
}

/// The fake git: a `/bin/sh` script written without an execute bit, wired in through the
/// `test-hooks` program override. Counts its intercepted invocations in `calls`.
struct FakeGit {
  _dir: tempfile::TempDir,
  calls: PathBuf,
}

impl FakeGit {
  fn new(options: &FakeGitOptions) -> Self {
    let dir = tempfile::tempdir().expect("temporary directory is available");
    let calls = dir.path().join("fake_git_calls");
    let code = if options.code == 0 { 128 } else { options.code };
    let merge_base_code = options.merge_base_code.map(|code| code.to_string()).unwrap_or_default();
    let overlap = options
      .overlap_dir
      .as_ref()
      .map(|path| format!("'{}'", path.display()))
      .unwrap_or_else(|| String::from("''"));
    let script = format!(
      r#"# charliebot-tasks test double for git: intercepts one verb, delegates the rest.
real=/usr/bin/git
verb='{verb}'
calls='{calls}'
hangs='{hangs}'
fails='{fails}'
code='{code}'
lock_err='{lock_err}'
lock_times='{lock_times}'
merge_base_code='{merge_base_code}'
overlap_dir={overlap}
delegate='{delegate}'
stdout_line='{stdout}'
if [ -n "$verb" ]; then
  case "$*" in
    (*"$verb"*)
      # Builtins only: a hung attempt must record itself before its limit cuts it, and a fork is slow on a loaded host.
      n=0
      if [ -f "$calls" ]; then read -r n < "$calls"; fi
      n=$((n + 1))
      echo "$n" > "$calls"
      if [ "$hangs" -ge "$n" ]; then exec sleep 30; fi
      if [ "$fails" -ge "$n" ]; then
        echo "fatal: unable to access remote (attempt $n)" >&2
        exit "$code"
      fi
      if [ -n "$lock_err" ] && [ "$n" -le "$lock_times" ]; then
        echo "$lock_err" >&2
        exit "$code"
      fi
      if [ -n "$merge_base_code" ]; then
        echo "fatal: bad object" >&2
        exit "$merge_base_code"
      fi
      if [ -n "$overlap_dir" ]; then
        (
          flock 9
          now=$(cat "$overlap_dir/now" 2>/dev/null || echo 0)
          now=$((now + 1))
          echo "$now" > "$overlap_dir/now"
          most=$(cat "$overlap_dir/most" 2>/dev/null || echo 0)
          if [ "$now" -gt "$most" ]; then echo "$now" > "$overlap_dir/most"; fi
          sleep 0.1
          echo $((now - 1)) > "$overlap_dir/now"
        ) 9>"$overlap_dir/lock"
        exec "$real" "$@"
      fi
      if [ "$delegate" = "true" ]; then exec "$real" "$@"; fi
      printf '%s' "$stdout_line"
      exit 0
      ;;
  esac
fi
exec "$real" "$@"
"#,
      verb = options.verb,
      calls = calls.display(),
      hangs = options.hangs,
      fails = options.fails,
      code = code,
      lock_err = options.lock_err,
      lock_times = options.lock_times,
      merge_base_code = merge_base_code,
      overlap = overlap,
      delegate = options.delegate,
      stdout = options.stdout,
    );
    // The script goes in with `-c`, here and in the other stand-ins of this file: a git call may still run it after
    // its fixture's directory is gone.
    charliebot_core::git::set_git_program_override("/bin/sh", &["-c", &script, "git"]);
    Self { _dir: dir, calls }
  }

  fn call_count(&self) -> usize {
    fs::read_to_string(&self.calls)
      .expect("call count file is written")
      .trim()
      .parse()
      .expect("call count is a number")
  }
}

impl Drop for FakeGit {
  fn drop(&mut self) {
    charliebot_core::git::clear_git_program_override();
  }
}

/// A git whose first `worktree add` creates the branch and then fails on a held lock.
fn locked_after_branch_once(repo: &Path) -> tempfile::TempDir {
  let dir = tempfile::tempdir().expect("temporary directory is available");
  let script = format!(
    r#"case "$*" in
  (*"worktree add"*)
    if [ ! -f '{done}' ]; then
      : > '{done}'
      /usr/bin/git -C '{repo}' branch --no-track task origin/feature || exit 1
      echo "fatal: could not lock config file .git/config: File exists" >&2
      exit 128
    fi ;;
esac
exec /usr/bin/git "$@"
"#,
    done = dir.path().join("done").display(),
    repo = repo.display(),
  );
  charliebot_core::git::set_git_program_override("/bin/sh", &["-c", &script, "git"]);
  dir
}

#[tokio::test]
#[ignore = "integration"]
async fn worktree_add_recovers_from_a_lock_failure_that_left_the_branch() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  let wt_path = repo.tmp().join("wt");
  let _fake = locked_after_branch_once(&repo.main_checkout);

  let created = git_create_worktree(&repo.main_checkout, "feature", "task", &wt_path, None).await;
  charliebot_core::git::clear_git_program_override();

  created.expect("the retry succeeds");
  assert_eq!(
    worktree_head(&wt_path),
    git_out(&repo.main_checkout, &["rev-parse", "origin/feature"])
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn worktree_add_keeps_a_branch_that_existed_before_the_call() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  git(&repo.main_checkout, &["branch", "task"]);
  let kept = git_out(&repo.main_checkout, &["rev-parse", "task"]);
  let wt_path = repo.tmp().join("wt");
  let _fake = FakeGit::new(&FakeGitOptions {
    verb: "worktree add",
    hangs: 0,
    fails: 0,
    code: 0,
    lock_err: "error: could not lock config file .git/config: File exists",
    lock_times: 1,
    merge_base_code: None,
    overlap_dir: None,
    delegate: true,
    stdout: String::new(),
  });

  let error = git_create_worktree(&repo.main_checkout, "feature", "task", &wt_path, None)
    .await
    .expect_err("the existing branch refuses the add");

  assert!(error.to_string().contains("already exists"), "{error}");
  assert_eq!(git_out(&repo.main_checkout, &["rev-parse", "task"]), kept);
}

fn worktree_head(wt_path: &Path) -> String {
  git_out(wt_path, &["rev-parse", "HEAD"])
}

#[tokio::test]
#[ignore = "integration"]
async fn queue_read_retries_when_a_heartbeat_moves_between_listing_and_fetch() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  let writer = Site::new(repo.main_checkout.clone());
  let parent = worktree_head(&repo.main_checkout);
  let name = EntryName::new(1_700_000_000_000, 41, "fixtureowner");
  let old_stamp = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .expect("system time follows the epoch")
    .as_secs()
    - 30;
  let output = Command::new("git")
    .arg("-C")
    .arg(&repo.main_checkout)
    .args([
      "-c",
      "commit.gpgsign=false",
      "commit-tree",
      "--no-gpg-sign",
      "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
      "-p",
      &parent,
      "-m",
      &name.refname(),
    ])
    .env("GIT_AUTHOR_NAME", "charliebot land queue")
    .env("GIT_AUTHOR_EMAIL", "land-queue@charliebot.invalid")
    .env("GIT_COMMITTER_NAME", "charliebot land queue")
    .env("GIT_COMMITTER_EMAIL", "land-queue@charliebot.invalid")
    .env("GIT_AUTHOR_DATE", format!("@{old_stamp} +0000"))
    .env("GIT_COMMITTER_DATE", format!("@{old_stamp} +0000"))
    .output()
    .expect("git commit-tree runs");
  assert!(
    output.status.success(),
    "git commit-tree failed: {}",
    String::from_utf8_lossy(&output.stderr)
  );
  let first =
    String::from_utf8(output.stdout).expect("the heartbeat sha is UTF-8").trim().to_string();
  assert_eq!(
    writer
      .push(&[Change::Create { refname: name.refname(), new: first.clone() }], &[])
      .await
      .expect("the first heartbeat pushes"),
    Pushed::Done
  );
  let mut claim =
    claim_of_entry(&writer, &name.owner, name.pr).await.expect("the writer reads its entry");
  assert_eq!(claim.beat(&parent).await.expect("the heartbeat moves"), Pushed::Done);
  let second = writer.read().await.expect("the second heartbeat reads").entries[0].1.sha.clone();
  assert_ne!(first, second, "the heartbeat moved to a new commit");

  let origin = repo.tmp().join("origin.git");
  git(&origin, &["update-ref", &name.refname(), &first]);
  let missing = run_git(&repo.seed, &["cat-file", "-e", &format!("{first}^{{commit}}")]);
  assert!(!missing.status.success(), "the reader has not fetched the listed heartbeat");

  let marker = repo.tmp().join("heartbeat-moved");
  let listing = repo.tmp().join("listed-refs");
  let script = format!(
    r#"real=/usr/bin/git
if [ "$1" = "ls-remote" ] && [ "$(pwd -P)" = '{reader}' ] && [ ! -e '{marker}' ]; then
  "$real" "$@" > '{listing}'
  status=$?
  if [ "$status" -ne 0 ]; then
    cat '{listing}'
    exit "$status"
  fi
  "$real" --git-dir='{origin}' update-ref '{refname}' '{second}' || exit $?
  : > '{marker}'
  cat '{listing}'
  exit 0
fi
exec "$real" "$@"
"#,
    reader = repo.seed.display(),
    marker = marker.display(),
    listing = listing.display(),
    origin = origin.display(),
    refname = name.refname(),
    second = second,
  );
  charliebot_core::git::set_git_program_override("/bin/sh", &["-c", &script, "git"]);
  let result = Site::new(repo.seed.clone()).read().await;
  charliebot_core::git::clear_git_program_override();

  assert!(marker.exists(), "the remote heartbeat moved after ls-remote returned");
  let view = result.expect("the queue retries after its listed heartbeat is missing");
  assert_eq!(view.entries.len(), 1);
  assert_eq!(view.entries[0].1.sha, second, "the read returns the fetched heartbeat");
}

// --- base-branch resolution matrix -----------------------------------------------------------

#[tokio::test]
#[ignore = "integration"]
async fn local_equals_origin_uses_origin_tip() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  let expected = git_out(&repo.main_checkout, &["rev-parse", "feature"]);

  let wt_path = repo.tmp().join("wt-equal");
  let resolution =
    git_create_worktree(&repo.main_checkout, "feature", "charliebot/task-equal", &wt_path, None)
      .await
      .expect("worktree is created");

  assert_eq!(worktree_head(&wt_path), expected);
  let tracking = ["config", "--get-regexp", r"^branch\.charliebot/task-equal\."];
  assert_eq!(git_out(&repo.main_checkout, &tracking), "", "the task branch records no upstream");
  assert_eq!(
    resolution,
    BaseResolution {
      canonical: "feature".to_string(),
      start_point: "origin/feature".to_string(),
      detail: format!("branch feature at origin tip {}", &expected[..12]),
      published: true,
    }
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_base_only_the_local_repository_holds_resolves_unpublished() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  git(&repo.main_checkout, &["branch", "local-only"]);

  let published =
    resolve_base_branch(&repo.main_checkout, "feature", None).await.expect("feature resolves");
  let local = resolve_base_branch(&repo.main_checkout, "local-only", None)
    .await
    .expect("local-only resolves");

  assert!(published.published, "origin holds feature: {published:?}");
  assert!(!local.published, "origin lacks local-only, so its landing cannot fetch it: {local:?}");
}

#[tokio::test]
#[ignore = "integration"]
async fn local_behind_origin_starts_from_origin_tip() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  let origin_tip = commit(&repo.seed, "advance.txt", "advance\n", "advance origin");
  git(&repo.seed, &["push", "origin", "feature"]);
  let local_tip = git_out(&repo.main_checkout, &["rev-parse", "feature"]);
  assert_ne!(local_tip, origin_tip, "the local branch is behind");

  let wt_path = repo.tmp().join("wt-behind");
  let resolution =
    git_create_worktree(&repo.main_checkout, "feature", "charliebot/task-behind", &wt_path, None)
      .await
      .expect("worktree is created");

  assert_eq!(worktree_head(&wt_path), origin_tip);
  assert_eq!(git_out(&repo.main_checkout, &["rev-parse", &resolution.start_point]), origin_tip);
  assert_eq!(
    git_out(&repo.main_checkout, &["rev-parse", "feature"]),
    local_tip,
    "the local ref never moved"
  );
  assert_eq!(resolution.canonical, "feature");
  assert_eq!(resolution.start_point, "origin/feature");
  assert_eq!(
    resolution.detail,
    format!(
      "branch feature at origin tip {} (local feature at {} is behind, unused)",
      &origin_tip[..12],
      &local_tip[..12]
    )
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_shallow_clone_that_reads_as_diverged_says_its_history_is_cut() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  let shallow = repo.tmp().join("shallow");
  let url = format!("file://{}", repo.tmp().join("origin.git").display());
  git(
    repo.tmp(),
    &["clone", "--depth", "1", "--branch", "feature", &url, &shallow.display().to_string()],
  );
  commit(&repo.seed, "advance.txt", "advance\n", "advance origin");
  git(&repo.seed, &["push", "origin", "feature"]);
  // A second shallow fetch brings the new tip without the commit between it and the local branch.
  git(&repo.seed, &["commit", "--allow-empty", "-m", "advance again"]);
  git(&repo.seed, &["push", "origin", "feature"]);
  git(&shallow, &["fetch", "--depth", "1", "origin", "feature"]);

  let error = git_create_worktree(
    &shallow,
    "feature",
    "charliebot/task-shallow",
    &repo.tmp().join("wt-shallow"),
    None,
  )
  .await
  .expect_err("git cannot see that the local branch is behind");

  let message = error.to_string();
  assert!(message.contains("shallow"), "{message}");
  assert!(message.contains("origin/feature"), "{message}");
}

#[tokio::test]
#[ignore = "integration"]
async fn merge_base_unexpected_exit_code_raises() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  commit(&repo.seed, "advance.txt", "advance\n", "advance origin");
  git(&repo.seed, &["push", "origin", "feature"]); // local feature is now behind: the probe runs
  let _fake = FakeGit::new(&FakeGitOptions {
    verb: "merge-base --is-ancestor",
    hangs: 0,
    fails: 0,
    code: 0,
    lock_err: "",
    lock_times: 0,
    merge_base_code: Some(2),
    overlap_dir: None,
    delegate: false,
    stdout: String::new(),
  });

  let error = git_create_worktree(
    &repo.main_checkout,
    "feature",
    "charliebot/task-mb-fail",
    &repo.tmp().join("wt-mb-fail"),
    None,
  )
  .await
  .expect_err("a broken merge-base probe is a hard error");
  let message = error.to_string();
  assert!(
    error.downcast_ref::<BaseBranchResolutionError>().is_some(),
    "resolution error type, got: {message}"
  );
  assert!(message.contains("merge-base --is-ancestor"), "{message}");
  assert!(message.contains("exit code 2"), "{message}");
  assert!(message.contains("fatal: bad object"), "{message}");
}

#[tokio::test]
#[ignore = "integration"]
async fn worktree_add_retries_a_transient_config_lock() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  let expected = git_out(&repo.main_checkout, &["rev-parse", "feature"]);
  let fake = FakeGit::new(&FakeGitOptions {
    verb: "worktree add",
    hangs: 0,
    fails: 0,
    code: 0,
    lock_err: "fatal: could not lock config file .git/config: File exists",
    lock_times: 1,
    merge_base_code: None,
    overlap_dir: None,
    delegate: true,
    stdout: String::new(),
  });

  let wt_path = repo.tmp().join("wt-retry");
  let resolution =
    git_create_worktree(&repo.main_checkout, "feature", "charliebot/task-retry", &wt_path, None)
      .await
      .expect("the retried add succeeds");

  assert_eq!(fake.call_count(), 2);
  assert_eq!(worktree_head(&wt_path), expected);
  assert_eq!(resolution.canonical, "feature");
}

#[tokio::test]
#[ignore = "integration"]
async fn concurrent_worktree_adds_in_one_repo_never_overlap() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  let overlap_dir = repo.tmp().join("overlap");
  fs::create_dir(&overlap_dir).expect("overlap directory is created");
  let _fake = FakeGit::new(&FakeGitOptions {
    verb: "worktree add",
    hangs: 0,
    fails: 0,
    code: 0,
    lock_err: "",
    lock_times: 0,
    merge_base_code: None,
    overlap_dir: Some(overlap_dir.clone()),
    delegate: true,
    stdout: String::new(),
  });

  let paths: Vec<PathBuf> = (0..3).map(|i| repo.tmp().join(format!("wt-parallel-{i}"))).collect();
  let (a, b, c) = tokio::join!(
    git_create_worktree(
      &repo.main_checkout,
      "feature",
      "charliebot/task-parallel-0",
      &paths[0],
      None
    ),
    git_create_worktree(
      &repo.main_checkout,
      "feature",
      "charliebot/task-parallel-1",
      &paths[1],
      None
    ),
    git_create_worktree(
      &repo.main_checkout,
      "feature",
      "charliebot/task-parallel-2",
      &paths[2],
      None
    ),
  );
  a.expect("first add succeeds");
  b.expect("second add succeeds");
  c.expect("third add succeeds");

  let most: usize = fs::read_to_string(overlap_dir.join("most"))
    .expect("overlap file is written")
    .trim()
    .parse()
    .expect("a number");
  assert_eq!(most, 1, "the adds of one repository run one at a time");
  for path in &paths {
    assert!(path.is_dir());
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn worktree_add_persistent_lock_error_raises_after_three_retries() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  let fake = FakeGit::new(&FakeGitOptions {
    verb: "worktree add",
    hangs: 0,
    fails: 0,
    code: 0,
    lock_err: "fatal: could not lock config file .git/config: File exists",
    lock_times: 99,
    merge_base_code: None,
    overlap_dir: None,
    delegate: false,
    stdout: String::new(),
  });

  let error = git_create_worktree(
    &repo.main_checkout,
    "feature",
    "charliebot/task-locked",
    &repo.tmp().join("wt-locked"),
    None,
  )
  .await
  .expect_err("a lock that never clears fails loudly");

  assert_eq!(fake.call_count(), 4, "the first invocation plus 3 retries");
  assert_eq!(charliebot_tasks::git::test_worktree_retry_backoff(1), Duration::from_millis(100));
  assert_eq!(charliebot_tasks::git::test_worktree_retry_backoff(2), Duration::from_millis(200));
  assert_eq!(charliebot_tasks::git::test_worktree_retry_backoff(3), Duration::from_millis(400));
  assert!(
    error.to_string().contains("could not lock config file .git/config: File exists"),
    "{error}"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn worktree_add_non_lock_failure_raises_immediately() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  let fake = FakeGit::new(&FakeGitOptions {
    verb: "worktree add",
    hangs: 0,
    fails: 0,
    code: 0,
    lock_err: "fatal: invalid reference: nope",
    lock_times: 1,
    merge_base_code: None,
    overlap_dir: None,
    delegate: false,
    stdout: String::new(),
  });
  let started = Instant::now();

  let error = git_create_worktree(
    &repo.main_checkout,
    "feature",
    "charliebot/task-bad-object",
    &repo.tmp().join("wt-bad-object"),
    None,
  )
  .await
  .expect_err("a non-lock failure raises on the first attempt");

  assert_eq!(fake.call_count(), 1);
  assert!(started.elapsed() < Duration::from_secs(2), "a non-lock failure must not back off");
  assert!(error.to_string().contains("fatal: invalid reference: nope"), "{error}");
}

#[tokio::test]
#[ignore = "integration"]
async fn baseless_launch_starts_at_remote_default_tip() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RemoteDefaultRepo::create();
  let origin_tip = commit(&repo.seed, "advance.txt", "advance\n", "advance origin main");
  git(&repo.seed, &["push", "origin", "main"]);
  assert_ne!(git_out(&repo.clone, &["rev-parse", "main"]), origin_tip, "local main is behind");

  git(&repo.clone, &["checkout", "-b", "local-only"]);

  let wt_path = repo.tmp().join("wt-baseless");
  let resolution =
    git_create_worktree(&repo.clone, "origin/main", "charliebot/task-baseless", &wt_path, None)
      .await
      .expect("worktree is created");

  assert_eq!(git_out(&repo.clone, &["rev-parse", &resolution.start_point]), origin_tip);
  assert!(wt_path.is_dir());
  assert_eq!(worktree_head(&wt_path), origin_tip);

  // The old fallback (the checkout's current branch) must never land on origin's main tip:
  // it either hard-errors or starts from a different commit.
  let old_base = git_current_branch(&repo.clone).await.expect("current branch resolves");
  assert_eq!(old_base, "local-only");
  let old_wt = repo.tmp().join("wt-old-fallback");
  match git_create_worktree(&repo.clone, &old_base, "charliebot/task-old-fallback", &old_wt, None)
    .await
  {
    Err(error) => assert!(error.downcast_ref::<BaseBranchResolutionError>().is_some(), "{error}"),
    Ok(_) => assert_ne!(worktree_head(&old_wt), origin_tip),
  }
}

// --- expected outputs: a stalled origin --------------------------------------------------------

/// An origin that accepts and never answers ends the check at the remote limit, and leaves no helper holding the
/// connection.
#[tokio::test]
#[ignore = "integration"]
async fn expected_refs_on_a_stalled_origin_fail_at_the_remote_limit() -> anyhow::Result<()> {
  let _guard = GIT_TEST_LOCK.lock().await;
  let _remote_timeouts =
    charliebot_tasks::git::override_git_remote_attempt_timeouts(&[Duration::from_secs(2)]);
  let dir = tempfile::tempdir()?;
  git(dir.path(), &["init", "-q"]);
  let listener = TcpListener::bind("127.0.0.1:0")?;
  let url = format!("http://{}/stalled.git", listener.local_addr()?);
  git(dir.path(), &["remote", "add", "origin", &url]);
  git(dir.path(), &["config", "http.proxy", ""]);

  let entries = ["ref:refs/heads/main".to_string()];
  let checked = tokio::time::timeout(
    Duration::from_secs(30),
    charliebot_tasks::expected_outputs::missing(&entries, Some(dir.path())),
  )
  .await
  .expect("the check returns at the remote limit");

  assert_eq!(
    checked.unwrap_err().to_string(),
    "git ls-remote --exit-code --refs origin refs/heads/main timed out after 2.0s"
  );
  // The read ends only when every process that holds the connection has ended.
  listener.set_nonblocking(true)?;
  let mut connection = listener.accept()?.0;
  connection.set_read_timeout(Some(Duration::from_secs(10)))?;
  connection.read_to_end(&mut Vec::new())?;
  Ok(())
}

/// A `ref:` output is read from origin itself, so a fetch that loses a ref race in the repository cannot block it.
#[tokio::test]
async fn an_expected_ref_on_origin_is_met_while_every_fetch_fails() -> anyhow::Result<()> {
  let _guard = GIT_TEST_LOCK.lock().await;
  let dir = tempfile::tempdir()?;
  let script = format!(
    r#"case "$*" in
  'fetch '*) echo "error: cannot lock ref 'refs/remotes/origin/main': is at 1 but expected 2" >&2; exit 1 ;;
  'ls-remote '*) printf '{}\trefs/heads/main\n' ;;
  *) exit 1 ;;
esac
"#,
    "1".repeat(40)
  );
  charliebot_core::git::set_git_program_override("/bin/sh", &["-c", &script, "git"]);
  let entries = ["ref:refs/heads/main".to_string()];
  let checked = charliebot_tasks::expected_outputs::missing(&entries, Some(dir.path())).await;
  charliebot_core::git::clear_git_program_override();
  assert_eq!(checked?, Vec::new());
  Ok(())
}

// --- remote operations: a per-attempt limit, retried at once on failure ----------------------

#[tokio::test]
#[ignore = "integration"]
async fn remote_op_hung_first_attempt_succeeds_on_retry() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let _remote_timeouts =
    charliebot_tasks::git::override_git_remote_attempt_timeouts(&[HUNG_LIMIT, SUCCESS_LIMIT]);
  let dir = tempfile::tempdir().expect("temporary directory is available");
  let sha = "a".repeat(40);
  let fake = FakeGit::new(&FakeGitOptions {
    verb: "ls-remote",
    hangs: 1,
    fails: 0,
    code: 0,
    lock_err: "",
    lock_times: 0,
    merge_base_code: None,
    overlap_dir: None,
    delegate: false,
    stdout: format!("ref: refs/heads/main\tHEAD\n{sha}\tHEAD\n{sha}\trefs/heads/main\n"),
  });
  let logs = LogCapture::default();
  let _subscriber = logs.install();

  let (branch, tip) =
    git_remote_default_branch_and_tip(dir.path()).await.expect("default branch resolves");

  assert_eq!(branch, "main");
  assert_eq!(tip.as_deref(), Some(sha.as_str()));
  assert_eq!(fake.call_count(), 2, "a hung first attempt is killed at the per-attempt limit");
  let text = logs.text();
  assert!(text.contains("git_remote_attempt_failed"), "{text}");
  assert!(text.contains("attempt=1"), "{text}");
  assert!(text.contains("git ls-remote timed out after 0.3s"), "{text}");
}

#[tokio::test]
#[ignore = "integration"]
async fn remote_op_failing_every_attempt_returns_timeout_error() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let _remote_timeouts = charliebot_tasks::git::override_git_remote_attempt_timeouts(&[HUNG_LIMIT]);
  let dir = tempfile::tempdir().expect("temporary directory is available");
  let fake = FakeGit::new(&FakeGitOptions {
    verb: "fetch",
    hangs: 99,
    fails: 99,
    code: 0,
    lock_err: "",
    lock_times: 0,
    merge_base_code: None,
    overlap_dir: None,
    delegate: false,
    stdout: String::new(),
  });
  let logs = LogCapture::default();
  let _subscriber = logs.install();

  let (verified, reason) =
    git_verify_commit_landed(dir.path(), "origin/main", &"a".repeat(40)).await;

  assert!(!verified);
  assert_eq!(
    reason,
    format!(
      "could not fetch origin/main in {}: git fetch timed out after 0.3s",
      dir.path().display()
    )
  );
  assert_eq!(fake.call_count(), 3, "every attempt runs under the per-attempt limit");
  let text = logs.text();
  assert_eq!(text.matches("git_remote_attempt_failed").count(), 3, "{text}");
  for attempt in 1..=3 {
    assert!(text.contains(&format!("attempt={attempt}")), "{text}");
  }
  assert!(text.contains("git fetch timed out after 0.3s"), "{text}");
}

#[tokio::test]
#[ignore = "integration"]
async fn remote_op_failing_every_attempt_returns_last_stderr() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let dir = tempfile::tempdir().expect("temporary directory is available");
  let fake = FakeGit::new(&FakeGitOptions {
    verb: "fetch",
    hangs: 0,
    fails: 99,
    code: 128,
    lock_err: "",
    lock_times: 0,
    merge_base_code: None,
    overlap_dir: None,
    delegate: false,
    stdout: String::new(),
  });
  let logs = LogCapture::default();
  let _subscriber = logs.install();

  let (verified, reason) =
    git_verify_commit_landed(dir.path(), "origin/main", &"a".repeat(40)).await;

  assert!(!verified);
  assert_eq!(
    reason,
    format!(
      "could not fetch origin/main in {}: fatal: unable to access remote (attempt 3)",
      dir.path().display()
    )
  );
  assert_eq!(fake.call_count(), 3);
  let text = logs.text();
  assert_eq!(text.matches("git_remote_attempt_failed").count(), 3, "{text}");
  for attempt in 1..=3 {
    assert!(text.contains(&format!("attempt={attempt}")), "{text}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn worktree_add_keeps_the_write_limit() {
  let _guard = GIT_TEST_LOCK.lock().await;
  // The add hangs.
  let _write_timeout = charliebot_tasks::git::override_git_write_timeout(HUNG_LIMIT);
  let repo = RepoFixture::create();
  let _fake = FakeGit::new(&FakeGitOptions {
    verb: "worktree add",
    hangs: 99,
    fails: 0,
    code: 0,
    lock_err: "",
    lock_times: 0,
    merge_base_code: None,
    overlap_dir: None,
    delegate: false,
    stdout: String::new(),
  });

  let error = git_create_worktree(
    &repo.main_checkout,
    "feature",
    "charliebot/task-limits",
    &repo.tmp().join("wt-limits"),
    None,
  )
  .await
  .expect_err("a hung worktree add is killed at its own limit");

  assert!(
    error.to_string().contains("git worktree add timed out after 0.3s for charliebot/task-limits"),
    "{error}"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn ls_remote_takes_the_attempt_limit() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let _remote_timeouts = charliebot_tasks::git::override_git_remote_attempt_timeouts(&[HUNG_LIMIT]);
  let repo = RepoFixture::create();
  let _fake = FakeGit::new(&FakeGitOptions {
    verb: "ls-remote",
    hangs: 99,
    fails: 0,
    code: 0,
    lock_err: "",
    lock_times: 0,
    merge_base_code: None,
    overlap_dir: None,
    delegate: false,
    stdout: String::new(),
  });

  let error = git_create_worktree(
    &repo.main_checkout,
    "feature",
    "charliebot/task-limits",
    &repo.tmp().join("wt-limits"),
    None,
  )
  .await
  .expect_err("a hung ls-remote is killed at the per-attempt limit");

  let message = error.to_string();
  assert!(error.downcast_ref::<BaseBranchResolutionError>().is_some(), "{message}");
  assert!(
    message.contains(
      "cannot reach origin to resolve base branch 'feature': git ls-remote timed out after 0.3s"
    ),
    "{message}"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn fetch_takes_the_attempt_limit() {
  let _guard = GIT_TEST_LOCK.lock().await;
  // The ls-remote before the fetch must succeed; the three fetch attempts hang.
  let _remote_timeouts =
    charliebot_tasks::git::override_git_remote_attempt_timeouts(&[SUCCESS_LIMIT, HUNG_LIMIT]);
  let repo = RepoFixture::create();
  commit(&repo.seed, "advance.txt", "advance\n", "advance origin");
  git(&repo.seed, &["push", "origin", "feature"]); // local feature is now behind: the resolution fetches
  let _fake = FakeGit::new(&FakeGitOptions {
    verb: "fetch",
    hangs: 99,
    fails: 0,
    code: 0,
    lock_err: "",
    lock_times: 0,
    merge_base_code: None,
    overlap_dir: None,
    delegate: false,
    stdout: String::new(),
  });

  let error = git_create_worktree(
    &repo.main_checkout,
    "feature",
    "charliebot/task-limits",
    &repo.tmp().join("wt-limits"),
    None,
  )
  .await
  .expect_err("a hung fetch is killed at the per-attempt limit");

  let message = error.to_string();
  assert!(error.downcast_ref::<BaseBranchResolutionError>().is_some(), "{message}");
  assert!(
    message.contains("git fetch origin feature failed: git fetch timed out after 0.3s"),
    "{message}"
  );
}

// --- worktree removal ------------------------------------------------------------------------

/// The suite's standard remove call: the fake repo path, the shared thread id, and the worktrees parent.
async fn remove_worktree(
  tmp: &Path,
  wt_path: &Path,
  expected_residue_name: &str,
) -> anyhow::Result<bool> {
  git_worktree_remove(
    &tmp.join("repo").display().to_string(),
    wt_path,
    "thread-id",
    &tmp.join("worktrees"),
    expected_residue_name,
    &tmp.join("runs"),
  )
  .await
}

#[tokio::test]
#[ignore = "integration"]
async fn git_worktree_remove_does_not_delete_residue_after_git_failure() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let tmp = tempfile::tempdir().expect("temporary directory is available");
  // The fake git runs with the repo path as its working directory, so the directory exists.
  fs::create_dir(tmp.path().join("repo")).expect("repository directory is created");
  let wt_path = tmp.path().join("worktrees").join("charliebot-task-leftover");
  fs::create_dir_all(&wt_path).expect("worktree directory is created");
  // A task worktree is a git checkout: the removal archives its untracked files and diffs its tracked files with
  // `git ls-files` and `git diff HEAD`, which need a commit to diff against.
  let init = Command::new("git")
    .arg("init")
    .arg("-q")
    .current_dir(&wt_path)
    .status()
    .expect("git is installed");
  assert!(init.success(), "git init in the leftover worktree");
  git(&wt_path, &["config", "user.email", "test@example.com"]);
  git(&wt_path, &["config", "user.name", "Test"]);
  commit(&wt_path, "seed.txt", "seed\n", "seed");
  fs::write(wt_path.join("scratch.log"), "leftover\n").expect("scratch file is written");
  let _fake = FakeGit::new(&FakeGitOptions {
    verb: "worktree remove",
    hangs: 0,
    fails: 0,
    code: 1,
    lock_err: "not a worktree",
    lock_times: 1,
    merge_base_code: None,
    overlap_dir: None,
    delegate: false,
    stdout: String::new(),
  });

  let removed =
    remove_worktree(tmp.path(), &wt_path, "charliebot-task-leftover").await.expect("no raise");

  assert!(!removed);
  assert!(wt_path.exists());
  assert!(wt_path.join("scratch.log").exists());
}

/// An attach at the path of a running removal keeps its worktree. Git deletes the directory before the registration, and
/// the registration of an attach made between the two has the name that the removal then deletes.
#[tokio::test]
#[ignore = "integration"]
async fn an_attach_during_a_removal_keeps_its_worktree() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let tmp = tempfile::tempdir().expect("temporary directory is available");
  let repo = tmp.path().join("repo");
  fs::create_dir(&repo).expect("repository directory is created");
  git(&repo, &["init", "-q"]);
  git(&repo, &["config", "user.email", "test@example.com"]);
  git(&repo, &["config", "user.name", "Test"]);
  commit(&repo, "seed.txt", "seed\n", "seed");
  let branch = "charliebot-task-reused";
  let wt_path = tmp.path().join("worktrees").join(branch);
  git(&repo, &["worktree", "add", "-q", "-b", branch, &wt_path.display().to_string()]);

  // A `worktree remove` that stops between git's two deletions until the test releases it.
  let removing = tmp.path().join("removing");
  let release = tmp.path().join("release");
  let script = format!(
    r#"case "$*" in
  (*"worktree remove"*)
    for path; do :; done
    rm -rf "$path"
    : > '{removing}'
    while [ ! -e '{release}' ]; do sleep 0.01; done
    rm -rf '{registration}'
    exit 0
    ;;
esac
exec /usr/bin/git "$@"
"#,
    removing = removing.display(),
    release = release.display(),
    registration = repo.join(".git/worktrees").join(branch).display(),
  );
  charliebot_core::git::set_git_program_override("/bin/sh", &["-c", &script, "git"]);

  let removal = tokio::spawn({
    let tmp = tmp.path().to_path_buf();
    let wt_path = wt_path.clone();
    async move { remove_worktree(&tmp, &wt_path, branch).await }
  });
  while !removing.exists() {
    assert!(!removal.is_finished(), "the removal ended before it deleted the directory");
    tokio::time::sleep(Duration::from_millis(10)).await;
  }
  let attach = git_attach_worktree(&repo, branch, &wt_path);
  // An add that the removal does not hold back runs to its end before the registration goes.
  let attached = if test_worktree_add_is_locked(&repo) {
    fs::write(&release, "").expect("the removal is released");
    attach.await
  } else {
    let attached = attach.await;
    fs::write(&release, "").expect("the removal is released");
    attached
  };
  let removed = removal.await.expect("the removal does not panic");
  charliebot_core::git::clear_git_program_override();

  attached.expect("the branch is attached");
  assert!(removed.expect("the removal does not fail"));
  assert_eq!(git_out(&wt_path, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(), branch);
}

#[tokio::test]
#[ignore = "integration"]
async fn git_worktree_remove_refuses_path_outside_allowed_parent() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let tmp = tempfile::tempdir().expect("temporary directory is available");
  let wt_path = tmp.path().join("other").join("charliebot-task-elsewhere");
  fs::create_dir_all(&wt_path).expect("worktree directory is created");

  let error = remove_worktree(tmp.path(), &wt_path, "charliebot-task-elsewhere")
    .await
    .expect_err("the remove refuses");

  assert!(error.to_string().contains("outside allowed parent"), "{error}");
  assert!(wt_path.exists());
}

#[tokio::test]
#[ignore = "integration"]
async fn git_worktree_remove_refuses_repo_root() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let tmp = tempfile::tempdir().expect("temporary directory is available");
  let worktree_parent = tmp.path().join("worktrees");
  let repo_path = worktree_parent.join("charliebot-task-repo-root");
  fs::create_dir_all(&repo_path).expect("repo directory is created");

  let error = git_worktree_remove(
    &repo_path.display().to_string(),
    &repo_path,
    "thread-id",
    &worktree_parent,
    "charliebot-task-repo-root",
    &tmp.path().join("runs"),
  )
  .await
  .expect_err("the remove refuses");

  assert!(error.to_string().contains("repo root"), "{error}");
  assert!(repo_path.exists());
}

#[tokio::test]
#[ignore = "integration"]
async fn git_worktree_remove_refuses_symlink_target() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let tmp = tempfile::tempdir().expect("temporary directory is available");
  let worktree_parent = tmp.path().join("worktrees");
  let real_target = tmp.path().join("real-target");
  fs::create_dir_all(&real_target).expect("real target directory is created");
  fs::create_dir_all(&worktree_parent).expect("worktree parent is created");
  let wt_path = worktree_parent.join("charliebot-task-symlink");
  std::os::unix::fs::symlink(&real_target, &wt_path).expect("symlink is created");

  let error = remove_worktree(tmp.path(), &wt_path, "charliebot-task-symlink")
    .await
    .expect_err("the remove refuses");

  assert!(error.to_string().contains("symlink"), "{error}");
  assert!(wt_path.is_symlink());
  assert!(real_target.exists());
}

#[test]
fn worktree_dir_name_replaces_slashes() {
  // Worktree names resolve through git_worktree_dir_name.
  assert_eq!(git_worktree_dir_name("charliebot/task-equal"), "charliebot-task-equal");
}

// --- checkout outside the repository lock ------------------------------------------------------

/// Route every `*.md` checkout of the fixture's worktrees through a smudge filter that acts on the worktree's name: a
/// `held` one waits for `release`, a `broken` one fails and a `hung` one never ends.
fn install_checkout_filter(repo: &RepoFixture) {
  let script = format!(
    "case \"$PWD\" in\n  *held) : > '{tmp}/holding'; while [ ! -e '{tmp}/release' ]; do sleep 0.01; done ;;\n  \
     *broken) exit 1 ;;\n  *hung) exec sleep 30 ;;\nesac\nexec cat\n",
    tmp = repo.tmp().display()
  );
  let filter = repo.tmp().join("filter.sh");
  fs::write(&filter, script).expect("filter script is written");
  let smudge = format!("sh '{}'", filter.display());
  git(&repo.main_checkout, &["config", "filter.probe.smudge", &smudge]);
  git(&repo.main_checkout, &["config", "filter.probe.required", "true"]);
  fs::write(repo.main_checkout.join(".git/info/attributes"), "*.md filter=probe\n")
    .expect("attributes are written");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_held_checkout_does_not_block_another_add() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  install_checkout_filter(&repo);
  let (main, held_path) = (repo.main_checkout.clone(), repo.tmp().join("wt-held"));
  let held =
    tokio::spawn(
      async move { git_create_worktree(&main, "feature", "held", &held_path, None).await },
    );
  while !repo.tmp().join("holding").exists() {
    assert!(!held.is_finished(), "the first add ended before its checkout was held");
    tokio::time::sleep(Duration::from_millis(10)).await;
  }

  let other = repo.tmp().join("wt-other");
  let second = tokio::time::timeout(
    Duration::from_secs(5),
    git_create_worktree(&repo.main_checkout, "feature", "other", &other, None),
  )
  .await;
  fs::write(repo.tmp().join("release"), "").expect("the checkout is released");

  second
    .expect("the second add does not wait for the first checkout")
    .expect("the second add succeeds");
  held.await.expect("the first add does not panic").expect("the first add succeeds");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_failed_or_timed_out_checkout_leaves_nothing() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  install_checkout_filter(&repo);
  let cases = [("broken", "git checkout failed"), ("hung", "git checkout timed out after 0.3s")];
  for (name, expected) in cases {
    let _limit =
      (name == "hung").then(|| charliebot_tasks::git::override_git_checkout_timeout(HUNG_LIMIT));
    let wt_path = repo.tmp().join(name);

    let error = git_create_worktree(&repo.main_checkout, "feature", name, &wt_path, None)
      .await
      .expect_err("the checkout fails");

    assert!(error.to_string().contains(expected), "{error:#}");
    assert!(!wt_path.exists());
    assert_eq!(git_out(&repo.main_checkout, &["branch", "--list", name]), "");
    let records = git_out(&repo.main_checkout, &["worktree", "list", "--porcelain"]);
    assert!(!records.contains(&wt_path.display().to_string()), "{records}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn a_created_worktree_matches_a_plain_add() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  let log = repo.tmp().join("hook.log");
  let hooks = repo.main_checkout.join(".git/hooks");
  let hook = hooks.join("post-checkout");
  fs::write(
    &hook,
    format!("#!/bin/sh\necho \"$PWD $* ${{GIT_DIR-unset}}\" >> '{}'\n", log.display()),
  )
  .expect("hook is written");
  fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
    .expect("hook is executable");
  git(&repo.main_checkout, &["config", "core.hooksPath", &hooks.display().to_string()]);
  let plain = repo.tmp().canonicalize().expect("the root resolves").join("plain");
  let ours = plain.with_file_name("ours");
  let plain_text = plain.display().to_string();
  git(
    &repo.main_checkout,
    &["worktree", "add", "--no-track", "-b", "plain", &plain_text, "origin/feature"],
  );

  git_create_worktree(&repo.main_checkout, "feature", "ours", &ours, None)
    .await
    .expect("the add succeeds");

  for (wt, branch) in [(&plain, "plain"), (&ours, "ours")] {
    assert_eq!(git_out(wt, &["status", "--porcelain"]), "");
    assert_eq!(git_out(wt, &["rev-parse", "--abbrev-ref", "HEAD"]), branch);
    assert!(!run_git(wt, &["rev-parse", "--abbrev-ref", "@{upstream}"]).status.success());
  }
  assert_eq!(worktree_head(&ours), worktree_head(&plain));
  assert_eq!(git_out(&ours, &["ls-files", "--stage"]), git_out(&plain, &["ls-files", "--stage"]));
  let head = worktree_head(&ours);
  let none = "0".repeat(40);
  let line = |wt: &Path| format!("{} {none} {head} 1 unset\n", wt.display());
  assert_eq!(
    fs::read_to_string(&log).expect("the hooks ran"),
    format!("{}{}", line(&plain), line(&ours))
  );
}

/// A stopped attempt leaves a record with no files. An attach at the path writes them.
#[tokio::test]
#[ignore = "integration"]
async fn an_attach_replaces_an_unfinished_checkout() {
  let _guard = GIT_TEST_LOCK.lock().await;
  let repo = RepoFixture::create();
  let wt_path = repo.tmp().join("wt");
  let wt_text = wt_path.display().to_string();
  git(&repo.main_checkout, &["worktree", "add", "--no-checkout", "-b", "task", &wt_text]);
  assert!(charliebot_tasks::git::checkout_is_unfinished(&wt_path));
  fs::write(wt_path.join("notes"), "keep").expect("user file is written");
  assert!(!charliebot_tasks::git::checkout_is_unfinished(&wt_path));
  fs::remove_file(wt_path.join("notes")).expect("user file is removed");
  git_attach_worktree(&repo.main_checkout, "task", &wt_path).await.expect("the attach succeeds");
  assert!(wt_path.join("README.md").is_file());

  fs::write(repo.main_checkout.join(".git/worktrees/wt/charliebot-checkout-pending"), "")
    .expect("marker is written");

  git_attach_worktree(&repo.main_checkout, "task", &wt_path).await.expect("the attach succeeds");

  assert!(wt_path.join("README.md").is_file());
  assert_eq!(git_out(&wt_path, &["status", "--porcelain"]), "");
}
