//! The shared folders of a host, which no delete by pattern or by age may start at: a folder that holds the files of
//! several sessions, each direct child of the home folder, and the home folder with each folder above it. A whole
//! folder, one of those that `Host::is_whole` names, may not be removed by its own name either.

use std::cell::LazyCell;
use std::path::Path;

use charliebot_core::config_section::load_section;
use charliebot_core::home::{SERVER_LOGS_DIR_NAME, charliebot_home_dir};
use charliebot_core::paths;
use charliebot_disk_sweep::config::{self, ClassName, DiskSweepConfig};

use super::super::tmp_env::normalize;

/// The temporary folders that are shared on every host. Typed-out deletes by pattern below them are refused too.
pub(super) const TMP_ROOTS: &[&str] = &["/tmp", "/var/tmp"];

/// The shared folders that depend on the host.
pub(super) struct HostFolders {
  /// The profile home, when the environment names a usable one. It and its direct child folders are shared.
  pub profile: Option<String>,
  /// The roots of the `tmp` class of `disk_sweep`, and each parent of such a root below the home directory.
  pub roots: Vec<String>,
}

/// The user's home, and the host's shared folders, read only when a delete needs them.
pub(super) struct Host<'a> {
  pub home: String,
  folders: LazyCell<HostFolders, Box<dyn FnOnce() -> HostFolders + 'a>>,
}

impl<'a> Host<'a> {
  pub(super) fn new(home: String, folders: impl FnOnce() -> HostFolders + 'a) -> Self {
    Host { home, folders: LazyCell::new(Box::new(folders)) }
  }

  /// This process's host.
  pub(super) fn of_process() -> Host<'static> {
    let home = paths::expanduser("~");
    let below = home.clone();
    Host::new(home, move || read_folders(&below))
  }

  /// `path` with a leading `~` replaced by the home directory.
  pub(super) fn absolute(&self, path: &str) -> String {
    let expanded = paths::expanduser_under(path, Some(Path::new(&self.home)))
      .expect("a home is supplied")
      .to_string_lossy()
      .into_owned();
    if expanded == path { expanded } else { normalize(&expanded) }
  }

  pub(super) fn profile(&self) -> Option<&str> {
    self.folders.profile.as_deref()
  }

  /// Whether no recursive delete may name the absolute, normalized `folder`: the home or a folder above it, a direct
  /// child of the home (hidden ones included), a temporary root, or the profile home or a direct child of it. A shared
  /// folder deeper down, such as a configured root, can still be removed by its full name.
  pub(super) fn is_whole(&self, folder: &str) -> bool {
    self.is_whole_without_config(folder)
      || self.profile().is_some_and(|profile| folder == profile || is_child(folder, profile))
  }

  /// Whether the absolute, normalized `folder` is shared. `path` is the operand whose delete starts there.
  pub(super) fn is_shared(&self, folder: &str, path: &str) -> bool {
    if self.is_whole_without_config(folder) {
      return true;
    }
    let host = &*self.folders;
    host.roots.iter().any(|root| root == folder)
      || host.profile.as_deref().is_some_and(|profile| {
        let Some(child) = folder.strip_prefix(profile).and_then(|s| s.strip_prefix('/')) else {
          return folder == profile;
        };
        if child == "sessions" && session_child(&path[folder.len()..]) {
          return false;
        }
        child == SERVER_LOGS_DIR_NAME || !child.contains('/')
      })
  }

  /// The whole folders that are known without reading the host's config.
  fn is_whole_without_config(&self, folder: &str) -> bool {
    let holds_home = folder.starts_with('/') && Path::new(&self.home).starts_with(folder);
    holds_home || TMP_ROOTS.contains(&folder) || is_child(folder, self.home.trim_end_matches('/'))
  }
}

/// Whether `folder` is a direct child of `parent`.
fn is_child(folder: &str, parent: &str) -> bool {
  folder
    .strip_prefix(parent)
    .and_then(|rest| rest.strip_prefix('/'))
    .is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

fn session_child(rest: &str) -> bool {
  let Some((id, child)) = rest.strip_prefix('/').and_then(|s| s.split_once('/')) else {
    return false;
  };
  !child.is_empty()
    && id.strip_suffix('*').is_some_and(|prefix| {
      prefix.len() >= 8 && prefix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

/// The profile home and the configured roots. A config that cannot be read, or has no `disk_sweep` section, adds no
/// root: the guard then covers the folders that need no config.
fn read_folders(home: &str) -> HostFolders {
  let Ok(profile) = charliebot_home_dir() else {
    return HostFolders { profile: None, roots: Vec::new() };
  };
  let section = load_section(&profile, &config::section()).ok();
  let configured = section
    .as_ref()
    .and_then(|value| value.downcast_ref::<DiskSweepConfig>())
    .and_then(|config| config.classes.get(&ClassName::Tmp))
    .and_then(|class| class.roots.as_ref());
  let roots: Vec<String> = configured
    .into_iter()
    .flatten()
    .map(|root| normalize(&paths::expanduser(&root.to_string_lossy())))
    .collect();
  HostFolders {
    profile: Some(normalize(&profile.to_string_lossy())),
    roots: with_parents(roots, home),
  }
}

/// `roots`, and each parent folder of a root that lies below `home`.
pub(super) fn with_parents(roots: Vec<String>, home: &str) -> Vec<String> {
  let below_home = format!("{}/", home.trim_end_matches('/'));
  let mut all = Vec::new();
  for root in roots {
    let mut folder = root.as_str();
    all.push(folder.to_string());
    while let Some((parent, _)) = folder.rsplit_once('/')
      && parent.starts_with(&below_home)
    {
      all.push(parent.to_string());
      folder = parent;
    }
  }
  all
}
