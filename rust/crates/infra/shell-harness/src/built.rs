//! The currency of a workspace binary that the running test's cargo command may not have built.
//!
//! `cargo test -p` and `cargo nextest run -p` build only the selected packages' own binaries, and a target directory
//! keeps every other binary from earlier commands. Cargo alone knows whether such a file matches the tree, so a file
//! older than anything in the tree goes to `cargo build`, which rebuilds it or finds it current. A marker beside the
//! binary records that answer, so the next call asks cargo only after the tree changes again.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use charliebot_core::compile_queue;
use tempfile::NamedTempFile;

/// The prefixes of the variables that cargo sets for one package's test process.
const PACKAGE_VARIABLES: [&str; 5] =
  ["CARGO_BIN_EXE_", "CARGO_CRATE_", "CARGO_MANIFEST_", "CARGO_PKG_", "OUT_DIR"];

/// The binary `name` of the tree at `repository`, in the profile directory `profile` (such as `target/debug`).
///
/// A profile directory without cargo's `.fingerprint` holds an unpacked test archive, as CI's integration shards do:
/// its binaries came with the tests, and nothing is built there.
pub(crate) fn current_binary(repository: &Path, profile: &Path, name: &str) -> PathBuf {
  let binary = profile.join(name);
  let profile_name =
    profile.file_name().and_then(OsStr::to_str).expect("the profile directory name");
  let mut arguments = vec!["build", "--locked", "--workspace", "--bin", name];
  match profile_name {
    "debug" => {}
    "release" => arguments.push("--release"),
    other => arguments.extend(["--profile", other]),
  }
  let command = format!("cargo {}", arguments.join(" "));
  if !profile.join(".fingerprint").is_dir() {
    assert!(
      binary.is_file(),
      "{name} is not in {}: build it from rust/ with `{command}`",
      profile.display()
    );
    return binary;
  }
  let marker = profile.join(format!("{name}.current"));
  let target = profile.parent().expect("the profile directory lies in the target directory");
  if binary.is_file()
    && !changed_since(repository, target, modified(&binary).max(modified(&marker)))
  {
    return binary;
  }
  // Staged before cargo reads the tree, so a file edited during the build is newer than the marker.
  let staged = NamedTempFile::new_in(profile).expect("stage the marker of a current binary");
  let mut cargo = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
  // Cargo describes the test's own package to the test process. A build script that tracks those variables (ring's
  // does) would rebuild itself and everything above it on each switch between this build and one from a shell.
  for (key, _) in env::vars_os() {
    if key
      .to_str()
      .is_some_and(|key| PACKAGE_VARIABLES.iter().any(|prefix| key.starts_with(prefix)))
    {
      cargo.env_remove(&key);
    }
  }
  let status = cargo
    .args(&arguments)
    .arg("--target-dir")
    .arg(target)
    .current_dir(compile_queue::cargo_workspace(repository))
    .status()
    .unwrap_or_else(|error| panic!("cannot run `{command}` to build {name}: {error}"));
  assert!(
    status.success(),
    "{name} may be older than the tree, and `{command}` (from rust/) failed with {status}"
  );
  staged.persist(&marker).unwrap_or_else(|error| panic!("write {}: {error}", marker.display()));
  binary
}

/// The modification time of `path`, or none when it does not exist.
fn modified(path: &Path) -> Option<SystemTime> {
  fs::metadata(path).and_then(|metadata| metadata.modified()).ok()
}

/// Whether a file under `directory` is newer than `since`. Build outputs and hidden entries are no build inputs.
fn changed_since(directory: &Path, target: &Path, since: Option<SystemTime>) -> bool {
  // An entry that a running process removes during the walk is skipped: a removed build input comes with an edit of
  // the file that named it.
  let Ok(entries) = fs::read_dir(directory) else { return false };
  entries.filter_map(Result::ok).any(|entry| {
    let name = entry.file_name();
    let name = name.to_string_lossy();
    if name.starts_with('.') || name == "target" || name == "node_modules" || entry.path() == target
    {
      return false;
    }
    let Ok(metadata) = entry.metadata() else { return false };
    if metadata.is_dir() {
      changed_since(&entry.path(), target, since)
    } else {
      metadata.modified().ok() > since
    }
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs::File;
  use std::time::Duration;

  /// A binary left over from an earlier tree must reach cargo, and only a change to the tree sends it there.
  #[test]
  fn a_binary_older_than_a_tree_file_is_not_taken_as_current() {
    let tree = tempfile::tempdir().expect("a temporary tree");
    let target = tree.path().join("out");
    fs::create_dir_all(tree.path().join("rust/src")).expect("the source directory");
    fs::create_dir_all(&target).expect("the target directory");
    let built = SystemTime::now();
    let write = |path: PathBuf, at: SystemTime| {
      File::create(&path).and_then(|file| file.set_modified(at)).expect("a file with a set time");
    };
    write(tree.path().join("rust/src/lib.rs"), built - Duration::from_secs(60));
    // The build's own outputs are newer than the binary and are no inputs.
    write(target.join("output"), built + Duration::from_secs(60));
    assert!(!changed_since(tree.path(), &target, Some(built)));
    write(tree.path().join("rust/src/lib.rs"), built + Duration::from_secs(60));
    assert!(changed_since(tree.path(), &target, Some(built)));
  }
}
