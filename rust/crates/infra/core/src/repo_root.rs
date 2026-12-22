//! The charlie-bot checkout the server serves, named by the `REPO_ROOT_ENV` environment variable.

use std::ffi::OsString;
use std::fmt::{self, Display, Formatter};
use std::path::{Path, PathBuf};

use crate::served_tree;

pub const REPO_ROOT_ENV: &str = "CHARLIEBOT_REPO_ROOT";

/// The checkout's `configs/` directory: the starter `config.yaml` and `credentials.yaml` that home provisioning
/// seeds, and the per-feature defaults that their seeders read.
pub const CONFIGS_DIR_NAME: &str = "configs";

/// The starter `config.yaml` template in the checkout's `configs/` directory: home provisioning copies it to a new
/// profile home, and the backend check reads it for the ids a repository's configuration names.
pub const CONFIG_EXAMPLE_FILE_NAME: &str = "config.example.yaml";

/// The starter `credentials.yaml` template in the checkout's `configs/` directory: home provisioning copies it to a
/// new profile home.
pub const CREDENTIALS_EXAMPLE_FILE_NAME: &str = "credentials.example.yaml";

/// The charlie-bot checkout whose `configs/` the server serves, and whose served directories
/// (`served_tree::SERVED_DIRS`) it reads unless the release directory of the running executable holds the directory
/// (`served_path`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RepoRoot {
  path: PathBuf,
  release_dir: PathBuf,
}

/// A `REPO_ROOT_ENV` value that is missing, empty, or not Unicode, or an executable whose path cannot be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepoRootError {
  /// The environment variable is unset.
  Missing,
  /// The environment variable is empty.
  Empty,
  /// The environment variable contains non-Unicode bytes.
  NonUnicode,
  /// The running executable's path cannot be read, so its release directory is unknown.
  Executable(String),
}

impl Display for RepoRootError {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    let detail = match self {
      RepoRootError::Missing => "is not set; set it to the charlie-bot checkout the server serves",
      RepoRootError::Empty => {
        "must not be empty; set it to the charlie-bot checkout the server serves"
      }
      RepoRootError::NonUnicode => "must be valid Unicode",
      RepoRootError::Executable(error) => {
        return write!(
          f,
          "cannot read the running executable's path, which names the release directory: {error}"
        );
      }
    };
    write!(f, "{REPO_ROOT_ENV} {detail}")
  }
}

impl std::error::Error for RepoRootError {}

impl RepoRoot {
  /// The checkout directory from the optional operating-system value of `REPO_ROOT_ENV`. The release directory is the
  /// directory of the running executable: a release installs its tree there, and a development build finds none.
  pub fn new(value: Option<OsString>) -> Result<RepoRoot, RepoRootError> {
    let value = value.ok_or(RepoRootError::Missing)?;
    let value = value.into_string().map_err(|_| RepoRootError::NonUnicode)?;
    if value.is_empty() {
      return Err(RepoRootError::Empty);
    }
    let executable =
      std::env::current_exe().map_err(|error| RepoRootError::Executable(error.to_string()))?;
    let release_dir = executable.parent().ok_or_else(|| {
      RepoRootError::Executable(format!("{} has no directory", executable.display()))
    })?;
    Ok(RepoRoot { path: PathBuf::from(value), release_dir: release_dir.to_path_buf() })
  }

  /// The checkout with `release_dir` as the directory of its release. A test names the release that a run reads.
  pub fn with_release_dir(mut self, release_dir: PathBuf) -> RepoRoot {
    self.release_dir = release_dir;
    self
  }

  /// The validated checkout directory.
  pub fn path(&self) -> &Path {
    &self.path
  }

  /// The root that holds the served directory `dir` (one of `served_tree::SERVED_DIRS`) as the server reads
  /// it: the release directory when it holds `dir`, and the checkout otherwise (`served_tree::served_root`). The
  /// directory itself is `root.join(dir)`.
  pub fn served_root(&self, dir: &str) -> PathBuf {
    served_tree::served_root(&self.release_dir, &self.path, dir)
  }

  /// The file of a repository path (such as `prompts/master.md`) in the served tree: under the root of the served
  /// directory that holds it, and under the checkout when no served directory does. A link that the release holds
  /// without its target, as a release an older release.sh installed can, is read from the checkout. The file is not
  /// read here: a caller reads it, and reports the error with its own context.
  pub fn served_path(&self, repo_path: &str) -> PathBuf {
    let Some(dir) = served_tree::served_dir_of(repo_path) else { return self.path.join(repo_path) };
    let served = self.served_root(dir).join(repo_path);
    if served.is_symlink() && !served.exists() { self.path.join(repo_path) } else { served }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn constructor_requires_a_set_nonempty_unicode_path() {
    assert!(RepoRoot::new(None).unwrap_err().to_string().contains(REPO_ROOT_ENV));
    assert!(RepoRoot::new(Some(OsString::new())).unwrap_err().to_string().contains(REPO_ROOT_ENV));
    assert_eq!(
      RepoRoot::new(Some(OsString::from("/synthetic/checkout"))).unwrap().path(),
      Path::new("/synthetic/checkout")
    );
  }

  #[test]
  fn a_repository_path_resolves_under_the_root_of_the_served_directory_that_holds_it() {
    let release = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(release.path().join("prompts")).unwrap();
    std::fs::create_dir_all(release.path().join("dev/improve")).unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let repo = RepoRoot::new(Some(checkout.path().as_os_str().to_owned()))
      .unwrap()
      .with_release_dir(release.path().to_path_buf());

    assert_eq!(
      repo.served_path("prompts/task_base.md"),
      release.path().join("prompts/task_base.md")
    );
    assert_eq!(
      repo.served_path("./prompts/task_base.md"),
      release.path().join("prompts/task_base.md")
    );
    assert_eq!(
      repo.served_path("dev/improve/rewrite-scan-perf.md"),
      release.path().join("dev/improve/rewrite-scan-perf.md")
    );
    assert_eq!(repo.served_path("web/index.html"), checkout.path().join("web/index.html"));
    assert_eq!(
      repo.served_path("dev/check-key-file-growth.sh"),
      checkout.path().join("dev/check-key-file-growth.sh")
    );
    assert_eq!(repo.served_path("README.md"), checkout.path().join("README.md"));
  }

  #[cfg(unix)]
  #[test]
  fn a_release_link_without_its_target_is_read_from_the_checkout() {
    let release = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(release.path().join("prompts")).unwrap();
    std::os::unix::fs::symlink("../dev/cron/a.md", release.path().join("prompts/a.md")).unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let repo = RepoRoot::new(Some(checkout.path().as_os_str().to_owned()))
      .unwrap()
      .with_release_dir(release.path().to_path_buf());

    assert_eq!(repo.served_path("prompts/a.md"), checkout.path().join("prompts/a.md"));
    std::fs::create_dir_all(release.path().join("dev/cron")).unwrap();
    std::fs::write(release.path().join("dev/cron/a.md"), "text").unwrap();
    assert_eq!(repo.served_path("prompts/a.md"), release.path().join("prompts/a.md"));
  }

  #[cfg(unix)]
  #[test]
  fn constructor_rejects_a_non_unicode_path() {
    use std::os::unix::ffi::OsStringExt;

    assert!(
      RepoRoot::new(Some(OsString::from_vec(vec![0xff])))
        .unwrap_err()
        .to_string()
        .contains(REPO_ROOT_ENV)
    );
  }
}
