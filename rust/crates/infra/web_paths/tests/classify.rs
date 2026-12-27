//! The binary the `screenshots-status` workflow runs: its lines and exit codes over one change of each kind.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// The stdout and exit code of the binary in `repo` for the changed paths, between the two commits of that repository.
fn classify(repo: &Path, changed: &[&str]) -> (String, i32) {
  let mut child = Command::new(env!("CARGO_BIN_EXE_charliebot-web-paths"))
    .args(["--base", "HEAD~1", "--head", "HEAD"])
    .current_dir(repo)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .spawn()
    .expect("the binary runs");
  child
    .stdin
    .take()
    .expect("stdin is piped")
    .write_all(changed.join("\n").as_bytes())
    .expect("stdin is written");
  let output = child.wait_with_output().expect("the binary ends");
  (
    String::from_utf8(output.stdout).expect("the lines are UTF-8"),
    output.status.code().expect("an exit code"),
  )
}

fn git(repo: &Path, args: &[&str]) {
  let status = Command::new("git")
    .arg("-C")
    .arg(repo)
    .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgSign=false"])
    .args(args)
    .status()
    .expect("git runs");
  assert!(status.success(), "git {args:?}");
}

#[test]
fn each_kind_of_change_has_its_lines_and_exit_code() {
  const PAGE: &str = "rust/crates/features/usage/src/page.rs";
  let repo = tempfile::tempdir().expect("temporary directory");
  let page = repo.path().join(PAGE);
  std::fs::create_dir_all(page.parent().expect("a parent")).expect("the directory is created");
  std::fs::write(&page, "fn served() {}\n").expect("the file is written");
  git(repo.path(), &["init", "-q"]);
  git(repo.path(), &["add", "."]);
  git(repo.path(), &["commit", "-q", "-m", "base"]);
  std::fs::write(&page, "fn served() {}\n#[cfg(test)]\nmod tests {}\n")
    .expect("the file is edited");
  git(repo.path(), &["commit", "-q", "-am", "a test module"]);

  let none = (String::new(), 0);
  assert_eq!(classify(repo.path(), &["docs/a.md"]), none);
  let fake_server = "rust/crates/app/script-tests/src/bin/fake_release_server/ready_actions.rs";
  assert_eq!(
    classify(repo.path(), &[fake_server]),
    none,
    "only the switch tests start this server"
  );
  assert_eq!(classify(repo.path(), &[PAGE]), none, "the served code did not change");
  assert_eq!(
    classify(repo.path(), &["web/static/js/a.js"]),
    ("web page change: 1 path(s)\n".to_string(), 1)
  );
  assert_eq!(
    classify(repo.path(), &["dev/git-hooks/pre-push"]),
    ("protected path: 1 path(s)\ndev/git-hooks/pre-push\n".to_string(), 3)
  );
  // A rename out of a protected directory lists both of its names.
  assert_eq!(
    classify(repo.path(), &["docs/ci.yml", ".github/workflows/ci.yml"]),
    ("protected path: 1 path(s)\n.github/workflows/ci.yml\n".to_string(), 3)
  );
}
