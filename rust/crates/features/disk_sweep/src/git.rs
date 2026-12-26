use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::fs::DirEntry;
use std::io::ErrorKind;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use charliebot_core::git::{
  GIT_DIR_NAME, GIT_OPTIONAL_LOCKS_ENV, GIT_OPTIONAL_LOCKS_OFF, common_dir_args, output_within,
  tracked_diff_args,
};
use charliebot_core::paths::{PYCACHE_DIR_NAME, UV_CACHE_DIR_NAME, VENV_DIR_NAME};
use tokio::runtime::Handle;

const GIT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_UNTRACKED_BYTES: u64 = 10 * 1024 * 1024;

pub(crate) struct WorktreeInspection {
  pub status: Vec<u8>,
  pub untracked: Vec<PathBuf>,
  pub skip_reason: Option<&'static str>,
}

/// A checkout can recreate these cache directories at any depth.
const REBUILDABLE_CACHE_DIRS: [&str; 4] =
  [PYCACHE_DIR_NAME, ".pytest_cache", ".mypy_cache", ".ruff_cache"];
const UV_CACHE_DIRS: [&str; 3] = ["uv-cache", UV_CACHE_DIR_NAME, ".task-uv-cache"];
const TORCH_LOCK_NAME: &str = ".torch-runtime.lock";

pub(crate) fn inspect_worktree(path: &Path) -> Result<WorktreeInspection> {
  let status = git_output(
    path,
    &["status", "--porcelain=v1", "-z", "--untracked-files=all", "--ignore-submodules=none"],
    None,
  )?;
  if has_dirty_submodule(path, &status)? {
    return Ok(WorktreeInspection {
      status,
      untracked: Vec::new(),
      skip_reason: Some("dirty-submodule"),
    });
  }
  if let Some(reason) = head_keeping_reason(path, status.is_empty())? {
    return Ok(WorktreeInspection { status, untracked: Vec::new(), skip_reason: Some(reason) });
  }
  if has_non_rebuildable_ignored(path)? {
    return Ok(WorktreeInspection {
      status,
      untracked: Vec::new(),
      skip_reason: Some("non-rebuildable-ignored"),
    });
  }
  let untracked = expanded_untracked_paths(path)?;
  for candidate in &untracked {
    if fs::symlink_metadata(candidate)
      .with_context(|| format!("inspecting untracked path {}", candidate.display()))?
      .size()
      > MAX_UNTRACKED_BYTES
    {
      return Ok(WorktreeInspection { status, untracked, skip_reason: Some("large-untracked") });
    }
  }
  Ok(WorktreeInspection { status, untracked, skip_reason: None })
}

/// Whether HEAD survives the removal of this checkout. A clean checkout on a named local branch keeps it: the removal
/// drops only the checkout directory, so `refs/heads/<branch>` and every commit on it remain. Any other checkout needs
/// a ref other than its own branch that contains HEAD. `unborn-head` names a repository with no commit, which keeps
/// nothing and is skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadKeeping {
  Reachable,
  Unreachable,
  Unborn,
}

fn head_keeping_reason(path: &Path, clean: bool) -> Result<Option<&'static str>> {
  Ok(match head_keeping(path, clean)? {
    HeadKeeping::Reachable => None,
    HeadKeeping::Unreachable => Some("unreachable-head"),
    HeadKeeping::Unborn => Some("unborn-head"),
  })
}

fn head_keeping(path: &Path, clean: bool) -> Result<HeadKeeping> {
  let head = run_git(path, &["rev-parse", "--verify", "-q", "HEAD"], None)?;
  match head.status.code() {
    Some(0) => {}
    Some(1) => return Ok(HeadKeeping::Unborn),
    _ => bail!("git rev-parse HEAD failed in {}: {}", path.display(), decode_error(&head.stderr)),
  }
  let commit = decode_error(&head.stdout);
  let branch = run_git(path, &["symbolic-ref", "-q", "HEAD"], None)?;
  let own_branch = match branch.status.code() {
    Some(0) => Some(decode_error(&branch.stdout)),
    Some(1) => None,
    _ => {
      bail!("git symbolic-ref HEAD failed in {}: {}", path.display(), decode_error(&branch.stderr))
    }
  };
  if clean && own_branch.is_some() {
    return Ok(HeadKeeping::Reachable);
  }
  let containing = git_output(
    path,
    &[
      "for-each-ref",
      "--contains",
      commit.as_str(),
      "--format=%(refname)",
      "refs/remotes",
      "refs/heads",
    ],
    None,
  )?;
  let other_ref = String::from_utf8_lossy(&containing)
    .lines()
    .any(|reference| own_branch.as_deref() != Some(reference));
  Ok(if other_ref { HeadKeeping::Reachable } else { HeadKeeping::Unreachable })
}

/// Whether the checkout holds an ignored entry that a removal would destroy. Ignored entries are listed as the
/// untracked-ignored files and as the collapsed `!!` entries of `status --ignored`. Each must be a cache directory,
/// a `.venv` entry that `venv_entry_is_rebuildable` accepts, or a 0-byte `.torch-runtime.lock`.
fn has_non_rebuildable_ignored(repo: &Path) -> Result<bool> {
  let listed = git_output(repo, &["ls-files", "-o", "-i", "--exclude-standard", "-z"], None)?;
  let collapsed =
    git_output(repo, &["status", "--ignored=matching", "--porcelain=v1", "-z"], None)?;
  let main_venv = main_checkout(repo)?.join(VENV_DIR_NAME);
  let ignored_files = listed.split(|byte| *byte == 0).filter(|raw| !raw.is_empty());
  let ignored_entries = collapsed
    .split(|byte| *byte == 0)
    .filter_map(|entry| entry.strip_prefix(b"!! "))
    // A collapsed `.cache/` directory is judged by the files under it, which `ls-files` lists one by one.
    .filter(|raw| !(raw.ends_with(b"/") && Path::new(OsStr::from_bytes(raw)).ends_with(".cache")));
  let ignored = ignored_files.chain(ignored_entries);
  for raw in ignored {
    let relative = PathBuf::from(OsString::from_vec(raw.to_vec()));
    if !is_rebuildable(repo, &relative, &main_venv)? {
      return Ok(true);
    }
  }
  Ok(false)
}

fn is_rebuildable(repo: &Path, relative: &Path, main_venv: &Path) -> Result<bool> {
  let mut prefix = PathBuf::new();
  let mut components = relative.components();
  while let Some(component) = components.next() {
    prefix.push(component);
    let name = component.as_os_str();
    if name == OsStr::new(VENV_DIR_NAME) {
      return venv_entry_is_rebuildable(&repo.join(&prefix), main_venv);
    }
    // Only uv owns a rebuildable subtree here. A deeper cache name cannot authorize a sibling.
    if name == ".cache" || UV_CACHE_DIRS.iter().any(|cache| name == OsStr::new(cache)) {
      if name == ".cache" && !components.next().is_some_and(|child| child.as_os_str() == "uv") {
        return Ok(false);
      }
      // Git marks a collapsed directory with a trailing slash. A bare leaf may be a private file.
      return Ok(components.next().is_some() || relative.as_os_str().as_bytes().ends_with(b"/"));
    }
    if REBUILDABLE_CACHE_DIRS.iter().any(|cache| name == OsStr::new(cache)) {
      return Ok(true);
    }
  }
  if relative.file_name().is_some_and(|name| name == OsStr::new(TORCH_LOCK_NAME)) {
    let metadata = fs::symlink_metadata(repo.join(relative))
      .with_context(|| format!("inspecting ignored path {}", repo.join(relative).display()))?;
    return Ok(metadata.is_file() && metadata.len() == 0);
  }
  Ok(false)
}

/// A `.venv` entry of a linked task worktree is rebuildable when it is a real directory, or a symlink that dangles or
/// resolves to the main checkout's `.venv`. A real directory is accepted without looking inside it. A regular file, or
/// a symlink to any other target, is refused.
fn venv_entry_is_rebuildable(entry: &Path, main_venv: &Path) -> Result<bool> {
  let metadata = fs::symlink_metadata(entry)
    .with_context(|| format!("inspecting ignored path {}", entry.display()))?;
  if metadata.file_type().is_dir() {
    return Ok(true);
  }
  if !metadata.file_type().is_symlink() {
    return Ok(false);
  }
  match fs::metadata(entry) {
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
    Err(error) => {
      Err(error).with_context(|| format!("inspecting ignored path {}", entry.display()))
    }
    Ok(_) => {
      let target =
        fs::canonicalize(entry).with_context(|| format!("resolving {}", entry.display()))?;
      match fs::canonicalize(main_venv) {
        Ok(main) => Ok(target == main),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("resolving {}", main_venv.display())),
      }
    }
  }
}

/// The main checkout that owns this repository's git directory: the parent of the common `.git` directory, which a
/// linked worktree shares with its main checkout.
pub(crate) fn main_checkout(repo: &Path) -> Result<PathBuf> {
  let common = git_output(repo, &common_dir_args(), None)?;
  let common = PathBuf::from(OsString::from_vec(common.trim_ascii_end().to_vec()));
  common
    .parent()
    .map(Path::to_path_buf)
    .with_context(|| format!("git common directory {} has no parent", common.display()))
}

pub(crate) fn tracked_diff(path: &Path) -> Result<Vec<u8>> {
  git_output(path, &tracked_diff_args(), None)
}

fn git_output(path: &Path, arguments: &[&str], input: Option<Vec<u8>>) -> Result<Vec<u8>> {
  let output = run_git(path, arguments, input)?;
  if !output.status.success() {
    bail!(
      "git {} failed in {}: {}",
      arguments.join(" "),
      path.display(),
      decode_error(&output.stderr)
    );
  }
  Ok(output.stdout)
}

pub(crate) fn run_git(path: &Path, arguments: &[&str], input: Option<Vec<u8>>) -> Result<Output> {
  // The sweep handlers already run on the blocking pool of the server runtime, so the async `git` subprocess rides
  // that runtime. The `block_on` call awaits the timed run that the core git module owns.
  Handle::current().block_on(async {
    let output = output_within(
      path,
      arguments,
      input,
      &[(GIT_OPTIONAL_LOCKS_ENV, GIT_OPTIONAL_LOCKS_OFF)],
      GIT_TIMEOUT,
    )
    .await
    .with_context(|| format!("running git {} in {}", arguments.join(" "), path.display()))?;
    match output {
      Some(output) => Ok(output),
      None => bail!("git {} timed out in {} after 60 seconds", arguments.join(" "), path.display()),
    }
  })
}

pub(crate) fn decode_error(bytes: &[u8]) -> String {
  String::from_utf8_lossy(bytes).trim().to_string()
}

fn submodule_paths(repo: &Path) -> Result<HashSet<Vec<u8>>> {
  let output = git_output(repo, &["ls-files", "--stage", "-z"], None)?;
  let mut result = HashSet::new();
  let entries = output.split(|byte| *byte == 0).filter(|entry| !entry.is_empty());
  for entry in entries {
    let Some(separator) = entry.iter().position(|byte| *byte == b'\t') else {
      bail!("git ls-files --stage returned a row without a path in {}", repo.display());
    };
    let metadata = &entry[..separator];
    let path = &entry[separator + 1..];
    if metadata.split(|byte| *byte == b' ').next() == Some(b"160000") {
      result.insert(path.to_vec());
    }
  }
  Ok(result)
}

fn has_dirty_submodule(repo: &Path, status: &[u8]) -> Result<bool> {
  let paths = submodule_paths(repo)?;
  if paths.is_empty() {
    return Ok(false);
  }
  let changed_entries = status.split(|byte| *byte == 0).filter(|entry| entry.len() >= 4);
  for entry in changed_entries {
    let changed_path = &entry[3..];
    if paths.contains(changed_path) && &entry[..2] != b"  " {
      return Ok(true);
    }
  }
  let submodule_status = git_output(repo, &["submodule", "status", "--recursive"], None)?;
  let submodule_status = String::from_utf8_lossy(&submodule_status);
  Ok(
    submodule_status
      .lines()
      .any(|line| line.starts_with('+') || line.starts_with('U') || line.contains("-dirty")),
  )
}

fn expanded_untracked_paths(repo: &Path) -> Result<Vec<PathBuf>> {
  let listed = git_output(repo, &["ls-files", "--others", "--exclude-standard", "-z"], None)?;
  let mut candidates: HashSet<PathBuf> = HashSet::new();
  let untracked = listed.split(|byte| *byte == 0).filter(|raw| !raw.is_empty());
  for raw in untracked {
    let relative = PathBuf::from(OsString::from_vec(raw.to_vec()));
    let path = repo.join(relative);
    let metadata = fs::symlink_metadata(&path)
      .with_context(|| format!("inspecting untracked path {}", path.display()))?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
      collect_untracked_leaves(&path, &mut candidates)?;
    } else {
      candidates.insert(path);
    }
  }
  let mut relative_paths = candidates
    .into_iter()
    .map(|path| {
      path.strip_prefix(repo).expect("untracked path is below its repository").to_path_buf()
    })
    .collect::<Vec<_>>();
  relative_paths.sort();
  if relative_paths.is_empty() {
    return Ok(Vec::new());
  }
  let mut input = Vec::new();
  for path in &relative_paths {
    input.extend_from_slice(path.as_os_str().as_bytes());
    input.push(0);
  }
  let output = run_git(repo, &["check-ignore", "--no-index", "-z", "--stdin"], Some(input))?;
  if !matches!(output.status.code(), Some(0 | 1)) {
    bail!("git check-ignore failed in {}: {}", repo.display(), decode_error(&output.stderr));
  }
  let ignored: HashSet<PathBuf> = output
    .stdout
    .split(|byte| *byte == 0)
    .filter(|raw| !raw.is_empty())
    .map(|raw| PathBuf::from(OsString::from_vec(raw.to_vec())))
    .collect();
  Ok(
    relative_paths
      .into_iter()
      .filter(|path| !ignored.contains(path))
      .map(|path| repo.join(path))
      .collect(),
  )
}

fn collect_untracked_leaves(directory: &Path, output: &mut HashSet<PathBuf>) -> Result<()> {
  for entry in sorted_entries(directory)? {
    let name = entry.file_name();
    if name.as_bytes() == GIT_DIR_NAME.as_bytes() {
      continue;
    }
    let path = entry.path();
    let metadata = fs::symlink_metadata(&path)
      .with_context(|| format!("inspecting untracked path {}", path.display()))?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
      collect_untracked_leaves(&path, output)?;
    } else {
      output.insert(path);
    }
  }
  Ok(())
}

pub(crate) fn sorted_entries(path: &Path) -> Result<Vec<DirEntry>> {
  let mut entries = fs::read_dir(path)
    .with_context(|| format!("reading directory {}", path.display()))?
    .collect::<std::io::Result<Vec<_>>>()
    .with_context(|| format!("reading directory entry in {}", path.display()))?;
  entries.sort_by_key(|entry| entry.file_name());
  Ok(entries)
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::{Path, PathBuf};
  use std::process::Command;

  use tempfile::tempdir;

  use super::{WorktreeInspection, decode_error, expanded_untracked_paths, inspect_worktree};

  fn git(path: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = Command::new("git").args(arguments).current_dir(path).output().unwrap();
    assert!(
      output.status.success(),
      "git {arguments:?} in {}: {}",
      path.display(),
      String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
  }

  fn git_init(path: &Path) {
    assert!(Command::new("git").args(["init", "-q"]).current_dir(path).status().unwrap().success());
  }

  fn create_repo(path: &Path) -> PathBuf {
    fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    git(path, &["config", "user.name", "Disk Sweep Test"]);
    git(path, &["config", "user.email", "disk-sweep@example.test"]);
    fs::write(path.join("tracked.txt"), b"original\n").unwrap();
    git(path, &["add", "tracked.txt"]);
    git(path, &["commit", "-q", "-m", "initial"]);
    path.to_path_buf()
  }

  fn add_worktree(repo: &Path, path: &Path, branch: &str) -> PathBuf {
    git(repo, &["worktree", "add", "-q", "-b", branch, path.to_str().unwrap(), "HEAD"]);
    path.to_path_buf()
  }

  fn head(path: &Path) -> String {
    decode_error(&git(path, &["rev-parse", "HEAD"]))
  }

  /// `inspect_worktree` runs on the blocking pool, which its git calls need for their runtime handle.
  async fn inspect(path: &Path) -> WorktreeInspection {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || inspect_worktree(&path)).await.unwrap().unwrap()
  }

  /// Every leaf of the nested repository is ignored by the outer one, so `check-ignore` answers 10,000 paths on its
  /// stdout while it still reads them on stdin. Both pipes fill, and the answers must be drained as the paths go in.
  #[tokio::test]
  #[ignore = "integration"]
  async fn check_ignore_answers_a_large_ignored_nested_repository_without_blocking() {
    let root = tempdir().unwrap();
    let repo = root.path().join("outer");
    let nested = repo.join("sub");
    fs::create_dir_all(&nested).unwrap();
    fs::write(repo.join(".gitignore"), "*.o\n").unwrap();
    git_init(&repo);
    git_init(&nested);
    for index in 0..10_000 {
      fs::write(nested.join(format!("f{index}.o")), b"").unwrap();
    }

    let gitignore = repo.join(".gitignore");
    let kept =
      tokio::task::spawn_blocking(move || expanded_untracked_paths(&repo)).await.unwrap().unwrap();
    // The outer `.gitignore` is untracked and not ignored, so it is the one candidate that survives.
    assert_eq!(kept, vec![gitignore]);
  }

  /// The four uv cache shapes are rebuildable at any depth; any other entry under `.cache` is not.
  #[tokio::test]
  #[ignore = "integration"]
  async fn test_uv_caches_are_rebuildable_and_other_cache_entries_are_not() {
    let root = tempdir().unwrap();
    let repo = create_repo(&root.path().join("repo"));
    fs::write(
      repo.join(".gitignore"),
      "**/uv-cache/\n**/.uv-cache/\n**/.task-uv-cache/\n**/.cache/uv/\n**/.cache/other/\n",
    )
    .unwrap();
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-q", "-m", "ignore rules"]);

    let caches = add_worktree(&repo, &root.path().join("caches"), "charliebot/caches");
    for relative in [
      "uv-cache/wheels-v6/root.whl",
      ".uv-cache/archive-v0/root",
      ".task-uv-cache/simple-v25/root",
      ".cache/uv/wheels-v6/root.whl",
      "pkg/uv-cache/wheels-v6/nested.whl",
      "pkg/.uv-cache/archive-v0/nested",
      "pkg/.task-uv-cache/simple-v25/nested",
      "pkg/.cache/uv/wheels-v6/nested.whl",
    ] {
      let path = caches.join(relative);
      fs::create_dir_all(path.parent().unwrap()).unwrap();
      fs::write(path, b"cache").unwrap();
    }
    let inspection = inspect(&caches).await;
    assert_eq!(inspection.skip_reason, None);
    assert!(inspection.status.is_empty());

    let other = add_worktree(&repo, &root.path().join("other"), "charliebot/other-cache");
    fs::create_dir_all(other.join(".cache/other/uv-cache")).unwrap();
    fs::write(other.join(".cache/other/uv-cache/data"), b"private").unwrap();
    assert_eq!(inspect(&other).await.skip_reason, Some("non-rebuildable-ignored"));
    fs::write(other.join(".cache/other/blob"), b"not a cache").unwrap();
    let inspection = inspect(&other).await;
    assert_eq!(inspection.skip_reason, Some("non-rebuildable-ignored"));
  }

  /// A `.cache/` ignore rule makes git report the whole directory as one entry, which the files under it decide.
  #[tokio::test]
  #[ignore = "integration"]
  async fn test_an_ignored_cache_directory_is_judged_by_its_files() {
    let root = tempdir().unwrap();
    let repo = create_repo(&root.path().join("repo"));
    fs::write(repo.join(".gitignore"), ".cache/\n").unwrap();
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-q", "-m", "ignore rules"]);
    let worktree = add_worktree(&repo, &root.path().join("cache"), "charliebot/cache-dir");
    for relative in [".cache/uv/wheels-v6/root.whl", "pkg/.cache/uv/wheels-v6/nested.whl"] {
      let path = worktree.join(relative);
      fs::create_dir_all(path.parent().unwrap()).unwrap();
      fs::write(path, b"cache").unwrap();
    }
    assert_eq!(inspect(&worktree).await.skip_reason, None);

    fs::write(worktree.join("pkg/.cache/blob"), b"not a cache").unwrap();
    assert_eq!(inspect(&worktree).await.skip_reason, Some("non-rebuildable-ignored"));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn test_ignored_files_named_like_uv_cache_directories_are_protected() {
    let root = tempdir().unwrap();
    let repo = create_repo(&root.path().join("repo"));
    fs::write(repo.join(".gitignore"), "uv-cache\n.uv-cache\n.task-uv-cache\n.cache/\n").unwrap();
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-q", "-m", "ignore rules"]);
    let tree = add_worktree(&repo, &root.path().join("tree"), "charliebot/files");
    fs::create_dir(tree.join(".cache")).unwrap();
    for name in ["uv-cache", ".uv-cache", ".task-uv-cache", ".cache/uv"] {
      let file = tree.join(name);
      fs::write(&file, b"private").unwrap();
      assert_eq!(inspect(&tree).await.skip_reason, Some("non-rebuildable-ignored"), "{name}");
      fs::remove_file(file).unwrap();
    }
  }

  /// A clean worktree on a named branch is removable although no other ref holds its commit, and the removal keeps
  /// the branch and every commit on it.
  #[tokio::test]
  #[ignore = "integration"]
  async fn test_a_clean_named_branch_worktree_keeps_its_branch_after_removal() {
    let root = tempdir().unwrap();
    let repo = create_repo(&root.path().join("repo"));
    let worktree = add_worktree(&repo, &root.path().join("clean"), "charliebot/clean");
    fs::write(worktree.join("tracked.txt"), b"branch commit\n").unwrap();
    git(&worktree, &["commit", "-q", "-am", "branch commit"]);
    let commit = head(&worktree);

    let inspection = inspect(&worktree).await;
    assert_eq!(inspection.skip_reason, None);
    assert!(inspection.status.is_empty());

    git(&repo, &["worktree", "remove", "--force", worktree.to_str().unwrap()]);
    assert!(!worktree.exists());
    assert_eq!(decode_error(&git(&repo, &["rev-parse", "refs/heads/charliebot/clean"])), commit);
    assert_eq!(
      decode_error(&git(&repo, &["log", "-1", "--format=%s", "charliebot/clean"])),
      "branch commit"
    );
  }

  /// A named branch keeps HEAD only while the checkout is clean: a modified or untracked file still needs another ref.
  #[tokio::test]
  #[ignore = "integration"]
  async fn test_a_dirty_named_branch_worktree_with_an_unmerged_commit_is_skipped() {
    let root = tempdir().unwrap();
    let repo = create_repo(&root.path().join("repo"));
    let modified = add_worktree(&repo, &root.path().join("modified"), "charliebot/modified");
    fs::write(modified.join("tracked.txt"), b"branch commit\n").unwrap();
    git(&modified, &["commit", "-q", "-am", "branch commit"]);
    fs::write(modified.join("tracked.txt"), b"uncommitted edit\n").unwrap();

    assert_eq!(inspect(&modified).await.skip_reason, Some("unreachable-head"));
    git(&modified, &["restore", "tracked.txt"]);
    fs::write(modified.join("new.txt"), b"untracked\n").unwrap();
    assert_eq!(inspect(&modified).await.skip_reason, Some("unreachable-head"));
  }

  /// A clean detached checkout still needs a ref that contains its commit, since the removal keeps no branch for it.
  #[tokio::test]
  #[ignore = "integration"]
  async fn test_a_clean_detached_worktree_with_an_unreferenced_commit_is_skipped() {
    let root = tempdir().unwrap();
    let repo = create_repo(&root.path().join("repo"));
    let worktree = add_worktree(&repo, &root.path().join("detached"), "charliebot/detached");
    git(&worktree, &["checkout", "-q", "--detach"]);
    fs::write(worktree.join("tracked.txt"), b"detached commit\n").unwrap();
    git(&worktree, &["commit", "-q", "-am", "commit no ref holds"]);

    let inspection = inspect(&worktree).await;
    assert_eq!(inspection.skip_reason, Some("unreachable-head"));
    assert!(inspection.status.is_empty());
  }
}
