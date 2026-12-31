//! `charliebot git-read` writes no file and starts no other program, whatever its arguments and the repository's own
//! configuration ask.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn git(dir: &Path, args: &[&str]) {
  let status = Command::new("git")
    .arg("-C")
    .arg(dir)
    .args(["-c", "user.name=Ada Example", "-c", "user.email=ada@example.invalid"])
    .args(args)
    .status()
    .unwrap();
  assert!(status.success(), "git {args:?}");
}

fn git_read(repo: &Path, args: &[&str]) -> Output {
  Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .arg("git-read")
    .arg(repo)
    .args(args)
    .output()
    .unwrap()
}

#[test]
#[ignore = "integration"]
fn no_argument_or_repository_setting_writes_a_file_or_starts_a_program() {
  let root = tempfile::tempdir().unwrap();
  let repo = root.path().join("repo");
  let marker = root.path().join("marker");
  let program = root.path().join("program.sh");
  fs::create_dir(&repo).unwrap();
  fs::write(&program, format!("#!/bin/sh\ntouch {}\ncat \"$@\"\n", marker.display())).unwrap();
  Command::new("chmod").arg("+x").arg(&program).status().unwrap();
  git(&repo, &["init", "-q", "-b", "main"]);
  fs::write(repo.join("a.txt"), "one\n").unwrap();
  fs::write(repo.join(".gitattributes"), "*.txt diff=hostile filter=hostile\n").unwrap();
  git(&repo, &["add", "."]);
  git(&repo, &["commit", "-q", "-m", "first"]);
  let program = program.to_str().unwrap();
  for key in [
    "diff.external",
    "diff.hostile.command",
    "diff.hostile.textconv",
    "filter.hostile.clean",
    "filter.hostile.process",
    "core.pager",
    "core.fsmonitor",
    "gpg.program",
  ] {
    git(&repo, &["config", key, program]);
  }
  // A work tree change, so a diff and a blame read the file through its attributes.
  fs::write(repo.join("a.txt"), "two\n").unwrap();

  for args in [
    &["log", "-p"][..],
    &["show"],
    &["diff"],
    &["blame", "a.txt"],
    &["grep", "two"],
    &["ls-tree", "HEAD"],
  ] {
    let output = git_read(&repo, args);
    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
  }
  assert!(
    String::from_utf8_lossy(&git_read(&repo, &["log", "--format=%an"]).stdout)
      .contains("Ada Example")
  );

  let written = root.path().join("written");
  let out = format!("--output={}", written.display());
  let abbreviated = format!("--outp={}", written.display());
  let pager = format!("-O{program}");
  let outside = program;
  for args in [
    &["log", &out][..],
    &["show", &abbreviated],
    &["diff", &out],
    &["grep", &pager, "two"],
    &["diff", "--ext-diff"],
    &["log", "-p", "--textconv"],
    &["diff", "--no-index", "a.txt", outside],
    &["grep", "--no-index", "-f", outside, "two"],
  ] {
    let output = git_read(&repo, args);
    assert!(!output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stdout));
  }
  let short_pager = format!("--op={program}");
  for args in [&["grep", &short_pager, "two"][..], &["grep", "-e", "--", &short_pager, "-e", "two"]]
  {
    let output = git_read(&repo, args);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("it starts another program"), "{args:?}: {stderr}");
  }
  let signed = git_read(&repo, &["log", "--show-signature"]);
  assert!(signed.status.success(), "{}", String::from_utf8_lossy(&signed.stderr));
  assert!(!marker.exists(), "a configured program ran");
  assert!(!written.exists(), "git wrote a file");
}
