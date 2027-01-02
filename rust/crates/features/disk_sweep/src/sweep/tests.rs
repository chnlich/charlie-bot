use std::collections::BTreeMap;
use std::fs::{self, File, FileTimes, Metadata, Permissions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use charliebot_services::worktree_removal::WorktreeRemoval;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use serde_json::json;
use tar::{Archive, EntryType};
use tempfile::{TempDir, tempdir};
use walkdir::WalkDir;

use super::{SweepAction, SweepMode, SweepReport, SweepRoots, SweepRow, run_sweep};
use crate::config::{ClassConfig, ClassName, DiskSweepConfig};
use crate::standing::HostServices;
use crate::standing::tests::{make_tree, never_expires};
use charliebot_core::deadline::{Clock, Deadline, StepClock};

/// The fixture's roots. Its config names the `task_worktrees` class on, so the worktree tests run their class; no
/// standing class is named. Its host services are empty under `base`, so the sweep reads no unit or crontab of
/// the host.
fn fixture(base: &Path) -> SweepRoots {
  let roots = SweepRoots {
    worktree_root: base.join("worktrees"),
    sessions_root: base.join("sessions"),
    proc_root: base.join("proc"),
    records_dir: base.join("records"),
    charliebot_home: base.to_path_buf(),
    host_services: HostServices {
      user_home: base.join("user"),
      etc_dir: base.join("etc"),
      crontab_command: "echo 'no crontab for test' >&2; exit 1".to_string(),
      devin_command: "devin-not-stubbed".to_string(),
    },
    codex_homes: Vec::new(),
    disk_sweep: DiskSweepConfig {
      classes: [(
        ClassName::TaskWorktrees,
        ClassConfig {
          enabled: true,
          roots: None,
          unchanged_hours: None,
          days: None,
          uv_cache: None,
          chrome_cache: None,
          markers: None,
          keep_newest: None,
          releases_dir: None,
        },
      )]
      .into_iter()
      .collect(),
      protected: Some(Vec::new()),
      run_deadline_seconds: Some(300),
      ..DiskSweepConfig::default()
    },
  };
  for path in [&roots.worktree_root, &roots.sessions_root, &roots.proc_root] {
    fs::create_dir_all(path).unwrap();
  }
  roots
}

fn git(directory: &Path, arguments: &[&str]) -> Vec<u8> {
  let output = Command::new("git").args(arguments).current_dir(directory).output().unwrap();
  assert!(
    output.status.success(),
    "git {arguments:?}: {}",
    String::from_utf8_lossy(&output.stderr)
  );
  output.stdout
}

fn create_repo(path: &Path) -> PathBuf {
  fs::create_dir_all(path).unwrap();
  git(path, &["init", "-b", "main"]);
  git(path, &["config", "user.name", "Disk Sweep Test"]);
  git(path, &["config", "user.email", "disk-sweep@example.test"]);
  // Git detaches a `git maintenance run --auto` after every commit. Its writes into `.git` land after a test has
  // aged the fixture, so the sweep would see a fresh tree and skip the entry. A walked `.git` entry could also
  // vanish mid-walk. The fixture must stay quiet while a test asserts on its age.
  git(path, &["config", "maintenance.auto", "false"]);
  git(path, &["config", "gc.auto", "0"]);
  fs::write(path.join("tracked.txt"), b"original\n").unwrap();
  git(path, &["add", "tracked.txt"]);
  git(path, &["commit", "-m", "initial"]);
  path.to_path_buf()
}

fn create_worktree(roots: &SweepRoots, repo: &Path, name: &str) -> (PathBuf, String) {
  let branch = format!("charliebot/{name}");
  let path = roots.worktree_root.join(branch.replace('/', "-"));
  let path_text = path.to_str().unwrap();
  git(repo, &["worktree", "add", "-b", &branch, path_text, "HEAD"]);
  (path, branch)
}

struct Owner<'a> {
  session_id: &'a str,
  worktree: &'a Path,
  repo: &'a Path,
  branch: &'a str,
  closed_at: Option<DateTime<Utc>>,
  keep_worktree: bool,
  reopened: bool,
}

fn write_owner(roots: &SweepRoots, owner: Owner<'_>) -> PathBuf {
  let run_id = format!("run-{}", owner.session_id);
  let session = roots.sessions_root.join(owner.session_id);
  let run = session.join("data/runs").join(&run_id);
  fs::create_dir_all(&run).unwrap();
  fs::write(
    session.join("metadata.json"),
    serde_json::to_vec(
      &json!({"task": {"goal": "synthetic task", "keep_worktree": owner.keep_worktree}}),
    )
    .unwrap(),
  )
  .unwrap();
  let mut events = Vec::new();
  if let Some(closed_at) = owner.closed_at {
    events.push(
      json!({"type": "task_closed", "timestamp": closed_at.to_rfc3339(), "outcome": "archived"}),
    );
  }
  if owner.reopened {
    events.push(json!({
      "type": "task_reopened",
      "timestamp": owner.closed_at.map(|value| value.to_rfc3339()),
    }));
  }
  let event_path = session.join("data/chat_events.jsonl");
  fs::create_dir_all(event_path.parent().unwrap()).unwrap();
  let event_lines = events.into_iter().map(|event| format!("{event}\n")).collect::<String>();
  fs::write(event_path, event_lines).unwrap();
  let worktree = owner.worktree.canonicalize().unwrap();
  let record = json!({
    "id": run_id,
    "session_id": owner.session_id,
    "worktree_path": worktree,
    "repo_path": owner.repo.to_string_lossy(),
    "branch_name": owner.branch,
  });
  fs::write(run.join("metadata.json"), serde_json::to_vec(&record).unwrap()).unwrap();
  run
}

/// The removal the sweep asks for: `git worktree remove --force`, which the task runtime performs in production.
fn remove_worktree(request: WorktreeRemoval<'_>) -> BoxFuture<'_, Option<String>> {
  Box::pin(async move {
    let output = Command::new("git")
      .args(["worktree", "remove", "--force"])
      .arg(request.worktree_path)
      .current_dir(request.repo_path)
      .output()
      .expect("the git worktree remove subprocess runs");
    if output.status.success() {
      None
    } else {
      Some(format!(
        "{} cleanup failed for {}: {}",
        request.label,
        request.worktree_path,
        String::from_utf8_lossy(&output.stderr).trim()
      ))
    }
  })
}

async fn run(roots: &SweepRoots, mode: SweepMode, now: DateTime<Utc>) -> SweepReport {
  run_sweep(roots.clone(), mode, now, never_expires(), remove_worktree, None).await.unwrap()
}

fn utc(value: &str) -> DateTime<Utc> {
  DateTime::parse_from_rfc3339(value).unwrap().to_utc()
}

fn row_by_path<'a>(report: &'a SweepReport, path: &Path) -> &'a SweepRow {
  let row = report.rows.iter().find(|row| row.path == path);
  if row.is_none() {
    // A missing row for a worktree means the sweep found it younger than its wait and skipped it without
    // a row. Name the newest entry so a failure points at whatever kept the tree fresh.
    let detail = if path.exists() {
      let (newest, freshest) = newest_entry(path);
      format!("its newest entry is {} at {newest:.3}", freshest.display())
    } else {
      "it does not exist".to_string()
    };
    panic!("no sweep row for {}: {detail}", path.display());
  }
  row.unwrap()
}

fn set_tree_mtime(path: &Path, timestamp: SystemTime) {
  for entry in fs::read_dir(path).unwrap() {
    let entry = entry.unwrap();
    let entry_path = entry.path();
    if entry.file_type().unwrap().is_dir() {
      set_tree_mtime(&entry_path, timestamp);
    }
    File::open(&entry_path)
      .unwrap_or_else(|error| panic!("opening {} to set its age: {error}", entry_path.display()))
      .set_times(FileTimes::new().set_modified(timestamp))
      .unwrap();
  }
  File::open(path)
    .unwrap_or_else(|error| panic!("opening {} to set its age: {error}", path.display()))
    .set_times(FileTimes::new().set_modified(timestamp))
    .unwrap();
}

/// The newest entry in one fixture tree, with the path that carries it.
fn newest_entry(path: &Path) -> (f64, PathBuf) {
  fn seconds(metadata: &Metadata) -> f64 {
    metadata.mtime() as f64 + metadata.mtime_nsec() as f64 / 1_000_000_000.0
  }
  let mut newest = (seconds(&fs::symlink_metadata(path).unwrap()), path.to_path_buf());
  for entry in WalkDir::new(path).min_depth(1) {
    let entry = entry.unwrap();
    let candidate = (seconds(&entry.metadata().unwrap()), entry.path().to_path_buf());
    if candidate.0 > newest.0 {
      newest = candidate;
    }
  }
  newest
}

type TreeEntry = (String, u32, u64, i64, i64, Option<Vec<u8>>);

fn snapshot_tree(path: &Path) -> Vec<TreeEntry> {
  fn visit(base: &Path, path: &Path, output: &mut Vec<TreeEntry>) {
    let mut entries =
      fs::read_dir(path).unwrap().map(|entry| entry.unwrap().path()).collect::<Vec<_>>();
    entries.sort();
    for entry in entries {
      let metadata = fs::symlink_metadata(&entry).unwrap();
      let kind = metadata.mode();
      let content = if metadata.is_file() && !metadata.file_type().is_symlink() {
        Some(fs::read(&entry).unwrap())
      } else {
        None
      };
      output.push((
        entry.strip_prefix(base).unwrap().to_string_lossy().into_owned(),
        kind,
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        content,
      ));
      if metadata.is_dir() && !metadata.file_type().is_symlink() {
        visit(base, &entry, output);
      }
    }
  }
  let mut result = Vec::new();
  visit(path, path, &mut result);
  result
}

struct FakeProcess<'a> {
  pid: &'a str,
  cwd: &'a Path,
  cmdline: &'a [u8],
  exe: &'a Path,
  fd_target: &'a Path,
  root: &'a Path,
  maps: &'a str,
}

fn fake_process(proc_root: &Path, fixture: FakeProcess<'_>) {
  let process = proc_root.join(fixture.pid);
  fs::create_dir_all(process.join("fd")).unwrap();
  std::os::unix::fs::symlink(fixture.cwd, process.join("cwd")).unwrap();
  std::os::unix::fs::symlink(fixture.root, process.join("root")).unwrap();
  std::os::unix::fs::symlink(fixture.exe, process.join("exe")).unwrap();
  std::os::unix::fs::symlink(fixture.fd_target, process.join("fd/3")).unwrap();
  fs::write(process.join("maps"), fixture.maps).unwrap();
  fs::write(process.join("cmdline"), fixture.cmdline).unwrap();
}

struct RestorePermissions(PathBuf);

impl Drop for RestorePermissions {
  fn drop(&mut self) {
    if self.0.exists() {
      fs::set_permissions(&self.0, Permissions::from_mode(0o700)).unwrap();
    }
  }
}

fn tar_files(path: &Path) -> BTreeMap<String, Vec<u8>> {
  let file = File::open(path).unwrap();
  Archive::new(file)
    .entries()
    .unwrap()
    .map(|entry| {
      let mut entry = entry.unwrap();
      let name = entry.path().unwrap().to_string_lossy().into_owned();
      let mut bytes = Vec::new();
      Read::read_to_end(&mut entry, &mut bytes).unwrap();
      (name, bytes)
    })
    .collect()
}

#[tokio::test]
#[ignore = "integration"]
async fn test_worktree_age_reopen_keep_and_unknown_owner_rules() {
  let root = tempdir().unwrap();
  let roots = fixture(root.path());
  let repo = create_repo(&root.path().join("repo"));
  let now = utc("2026-05-20T00:00:00Z");

  let (due, due_branch) = create_worktree(&roots, &repo, "due");
  write_owner(
    &roots,
    Owner {
      session_id: "due",
      worktree: &due,
      repo: &repo,
      branch: &due_branch,
      closed_at: Some(now - chrono::Duration::days(3)),
      keep_worktree: false,
      reopened: false,
    },
  );
  let (young, young_branch) = create_worktree(&roots, &repo, "young");
  write_owner(
    &roots,
    Owner {
      session_id: "young",
      worktree: &young,
      repo: &repo,
      branch: &young_branch,
      closed_at: Some(now - chrono::Duration::days(2) - chrono::Duration::hours(23)),
      keep_worktree: false,
      reopened: false,
    },
  );
  let (kept, kept_branch) = create_worktree(&roots, &repo, "kept");
  write_owner(
    &roots,
    Owner {
      session_id: "kept",
      worktree: &kept,
      repo: &repo,
      branch: &kept_branch,
      closed_at: Some(now - chrono::Duration::days(14)),
      keep_worktree: true,
      reopened: false,
    },
  );
  let (kept_young, kept_young_branch) = create_worktree(&roots, &repo, "kept-young");
  write_owner(
    &roots,
    Owner {
      session_id: "kept-young",
      worktree: &kept_young,
      repo: &repo,
      branch: &kept_young_branch,
      closed_at: Some(now - chrono::Duration::days(13)),
      keep_worktree: true,
      reopened: false,
    },
  );
  let (reopened, reopened_branch) = create_worktree(&roots, &repo, "reopened");
  write_owner(
    &roots,
    Owner {
      session_id: "reopened",
      worktree: &reopened,
      repo: &repo,
      branch: &reopened_branch,
      closed_at: Some(now - chrono::Duration::days(30)),
      keep_worktree: false,
      reopened: true,
    },
  );
  let (unknown, unknown_branch) = create_worktree(&roots, &repo, "unknown");
  let unknown_run = roots.sessions_root.join("missing-owner/data/runs/run-missing-owner");
  fs::create_dir_all(&unknown_run).unwrap();
  fs::write(
    unknown_run.join("metadata.json"),
    serde_json::to_vec(&json!({
      "id": "run-missing-owner",
      "session_id": "missing-owner",
      "repo_path": repo.to_string_lossy(),
      "branch_name": unknown_branch,
      "worktree_path": unknown.canonicalize().unwrap(),
    }))
    .unwrap(),
  )
  .unwrap();

  let report = run(&roots, SweepMode::List, now).await;
  assert_eq!(row_by_path(&report, &due).action, SweepAction::Delete);
  assert_eq!(row_by_path(&report, &kept).action, SweepAction::Delete);
  assert_eq!(row_by_path(&report, &reopened).reason, "task-open");
  assert_eq!(row_by_path(&report, &unknown).reason, "unknown-owner");
  assert!(report.rows.iter().all(|row| row.path != young));
  assert!(report.rows.iter().all(|row| row.path != kept_young));
}

#[tokio::test]
#[ignore = "integration"]
async fn test_shared_worktree_uses_newest_owner_close_and_any_keep_flag() {
  let root = tempdir().unwrap();
  let roots = fixture(root.path());
  let repo = create_repo(&root.path().join("repo"));
  let now = utc("2026-05-20T00:00:00Z");

  let (recent, recent_branch) = create_worktree(&roots, &repo, "recent-owner");
  write_owner(
    &roots,
    Owner {
      session_id: "old-owner",
      worktree: &recent,
      repo: &repo,
      branch: &recent_branch,
      closed_at: Some(now - chrono::Duration::days(30)),
      keep_worktree: false,
      reopened: false,
    },
  );
  write_owner(
    &roots,
    Owner {
      session_id: "recent-owner",
      worktree: &recent,
      repo: &repo,
      branch: &recent_branch,
      closed_at: Some(now - chrono::Duration::days(2)),
      keep_worktree: false,
      reopened: false,
    },
  );
  let (kept, kept_branch) = create_worktree(&roots, &repo, "shared-kept");
  write_owner(
    &roots,
    Owner {
      session_id: "shared-ordinary-owner",
      worktree: &kept,
      repo: &repo,
      branch: &kept_branch,
      closed_at: Some(now - chrono::Duration::days(15)),
      keep_worktree: false,
      reopened: false,
    },
  );
  write_owner(
    &roots,
    Owner {
      session_id: "shared-kept-owner",
      worktree: &kept,
      repo: &repo,
      branch: &kept_branch,
      closed_at: Some(now - chrono::Duration::days(15)),
      keep_worktree: true,
      reopened: false,
    },
  );

  let report = run(&roots, SweepMode::List, now).await;
  assert!(report.rows.iter().all(|row| row.path != recent));
  assert_eq!(row_by_path(&report, &kept).action, SweepAction::Delete);
}

#[tokio::test]
#[ignore = "integration"]
async fn test_apply_archives_worktree_changes_before_removing_it() {
  let root = tempdir().unwrap();
  for change in ["tracked", "untracked"] {
    let leg = root.path().join(change);
    let roots = fixture(&leg);
    let repo = create_repo(&leg.join("repo"));
    let (worktree, branch) = create_worktree(&roots, &repo, change);
    let run_dir = write_owner(
      &roots,
      Owner {
        session_id: change,
        worktree: &worktree,
        repo: &repo,
        branch: &branch,
        closed_at: Some(utc("2026-01-01T00:00:00Z")),
        keep_worktree: false,
        reopened: false,
      },
    );
    match change {
      "tracked" => fs::write(worktree.join("tracked.txt"), b"changed\n").unwrap(),
      "untracked" => fs::write(worktree.join("new.txt"), b"untracked contents\n").unwrap(),
      other => panic!("unknown change {other}"),
    }
    let report = run(&roots, SweepMode::Apply, utc("2026-01-20T00:00:00Z")).await;
    let row = row_by_path(&report, &worktree);
    let archive = run_dir.join("worktree-changes.tar");
    assert_eq!(row.action, SweepAction::ArchiveDelete);
    assert!(!worktree.exists());
    assert!(archive.is_file());
    assert_eq!(
      fs::metadata(&archive).unwrap().mode() & 0o777,
      0o600,
      "the archive holds uncommitted content, so only its owner reads it"
    );
    let files = tar_files(&archive);
    assert!(files.contains_key("tracked.patch"));
    match change {
      "tracked" => {
        assert!(files["tracked.patch"].windows(b"changed".len()).any(|bytes| bytes == b"changed"));
        assert!(!files.contains_key("untracked/new.txt"));
      }
      "untracked" => {
        assert!(files["tracked.patch"].is_empty());
        assert_eq!(files["untracked/new.txt"], b"untracked contents\n");
      }
      other => panic!("unknown change {other}"),
    }
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn test_large_untracked_and_dirty_submodule_worktrees_are_skipped() {
  let root = tempdir().unwrap();
  let roots = fixture(root.path());
  let repo = create_repo(&root.path().join("repo"));
  let submodule_source = create_repo(&root.path().join("submodule-source"));
  let submodule_text = submodule_source.to_str().unwrap();
  git(&repo, &["-c", "protocol.file.allow=always", "submodule", "add", submodule_text, "deps/lib"]);
  git(&repo, &["commit", "-m", "add submodule"]);
  let (large, large_branch) = create_worktree(&roots, &repo, "large");
  let (dirty, dirty_branch) = create_worktree(&roots, &repo, "dirty-submodule");
  git(&dirty, &["-c", "protocol.file.allow=always", "submodule", "update", "--init"]);
  write_owner(
    &roots,
    Owner {
      session_id: "large",
      worktree: &large,
      repo: &repo,
      branch: &large_branch,
      closed_at: Some(utc("2026-01-01T00:00:00Z")),
      keep_worktree: false,
      reopened: false,
    },
  );
  write_owner(
    &roots,
    Owner {
      session_id: "dirty-submodule",
      worktree: &dirty,
      repo: &repo,
      branch: &dirty_branch,
      closed_at: Some(utc("2026-01-01T00:00:00Z")),
      keep_worktree: false,
      reopened: false,
    },
  );
  fs::write(large.join("too-large.bin"), vec![b'x'; 10 * 1024 * 1024 + 1]).unwrap();
  fs::write(dirty.join("deps/lib/tracked.txt"), b"submodule edit\n").unwrap();

  let report = run(&roots, SweepMode::List, utc("2026-01-20T00:00:00Z")).await;
  assert_eq!(row_by_path(&report, &large).reason, "large-untracked");
  assert_eq!(row_by_path(&report, &dirty).reason, "dirty-submodule");
  assert!(large.is_dir());
  assert!(dirty.is_dir());
}

#[tokio::test]
#[ignore = "integration"]
async fn test_process_cwd_and_cmdline_paths_protect_a_worktree() {
  let root = tempdir().unwrap();
  for source in ["cwd", "cmdline"] {
    let leg = root.path().join(source);
    let roots = fixture(&leg);
    let repo = create_repo(&leg.join("repo"));
    let (worktree, branch) = create_worktree(&roots, &repo, source);
    write_owner(
      &roots,
      Owner {
        session_id: source,
        worktree: &worktree,
        repo: &repo,
        branch: &branch,
        closed_at: Some(utc("2026-01-01T00:00:00Z")),
        keep_worktree: false,
        reopened: false,
      },
    );
    let outside = leg.join("outside");
    fs::write(&outside, b"open file\n").unwrap();
    let (cwd, target) = match source {
      "cwd" => (worktree.as_path(), outside.clone()),
      "cmdline" => (leg.as_path(), worktree.join("tracked.txt")),
      other => panic!("unknown source {other}"),
    };
    let mut cmdline = b"python\0".to_vec();
    cmdline.extend_from_slice(target.to_str().unwrap().as_bytes());
    cmdline.push(0);
    let exe = std::env::current_exe().unwrap();
    fake_process(
      &roots.proc_root,
      FakeProcess {
        pid: "12345",
        cwd,
        cmdline: &cmdline,
        exe: &exe,
        fd_target: &outside,
        root: Path::new("/"),
        maps: "",
      },
    );

    let report = run(&roots, SweepMode::List, utc("2026-01-20T00:00:00Z")).await;
    let row = row_by_path(&report, &worktree);
    assert_eq!(row.reason, "in-use");
    assert_eq!(row.action, SweepAction::Skip);
    assert!(worktree.is_dir());
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn test_process_root_exe_fd_and_maps_paths_protect_a_worktree() {
  let root = tempdir().unwrap();
  for source in ["root", "exe", "fd", "maps"] {
    let leg = root.path().join(source);
    let roots = fixture(&leg);
    let repo = create_repo(&leg.join("repo"));
    let (worktree, branch) = create_worktree(&roots, &repo, source);
    write_owner(
      &roots,
      Owner {
        session_id: source,
        worktree: &worktree,
        repo: &repo,
        branch: &branch,
        closed_at: Some(utc("2026-01-01T00:00:00Z")),
        keep_worktree: false,
        reopened: false,
      },
    );
    let outside = leg.join("outside");
    fs::write(&outside, b"open file\n").unwrap();
    let target = worktree.join("tracked.txt");
    let (exe, fd, process_root, maps) = match source {
      "exe" => (target.as_path(), outside.as_path(), Path::new("/"), String::new()),
      "fd" => (Path::new("/bin/sh"), target.as_path(), Path::new("/"), String::new()),
      "root" => (Path::new("/bin/sh"), outside.as_path(), worktree.as_path(), String::new()),
      "maps" => (
        Path::new("/bin/sh"),
        outside.as_path(),
        Path::new("/"),
        format!("1000-2000 r-xp 00000000 08:01 123 {}\n", target.display()),
      ),
      other => panic!("unknown source {other}"),
    };
    fake_process(
      &roots.proc_root,
      FakeProcess {
        pid: "12346",
        cwd: &leg,
        cmdline: b"python\0",
        exe,
        fd_target: fd,
        root: process_root,
        maps: &maps,
      },
    );

    let report = run(&roots, SweepMode::List, utc("2026-01-20T00:00:00Z")).await;
    let row = row_by_path(&report, &worktree);
    assert_eq!(row.reason, "in-use");
    assert_eq!(row.action, SweepAction::Skip);
    assert!(worktree.is_dir());
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn test_a_deleted_marker_on_a_process_target_still_protects_a_worktree() {
  let root = tempdir().unwrap();
  let roots = fixture(root.path());
  let repo = create_repo(&root.path().join("repo"));
  let (worktree, branch) = create_worktree(&roots, &repo, "deleted");
  write_owner(
    &roots,
    Owner {
      session_id: "deleted",
      worktree: &worktree,
      repo: &repo,
      branch: &branch,
      closed_at: Some(utc("2026-01-01T00:00:00Z")),
      keep_worktree: false,
      reopened: false,
    },
  );
  let marked = PathBuf::from(format!("{} (deleted)", worktree.join("tracked.txt").display()));
  fake_process(
    &roots.proc_root,
    FakeProcess {
      pid: "12347",
      cwd: root.path(),
      cmdline: b"python\0",
      exe: Path::new("/bin/sh"),
      fd_target: &marked,
      root: Path::new("/"),
      maps: "",
    },
  );

  let report = run(&roots, SweepMode::List, utc("2026-01-20T00:00:00Z")).await;
  let row = row_by_path(&report, &worktree);
  assert_eq!(row.reason, "in-use");
  assert_eq!(row.action, SweepAction::Skip);
  assert!(worktree.is_dir());
}

#[tokio::test]
#[ignore = "integration"]
async fn test_cli_without_yes_is_read_only_and_reports_a_total() {
  let root = tempdir().unwrap();
  let roots = fixture(root.path());
  let repo = create_repo(&root.path().join("repo"));
  let (worktree, branch) = create_worktree(&roots, &repo, "dry-run");
  let run_dir = write_owner(
    &roots,
    Owner {
      session_id: "dry-run",
      worktree: &worktree,
      repo: &repo,
      branch: &branch,
      closed_at: Some(utc("2026-01-01T00:00:00Z")),
      keep_worktree: false,
      reopened: false,
    },
  );
  fs::write(worktree.join("tracked.txt"), b"dry-run edit\n").unwrap();
  let before = snapshot_tree(root.path());

  let report = run(&roots, SweepMode::List, utc("2026-01-20T00:00:00Z")).await;
  let row = row_by_path(&report, &worktree);
  let fields = row.to_tsv().split('\t').map(str::to_string).collect::<Vec<_>>();
  assert_eq!(fields.len(), 5);
  assert_eq!(&fields[0], "task_worktrees");
  assert_eq!(&fields[1], worktree.to_str().unwrap());
  assert_eq!(&fields[3..], ["archive+delete", "uncommitted-changes"]);
  assert_eq!(report.total_line(), format!("total\t1\t{}\t0\t0", row.freed_bytes));
  assert!(worktree.is_dir());
  assert!(!run_dir.join("worktree-changes.tar").exists());
  assert_eq!(snapshot_tree(root.path()), before);
}

#[test]
fn test_bare_chat_events_archive_name_does_not_change_close_time() {
  let root = tempdir().unwrap();
  let session = root.path().join("sessions").join("sess");
  let archives = session.join("data").join("archives");
  fs::create_dir_all(&archives).unwrap();
  fs::write(
    archives.join("chat_events.2026-W05.jsonl"),
    "{\"type\": \"task_closed\", \"timestamp\": \"2026-02-02T00:00:00Z\"}\n",
  )
  .unwrap();
  fs::write(
    archives.join("chat_events.jsonl"),
    "{\"type\": \"task_closed\", \"timestamp\": \"2026-02-09T00:00:00Z\"}\n",
  )
  .unwrap();
  assert_eq!(
    crate::standing::latest_closed_at(&session).unwrap(),
    Some(utc("2026-02-02T00:00:00Z"))
  );
}

/// The live log of a session holding `contents`, in a fresh sessions root.
fn session_with_chat_events(contents: &str) -> (TempDir, PathBuf) {
  let root = tempdir().unwrap();
  let session = root.path().join("sessions").join("sess");
  let data = session.join("data");
  fs::create_dir_all(&data).unwrap();
  fs::write(data.join("chat_events.jsonl"), contents).unwrap();
  (root, session)
}

/// The error text that the live log's torn line carried.
const TORN_ERROR: &str = "invalid chat event: expected `,` or `}` at line 1 column 64";

/// A line that is valid UTF-8 but not one JSON value: a truncated error object, then a complete copy of it.
fn torn_line() -> String {
  format!(r#"{{"error":"{TORN_ERROR}"{{"error": "{TORN_ERROR}"}}"#)
}

#[test]
fn test_a_torn_chat_line_is_skipped_and_the_close_after_it_still_counts() {
  let (_root, session) = session_with_chat_events(&format!(
    "{}\n{{\"type\": \"task_closed\", \"timestamp\": \"2026-02-09T00:00:00Z\"}}\n",
    torn_line()
  ));
  assert_eq!(
    crate::standing::latest_closed_at(&session).unwrap(),
    Some(utc("2026-02-09T00:00:00Z"))
  );
}

#[test]
fn test_a_session_whose_only_close_line_is_torn_is_not_closed() {
  let (_root, session) = session_with_chat_events(&format!("{}\n", torn_line()));
  assert_eq!(crate::standing::latest_closed_at(&session).unwrap(), None);
}

#[test]
fn test_a_chat_line_that_is_json_but_not_an_object_still_fails_the_close_scan() {
  let (_root, session) = session_with_chat_events(
    "[1, 2]\n{\"type\": \"task_closed\", \"timestamp\": \"2026-02-09T00:00:00Z\"}\n",
  );
  let error = crate::standing::latest_closed_at(&session).unwrap_err();
  assert!(format!("{error:#}").contains("is not an object"), "{error:#}");
}

/// A worktree named `name` on its own branch, owned by a session closed on 2026-01-01.
fn closed_worktree(roots: &SweepRoots, repo: &Path, name: &str) -> PathBuf {
  let (worktree, branch) = create_worktree(roots, repo, name);
  write_owner(
    roots,
    Owner {
      session_id: name,
      worktree: &worktree,
      repo,
      branch: &branch,
      closed_at: Some(utc("2026-01-01T00:00:00Z")),
      keep_worktree: false,
      reopened: false,
    },
  );
  worktree
}

fn row_reason(report: &SweepReport, path: &Path) -> (SweepAction, String) {
  let row = row_by_path(report, path);
  (row.action, row.reason.clone())
}

#[test]
fn test_a_session_that_vanishes_after_the_listing_fails_the_run_group_load() {
  let root = tempdir().unwrap();
  let roots = fixture(root.path());
  let worktree = root.path().join("worktree");
  fs::create_dir_all(&worktree).unwrap();
  write_owner(
    &roots,
    Owner {
      session_id: "closed-first",
      worktree: &worktree,
      repo: root.path(),
      branch: "branch",
      closed_at: Some(utc("2026-01-01T00:00:00Z")),
      keep_worktree: false,
      reopened: false,
    },
  );
  write_owner(
    &roots,
    Owner {
      session_id: "closed-last",
      worktree: &worktree,
      repo: root.path(),
      branch: "branch",
      closed_at: Some(utc("2026-01-10T00:00:00Z")),
      keep_worktree: false,
      reopened: false,
    },
  );
  // The session the listing names last vanishes before the load looks at it. Dropping it would leave `closed-first`
  // as the worktree's only owner, so the worktree's latest close would move to an older time. The load must fail.
  let vanished = roots.sessions_root.join("closed-last");
  crate::standing::VANISH_WHEN_LISTED.with(|armed| *armed.borrow_mut() = Some(vanished));
  let error = match super::load_run_groups(&roots.sessions_root) {
    Ok(_) => panic!("the load must fail"),
    Err(error) => error,
  };
  assert!(format!("{error:#}").contains("vanished after the sweep listed it"), "{error:#}");
}

#[tokio::test]
#[ignore = "integration"]
async fn test_ignored_entries_outside_the_rebuildable_whitelist_keep_a_worktree() {
  let root = tempdir().unwrap();
  let roots = fixture(root.path());
  let repo = create_repo(&root.path().join("repo"));
  fs::write(repo.join(".gitignore"), "*.bin\n__pycache__/\n.venv\n.torch-runtime.lock\n").unwrap();
  git(&repo, &["add", ".gitignore"]);
  git(&repo, &["commit", "-m", "ignore rules"]);
  // The main checkout's env, which a worktree's `.venv` symlink may point at.
  fs::create_dir_all(repo.join(".venv/bin")).unwrap();

  let cache_only = closed_worktree(&roots, &repo, "cache-only");
  fs::create_dir_all(cache_only.join("pkg/__pycache__")).unwrap();
  fs::write(cache_only.join("pkg/__pycache__/module.pyc"), b"bytecode").unwrap();
  fs::write(cache_only.join(".torch-runtime.lock"), b"").unwrap();

  let linked_env = closed_worktree(&roots, &repo, "linked-env");
  std::os::unix::fs::symlink(repo.join(".venv"), linked_env.join(".venv")).unwrap();

  let binary = closed_worktree(&roots, &repo, "binary");
  fs::write(binary.join("weights.bin"), b"checkpoint").unwrap();

  let real_env = closed_worktree(&roots, &repo, "real-env");
  fs::create_dir_all(real_env.join(".venv/bin")).unwrap();
  fs::write(real_env.join(".venv/bin/python"), b"interpreter").unwrap();

  let file_env = closed_worktree(&roots, &repo, "file-env");
  fs::write(file_env.join(".venv"), b"not an env").unwrap();

  let outside_env = closed_worktree(&roots, &repo, "outside-env");
  let elsewhere = root.path().join("elsewhere/venv");
  fs::create_dir_all(&elsewhere).unwrap();
  std::os::unix::fs::symlink(&elsewhere, outside_env.join(".venv")).unwrap();

  let report = run(&roots, SweepMode::List, utc("2026-01-20T00:00:00Z")).await;
  assert_eq!(row_reason(&report, &cache_only), (SweepAction::Delete, "closed-task".to_string()));
  assert_eq!(row_reason(&report, &linked_env), (SweepAction::Delete, "closed-task".to_string()));
  assert_eq!(row_reason(&report, &real_env), (SweepAction::Delete, "closed-task".to_string()));
  assert_eq!(
    row_reason(&report, &binary),
    (SweepAction::Skip, "non-rebuildable-ignored".to_string())
  );
  assert_eq!(
    row_reason(&report, &file_env),
    (SweepAction::Skip, "non-rebuildable-ignored".to_string())
  );
  assert_eq!(
    row_reason(&report, &outside_env),
    (SweepAction::Skip, "non-rebuildable-ignored".to_string())
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn test_apply_removes_a_closed_worktree_with_a_real_venv_and_keeps_the_main_venv() {
  let root = tempdir().unwrap();
  let roots = fixture(root.path());
  let repo = create_repo(&root.path().join("repo"));
  fs::write(repo.join(".gitignore"), ".venv\n").unwrap();
  git(&repo, &["add", ".gitignore"]);
  git(&repo, &["commit", "-m", "ignore rules"]);
  fs::create_dir_all(repo.join(".venv/bin")).unwrap();
  fs::write(repo.join(".venv/bin/python"), b"main interpreter").unwrap();

  let real_env = closed_worktree(&roots, &repo, "real-env");
  fs::create_dir_all(real_env.join(".venv/bin")).unwrap();
  fs::write(real_env.join(".venv/bin/python"), b"interpreter").unwrap();

  let report = run(&roots, SweepMode::Apply, utc("2026-01-20T00:00:00Z")).await;
  assert_eq!(row_reason(&report, &real_env), (SweepAction::Delete, "closed-task".to_string()));
  assert!(!real_env.exists(), "the closed worktree and its real .venv tree are removed");
  assert_eq!(fs::read(repo.join(".venv/bin/python")).unwrap(), b"main interpreter");
}

#[tokio::test]
#[ignore = "integration"]
async fn test_head_reachable_only_from_no_other_ref_keeps_a_worktree_and_unborn_repo_is_skipped() {
  let root = tempdir().unwrap();
  let roots = fixture(root.path());
  let repo = create_repo(&root.path().join("repo"));
  let detached = closed_worktree(&roots, &repo, "detached");
  git(&detached, &["checkout", "--detach"]);
  fs::write(detached.join("tracked.txt"), b"detached commit\n").unwrap();
  git(&detached, &["commit", "-am", "commit no ref holds"]);

  let unborn = roots.worktree_root.join("unborn");
  fs::create_dir_all(&unborn).unwrap();
  git(&unborn, &["init", "-b", "main"]);
  write_owner(
    &roots,
    Owner {
      session_id: "unborn",
      worktree: &unborn,
      repo: &unborn,
      branch: "charliebot/unborn",
      closed_at: Some(utc("2026-01-01T00:00:00Z")),
      keep_worktree: false,
      reopened: false,
    },
  );

  let report = run(&roots, SweepMode::List, utc("2026-01-20T00:00:00Z")).await;
  assert_eq!(row_reason(&report, &detached), (SweepAction::Skip, "unreachable-head".to_string()));
  assert_eq!(row_reason(&report, &unborn), (SweepAction::Skip, "unborn-head".to_string()));
}

#[tokio::test]
#[ignore = "integration"]
async fn test_reference_command_keeps_the_named_worktree_and_not_one_whose_name_it_extends() {
  let root = tempdir().unwrap();
  let mut roots = fixture(root.path());
  let repo = create_repo(&root.path().join("repo"));
  let one = closed_worktree(&roots, &repo, "wt-1");
  let ten = closed_worktree(&roots, &repo, "wt-10");
  let records = root.path().join("records.json");
  fs::write(
    &records,
    json!([{"submit_cwd": ten.to_str().unwrap(), "state": "RUNNING"}]).to_string(),
  )
  .unwrap();
  roots.disk_sweep.reference_command = Some(format!("cat {}", records.display()));

  let report = run(&roots, SweepMode::List, utc("2026-01-20T00:00:00Z")).await;
  assert_eq!(row_reason(&report, &ten), (SweepAction::Skip, "external-reference".to_string()));
  assert_eq!(row_reason(&report, &one), (SweepAction::Delete, "closed-task".to_string()));
}

#[tokio::test]
#[ignore = "integration"]
async fn test_failing_or_non_array_reference_command_fails_the_sweep_and_removes_nothing() {
  let root = tempdir().unwrap();
  let mut roots = fixture(root.path());
  let repo = create_repo(&root.path().join("repo"));
  let worktree = closed_worktree(&roots, &repo, "guarded");
  let now = utc("2026-01-20T00:00:00Z");

  for command in ["exit 1", "echo '{}'"] {
    roots.disk_sweep.reference_command = Some(command.to_string());
    let result =
      run_sweep(roots.clone(), SweepMode::Apply, now, never_expires(), remove_worktree, None).await;
    assert!(result.is_err(), "reference command {command:?} must fail the sweep");
    assert!(worktree.is_dir(), "reference command {command:?} must not remove anything");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn test_a_worktree_whose_owner_record_names_a_missing_repo_is_removed() {
  let root = tempdir().unwrap();
  let roots = fixture(root.path());
  let repo = create_repo(&root.path().join("repo"));
  let (worktree, branch) = create_worktree(&roots, &repo, "missing-repo");
  let recorded = worktree.canonicalize().unwrap();
  let gone = root.path().join("gone");
  write_owner(
    &roots,
    Owner {
      session_id: "missing-repo",
      worktree: &worktree,
      repo: &gone,
      branch: &branch,
      closed_at: Some(utc("2026-01-01T00:00:00Z")),
      keep_worktree: false,
      reopened: false,
    },
  );

  let report = run(&roots, SweepMode::Apply, utc("2026-01-20T00:00:00Z")).await;
  assert!(report.failures().is_empty(), "{:?}", report.failures());
  assert_eq!(row_reason(&report, &recorded), (SweepAction::Delete, "closed-task".to_string()));
  assert!(!worktree.exists());
  let listed = String::from_utf8(git(&repo, &["worktree", "list", "--porcelain"])).unwrap();
  assert!(!listed.contains("missing-repo"), "{listed}");
}

#[tokio::test]
#[ignore = "integration"]
async fn test_the_archive_holds_a_valid_links_target_and_a_dangling_link_as_a_link() {
  let root = tempdir().unwrap();
  let roots = fixture(root.path());
  let repo = create_repo(&root.path().join("repo"));
  let (worktree, branch) = create_worktree(&roots, &repo, "links");
  let run_dir = write_owner(
    &roots,
    Owner {
      session_id: "links",
      worktree: &worktree,
      repo: &repo,
      branch: &branch,
      closed_at: Some(utc("2026-01-01T00:00:00Z")),
      keep_worktree: false,
      reopened: false,
    },
  );
  fs::write(worktree.join("target.txt"), b"link target\n").unwrap();
  std::os::unix::fs::symlink("target.txt", worktree.join("valid-link")).unwrap();
  let missing = root.path().join("missing");
  std::os::unix::fs::symlink(&missing, worktree.join("dangling-link")).unwrap();

  let report = run(&roots, SweepMode::Apply, utc("2026-01-20T00:00:00Z")).await;
  assert!(report.failures().is_empty(), "{:?}", report.failures());
  assert!(!worktree.exists());
  let mut entries = BTreeMap::new();
  for entry in
    Archive::new(File::open(run_dir.join("worktree-changes.tar")).unwrap()).entries().unwrap()
  {
    let mut entry = entry.unwrap();
    let name = entry.path().unwrap().to_string_lossy().into_owned();
    let link = entry.link_name().unwrap().map(|target| target.to_string_lossy().into_owned());
    let mut bytes = Vec::new();
    Read::read_to_end(&mut entry, &mut bytes).unwrap();
    entries.insert(name, (entry.header().entry_type(), link, bytes));
  }
  assert_eq!(entries["untracked/target.txt"].2, b"link target\n");
  assert_eq!(entries["untracked/valid-link"].0, EntryType::Regular);
  assert_eq!(entries["untracked/valid-link"].2, b"link target\n");
  assert_eq!(entries["untracked/dangling-link"].0, EntryType::Symlink);
  assert_eq!(entries["untracked/dangling-link"].1.as_deref(), Some(missing.to_str().unwrap()));
}

/// A delete that the filesystem refuses fails the run: the failure line names the path, the summary follows it with
/// each class's line, and the other class's candidate is still removed.
#[tokio::test]
async fn test_a_failed_standing_delete_reports_the_failure_line_and_the_full_summary() {
  let root = tempdir().unwrap();
  let mut roots = fixture(root.path());
  let tmp_root = root.path().join("tmp-root");
  let scripts = root.path().join("scripts");
  fs::create_dir_all(&tmp_root).unwrap();
  fs::create_dir_all(&scripts).unwrap();
  let good = make_tree(&tmp_root.join("good"));
  let bad = make_tree(&scripts.join("bad"));
  let now = utc("2026-05-20T00:00:00Z");
  let old_time = SystemTime::UNIX_EPOCH
    + Duration::from_secs((now - chrono::Duration::days(15)).timestamp() as u64);
  set_tree_mtime(&good, old_time);
  set_tree_mtime(&bad, old_time);
  roots.disk_sweep = serde_json::from_value(json!({
    "classes": {
      "tmp": {"roots": [tmp_root.to_str().unwrap()], "unchanged_hours": 24},
      "scripts_dirs": {"roots": [scripts.to_str().unwrap()], "unchanged_hours": 72},
    },
    "protected": [],
    "run_deadline_seconds": 300,
  }))
  .unwrap();
  // A read-only root keeps its child's entry from being unlinked, so the removal of `bad` fails after its contents go.
  let _restore = RestorePermissions(scripts.clone());
  fs::set_permissions(&scripts, Permissions::from_mode(0o555)).unwrap();

  let report =
    run_sweep(roots.clone(), SweepMode::Apply, now, never_expires(), remove_worktree, None)
      .await
      .unwrap();
  let error = crate::entry::handler_result(&report).expect_err("a failed delete fails the handler");
  let message = error.to_string();
  let (first, rest) = message.split_once('\n').expect("the summary follows the failure line");
  assert!(first.starts_with("disk_sweep failed: "), "{first}");
  assert!(first.contains(&bad.display().to_string()), "{first}");
  assert_eq!(rest, report.apply_summary());
  let class_line =
    |name: &str| rest.lines().find(|line| line.starts_with(&format!("class\t{name}\t"))).unwrap();
  assert!(class_line("tmp").contains("deleted=1"), "{rest}");
  assert!(class_line("scripts_dirs").contains("deleted=0\tfreed=0\tkept=0\tfailed=1"), "{rest}");
  assert!(rest.contains("total\t1\t"), "{rest}");
  assert!(!good.exists());
  assert!(bad.is_dir());
}

/// The handler's error stays short however many deletes fail.
#[tokio::test]
async fn test_many_failed_deletes_name_five_paths_and_their_total() {
  let root = tempdir().unwrap();
  let mut roots = fixture(root.path());
  let scripts = root.path().join("scripts");
  fs::create_dir_all(&scripts).unwrap();
  let now = utc("2026-05-20T00:00:00Z");
  let old_time = SystemTime::UNIX_EPOCH
    + Duration::from_secs((now - chrono::Duration::days(15)).timestamp() as u64);
  let failed_deletes = 100;
  for index in 0..failed_deletes {
    // An empty directory is the cheapest candidate, which keeps them inside the unit test time limit.
    let bad = scripts.join(format!("bad-{index:04}"));
    fs::create_dir(&bad).unwrap();
    set_tree_mtime(&bad, old_time);
  }
  roots.disk_sweep = serde_json::from_value(json!({
    "classes": {"scripts_dirs": {"roots": [scripts.to_str().unwrap()], "unchanged_hours": 72}},
    "protected": [],
    "run_deadline_seconds": 300,
  }))
  .unwrap();
  let _restore = RestorePermissions(scripts.clone());
  fs::set_permissions(&scripts, Permissions::from_mode(0o555)).unwrap();

  let report =
    run_sweep(roots, SweepMode::Apply, now, never_expires(), remove_worktree, None).await.unwrap();
  let message = crate::entry::handler_result(&report).unwrap_err().to_string();

  let (first, rest) = message.split_once('\n').expect("the summary follows the failure line");
  assert_eq!(first.matches(&format!("{}/bad-", scripts.display())).count(), 5 * 2, "{first}");
  assert!(first.ends_with(&format!("; total failures: {failed_deletes}")), "{first}");
  assert_eq!(rest, report.apply_summary());
}

/// An apply run records one line per path it considered, the class and the bytes its removal freed, and its summary
/// names each class that ran and the record file.
#[tokio::test]
async fn test_an_apply_run_records_each_path_it_considered_and_names_its_classes() {
  let root = tempdir().unwrap();
  let mut roots = fixture(root.path());
  let tmp_root = root.path().join("tmp-root");
  let old = make_tree(&tmp_root.join("old-dir"));
  let fresh = make_tree(&tmp_root.join("fresh-dir"));
  let now = utc("2026-05-20T00:00:00Z");
  let old_time = SystemTime::UNIX_EPOCH
    + Duration::from_secs((now - chrono::Duration::days(15)).timestamp() as u64);
  let fresh_time = SystemTime::UNIX_EPOCH
    + Duration::from_secs((now - chrono::Duration::days(1)).timestamp() as u64);
  set_tree_mtime(&old, old_time);
  set_tree_mtime(&fresh, fresh_time);
  roots.disk_sweep = serde_json::from_value(json!({
    "classes": {"tmp": {"roots": [tmp_root.to_str().unwrap()], "unchanged_hours": 24}},
    "protected": [],
    "run_deadline_seconds": 300,
  }))
  .unwrap();

  let report =
    run_sweep(roots.clone(), SweepMode::Apply, now, never_expires(), remove_worktree, None)
      .await
      .unwrap();

  let file = report.records_file.clone().expect("the run wrote its record file");
  assert_eq!(file, roots.records_dir.join("20260520T000000Z.tsv"));
  let freed = report.outcomes[0].freed;
  assert_eq!(
    fs::read_to_string(&file).unwrap(),
    format!("tmp\t{freed}\t{}\tdeleted\n", old.display())
  );
  let summary = report.apply_summary();
  assert!(summary.contains("class\ttmp\tunchanged-24h\tcandidates=1\t"), "{summary}");
  assert!(summary.contains(&format!("records\t{}", file.display())), "{summary}");
  assert!(summary.contains("\nfree\t"), "{summary}");
  assert!(!old.exists() && fresh.is_dir());
  assert!(crate::entry::handler_result(&report).is_ok(), "a clean run succeeds");
}

/// Sets the sweep's config to the `tmp` class over `tmp_root`, and makes one tree there old enough for the class to
/// select. Returns that tree's path.
fn old_tmp_candidate(roots: &mut SweepRoots, tmp_root: &Path, now: DateTime<Utc>) -> PathBuf {
  let old = make_tree(&tmp_root.join("old-dir"));
  let old_time = SystemTime::UNIX_EPOCH
    + Duration::from_secs((now - chrono::Duration::days(15)).timestamp() as u64);
  set_tree_mtime(&old, old_time);
  roots.disk_sweep = serde_json::from_value(json!({
    "classes": {"tmp": {"roots": [tmp_root.to_str().unwrap()], "unchanged_hours": 24}},
    "protected": [],
    "run_deadline_seconds": 300,
  }))
  .unwrap();
  old
}

/// A list run reads the process table through the delete stage's function, so a read error that stops the delete stage
/// stops the list too. An fd entry that is a file lists with `ENOTDIR`, which no permission denial explains.
#[tokio::test]
async fn test_a_list_run_stops_on_a_process_read_error_that_stops_the_delete_stage() {
  let root = tempdir().unwrap();
  let mut roots = fixture(root.path());
  let now = utc("2026-05-20T00:00:00Z");
  let old = old_tmp_candidate(&mut roots, &root.path().join("tmp-root"), now);
  let process = roots.proc_root.join("4242");
  fs::create_dir_all(&process).unwrap();
  fs::write(process.join("fd"), b"not a directory").unwrap();

  let report = run(&roots, SweepMode::List, now).await;

  assert!(
    report.stopped.as_deref().is_some_and(|reason| reason.contains("4242")),
    "{:?}",
    report.stopped
  );
  assert!(old.is_dir());
}

/// Makes `proc_root/4242` a same-uid process, named `ssh-agent`, whose fd table and maps the kernel withholds. Its fd 3
/// and its command line name `held`. The returned guard restores the fd directory's mode when the test ends.
fn withheld_holder(proc_root: &Path, held: &Path) -> RestorePermissions {
  let process = proc_root.join("4242");
  fs::create_dir_all(process.join("fd")).unwrap();
  std::os::unix::fs::symlink(held, process.join("fd/3")).unwrap();
  // The fd directory lists, but its entries need the search permission that the kernel's access check denies.
  fs::set_permissions(process.join("fd"), Permissions::from_mode(0o400)).unwrap();
  fs::write(process.join("maps"), b"").unwrap();
  fs::set_permissions(process.join("maps"), Permissions::from_mode(0o000)).unwrap();
  fs::write(process.join("cmdline"), format!("ssh-agent\0{}\0", held.display())).unwrap();
  fs::write(process.join("comm"), "ssh-agent\n").unwrap();
  RestorePermissions(process.join("fd"))
}

/// A list run shows a candidate that a same-uid process holds as an `in-use` row, not as a candidate. The kernel's
/// access check denies the process's fd table and maps, so the process is named as unreadable, and the run completes.
#[tokio::test]
async fn test_a_list_run_shows_a_held_candidate_as_in_use_and_names_a_withheld_process() {
  assert_ne!(crate::standing::current_uid(), 0, "a denied fd table needs a non-root test user");
  let root = tempdir().unwrap();
  let mut roots = fixture(root.path());
  let now = utc("2026-05-20T00:00:00Z");
  let old = old_tmp_candidate(&mut roots, &root.path().join("tmp-root"), now);
  let _restore = withheld_holder(&roots.proc_root, &old);

  let report = run(&roots, SweepMode::List, now).await;

  assert_eq!(report.stopped, None);
  assert_eq!(report.unreadable.keys().copied().collect::<Vec<u32>>(), vec![4242]);
  assert_eq!(report.withheld_lines(), vec!["withheld\t4242\tssh-agent\tEACCES".to_string()]);
  let selection = &report.standing[0];
  assert!(selection.candidates.is_empty());
  assert_eq!(
    selection.in_use.iter().map(|candidate| &candidate.path).collect::<Vec<_>>(),
    vec![&old]
  );
  let bytes = selection.in_use[0].bytes;
  let lines = report.list_lines();
  assert!(
    lines.contains(&format!("tmp\t{}\t{bytes}\tin-use\tunchanged-24h\n", old.display())),
    "{lines}"
  );
  assert!(lines.contains("class\ttmp\t0\t0\tunchanged-24h\n"), "{lines}");
  assert!(old.is_dir());
}

/// The scheduled run's result names each withheld process by its pid, command name and errno, and counts it in the total
/// line. The candidate the withheld process holds stays, as in use.
#[tokio::test]
async fn test_a_run_report_names_each_withheld_process_by_pid_command_and_errno() {
  assert_ne!(crate::standing::current_uid(), 0, "a denied fd table needs a non-root test user");
  let root = tempdir().unwrap();
  let mut roots = fixture(root.path());
  let now = utc("2026-05-20T00:00:00Z");
  let old = old_tmp_candidate(&mut roots, &root.path().join("tmp-root"), now);
  let _restore = withheld_holder(&roots.proc_root, &old);

  let report = run(&roots, SweepMode::Apply, now).await;

  assert_eq!(report.stopped, None);
  let result =
    crate::entry::handler_result(&report).expect("a withheld process does not fail the run");
  assert!(result.contains("\nwithheld\t4242\tssh-agent\tEACCES\n"), "{result}");
  assert_eq!(result.lines().last(), Some("total\t0\t0\t1\t1"), "{result}");
  assert!(old.is_dir());
}

/// The run deadline counts from the handler's start, scan included: when it passes during the scan, the run removes
/// nothing, records no file, and fails with the stop line.
#[tokio::test]
async fn test_a_deadline_passing_during_the_scan_removes_nothing_and_fails_the_handler() {
  let root = tempdir().unwrap();
  let mut roots = fixture(root.path());
  let tmp_root = root.path().join("tmp-root");
  let old = make_tree(&tmp_root.join("old-dir"));
  let now = utc("2026-05-20T00:00:00Z");
  let old_time = SystemTime::UNIX_EPOCH
    + Duration::from_secs((now - chrono::Duration::days(15)).timestamp() as u64);
  set_tree_mtime(&old, old_time);
  roots.disk_sweep = serde_json::from_value(json!({
    "classes": {"tmp": {"roots": [tmp_root.to_str().unwrap()], "unchanged_hours": 24}},
    "protected": [],
    "run_deadline_seconds": 1,
  }))
  .unwrap();
  // The clock reads 1 s after the start at the scan's first check, which is the limit.
  let deadline = Deadline::start(StepClock::new(Duration::from_secs(1)), Some(1));

  let report =
    run_sweep(roots.clone(), SweepMode::Apply, now, deadline, remove_worktree, None).await.unwrap();

  assert_eq!(report.stopped.as_deref(), Some("run deadline of 1 s exceeded"));
  assert_eq!(report.records_file, None);
  assert!(old.is_dir(), "a stopped run removes nothing");
  let error = crate::entry::handler_result(&report).expect_err("a stopped run fails the handler");
  assert!(
    error.to_string().starts_with("disk_sweep stopped: run deadline of 1 s exceeded\n"),
    "{error:#}"
  );
}

/// A clock that stands still until the test moves it.
struct HandClock {
  start: Instant,
  seconds: AtomicU64,
}

impl Clock for HandClock {
  fn now(&self) -> Instant {
    self.start + Duration::from_secs(self.seconds.load(Ordering::SeqCst))
  }
}

/// A sweep that waits for the sign, here longer than its whole budget, still has the budget when it gets it.
#[tokio::test]
async fn test_a_wait_for_the_sign_uses_none_of_the_run_deadline() {
  let root = tempdir().unwrap();
  let mut roots = fixture(root.path());
  let tmp_root = root.path().join("tmp-root");
  fs::create_dir_all(&tmp_root).unwrap();
  roots.disk_sweep = serde_json::from_value(json!({
    "classes": {"tmp": {"roots": [tmp_root.to_str().unwrap()], "unchanged_hours": 24}},
    "protected": [],
    "run_deadline_seconds": 60,
  }))
  .unwrap();
  let clock = Arc::new(HandClock { start: Instant::now(), seconds: AtomicU64::new(0) });
  let deadline = Deadline::start(clock.clone(), Some(60));
  let held = charliebot_core::switch_sign::hold(&roots.charliebot_home).unwrap();

  let now = utc("2026-05-20T00:00:00Z");
  let sweep =
    tokio::spawn(run_sweep(roots.clone(), SweepMode::Apply, now, deadline, remove_worktree, None));
  clock.seconds.store(3600, Ordering::SeqCst);
  drop(held);

  assert_eq!(sweep.await.unwrap().unwrap().stopped, None);
}

/// A host whose `disk_sweep:` section names no class runs nothing: the apply run removes nothing, writes no record,
/// and succeeds. A closed linked worktree stays, because the `task_worktrees` class is not configured.
#[tokio::test]
#[ignore = "integration"]
async fn test_a_config_with_no_class_runs_nothing_and_leaves_closed_worktrees_alone() {
  let root = tempdir().unwrap();
  let mut roots = fixture(root.path());
  let repo = create_repo(&root.path().join("repo"));
  let worktree = closed_worktree(&roots, &repo, "closed");
  roots.disk_sweep = DiskSweepConfig::default();

  let report = run_sweep(
    roots.clone(),
    SweepMode::Apply,
    utc("2026-05-20T00:00:00Z"),
    never_expires(),
    remove_worktree,
    None,
  )
  .await
  .unwrap();

  assert!(report.standing.is_empty() && report.outcomes.is_empty());
  assert!(report.rows.is_empty(), "the run reads no worktree rows");
  assert_eq!(report.records_file, None);
  assert!(worktree.is_dir());
  assert!(crate::entry::handler_result(&report).is_ok(), "an empty run succeeds");
}

/// The sign the release switch reads: an apply run leaves the home's `run/disk-sweep.lock`, and a list run creates
/// none. The file stays after the run; only its held lock is the sign.
#[tokio::test]
async fn test_only_an_apply_run_touches_the_sweep_sign() {
  let root = tempdir().unwrap();
  let roots = fixture(root.path());
  let sign = charliebot_core::switch_sign::lock_path(&roots.charliebot_home);

  run(&roots, SweepMode::List, utc("2026-05-20T00:00:00Z")).await;
  assert!(!sign.exists(), "a list run takes no sign");

  run(&roots, SweepMode::Apply, utc("2026-05-20T00:00:00Z")).await;
  assert!(sign.is_file(), "an apply run leaves the sign file");
}
