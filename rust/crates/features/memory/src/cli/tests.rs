use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use charliebot_cli_common::exit::CliExit;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::add::{session_slug8, write_capture};
use super::proposal::{ProposalError, commit};
use super::store;
use crate::tests::git_stdout;

fn run_with_timeout(test: impl FnOnce() + Send + 'static) {
  let (sender, receiver) = mpsc::channel();
  std::thread::spawn(move || {
    test();
    let _ = sender.send(());
  });
  receiver.recv_timeout(Duration::from_secs(2)).expect("the test finishes within two seconds");
}

fn fixed_clock() -> OffsetDateTime {
  OffsetDateTime::parse("2026-10-27T12:34:56Z", &Rfc3339).expect("the test timestamp parses")
}

#[test]
fn test_session_slug8_resolves_a_symlinked_sessions_root() {
  run_with_timeout(|| {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real-home").join("sessions").join("12345678-session-id");
    fs::create_dir_all(&real).unwrap();
    let linked = temp.path().join("linked-home");
    std::os::unix::fs::symlink(temp.path().join("real-home"), &linked).unwrap();
    assert_eq!(session_slug8(&linked.join("sessions"), &real), "12345678");
  });
}

#[test]
#[ignore = "integration"]
fn test_cli_add_creates_one_staging_file() {
  run_with_timeout(|| {
    let temp = tempfile::tempdir().unwrap();
    let home_dir = temp.path().join("home");
    let memory_dir = home_dir.join("memory");
    let sessions_root = home_dir.join("sessions");
    let cwd = sessions_root.join("12345678-session-id");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&memory_dir).unwrap();
    fs::write(memory_dir.join(crate::memory::TOPICS_FILENAME), "profile resident\n").unwrap();
    let body = "# Prefers Dark Mode\n\nThe user prefers dark themes across all UIs.\n";
    let target =
      write_capture(&memory_dir, &sessions_root, &cwd, "Prefers Dark Mode", body, || {
        Ok(fixed_clock())
      })
      .unwrap();
    let files =
      store::sorted_markdown_files(&memory_dir.join(crate::memory::STAGING_DIRNAME)).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(target.file_name().unwrap(), "20261027T123456Z-12345678-prefers-dark-mode.md");
    assert_eq!(fs::read_to_string(&target).unwrap(), body);
    assert!(store::entry_files(&memory_dir).unwrap().is_empty());
  });
}

#[test]
#[ignore = "integration"]
fn test_cli_add_on_a_fresh_home_creates_the_scaffold_and_the_capture() {
  run_with_timeout(|| {
    let temp = tempfile::tempdir().unwrap();
    let home_dir = temp.path().join("home");
    fs::create_dir_all(&home_dir).unwrap();
    let memory_dir = home_dir.join("memory");
    let sessions_root = home_dir.join("sessions");
    let cwd = temp.path().to_path_buf();
    let body = "# Fresh Capture\n\nA fact to record.\n";
    let target =
      write_capture(&memory_dir, &sessions_root, &cwd, "Fresh Capture", body, || Ok(fixed_clock()))
        .unwrap();
    for name in [".git", "topics", ".gitignore", "entries", "staging"] {
      assert!(memory_dir.join(name).exists(), "{name}");
    }
    assert_eq!(
      fs::read_to_string(memory_dir.join(crate::memory::TOPICS_FILENAME)).unwrap(),
      crate::memory::DEFAULT_MEMORY_TOPICS
    );
    assert_eq!(
      fs::read_to_string(memory_dir.join(".gitignore")).unwrap(),
      crate::memory::default_memory_gitignore()
    );
    let files =
      store::sorted_markdown_files(&memory_dir.join(crate::memory::STAGING_DIRNAME)).unwrap();
    assert_eq!(files.as_slice(), std::slice::from_ref(&target));
    assert_eq!(fs::read_to_string(target).unwrap(), body);
  });
}

const REPO_NAME: &str = "Example-Service";
const ADMITTED: &str = "entries/example-service/new-entry.md";
const REVISED: &str = "entries/example-service/existing.md";
const SUBSTANTIVE_REASON: &str =
  "Why-not-repo: host-local helm pin cannot be committed to shared repo";

fn entry_text(topic: &str, title: &str) -> String {
  format!(
    "---\nscope: user\ntopic: {topic}\naudience: master, worker\ntitle: {title}\n---\n\
     The {title} records one fact.\n"
  )
}

/// A memory store at `root/memory` with `entries/example-service/existing.md` committed on its default branch, and its
/// proposal worktree at `root/memory-proposal`. The workspace `root/workspace` holds the repository `Example-Service`,
/// whose name matches the topic `example-service` case-insensitively. Returns the store and the workspace.
fn repo_store(root: &Path) -> (PathBuf, PathBuf) {
  let memory = root.join("memory");
  let workspace = root.join("workspace");
  let repository = workspace.join(REPO_NAME);
  fs::create_dir_all(&repository).unwrap();
  git_stdout(&repository, &["init", "--quiet"]);
  fs::create_dir_all(memory.join("entries").join("example-service")).unwrap();
  fs::write(memory.join(REVISED), entry_text("example-service", "Existing Entry")).unwrap();
  // A plain `git init` installs no commit hook, so the commit gate runs as it does in a store.
  git_stdout(&memory, &["init", "--quiet"]);
  git_stdout(&memory, &["config", "user.name", "memory test"]);
  git_stdout(&memory, &["config", "user.email", "memory@test.invalid"]);
  git_stdout(&memory, &["add", "-A"]);
  git_stdout(&memory, &["commit", "--quiet", "-m", "seed the store"]);
  let worktree = root.join("memory-proposal");
  git_stdout(
    &memory,
    &["worktree", "add", "--quiet", "-b", "proposal", worktree.to_str().unwrap()],
  );
  (memory, workspace)
}

/// The refusal that `charliebot memory proposal commit` gives for `path` with the commit `message`, or `None` when the
/// commit goes through. The workspace directories are `workspace_dirs`.
fn commit_refusal(
  memory: &Path,
  workspace_dirs: &[PathBuf],
  path: &str,
  message: &str,
) -> Option<String> {
  let scratch = tempfile::tempdir().unwrap();
  let message_file = scratch.path().join("message");
  fs::write(&message_file, message).unwrap();
  let dirs = workspace_dirs.to_vec();
  let loader = move || -> Result<Vec<PathBuf>, CliExit> { Ok(dirs.clone()) };
  match commit(memory, path, &message_file, false, &loader) {
    Ok(_) => None,
    Err(ProposalError::Refusal(reason)) => Some(reason),
    Err(ProposalError::Cli(_)) => panic!("{path}: the commit failed before the gate"),
  }
}

#[test]
fn admit_and_revise_of_a_repository_topic_refuse_a_missing_or_placeholder_reason() {
  let temp = tempfile::tempdir().unwrap();
  let (memory, workspace) = repo_store(temp.path());
  let worktree = temp.path().join("memory-proposal");
  let dirs = [workspace.clone()];
  let repository = workspace.join(REPO_NAME).display().to_string();
  let refused = [
    "Add the entry\n",
    "Add the entry\n\nWhy-not-repo:\n",
    "Add the entry\n\nWhy-not-repo: none\n",
  ];
  fs::write(worktree.join(ADMITTED), entry_text("example-service", "New Entry")).unwrap();
  fs::write(worktree.join(REVISED), entry_text("example-service", "Existing Entry Revised"))
    .unwrap();
  for path in [ADMITTED, REVISED] {
    for message in refused {
      let reason = commit_refusal(&memory, &dirs, path, message)
        .unwrap_or_else(|| panic!("{path} committed without a reason: {message:?}"));
      assert!(reason.contains(&repository), "{reason}");
    }
  }
}

#[test]
fn admit_and_revise_of_a_repository_topic_commit_with_a_substantive_reason() {
  let temp = tempfile::tempdir().unwrap();
  let (memory, workspace) = repo_store(temp.path());
  let worktree = temp.path().join("memory-proposal");
  let dirs = [workspace.clone()];
  let message = format!("Add the entry\n\n{SUBSTANTIVE_REASON}\n");
  fs::write(worktree.join(ADMITTED), entry_text("example-service", "New Entry")).unwrap();
  fs::write(worktree.join(REVISED), entry_text("example-service", "Existing Entry Revised"))
    .unwrap();
  for path in [ADMITTED, REVISED] {
    assert_eq!(commit_refusal(&memory, &dirs, path, &message), None, "{path}");
  }
  let log = git_stdout(&worktree, &["log", "--format=%B", "-2"]);
  assert_eq!(log.matches(SUBSTANTIVE_REASON).count(), 2, "{log}");
}

#[test]
fn remove_of_a_repository_topic_needs_no_reason() {
  let temp = tempfile::tempdir().unwrap();
  let (memory, workspace) = repo_store(temp.path());
  let worktree = temp.path().join("memory-proposal");
  fs::remove_file(worktree.join(REVISED)).unwrap();
  assert_eq!(commit_refusal(&memory, &[workspace], REVISED, "Remove the entry\n"), None);
  assert!(!worktree.join(REVISED).exists());
}

#[test]
fn admit_and_revise_of_other_topics_need_no_reason() {
  let temp = tempfile::tempdir().unwrap();
  let (memory, workspace) = repo_store(temp.path());
  let worktree = temp.path().join("memory-proposal");
  // The first workspace directory does not exist; it holds no repository and is skipped.
  let dirs = [temp.path().join("missing"), workspace];
  let path = "entries/profile/new-profile.md";
  fs::create_dir_all(worktree.join("entries").join("profile")).unwrap();
  fs::write(worktree.join(path), entry_text("profile", "New Profile")).unwrap();
  assert_eq!(commit_refusal(&memory, &dirs, path, "Add the profile\n"), None);
}
