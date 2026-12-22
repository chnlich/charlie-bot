//! The `gc-trash` command: inspect and (only with `--yes`) purge
//! the worktree quarantine trash.
//!
//! The startup sweep moves stale failed worktrees into `<paths.worktree_dir>/.trash/`; nothing
//! hard-deletes them automatically. This command lists what is there — path, age, size — and, only
//! with `--yes`, removes every entry. A failed deletion prints to stderr and exits 1 after the
//! remaining entries; root-owned entries are reported for a manual `sudo rm`, never escalated.

use std::ffi::OsString;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::git::TRASH_DIR_NAME;
use charliebot_core::human_size::format_size;
use charliebot_core::os_error;
use charliebot_core::paths;
use charliebot_core::text_repr::{format_f, str_repr};
use clap::Parser;

#[derive(Parser)]
#[command(name = "gc-trash", about = "List or purge the CharlieBot worktree quarantine trash")]
struct GcTrashCli {
  /// Actually hard-delete every entry. Without it, this is a dry-run that deletes nothing.
  #[arg(long)]
  yes: bool,
}

/// One top-level entry sitting in the quarantine trash.
struct TrashEntry {
  path: PathBuf,
  age_days: f64,
  size_bytes: u64,
}

/// Parse the arguments and run one sweep. Parser errors print and exit on their own: help exits 0,
/// a usage error exits 2.
pub fn main(args: &[OsString], lazy_host: &LazyHost) -> Result<(), CliExit> {
  let cli: GcTrashCli = cli_args::parse("charliebot gc-trash", args);
  let host = lazy_host.get().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let worktree_dir = paths::expanduser(&host.cfg.paths.worktree_dir);
  run(&PathBuf::from(worktree_dir).join(TRASH_DIR_NAME), cli.yes)
}

fn run(trash_path: &Path, yes: bool) -> Result<(), CliExit> {
  let entries = list_trash_entries(trash_path, SystemTime::now())?;

  if entries.is_empty() {
    println!("Quarantine trash is empty: {}", trash_path.display());
    return Ok(());
  }

  let total: u64 = entries.iter().map(|entry| entry.size_bytes).sum();
  for entry in &entries {
    println!(
      "{}  age={}d  size={}",
      entry.path.display(),
      format_f(entry.age_days, 1),
      format_size(entry.size_bytes)
    );
  }
  println!(
    "\n{} {}, {} total in {}",
    entries.len(),
    if entries.len() == 1 { "entry" } else { "entries" },
    format_size(total),
    trash_path.display()
  );

  if !yes {
    println!("Dry run — nothing deleted. Re-run with --yes to hard-delete.");
    return Ok(());
  }

  if purge(&entries) {
    std::process::exit(1);
  }
  Ok(())
}

/// The text a failed trash operation prints: Python's `str(OSError)`, which names the entry by its repr.
///
/// `charliebot_core::os_error::text` owns the sentence, so the path arrives here in one pair of quotes.
fn failure_text(error: &std::io::Error, path: &str) -> String {
  os_error::text(error, &str_repr(path))
}

/// Every top-level child of the trash directory with its age (since the entry's own last
/// modification, never negative) and recursive size.
fn list_trash_entries(trash_path: &Path, now: SystemTime) -> Result<Vec<TrashEntry>, CliExit> {
  if !trash_path.is_dir() {
    return Ok(Vec::new());
  }
  let now_seconds = unix_seconds(now);
  let mut children: Vec<PathBuf> = std::fs::read_dir(trash_path)
    .map_err(|error| CliExit::error(failure_text(&error, &paths::display(trash_path))))?
    .map(|entry| entry.map(|entry| entry.path()))
    .collect::<Result<_, _>>()
    .map_err(|error| CliExit::error(failure_text(&error, &paths::display(trash_path))))?;
  children.sort_by(|first, second| first.as_os_str().cmp(second.as_os_str()));
  let mut entries = Vec::new();
  for child in children {
    let metadata = std::fs::symlink_metadata(&child)
      .map_err(|error| CliExit::error(failure_text(&error, &paths::display(&child))))?;
    let age_seconds = now_seconds - modified_seconds(&metadata);
    entries.push(TrashEntry {
      size_bytes: dir_size_bytes(&child),
      path: child,
      age_days: (age_seconds / 86_400.0).max(0.0),
    });
  }
  Ok(entries)
}

/// Every non-directory entry's own size; unreadable entries are skipped. A symlink is counted when
/// its target is not a directory.
fn dir_size_bytes(path: &Path) -> u64 {
  let Ok(children) = std::fs::read_dir(path) else { return 0 };
  let mut total = 0;
  let dir_children = children.flatten();
  for child in dir_children {
    let Ok(file_type) = child.file_type() else { continue };
    if file_type.is_dir() {
      total += dir_size_bytes(&child.path());
    } else if file_type.is_symlink()
      && std::fs::metadata(child.path()).map(|metadata| metadata.is_dir()).unwrap_or(false)
    {
      continue;
    } else if let Ok(metadata) = child.metadata() {
      total += metadata.len();
    }
  }
  total
}

/// Remove every entry recursively; `true` when any deletion failed. Only entries under the trash
/// directory are removed; the trash directory itself stays.
fn purge(entries: &[TrashEntry]) -> bool {
  let mut failed = false;
  for entry in entries {
    match std::fs::remove_dir_all(&entry.path) {
      Ok(()) => println!("deleted {}", entry.path.display()),
      Err(error) => {
        failed = true;
        if error.kind() == ErrorKind::PermissionDenied {
          eprintln!(
            "PERMISSION DENIED: {} ({}); contains root-owned files — remove manually with: sudo rm -rf {}",
            entry.path.display(),
            failure_text(&error, &entry.path.display().to_string()),
            entry.path.display()
          );
        } else {
          eprintln!(
            "FAILED to delete {}: {}",
            entry.path.display(),
            failure_text(&error, &entry.path.display().to_string())
          );
        }
      }
    }
  }
  failed
}

fn unix_seconds(moment: SystemTime) -> f64 {
  match moment.duration_since(UNIX_EPOCH) {
    Ok(duration) => duration.as_secs_f64(),
    Err(error) => -(error.duration().as_secs_f64()),
  }
}

fn modified_seconds(metadata: &Metadata) -> f64 {
  metadata.modified().map(unix_seconds).unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
  use super::*;

  /// `test_gc_trash_yes_hard_deletes`: `--yes` removes every listed entry and keeps the trash
  /// directory itself. The `cli_contract` gc_trash tests pin the printed lines and the dry run;
  /// this pins the deletion.
  #[test]
  fn test_gc_trash_yes_hard_deletes() {
    let temp = tempfile::tempdir().unwrap();
    let trash = temp.path().join(".trash");
    for name in ["charliebot-task-a", "charliebot-task-b"] {
      let entry = trash.join(name);
      std::fs::create_dir_all(&entry).unwrap();
      std::fs::write(entry.join("diff.txt"), "content").unwrap();
    }

    let entries = list_trash_entries(&trash, SystemTime::now()).unwrap();

    assert_eq!(entries.len(), 2);
    assert!(!purge(&entries));

    assert!(!trash.join("charliebot-task-a").exists());
    assert!(!trash.join("charliebot-task-b").exists());
    // The trash dir itself remains; it is just empty now.
    assert_eq!(std::fs::read_dir(&trash).unwrap().count(), 0);
  }

  #[test]
  fn a_failed_entry_prints_its_path_in_one_pair_of_quotes() {
    let error = std::io::Error::from_raw_os_error(2);
    assert_eq!(
      failure_text(&error, "/trash/charliebot-task-a"),
      "[Errno 2] No such file or directory: '/trash/charliebot-task-a'"
    );
  }
}
