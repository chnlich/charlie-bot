//! The served tree: the rule files, web files and cron prompt files that a server reads, each from its release
//! directory when the release holds the served directory that the path lies under, and from the checkout otherwise.
//!
//! scripts/release.sh installs a commit's `web/`, `prompts/` and `skills/` trees, and the markdown files of
//! `dev/improve/` and `dev/cron/`, beside its binaries, at the repository's own paths, under checksums. A server that runs from such a
//! release directory reads each of those paths from it, so a checkout or a pull in the runtime clone leaves what the
//! server reads as it is until the next switch. The decision is made per served directory: a release that holds only
//! `web/`, as an older release.sh installs it, serves its web files from the release and its prompts from the checkout.
//! A process that runs from anywhere else, such as a development build or a test binary, reads the checkout.

use std::path::{Path, PathBuf};

use crate::home::SKILLS_DIR_NAME;

/// The repository directory of the cron prompts that serve CharlieBot development.
pub const DEV_CRON_DIR: &str = "dev/cron";

/// The repository directories that a release serves. A path under one of them is read from the release when the
/// release holds that directory. `dev/improve` and `dev/cron` serve their markdown files only: the programs stay in the
/// checkout.
pub const SERVED_DIRS: [&str; 5] = ["web", "prompts", SKILLS_DIR_NAME, "dev/improve", DEV_CRON_DIR];

/// The served directory that holds the repository path `repo_path`, or `None` when no served directory holds it. A
/// leading `./` names the same path as the path without it.
pub fn served_dir_of(repo_path: &str) -> Option<&'static str> {
  let repo_path = repo_path.strip_prefix("./").unwrap_or(repo_path);
  SERVED_DIRS
    .into_iter()
    .find(|dir| repo_path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/')))
}

/// The root that serves the files under the served directory `dir`: `release_dir` when it holds `dir` as a directory,
/// and `checkout` otherwise.
pub fn served_root(release_dir: &Path, checkout: &Path, dir: &str) -> PathBuf {
  if release_dir.join(dir).is_dir() { release_dir.to_path_buf() } else { checkout.to_path_buf() }
}

#[cfg(test)]
mod tests {
  use tempfile::TempDir;

  use super::*;

  fn directory_with(tops: &[&str]) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    for top in tops {
      std::fs::create_dir_all(dir.path().join(top)).unwrap();
    }
    dir
  }

  #[test]
  fn a_path_is_served_by_the_served_directory_that_holds_it() {
    assert_eq!(served_dir_of("prompts/cron/tenx_project/prompt.md"), Some("prompts"));
    assert_eq!(served_dir_of("./prompts/cron/tenx_project/prompt.md"), Some("prompts"));
    assert_eq!(served_dir_of("dev/improve/rewrite-scan-perf.md"), Some("dev/improve"));
    assert_eq!(served_dir_of("./dev/improve/rewrite-scan-perf.md"), Some("dev/improve"));
    assert_eq!(served_dir_of("dev/cron/tenx_project/prompt.md"), Some("dev/cron"));
    assert_eq!(served_dir_of("dev/check-key-file-growth.sh"), None);
    assert_eq!(served_dir_of("./dev/check-key-file-growth.sh"), None);
    assert_eq!(served_dir_of("dev/improve.md"), None);
    assert_eq!(served_dir_of("promptsx/a.md"), None);
    assert_eq!(served_dir_of("README.md"), None);
  }

  #[test]
  fn a_release_holding_only_web_serves_web_and_leaves_prompts_to_the_checkout() {
    let release = directory_with(&["web"]);
    let checkout = directory_with(&["prompts", "skills", "web"]);

    assert_eq!(served_root(release.path(), checkout.path(), "web"), release.path());
    assert_eq!(served_root(release.path(), checkout.path(), "prompts"), checkout.path());
    assert_eq!(served_root(release.path(), checkout.path(), "skills"), checkout.path());
  }

  #[test]
  fn a_release_without_dev_improve_leaves_dev_improve_to_the_checkout() {
    let release = directory_with(&["web", "prompts", "skills"]);
    let checkout = directory_with(&["dev/improve", "prompts"]);

    assert_eq!(served_root(release.path(), checkout.path(), "prompts"), release.path());
    assert_eq!(served_root(release.path(), checkout.path(), "dev/improve"), checkout.path());
  }

  #[test]
  fn a_release_holding_every_served_directory_serves_all_of_them() {
    let release = directory_with(&["prompts", "skills", "web", "dev/improve", "dev/cron"]);
    let checkout = directory_with(&["prompts", "skills", "web", "dev/improve", "dev/cron"]);

    for dir in SERVED_DIRS {
      assert_eq!(served_root(release.path(), checkout.path(), dir), release.path(), "{dir}");
    }
  }

  #[test]
  fn a_directory_without_a_release_serves_the_checkout() {
    let not_a_release = directory_with(&[]);
    let checkout = directory_with(&["prompts"]);

    assert_eq!(served_root(not_a_release.path(), checkout.path(), "prompts"), checkout.path());
  }

  #[test]
  fn a_file_named_like_a_served_directory_does_not_make_a_release() {
    let release = directory_with(&[]);
    std::fs::write(release.path().join("prompts"), "not a directory").unwrap();
    let checkout = directory_with(&["prompts"]);

    assert_eq!(served_root(release.path(), checkout.path(), "prompts"), checkout.path());
  }
}
