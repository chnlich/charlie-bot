//! The git guard script of agent runs, run for real with a PATH that holds only the guard and real
//! git. The guard starts no program but git, so it runs where cat and dirname are not reachable.

use std::env;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use charliebot_shell_harness::{self as harness, Env, Sandbox};

/// The notice a refused `git stash` prints, byte for byte as main's script prints it.
const NOTICE: &str = r#"CharlieBot worker runs refuse git stash writes: every worktree of this
repository shares one stash stack, so a pop can take another task's entry.
Set changes aside by committing them on the task branch.
Compare against a clean tree in a separate snapshot under paths.worktree_dir
from $CHARLIEBOT_HOME/config.yaml, shown below as <worktree_dir>:
  git worktree add --detach "<worktree_dir>/<name>" HEAD
  (remove it afterwards with: git worktree remove "<worktree_dir>/<name>")
"#;

/// The guard's directory: the checkout's `git_stash_guard`, which every worker and reviewer child
/// has first on PATH.
fn guard_dir() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR")).join("git_stash_guard")
}

/// Whether `path` begins with `#!`, as a shell script does.
fn is_script(path: &Path) -> bool {
  let mut head = [0u8; 2];
  let read = File::open(path)
    .and_then(|mut file| file.read(&mut head))
    .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
  head[..read] == *b"#!"
}

/// The real git on the test process's PATH: its first git that is a binary. A worker's PATH holds
/// the guard's script first, and the guard execs this binary.
fn real_git() -> PathBuf {
  let path = env::var_os("PATH").expect("the test process has a PATH");
  env::split_paths(&path)
    .map(|dir| dir.join("git"))
    .find(|candidate| candidate.is_file() && !is_script(candidate))
    .expect("a real git binary is on PATH")
}

/// A sandbox with an empty repository, and a directory that holds nothing but a link to real git.
struct Fixture {
  _sandbox: Sandbox,
  repo: PathBuf,
  git_only: PathBuf,
}

impl Fixture {
  fn new() -> Self {
    let sandbox = Sandbox::new();
    let repo = sandbox.dir("repo");
    let git_only = sandbox.dir("git-only");
    symlink(real_git(), git_only.join("git")).expect("link real git into its own directory");
    let init =
      harness::run(harness::command(real_git(), &Env::new()).arg("init").arg("-q").arg(&repo));
    assert_eq!(init.code, 0, "{}", init.describe());
    Self { _sandbox: sandbox, repo, git_only }
  }

  /// A PATH with the guard first and only the link to real git after it.
  fn restricted_path(&self) -> String {
    format!("{}:{}", guard_dir().display(), self.git_only.display())
  }

  /// Runs `git -C <repo> <args>` through the guard, with `path` as the whole PATH.
  fn run_guard(&self, path: &str, args: &[&str]) -> harness::Run {
    let env: Env = [("PATH".to_string(), path.to_string())].into();
    let mut command = harness::command(guard_dir().join("git"), &env);
    command.arg("-C").arg(&self.repo).args(args);
    harness::run(&mut command)
  }
}

#[test]
fn stash_list_passes_through_with_only_the_guard_and_git_on_path() {
  let fixture = Fixture::new();
  let listed = fixture.run_guard(&fixture.restricted_path(), &["stash", "list"]);
  assert_eq!(listed.code, 0, "{}", listed.describe());
  assert_eq!(listed.stdout, "");
}

#[test]
fn bare_stash_is_refused_with_main_notice_with_only_the_guard_and_git_on_path() {
  let fixture = Fixture::new();
  let refused = fixture.run_guard(&fixture.restricted_path(), &["stash"]);
  assert_eq!(refused.code, 2, "{}", refused.describe());
  assert_eq!(refused.stdout, "");
  assert_eq!(refused.stderr, NOTICE, "{}", refused.describe());
}

/// A `[branch ...]` section per task branch in the shared config slows every git command in the repository.
#[test]
fn branches_made_and_pushed_through_the_guard_record_no_upstream() {
  let fixture = Fixture::new();
  let path = fixture.restricted_path();
  let run = |args: &[&str]| {
    let done = fixture.run_guard(&path, args);
    assert_eq!(done.code, 0, "{args:?}: {}", done.describe());
    done.stdout
  };
  let identity = ["-c", "user.name=t", "-c", "user.email=t@example.test"];
  run(&[&identity[..], &["commit", "-q", "--allow-empty", "-m", "base"]].concat());
  // The repository is its own remote, so `origin/HEAD` names a remote-tracking start point.
  run(&["remote", "add", "origin", "."]);
  run(&["fetch", "-q", "origin"]);
  run(&["update-ref", "refs/remotes/origin/base", "HEAD"]);

  run(&["branch", "made", "origin/base"]);
  run(&["switch", "-q", "-c", "switched", "origin/base"]);
  run(&["checkout", "-q", "-b", "checked-out", "origin/base"]);
  run(&["push", "-q", "-u", "origin", "made:pushed"]);
  run(&["push", "-qu", "origin", "--", "switched:pushed-after-options"]);

  let sections = fixture.run_guard(&path, &["config", "--get-regexp", r"^branch\."]);
  assert_eq!(sections.stdout, "", "{}", sections.describe());
  run(&["rev-parse", "--verify", "refs/heads/pushed-after-options"]);
}
