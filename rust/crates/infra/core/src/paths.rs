//! Path resolution: `expanduser` and the caller-supplied-home form `expanduser_under`, the non-strict `realpath`, the
//! `PATH` a process without one searches, the executable a `PATH` value names, and the file a bare `argv[0]` names.
//!
//! The home resolution, the fence's containment check and the static-file containment check all
//! compare paths these two functions produce. Those checks therefore follow POSIX path resolution step
//! for step, not `std::fs::canonicalize`, which fails on a missing tail.

use std::collections::HashMap;
use std::env::VarError;
use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use nix::unistd::User;

/// The search path a process without a `PATH` variable uses: the glibc default executable path.
pub const DEFAULT_PATH: &str = "/bin:/usr/bin";

/// The name of a checkout's Python virtual environment directory, as `uv venv` and `python -m venv` create it.
pub const VENV_DIR_NAME: &str = ".venv";

/// The name of a checkout's pixi environment directory, which its sibling `pixi.lock` rebuilds.
pub const PIXI_ENV_DIR_NAME: &str = ".pixi";

/// The name of a pixi cache directory that sits inside a checkout.
pub const PIXI_CACHE_DIR_NAME: &str = ".pixi-cache";

/// The name of a uv cache directory that sits inside a checkout.
pub const UV_CACHE_DIR_NAME: &str = ".uv-cache";

/// The name of the directory that Python writes its bytecode cache into, beside each module it compiles.
pub const PYCACHE_DIR_NAME: &str = "__pycache__";

/// The name of the file that makes its directory a Python virtual environment, as `uv venv` and
/// `python -m venv` write it.
pub const PYVENV_CFG_NAME: &str = "pyvenv.cfg";

/// The environment variable that names a home directory. This process reads it through `process_home`, and the
/// backends read or set it in a child's environment map.
pub const HOME_ENV: &str = "HOME";

/// The environment variable that names a process's XDG data directory. The Devin backend reads it to find its session
/// store, and the OpenCode backend sets it on each OpenCode process it starts.
pub const XDG_DATA_HOME_ENV: &str = "XDG_DATA_HOME";

/// The environment variable that names a process's XDG cache directory. The OpenCode backend sets it on each OpenCode
/// process it starts, and the scan guard refuses a cache directory under a tmpfs root that it names.
pub const XDG_CACHE_HOME_ENV: &str = "XDG_CACHE_HOME";

/// The environment variable that names a process's active Python virtual environment. The agent environment removes it
/// from each agent process, and the scan guard reads it to find the venv a command puts in a shared checkout.
pub const VIRTUAL_ENV_ENV: &str = "VIRTUAL_ENV";

/// The `HOME` variable as a path, or `None` when it is unset. Each caller decides what a missing `HOME` means.
pub fn process_home() -> Option<OsString> {
  std::env::var_os(HOME_ENV)
}

/// The `HOME` variable as text: `Err` when it is unset or not valid Unicode, as `std::env::var` reports it.
pub fn process_home_text() -> Result<String, VarError> {
  std::env::var(HOME_ENV)
}

/// The `PATH` variable as a search path, or `None` when it is unset. Each caller decides what a missing `PATH` means.
pub fn process_path() -> Option<OsString> {
  std::env::var_os("PATH")
}

/// The `PATH` variable as text: `Err` when it is unset or not valid Unicode, as `std::env::var` reports it.
pub fn process_path_text() -> Result<String, VarError> {
  std::env::var("PATH")
}

/// `expanduser`: `~` and `~user` prefixes become the home directory; other paths pass through.
///
/// `~` reads `HOME`, falling back to the password database entry of the current uid; `~user` reads
/// that user's entry. An unknown user leaves the path unchanged.
pub fn expanduser(path: &str) -> String {
  if !path.starts_with('~') {
    return path.to_string();
  }
  let end = path[1..].find('/').map_or(path.len(), |offset| offset + 1);
  let home = if end == 1 {
    match process_home() {
      Some(home) => Some(home.to_string_lossy().into_owned()),
      None => User::from_uid(nix::unistd::getuid())
        .ok()
        .flatten()
        .map(|user| user.dir.to_string_lossy().into_owned()),
    }
  } else {
    User::from_name(&path[1..end])
      .ok()
      .flatten()
      .map(|user| user.dir.to_string_lossy().into_owned())
  };
  match home {
    None => path.to_string(),
    Some(home) => {
      let joined = format!("{}{}", home.trim_end_matches('/'), &path[end..]);
      if joined.is_empty() { "/".to_string() } else { joined }
    }
  }
}

/// `expanduser_under`: a leading `~` or `~/` becomes `home`; `~user` and every other path stay as written.
///
/// The home comes from the caller, so this reads no process environment and looks up no user. It serves a path
/// written for another account, whose home this process does not know. `None` when the path names `~` or `~/` and
/// the caller supplies no home.
pub fn expanduser_under(path: &str, home: Option<&Path>) -> Option<PathBuf> {
  let under_home = match path.strip_prefix('~') {
    Some(rest) if rest.is_empty() || rest.starts_with('/') => rest,
    _ => return Some(PathBuf::from(path)),
  };
  let home = home?;
  // Every leading slash drops, so a second one cannot turn the tail into an absolute path that leaves `home`.
  let tail = under_home.trim_start_matches('/');
  if tail.is_empty() {
    return Some(home.to_path_buf());
  }
  Some(home.join(tail))
}

/// The real path of an absolute path: every symlink resolved.
///
/// A component that does not exist, or that fails to stat, is kept as written and resolution goes on
/// with the components after it. A symlink loop leaves the looping link unresolved.
pub fn realpath(path: &Path) -> PathBuf {
  let filename = path.as_os_str().as_bytes();
  let mut rest: Vec<Option<Vec<u8>>> =
    filename.split(|b| *b == b'/').rev().map(|part| Some(part.to_vec())).collect();
  let mut part_count = rest.len();
  let mut resolved: Vec<u8> = if filename.starts_with(b"/") {
    b"/".to_vec()
  } else {
    std::env::current_dir().expect("the working directory is readable").into_os_string().into_vec()
  };
  // Symlink path -> fully resolved target; None marks a link whose resolution is in progress.
  let mut seen: HashMap<Vec<u8>, Option<Vec<u8>>> = HashMap::new();

  while part_count > 0 {
    let name = match rest.pop().expect("part_count counts the stack's unprocessed parts") {
      None => {
        let link = rest.pop().flatten().expect("a resolution marker follows its link path");
        seen.insert(link, Some(resolved.clone()));
        continue;
      }
      Some(name) => name,
    };
    part_count -= 1;
    if name.is_empty() || name == b"." {
      continue;
    }
    if name == b".." {
      let cut = resolved.iter().rposition(|b| *b == b'/').expect("the resolved path is absolute");
      resolved.truncate(cut);
      if resolved.is_empty() {
        resolved.push(b'/');
      }
      continue;
    }
    let mut candidate = resolved.clone();
    if candidate != b"/" {
      candidate.push(b'/');
    }
    candidate.extend_from_slice(&name);
    let candidate_path = PathBuf::from(OsString::from_vec(candidate.clone()));
    let is_link = match std::fs::symlink_metadata(&candidate_path) {
      Ok(metadata) => metadata.file_type().is_symlink(),
      Err(_) => false,
    };
    if !is_link {
      resolved = candidate;
      continue;
    }
    if let Some(cached) = seen.get(&candidate) {
      match cached {
        Some(target) => resolved = target.clone(),
        None => resolved = candidate,
      }
      continue;
    }
    let target = match std::fs::read_link(&candidate_path) {
      Ok(target) => target.into_os_string().into_vec(),
      Err(_) => {
        resolved = candidate;
        continue;
      }
    };
    if target.starts_with(b"/") {
      resolved = b"/".to_vec();
    }
    seen.insert(candidate.clone(), None);
    rest.push(Some(candidate));
    rest.push(None);
    let target_parts: Vec<Vec<u8>> =
      target.split(|b| *b == b'/').map(|part| part.to_vec()).collect();
    part_count += target_parts.len();
    rest.extend(target_parts.into_iter().rev().map(Some));
  }
  PathBuf::from(OsString::from_vec(resolved))
}

/// The tmpfs roots a durable CharlieBot input must not name: shared scratch that a reboot or another user clears.
const TMPFS_ROOTS: [&str; 4] = ["/tmp", "/var/tmp", "/dev/shm", "/run/shm"];

/// Whether `path` resolves under a tmpfs root without lying under one of `allowed`. Both sides resolve symlinks, so
/// a link into a tmpfs root counts and a test home under `/tmp` still counts as allowed.
pub fn tmpfs_outside(path: &Path, allowed: &[&Path]) -> bool {
  let lexical = absolute_normalized(path);
  let resolved = realpath(path);
  let lexical_tmpfs = TMPFS_ROOTS.iter().any(|root| lexical.starts_with(root));
  let resolved_tmpfs = TMPFS_ROOTS.iter().any(|root| resolved.starts_with(root));
  (lexical_tmpfs && !allowed.iter().any(|root| lexical.starts_with(absolute_normalized(root))))
    || (resolved_tmpfs && !allowed.iter().any(|root| resolved.starts_with(realpath(root))))
}

/// The absolute lexical path with `.` and `..` components folded, without resolving symlinks.
fn absolute_normalized(path: &Path) -> PathBuf {
  let path = if path.is_absolute() {
    path.to_path_buf()
  } else {
    std::env::current_dir().expect("the working directory is readable").join(path)
  };
  let mut absolute = PathBuf::new();
  for component in path.components() {
    match component {
      Component::Prefix(prefix) => absolute.push(prefix.as_os_str()),
      Component::RootDir => absolute.push("/"),
      Component::CurDir => {}
      Component::ParentDir => {
        absolute.pop();
      }
      Component::Normal(name) => absolute.push(name),
    }
  }
  absolute
}

/// Whether `path` is `directory` or lies under it, for two
/// absolute normalized paths.
pub fn is_within(path: &Path, directory: &Path) -> bool {
  path.starts_with(directory)
}

/// The text of `path` as its display form prints it (lossy for non-UTF-8 bytes).
pub fn display(path: &Path) -> String {
  path.to_string_lossy().into_owned()
}

/// The UTF-8 text of `path`, or `None` when its OS bytes are not valid UTF-8.
pub fn utf8(path: &Path) -> Option<&str> {
  path.to_str()
}

/// The last component, after empty and `.` components are dropped. A `..`
/// component is kept.
pub fn name(path: &str) -> &str {
  path.rsplit('/').find(|part| !part.is_empty() && *part != ".").unwrap_or("")
}

/// Whether `metadata` describes a regular file with an execute bit for someone. A directory never does.
pub fn metadata_is_executable(metadata: &Metadata) -> bool {
  metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
}

/// Whether `path` is a regular file with an execute bit for someone. A symlink is judged by its target, and a path
/// that does not stat is no executable.
pub fn is_executable(path: &Path) -> bool {
  std::fs::metadata(path).is_ok_and(|metadata| metadata_is_executable(&metadata))
}

/// The first executable `name` on `search_path`, a `PATH` value: its entries are searched in order, and an entry
/// that holds no executable — or that cannot be read — is skipped.
pub fn executable_on_path(name: &str, search_path: &OsStr) -> Option<PathBuf> {
  std::env::split_paths(search_path)
    .map(|directory| directory.join(name))
    .find(|candidate| is_executable(candidate))
}

/// The data file beside a fake program's symlink: the behavior of every role the program plays.
///
/// Every fake program reads the same file name, whatever vocabulary its steps use, so the name sits beside the
/// `program_path` that resolves the link it sits next to.
pub const PROBE_FILE_NAME: &str = "probe.json";

/// The file the caller ran: `argv[0]` when it has a directory part, else the first `PATH` entry that holds it.
///
/// A fake program links its role name to one binary and finds its data file beside the link. The entry it ran is
/// `argv[0]`, which the caller may spell bare for `PATH` resolution, so this resolves it the way the caller's own
/// `exec` did. The file need not be executable: the caller already ran it.
pub fn program_path(invoked: &OsStr) -> PathBuf {
  let path = Path::new(invoked);
  if path.components().count() > 1 {
    return path.to_path_buf();
  }
  let search = process_path().expect("a bare argv[0] is resolved on PATH");
  std::env::split_paths(&search)
    .map(|directory| directory.join(path))
    .find(|candidate| candidate.is_file())
    .unwrap_or_else(|| panic!("{} is on no PATH entry", path.display()))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn realpath_resolves_links_and_keeps_a_missing_tail() {
    let dir = tempfile::tempdir().unwrap();
    let base = realpath(dir.path());
    std::fs::create_dir(base.join("real")).unwrap();
    std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
    assert_eq!(realpath(&base.join("link/missing/x")), base.join("real/missing/x"));
    assert_eq!(realpath(&base.join("real/../link")), base.join("real"));
    std::os::unix::fs::symlink(base.join("loop"), base.join("loop")).unwrap();
    assert_eq!(realpath(&base.join("loop")), base.join("loop"));
  }

  #[test]
  fn tmpfs_paths_check_both_lexical_and_resolved_locations() {
    let home = tempfile::Builder::new()
      .prefix("tmpfs-home-")
      .tempdir_in(std::env::current_dir().unwrap())
      .unwrap();
    let file = home.path().join("inside.txt");
    std::fs::write(&file, "inside").unwrap();
    assert!(!tmpfs_outside(&file, &[home.path()]));

    let tmp = tempfile::Builder::new().prefix("tmpfs-alias-").tempdir().unwrap();
    let alias = tmp.path().join("home-link");
    std::os::unix::fs::symlink(home.path(), &alias).unwrap();
    assert!(tmpfs_outside(&alias.join("inside.txt"), &[home.path()]));

    let stray = tmp.path().join("outside.txt");
    std::fs::write(&stray, "outside").unwrap();
    let link_into_tmpfs = home.path().join("tmp-link");
    std::os::unix::fs::symlink(&stray, &link_into_tmpfs).unwrap();
    assert!(tmpfs_outside(&link_into_tmpfs, &[home.path()]));

    let tmp_home = tempfile::Builder::new().prefix("tmpfs-allowed-").tempdir().unwrap();
    let allowed_file = tmp_home.path().join("session/input.txt");
    std::fs::create_dir_all(allowed_file.parent().unwrap()).unwrap();
    std::fs::write(&allowed_file, "allowed").unwrap();
    assert!(!tmpfs_outside(&allowed_file, &[tmp_home.path()]));
  }

  #[test]
  fn expanduser_reads_home_for_a_bare_tilde() {
    let home = std::env::var("HOME").unwrap();
    assert_eq!(expanduser("~/x"), format!("{}/x", home.trim_end_matches('/')));
    assert_eq!(expanduser("/abs"), "/abs");
  }

  #[test]
  fn expanduser_under_reads_the_supplied_home_for_a_tilde_prefix() {
    let home = Path::new("/synthetic/home");
    assert_eq!(
      expanduser_under("~/.claude-b", Some(home)),
      Some(PathBuf::from("/synthetic/home/.claude-b"))
    );
    assert_eq!(expanduser_under("/abs/.claude", Some(home)), Some(PathBuf::from("/abs/.claude")));
    assert_eq!(expanduser_under("~user/.claude", Some(home)), Some(PathBuf::from("~user/.claude")));
    assert_eq!(expanduser_under("~", Some(home)), Some(PathBuf::from("/synthetic/home")));
    assert_eq!(
      expanduser_under("~/.claude-b", Some(Path::new("/synthetic/home/"))),
      Some(PathBuf::from("/synthetic/home/.claude-b"))
    );
    assert_eq!(expanduser_under("~", Some(Path::new("/"))), Some(PathBuf::from("/")));
    assert_eq!(expanduser_under("~/claude", Some(Path::new("/"))), Some(PathBuf::from("/claude")));
    assert_eq!(
      expanduser_under("~//cache", Some(home)),
      Some(PathBuf::from("/synthetic/home/cache"))
    );
    assert_eq!(expanduser_under("~/", Some(home)), Some(PathBuf::from("/synthetic/home")));
    assert_eq!(expanduser_under("~/.claude-b", None), None);
  }

  #[test]
  fn name_reads_the_last_component_as_pure_posix_path_does() {
    assert_eq!(name("/synthetic/uploads/error-shot.PNG"), "error-shot.PNG");
    assert_eq!(name("error-shot.PNG"), "error-shot.PNG");
    assert_eq!(name("/synthetic/uploads/error-shot.PNG/"), "error-shot.PNG");
    assert_eq!(name("/models/a//b"), "b");
    assert_eq!(name("repo/./"), "repo");
    assert_eq!(name("/synthetic/uploads/.."), "..");
    assert_eq!(name("."), "");
    assert_eq!(name("/"), "");
    assert_eq!(name(""), "");
  }

  #[test]
  fn executable_on_path_skips_a_directory_and_a_file_without_an_execute_bit() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    std::fs::create_dir(first.join("tool")).unwrap();
    std::fs::write(second.join("tool"), "#!/bin/sh\n").unwrap();
    let search = std::env::join_paths([&first, &second]).unwrap();

    assert_eq!(executable_on_path("tool", &search), None);
    assert!(!is_executable(&first.join("tool")));
    assert!(!is_executable(&second.join("missing")));

    let mut permissions = std::fs::metadata(second.join("tool")).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(second.join("tool"), permissions).unwrap();

    assert_eq!(executable_on_path("tool", &search), Some(second.join("tool")));
    assert!(is_executable(&second.join("tool")));
  }
}
