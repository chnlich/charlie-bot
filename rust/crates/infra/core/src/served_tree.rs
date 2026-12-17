//! The served tree: the rule files and web files that a server reads, each from its release directory when the release
//! holds the top-level directory of its repository path, and from the checkout otherwise.
//!
//! scripts/release.sh installs a commit's `web/`, `prompts/` and `skills/` trees beside its binaries, at the
//! repository's own paths, under checksums. A server that runs from such a release directory reads each of those
//! directories from it, so a checkout or a pull in the runtime clone leaves what the server reads as it is until
//! the next switch. The decision is made per top-level directory: a release that holds only `web/`, as an older
//! release.sh installs it, serves its web files from the release and its prompts from the checkout. A process that
//! runs from anywhere else, such as a development build or a test binary, reads the checkout.

use std::path::{Path, PathBuf};

/// The root that serves the files under the top-level directory `top`: `release_dir` when it holds `top` as a
/// directory, and `checkout` otherwise.
pub fn served_root(release_dir: &Path, checkout: &Path, top: &str) -> PathBuf {
  if release_dir.join(top).is_dir() { release_dir.to_path_buf() } else { checkout.to_path_buf() }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn directory_with(tops: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for top in tops {
      std::fs::create_dir(dir.path().join(top)).unwrap();
    }
    dir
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
  fn a_release_holding_every_top_level_directory_serves_all_of_them() {
    let release = directory_with(&["prompts", "skills", "web"]);
    let checkout = directory_with(&["prompts", "skills", "web"]);

    for top in ["prompts", "skills", "web"] {
      assert_eq!(served_root(release.path(), checkout.path(), top), release.path(), "{top}");
    }
  }

  #[test]
  fn a_directory_without_a_release_serves_the_checkout() {
    let not_a_release = directory_with(&[]);
    let checkout = directory_with(&["prompts"]);

    assert_eq!(served_root(not_a_release.path(), checkout.path(), "prompts"), checkout.path());
  }

  #[test]
  fn a_file_named_like_a_top_level_directory_does_not_make_a_release() {
    let release = directory_with(&[]);
    std::fs::write(release.path().join("prompts"), "not a directory").unwrap();
    let checkout = directory_with(&["prompts"]);

    assert_eq!(served_root(release.path(), checkout.path(), "prompts"), checkout.path());
  }
}
