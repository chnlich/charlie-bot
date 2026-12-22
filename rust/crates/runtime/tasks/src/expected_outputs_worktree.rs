//! Refuses an Expected Outputs path that sits inside the task worktree directory.
//!
//! A task worktree is removed when its run ends, so a file the run writes there is gone before anyone reads it. The
//! dispatch check resolves each absolute entry through its symbolic links and refuses one that lands under the
//! worktree directory, which holds every task worktree.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, bail};

/// Refuse `entry` when it resolves under `worktree_dir`, the directory that holds every task worktree.
pub(crate) fn refuse_worktree_path(entry: &str, worktree_dir: &Path) -> anyhow::Result<()> {
  let base = resolve(worktree_dir)?;
  let path = resolve(Path::new(entry))?;
  if path.starts_with(&base) {
    bail!(
      "expected output '{entry}' is inside the task worktree directory {}; the worktree is removed when its run \
       ends, so declare a path under the session directory or the run directory instead",
      base.display()
    );
  }
  Ok(())
}

/// The absolute form of `path` with its symbolic links resolved. Each existing component is canonicalized before the
/// next component is handled, so `..` after a symlink uses the symlink target's parent. Missing suffixes are folded
/// lexically and appended, so a file that a run has not written yet resolves through the directory that holds it.
fn resolve(path: &Path) -> anyhow::Result<PathBuf> {
  let path =
    if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir()?.join(path) };
  let mut resolved = PathBuf::new();
  let mut missing = Vec::new();
  for component in path.components() {
    match component {
      Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
      Component::RootDir => resolved.push(component.as_os_str()),
      Component::ParentDir if missing.pop().is_none() => {
        resolved.pop();
      }
      Component::ParentDir => {}
      Component::CurDir => {}
      Component::Normal(name) if missing.is_empty() => {
        let candidate = resolved.join(name);
        match candidate.canonicalize() {
          Ok(canonical) => resolved = canonical,
          Err(error) if error.kind() == ErrorKind::NotFound => missing.push(name.to_os_string()),
          Err(error) => {
            return Err(error)
              .with_context(|| format!("resolve expected output path {}", candidate.display()));
          }
        }
      }
      Component::Normal(name) => missing.push(name.to_os_string()),
    }
  }
  Ok(missing.iter().fold(resolved, |acc, name| acc.join(name)))
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::refuse_worktree_path;

  #[test]
  fn a_path_inside_the_worktree_directory_is_refused_directly_and_through_a_symlink() {
    let root = tempfile::tempdir().unwrap();
    let worktrees = root.path().join("worktrees");
    let task = worktrees.join("charliebot-task-one");
    fs::create_dir_all(task.join("artifacts")).unwrap();
    let link = root.path().join("link-to-task");
    std::os::unix::fs::symlink(&task, &link).unwrap();
    let link_to_task_subdir = root.path().join("link-to-task-subdir");
    fs::create_dir_all(task.join("subdir")).unwrap();
    std::os::unix::fs::symlink(task.join("subdir"), &link_to_task_subdir).unwrap();

    for inside in [
      task.join("artifacts/report.md"),
      task.join("not-yet-written.md"),
      worktrees.join("charliebot-task-one/../charliebot-task-one/report.md"),
      link.join("report.md"),
      link.join("artifacts/*.md"),
      link_to_task_subdir.join("../report.md"),
    ] {
      let entry = inside.display().to_string();
      let error = refuse_worktree_path(&entry, &worktrees).unwrap_err().to_string();
      assert!(
        error.contains(&format!("expected output '{entry}' is inside the task worktree directory")),
        "{error}"
      );
      assert!(
        error.contains("declare a path under the session directory or the run directory"),
        "{error}"
      );
    }
  }

  #[test]
  fn a_path_outside_the_worktree_directory_passes() {
    let root = tempfile::tempdir().unwrap();
    let worktrees = root.path().join("worktrees");
    fs::create_dir_all(worktrees.join("charliebot-task-one")).unwrap();
    let sibling = root.path().join("worktrees-sibling");
    fs::create_dir_all(&sibling).unwrap();
    let run_dir = root.path().join("sessions/s1/data/runs/r1");
    fs::create_dir_all(&run_dir).unwrap();

    for outside in
      [run_dir.join("report.md"), sibling.join("report.md"), root.path().join("missing/x.md")]
    {
      refuse_worktree_path(&outside.display().to_string(), &worktrees).unwrap();
    }
  }
}
