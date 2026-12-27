//! The `xattr` verb: the value of one extended attribute of one path, read with libc `getxattr`.
//!
//! `scripts/release/trial-oomd.sh` reads `user.oomd_avoid` on its probe scope's cgroup through this verb. A missing
//! attribute and any other failure each exit non-zero with a line that names its case, so the caller can tell an unset
//! attribute from a failed read.

use std::ffi::CString;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Dispatch of `release-helper xattr PATH NAME`: prints the value and a newline, or returns the failure line.
pub(super) fn xattr_verb(args: &[String]) -> Result<i32, String> {
  let [path, name] = args else {
    return Err("xattr: expected PATH NAME".to_string());
  };
  let value = read_value(Path::new(path), name)?;
  let mut stdout = io::stdout();
  stdout
    .write_all(&value)
    .and_then(|()| writeln!(stdout))
    .map_err(|error| format!("xattr: writing the value of {name} on {path}: {error}"))?;
  Ok(0)
}

/// Reads the extended attribute `name` of `path`. A missing attribute and any other `getxattr` failure each return a
/// line that names its case.
fn read_value(path: &Path, name: &str) -> Result<Vec<u8>, String> {
  let c_path = CString::new(path.as_os_str().as_bytes())
    .map_err(|error| format!("{}: {error}", path.display()))?;
  let c_name = CString::new(name).map_err(|error| format!("{name}: {error}"))?;
  // SAFETY: both strings are NUL-terminated and outlive the call. A null buffer with size 0 asks only for the length.
  let length = unsafe { libc::getxattr(c_path.as_ptr(), c_name.as_ptr(), std::ptr::null_mut(), 0) };
  if length < 0 {
    return Err(failure(path, name, io::Error::last_os_error()));
  }
  let mut value = vec![0u8; length as usize];
  // SAFETY: both strings are NUL-terminated and outlive the call, and `value` is valid for `value.len()` bytes, the
  // most that getxattr writes into it.
  let read = unsafe {
    libc::getxattr(c_path.as_ptr(), c_name.as_ptr(), value.as_mut_ptr().cast(), value.len())
  };
  if read < 0 {
    return Err(failure(path, name, io::Error::last_os_error()));
  }
  value.truncate(read as usize);
  Ok(value)
}

/// The failure line for a `getxattr` error: ENODATA is a missing attribute, and any other error names the failed call.
fn failure(path: &Path, name: &str, error: io::Error) -> String {
  if error.raw_os_error() == Some(libc::ENODATA) {
    format!("missing attribute: {name} on {} (ENODATA)", path.display())
  } else {
    format!("getxattr {name} on {} failed: {error}", path.display())
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::PathBuf;

  use tempfile::TempDir;

  use super::*;

  /// The name of the attribute that the tests set and read: a user attribute, as the release scripts read one.
  const TEST_ATTRIBUTE: &str = "user.charliebot-xattr-verb-test";

  /// Sets `name` to `value` on `path`.
  fn set_user_attribute(path: &Path, name: &str, value: &[u8]) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes()).expect("a path without NUL");
    let c_name = CString::new(name).expect("an attribute name without NUL");
    // SAFETY: both strings are NUL-terminated and outlive the call, and `value` is valid for its length.
    let set = unsafe {
      libc::setxattr(c_path.as_ptr(), c_name.as_ptr(), value.as_ptr().cast(), value.len(), 0)
    };
    if set == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
  }

  /// A new empty file in `dir` whose attribute TEST_ATTRIBUTE is `value`. It returns None after printing a skip line
  /// when the filesystem of `dir` keeps no user extended attributes.
  fn file_with_attribute(dir: &TempDir, value: &[u8]) -> Option<PathBuf> {
    let path = dir.path().join("file");
    fs::write(&path, b"").expect("the test file");
    match set_user_attribute(&path, TEST_ATTRIBUTE, value) {
      Ok(()) => Some(path),
      Err(error) if error.raw_os_error() == Some(libc::ENOTSUP) => {
        eprintln!("skipped: {} keeps no user extended attributes ({error})", dir.path().display());
        None
      }
      Err(error) => panic!("set {TEST_ATTRIBUTE} on {}: {error}", path.display()),
    }
  }

  #[test]
  fn a_present_attribute_reads_its_value() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let Some(path) = file_with_attribute(&dir, b"1") else { return };

    assert_eq!(read_value(&path, TEST_ATTRIBUTE), Ok(b"1".to_vec()));
  }

  #[test]
  fn a_missing_attribute_fails_with_the_missing_attribute_line() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let Some(path) = file_with_attribute(&dir, b"1") else { return };

    let message = read_value(&path, "user.charliebot-xattr-verb-absent")
      .expect_err("a missing attribute fails");

    assert!(
      message.starts_with("missing attribute: user.charliebot-xattr-verb-absent on "),
      "{message}"
    );
  }

  #[test]
  fn a_failed_read_fails_with_the_getxattr_line() {
    let path = Path::new("/nonexistent/charliebot-xattr-verb-test");

    let message = read_value(path, TEST_ATTRIBUTE).expect_err("a path that does not exist fails");

    assert!(
      message.starts_with(&format!("getxattr {TEST_ATTRIBUTE} on /nonexistent/")),
      "{message}"
    );
  }
}
