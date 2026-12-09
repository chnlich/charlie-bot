//! The helpers that the suites' test worlds share: a git command under a sandbox environment, the git identity of a
//! suite's fixture commits, and the SHA-256 of a file. Each suite includes this file as `shared_world` beside its own
//! `world.rs`, which keeps the setup only its fixtures need.

use std::fs;
use std::path::Path;

use charliebot_shell_harness::{self as harness, Env};
use sha2::{Digest as _, Sha256};

/// The git identity variables of a suite's fixture commits. The name and mail both carry `suite`. The improve suite
/// makes no commits, so its binary never calls this.
#[allow(dead_code)]
pub fn git_identity(suite: &str) -> [(String, String); 4] {
  let mail = format!("{suite}@example.invalid");
  [
    ("GIT_AUTHOR_NAME".to_string(), suite.to_string()),
    ("GIT_AUTHOR_EMAIL".to_string(), mail.clone()),
    ("GIT_COMMITTER_NAME".to_string(), suite.to_string()),
    ("GIT_COMMITTER_EMAIL".to_string(), mail),
  ]
}

/// Run `git -C cwd args` under `env` and return its trimmed stdout. A non-zero exit fails the calling test.
pub fn git(env: &Env, cwd: &Path, args: &[&str]) -> String {
  let mut command = harness::command("git", env);
  command.arg("-C").arg(cwd).args(args);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "git {args:?} in {}: {}", cwd.display(), run.describe());
  run.stdout.trim().to_string()
}

/// The lowercase hex SHA-256 of the file at `path`.
pub fn sha256_hex(path: &Path) -> String {
  let bytes = fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
  format!("{:x}", Sha256::digest(bytes))
}
