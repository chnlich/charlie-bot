//! Local scripts that the command starts without writing them first.

use std::cell::OnceCell;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use charliebot_core::git::GIT_DIR_NAME;
use charliebot_core::release_start::releases_dir;

use super::super::command::{self as words, base_name};

const LIMIT: u64 = 256 * 1024;

#[derive(Default)]
pub(super) struct Disk {
  pub(super) remote: bool,
  active: Vec<(u64, u64)>,
  reviewed: OnceCell<Reviewed>,
}

impl Disk {
  pub(super) fn remote() -> Self {
    Self { remote: true, ..Self::default() }
  }

  pub(super) fn start(&mut self, file: &str, by_path: bool) -> Option<String> {
    if self.remote || !Path::new(file).is_absolute() {
      return None;
    }
    let path = Path::new(file).canonicalize().ok()?;
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > LIMIT {
      return None;
    }
    let id = (meta.dev(), meta.ino());
    if self.active.contains(&id) || self.reviewed.get_or_init(Reviewed::load).contains(&path) {
      return None;
    }
    let input = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).ok()?;
    let mut body = String::new();
    input.take(LIMIT + 1).read_to_string(&mut body).ok()?;
    if body.len() as u64 > LIMIT || body.contains('\0') || (by_path && !runs_by_shell(&body)) {
      return None;
    }
    self.active.push(id);
    Some(body)
  }

  pub(super) fn finish(&mut self) {
    self.active.pop();
  }
}

/// Whether a file started by its path is read by a shell: it has no shebang, or its shebang names a shell.
pub(super) fn runs_by_shell(text: &str) -> bool {
  let Some(shebang) = text.strip_prefix("#!") else {
    return true;
  };
  shebang
    .lines()
    .next()
    .unwrap_or_default()
    .split_whitespace()
    .any(|word| words::SHELLS.contains(&base_name(word)))
}

struct Reviewed {
  release: Option<PathBuf>,
  workspaces: Vec<PathBuf>,
}

impl Reviewed {
  fn load() -> Self {
    Self {
      release: releases_dir().join("current").canonicalize().ok(),
      workspaces: super::super::checkouts::roots()
        .map(|roots| roots.workspaces)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|dir| Path::new(&dir).canonicalize().ok())
        .collect(),
    }
  }

  fn contains(&self, path: &Path) -> bool {
    if self.release.as_ref().is_some_and(|root| path.starts_with(root)) {
      return true;
    }
    for dir in path.ancestors().skip(1) {
      let git = dir.join(GIT_DIR_NAME);
      if git.is_dir() {
        return self.in_workspace(dir);
      }
      if git.is_file() {
        return self.in_workspace(dir)
          || linked_repository(&git).is_some_and(|repo| self.in_workspace(&repo));
      }
    }
    false
  }

  fn in_workspace(&self, repo: &Path) -> bool {
    self.workspaces.iter().any(|root| repo != root && repo.starts_with(root))
  }
}

/// Git registers a linked worktree under the main checkout. Check its backlink before trusting
/// a path supplied by a script's own directory.
fn linked_repository(git: &Path) -> Option<PathBuf> {
  let pointer = std::fs::read_to_string(git).ok()?;
  let admin = git.parent()?.join(pointer.trim().strip_prefix("gitdir: ")?).canonicalize().ok()?;
  let backlink = std::fs::read_to_string(admin.join("gitdir")).ok()?;
  if admin.join(backlink.trim()).canonicalize().ok()? != git
    || admin.parent()?.file_name()? != "worktrees"
  {
    return None;
  }
  let common = admin.parent()?.parent()?;
  (common.file_name()? == GIT_DIR_NAME).then(|| common.parent().map(Path::to_path_buf))?
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::os::unix::fs::symlink;

  use super::*;

  #[test]
  fn only_the_checkout_and_live_release_own_their_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let workspace = base.join("workspace");
    let repo = workspace.join("repo");
    let release = base.join("release");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir(&release).unwrap();
    let reviewed = Reviewed { release: Some(release.clone()), workspaces: vec![workspace.clone()] };
    let mut disk = Disk { reviewed: OnceCell::from(reviewed), ..Disk::default() };
    for root in [&repo, &release, &workspace] {
      let script = root.join("server-log-retention.sh");
      fs::write(&script, "rm ~/.profile/logs/server/*").unwrap();
      assert_eq!(disk.start(script.to_str().unwrap(), true).is_some(), root == &workspace);
    }
    disk.finish();
    let tree = base.join("tree");
    let admin = repo.join(".git/worktrees/tree");
    fs::create_dir_all(&admin).unwrap();
    fs::create_dir(&tree).unwrap();
    let marker = tree.join(".git");
    fs::write(&marker, format!("gitdir: {}", admin.display())).unwrap();
    assert!(!disk.reviewed.get().unwrap().contains(&tree.join("clean")));
    fs::write(admin.join("gitdir"), marker.as_os_str().as_encoded_bytes()).unwrap();
    assert!(disk.reviewed.get().unwrap().contains(&tree.join("clean")));
    let link = repo.join("link");
    symlink(workspace.join("server-log-retention.sh"), &link).unwrap();
    assert!(disk.start(link.to_str().unwrap(), true).is_some());
  }
}
