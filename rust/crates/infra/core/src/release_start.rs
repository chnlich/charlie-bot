//! The start of the running release: the instant the release switch moved `current` to the release that runs now.
//!
//! The switch (`set_current` in `scripts/switch-server.sh`) points `current` at the target release with one rename,
//! before it starts the new server, so the modification time of the `current` link is the release's first start. A
//! restart of the same release leaves the link alone, and a switch back or a later switch moves it to the release that
//! runs then. The host keeps that link already, so this module adds no record of its own. The link is read without
//! being followed, so its own time counts, not the release directory's.
//!
//! The releases root is `CHARLIEBOT_RELEASES_DIR`, or `~/charliebot-releases` when the variable is unset or empty, the
//! root that `scripts/start-server.sh` and the switch read. The environment is read only in [`raw_env_value`].

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::home::process_home_dir;

/// The variable that names the releases root.
pub const RELEASES_DIR_ENV: &str = "CHARLIEBOT_RELEASES_DIR";

/// The directory under the user's home that holds the releases when `CHARLIEBOT_RELEASES_DIR` is unset or empty.
const DEFAULT_RELEASES_DIR_NAME: &str = "charliebot-releases";

/// The name of the link that points at the running release.
const CURRENT_LINK_NAME: &str = "current";

/// The raw `CHARLIEBOT_RELEASES_DIR` value, or `""` when the variable is unset.
fn raw_env_value() -> String {
  std::env::var_os(RELEASES_DIR_ENV)
    .map(|value| value.to_string_lossy().into_owned())
    .unwrap_or_default()
}

/// The releases root that a raw `CHARLIEBOT_RELEASES_DIR` value names: the value itself, or the default under
/// `user_home` when the value is empty.
pub fn releases_dir_for(raw: &str, user_home: &Path) -> PathBuf {
  if raw.is_empty() { user_home.join(DEFAULT_RELEASES_DIR_NAME) } else { PathBuf::from(raw) }
}

/// The releases root of this process.
pub fn releases_dir() -> PathBuf {
  releases_dir_for(&raw_env_value(), &process_home_dir())
}

/// The instant the running release first started: the modification time of the `current` link under the releases root.
pub fn release_started_at() -> io::Result<SystemTime> {
  release_started_at_in(&releases_dir())
}

/// The modification time of the `current` link under `releases`, read without following the link. A missing link is
/// an error: a server runs from a release that the launcher selected, so the link is always there.
pub fn release_started_at_in(releases: &Path) -> io::Result<SystemTime> {
  let link = releases.join(CURRENT_LINK_NAME);
  std::fs::symlink_metadata(&link).and_then(|metadata| metadata.modified()).map_err(|error| {
    io::Error::new(
      error.kind(),
      format!("the running release's start is unknown: cannot read {}: {error}", link.display()),
    )
  })
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::symlink;
  use std::time::{Duration, SystemTime};

  use super::*;

  #[test]
  fn an_empty_or_unset_variable_selects_the_default_root_under_the_home() {
    let home = Path::new("/synthetic/home");

    assert_eq!(releases_dir_for("", home), Path::new("/synthetic/home/charliebot-releases"));
    assert_eq!(releases_dir_for("/srv/releases", home), Path::new("/srv/releases"));
  }

  #[test]
  fn the_start_is_the_time_the_current_link_was_made_and_a_missing_link_is_an_error() {
    let releases = tempfile::tempdir().unwrap();
    let before = SystemTime::now() - Duration::from_secs(5);
    symlink("sha-target", releases.path().join(CURRENT_LINK_NAME)).unwrap();
    let after = SystemTime::now() + Duration::from_secs(5);

    let started = release_started_at_in(releases.path()).unwrap();

    assert!(before <= started && started <= after, "{started:?} outside [{before:?}, {after:?}]");
    let missing = tempfile::tempdir().unwrap();
    let error = release_started_at_in(missing.path()).unwrap_err();
    assert!(format!("{error:#}").contains("the running release's start is unknown"), "{error:#}");
  }
}
