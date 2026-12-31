//! The disk-space facts of a local full-workspace compile. The needed free space starts at 30 GiB and is reduced by
//! the output Cargo can reuse, down to a 10 GiB floor. Output counts as reusable only when every input that decides
//! Cargo's fingerprints is older than it and the compile uses the workspace's default debug target directory.

use std::collections::{BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use crate::fsutil;

/// One gibibyte, the unit the refusal reports.
pub const GIB: u64 = 1 << 30;

/// The space a compile with no reusable output needs.
pub const FULL_COMPILE_NEED_BYTES: u64 = 30 * GIB;

/// The smallest space a compile needs, however much output it can reuse.
pub const MIN_COMPILE_NEED_BYTES: u64 = 10 * GIB;

/// How often a space wait reads the file system again.
pub const SPACE_POLL: Duration = Duration::from_secs(1);

/// The free space `reusable` bytes of reusable output leave: the full need less that output, never below the floor.
pub fn needed_bytes(reusable: u64) -> u64 {
  MIN_COMPILE_NEED_BYTES.max(FULL_COMPILE_NEED_BYTES.saturating_sub(reusable))
}

/// A free-space shortage, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortage {
  pub free: u64,
  pub needed: u64,
}

impl Shortage {
  /// The shortage as GiB values with one decimal, for a refusal or waiting notice.
  pub fn text(&self) -> String {
    format!(
      "{:.1} GiB free, {:.1} GiB needed",
      self.free as f64 / GIB as f64,
      self.needed as f64 / GIB as f64
    )
  }
}

/// One free-space reading. The error is the reading's own; a low reading is no error.
pub fn check_space(
  mut free: impl FnMut() -> io::Result<u64>,
  needed: u64,
) -> io::Result<Result<(), Shortage>> {
  let free = free()?;
  if free >= needed { Ok(Ok(())) } else { Ok(Err(Shortage { free, needed })) }
}

/// The checkout that holds `dir`: its nearest ancestor that has a `.git` entry.
pub fn checkout_root(dir: &Path) -> Option<PathBuf> {
  dir.ancestors().find(|ancestor| ancestor.join(".git").exists()).map(Path::to_path_buf)
}

/// The directory of `checkout`'s Cargo workspace.
pub fn cargo_workspace(checkout: &Path) -> PathBuf {
  checkout.join("rust")
}

/// The default build directory of `checkout`'s Cargo workspace.
pub fn cargo_target(checkout: &Path) -> PathBuf {
  cargo_workspace(checkout).join("target")
}

/// The target directory the command uses, as far as its direct arguments and environment state it. Without a stated
/// override this is the checkout's `rust/target`, or `cwd` outside a checkout.
pub fn build_dir(
  cwd: &Path,
  words: &[OsString],
  env: &dyn Fn(&str) -> Option<OsString>,
) -> PathBuf {
  if let Some(target) = target_dir_override(cwd, words, env) {
    return target;
  }
  checkout_root(cwd).map_or_else(|| cwd.to_path_buf(), |root| cargo_target(&root))
}

/// The free bytes an unprivileged writer can use on the file system that will hold `build_dir`.
pub fn free_build_space(build_dir: &Path) -> io::Result<u64> {
  fsutil::free_bytes(fsutil::nearest_existing(build_dir))
}

/// The allocated bytes of reusable workspace output for a command started in `cwd`, read through the process
/// environment. Any unreadable fact and every non-default compile input makes the output count as nothing.
pub fn reusable_size(cwd: &Path, words: &[OsString]) -> u64 {
  let sysroot = checkout_root(cwd).and_then(|root| rustc_sysroot(&cargo_workspace(&root)));
  reusable_size_with(cwd, words, &|name| std::env::var_os(name), sysroot.as_deref())
}

/// [`reusable_size`] with its environment and active rustc sysroot given by the caller. Tests use this entry point so
/// no free-space or toolchain fact is read from the host.
pub fn reusable_size_with(
  cwd: &Path,
  words: &[OsString],
  env: &dyn Fn(&str) -> Option<OsString>,
  sysroot: Option<&Path>,
) -> u64 {
  if compile_bypasses_default_target(words, env) {
    return 0;
  }
  let Some(root) = checkout_root(cwd) else { return 0 };
  let rust = cargo_workspace(&root);
  let Some(sysroot) = sysroot else { return 0 };
  let Some(cargo_home) = cargo_home(words, env) else { return 0 };
  let required =
    [rust.join("Cargo.toml"), rust.join("Cargo.lock"), sysroot.join("bin").join("rustc")];
  let optional = ["rust-toolchain.toml", "rust-toolchain"]
    .iter()
    .flat_map(|name| [root.join(name), rust.join(name)])
    .chain(cargo_config_paths(&rust, &cargo_home));
  let mut newest = SystemTime::UNIX_EPOCH;
  let read_modified = |input: &Path, required: bool| -> Option<SystemTime> {
    match fs::symlink_metadata(input) {
      Ok(_) => {}
      Err(error) if error.kind() == ErrorKind::NotFound && !required => {
        return Some(SystemTime::UNIX_EPOCH);
      }
      Err(_) => return None,
    }
    let metadata = match fs::metadata(input) {
      Ok(metadata) if metadata.is_file() => metadata,
      _ => return None,
    };
    metadata.modified().ok()
  };
  for input in required {
    let Some(modified) = read_modified(&input, true) else { return 0 };
    newest = newest.max(modified);
  }
  for input in optional {
    let Some(modified) = read_modified(&input, false) else { return 0 };
    newest = newest.max(modified);
  }
  allocated_since(&cargo_target(&root).join("debug"), newest).unwrap_or(0)
}

/// The active toolchain's sysroot, as rustup resolves it for `rust_dir`. The command runs in that directory so a
/// toolchain file of the checkout applies.
pub fn rustc_sysroot(rust_dir: &Path) -> Option<PathBuf> {
  let output =
    Command::new("rustc").args(["--print", "sysroot"]).current_dir(rust_dir).output().ok()?;
  if !output.status.success() {
    return None;
  }
  let text = String::from_utf8(output.stdout).ok()?;
  let path = PathBuf::from(text.trim());
  if path.as_os_str().is_empty() { None } else { Some(path) }
}

/// Whether the words or environment make the default debug output irrelevant to this compile.
fn compile_bypasses_default_target(
  words: &[OsString],
  env: &dyn Fn(&str) -> Option<OsString>,
) -> bool {
  // A shell script hides the compile's real arguments inside one word, so its inputs cannot be read here.
  let shell = words.iter().any(|word| {
    word
      .to_str()
      .and_then(|word| word.rsplit('/').next())
      .is_some_and(|name| matches!(name, "bash" | "dash" | "ksh" | "sh" | "zsh"))
  });
  shell
    || words.iter().any(|word| {
      word == OsStr::new("--release")
        || word == OsStr::new("--target-dir")
        || word.to_string_lossy().starts_with("--target-dir=")
        || (word.to_string_lossy().starts_with('+') && word.len() > 1)
    })
    || env_or_assignment("CARGO_TARGET_DIR", words, env).is_some()
    || env_or_assignment("RUSTFLAGS", words, env).is_some()
    || env_or_assignment("CARGO_ENCODED_RUSTFLAGS", words, env).is_some()
}

/// The explicit target directory the command states, with the last setting winning as Cargo's environment does.
fn target_dir_override(
  cwd: &Path,
  words: &[OsString],
  env: &dyn Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
  let mut target = env_or_assignment("CARGO_TARGET_DIR", words, env).map(PathBuf::from);
  let mut index = 0;
  while index < words.len() {
    let word = &words[index];
    if word == OsStr::new("--target-dir") {
      if let Some(value) = words.get(index + 1) {
        target = Some(PathBuf::from(value));
        index += 1;
      }
    } else if let Some(value) = word.to_string_lossy().strip_prefix("--target-dir=") {
      target = Some(PathBuf::from(value));
    }
    index += 1;
  }
  target
    .filter(|path| !path.as_os_str().is_empty())
    .map(|path| if path.is_absolute() { path } else { cwd.join(path) })
}

/// The Cargo home the command uses, or the process's default `$HOME/.cargo`.
fn cargo_home(words: &[OsString], env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
  env_or_assignment("CARGO_HOME", words, env)
    .map(PathBuf::from)
    .or_else(|| env("HOME").map(|home| PathBuf::from(home).join(".cargo")))
    .filter(|path| !path.as_os_str().is_empty())
}

/// The value of `name` in the environment or in a `NAME=value` word. The word form covers `env` and wrapper commands,
/// whose assignments reach their child.
fn env_or_assignment(
  name: &str,
  words: &[OsString],
  env: &dyn Fn(&str) -> Option<OsString>,
) -> Option<OsString> {
  let prefix = format!("{name}=");
  words
    .iter()
    .filter_map(|word| word.to_str().and_then(|text| text.strip_prefix(&prefix)))
    .next_back()
    .map(OsString::from)
    .or_else(|| env(name))
}

/// Every Cargo configuration file Cargo reads for the Rust workspace: the chain from the workspace directory upward,
/// and the Cargo home. Both the extension-less legacy form and `config.toml` count.
fn cargo_config_paths(rust: &Path, cargo_home: &Path) -> Vec<PathBuf> {
  let mut paths = BTreeSet::new();
  for base in rust.ancestors() {
    paths.insert(base.join(".cargo").join("config.toml"));
    paths.insert(base.join(".cargo").join("config"));
  }
  paths.insert(cargo_home.join("config.toml"));
  paths.insert(cargo_home.join("config"));
  paths.into_iter().collect()
}

/// The allocated bytes of regular files under `dir` whose modification time is after `newest_input`. A hard-linked
/// inode counts once. A symbolic link is never followed.
fn allocated_since(dir: &Path, newest_input: SystemTime) -> io::Result<u64> {
  let mut total: u64 = 0;
  let mut inodes = HashSet::new();
  let mut pending = vec![dir.to_path_buf()];
  while let Some(path) = pending.pop() {
    let metadata = match fs::symlink_metadata(&path) {
      Ok(metadata) => metadata,
      Err(error) if error.kind() == ErrorKind::NotFound && path == *dir => return Ok(0),
      Err(error) => return Err(error),
    };
    let kind = metadata.file_type();
    if kind.is_symlink() {
      continue;
    }
    if kind.is_dir() {
      for entry in fs::read_dir(&path)? {
        pending.push(entry?.path());
      }
      continue;
    }
    if !kind.is_file() || metadata.modified()? <= newest_input {
      continue;
    }
    if inodes.insert((metadata.dev(), metadata.ino())) {
      total = total.saturating_add(metadata.blocks().saturating_mul(512));
    }
  }
  Ok(total)
}

#[cfg(test)]
mod tests {
  use std::ffi::CString;
  use std::os::unix::ffi::OsStrExt;

  use super::*;

  fn os(text: &str) -> OsString {
    OsString::from(text)
  }

  fn set_modified(path: &Path, seconds: i64) {
    let name = CString::new(path.as_os_str().as_bytes()).expect("the path holds no NUL");
    let time = libc::timespec { tv_sec: seconds, tv_nsec: 0 };
    let times = [time, time];
    // SAFETY: `name` is NUL-terminated and `times` points at two initialized timespec values for the call.
    assert_eq!(unsafe { libc::utimensat(libc::AT_FDCWD, name.as_ptr(), times.as_ptr(), 0) }, 0);
  }

  /// A checkout with the Rust workspace inputs at time 1000, and one target file at time 2000.
  fn checkout(root: &Path) -> (PathBuf, PathBuf) {
    let rust = root.join("rust");
    fs::create_dir_all(root.join(".git")).expect("the checkout marker is created");
    fs::create_dir_all(rust.join("target").join("debug")).expect("the target directory is created");
    fs::write(rust.join("Cargo.toml"), "[workspace]\n").expect("the manifest is written");
    fs::write(rust.join("Cargo.lock"), "version = 4\n").expect("the lockfile is written");
    let sysroot = root.join("sysroot");
    fs::create_dir_all(sysroot.join("bin")).expect("the sysroot is created");
    fs::write(sysroot.join("bin").join("rustc"), "rustc").expect("rustc is written");
    for input in
      [rust.join("Cargo.toml"), rust.join("Cargo.lock"), sysroot.join("bin").join("rustc")]
    {
      set_modified(&input, 1000);
    }
    let output = rust.join("target").join("debug").join("output");
    fs::write(&output, vec![0; 8192]).expect("the output is written");
    set_modified(&output, 2000);
    (rust, sysroot)
  }

  fn no_env(_: &str) -> Option<OsString> {
    None
  }

  fn measured(root: &Path) -> u64 {
    let (rust, sysroot) = checkout(root);
    let home = |name: &str| (name == "HOME").then(|| root.join("home").into_os_string());
    reusable_size_with(&rust, &[], &home, Some(&sysroot))
  }

  #[test]
  fn the_needed_space_is_the_full_need_less_reusable_output_down_to_the_floor() {
    assert_eq!(needed_bytes(0), 30 * GIB);
    assert_eq!(needed_bytes(12 * GIB), 18 * GIB);
    assert_eq!(needed_bytes(25 * GIB), 10 * GIB);
    assert_eq!(needed_bytes(30 * GIB), 10 * GIB);
  }

  #[test]
  fn newer_debug_output_counts_once_per_inode_and_old_output_does_not_count() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let root = directory.path().join("checkout");
    let size = measured(&root);
    assert!(size >= 8192, "the newer output counts: {size}");
    let (rust, sysroot) = (root.join("rust"), root.join("sysroot"));
    let output = rust.join("target").join("debug").join("output");
    let link = rust.join("target").join("debug").join("output-link");
    fs::hard_link(&output, &link).expect("the hard link is created");
    let home = |name: &str| (name == "HOME").then(|| root.join("home").into_os_string());
    assert_eq!(
      reusable_size_with(&rust, &[], &home, Some(&sysroot)),
      size,
      "the second name of the inode adds nothing"
    );
    set_modified(&output, 500);
    assert_eq!(
      reusable_size_with(&rust, &[], &home, Some(&sysroot)),
      0,
      "old output is not reusable"
    );
  }

  #[test]
  fn a_newer_cargo_config_makes_output_not_reusable() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let root = directory.path().join("checkout");
    assert!(measured(&root) > 0);
    let rust = root.join("rust");
    let config = root.join(".cargo").join("config.toml");
    fs::create_dir_all(config.parent().expect("the config has a parent"))
      .expect("the config directory is created");
    let broken = root.join(".cargo").join("config");
    std::os::unix::fs::symlink(root.join("missing"), &broken).expect("the broken link is created");
    let home = |name: &str| (name == "HOME").then(|| root.join("home").into_os_string());
    assert_eq!(
      reusable_size_with(&rust, &[], &home, Some(&root.join("sysroot"))),
      0,
      "an unreadable Cargo config makes the output not reusable"
    );
    fs::remove_file(&broken).expect("the broken link is removed");
    fs::write(&config, "[build]\n").expect("the config is written");
    set_modified(&config, 3000);
    let home = |name: &str| (name == "HOME").then(|| root.join("home").into_os_string());
    assert_eq!(
      reusable_size_with(&rust, &[], &home, Some(&root.join("sysroot"))),
      0,
      "the output predates the config change"
    );
    set_modified(&config, 1000);
    set_modified(&root.join("sysroot").join("bin").join("rustc"), 3000);
    assert_eq!(
      reusable_size_with(&rust, &[], &home, Some(&root.join("sysroot"))),
      0,
      "the output predates the active rustc"
    );
  }

  #[test]
  fn a_toolchain_file_of_the_checkout_is_an_input() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let root = directory.path().join("checkout");
    assert!(measured(&root) > 0);
    let toolchain = root.join("rust-toolchain.toml");
    fs::write(&toolchain, "[toolchain]\n").expect("the toolchain file is written");
    set_modified(&toolchain, 3000);
    let home = |name: &str| (name == "HOME").then(|| root.join("home").into_os_string());
    assert_eq!(
      reusable_size_with(&root.join("rust"), &[], &home, Some(&root.join("sysroot"))),
      0,
      "the output predates the checkout's toolchain file"
    );
    set_modified(&toolchain, 1000);
    assert!(
      reusable_size_with(&root.join("rust"), &[], &home, Some(&root.join("sysroot"))) > 0,
      "output newer than it counts"
    );
  }

  #[test]
  fn non_default_compile_inputs_make_output_not_reusable() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let root = directory.path().join("checkout");
    assert!(measured(&root) > 0);
    let rust = root.join("rust");
    let sysroot = root.join("sysroot");
    let home = |name: &str| (name == "HOME").then(|| root.join("home").into_os_string());
    for words in [
      vec![os("cargo"), os("test"), os("--release")],
      vec![os("cargo"), os("test"), os("--target-dir"), os("elsewhere")],
      vec![os("cargo"), os("+stable"), os("test")],
    ] {
      assert_eq!(reusable_size_with(&rust, &words, &home, Some(&sysroot)), 0, "{words:?}");
    }
    for shell in [
      vec![os("bash"), os("-c"), os("cargo test --workspace")],
      vec![os("env"), os("CPATH=/usr/include"), os("bash"), os("-c"), os("cargo test")],
    ] {
      assert_eq!(
        reusable_size_with(&rust, &shell, &home, Some(&sysroot)),
        0,
        "a shell script's compile inputs cannot be read: {shell:?}"
      );
    }
    let rustflags = |name: &str| (name == "RUSTFLAGS").then(|| os("-Ctarget-cpu=native"));
    assert_eq!(reusable_size_with(&rust, &[], &rustflags, Some(&sysroot)), 0);
  }

  #[test]
  fn the_build_dir_is_the_stated_target_or_the_checkout_target() {
    let directory = tempfile::tempdir().expect("the test directory is created");
    let root = directory.path().join("checkout");
    let (rust, _) = checkout(&root);
    assert_eq!(build_dir(&rust, &[], &no_env), root.join("rust").join("target"));
    let words = vec![os("cargo"), os("test"), os("--target-dir"), os("elsewhere")];
    assert_eq!(build_dir(&rust, &words, &no_env), rust.join("elsewhere"));
  }
}
