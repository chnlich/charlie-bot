use super::local_copy::{SourceCheckError, git_objects, output_text};
use sha1::digest::Output;
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt::LowerHex;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

fn blob_id<D: Digest>(bytes: &[u8]) -> String
where
  Output<D>: LowerHex,
{
  let mut hash = D::new();
  hash.update(format!("blob {}\0", bytes.len()));
  hash.update(bytes);
  format!("{:x}", hash.finalize())
}

// A separate clone may lack the task's base object. Read the tree from the task repository
// and hash the author's bytes directly, independent of the clone's index timestamps and filters.
pub(super) fn matches_base(
  repo: &Path,
  reference: &str,
  root: &Path,
  path: &str,
) -> Result<bool, SourceCheckError> {
  let tree = git_objects(repo, &["--literal-pathspecs", "ls-tree", "-rz", reference, "--", path])?;
  if !tree.status.success() || tree.stdout.is_empty() {
    return Ok(false);
  }
  let files = git_objects(
    root,
    &[
      "--literal-pathspecs",
      "ls-files",
      "-z",
      "--cached",
      "--others",
      "--exclude-standard",
      "--",
      path,
    ],
  )?;
  if !files.status.success() {
    return Err(SourceCheckError::Failed(output_text(&files.stderr)?.to_owned()));
  }
  let mut names: HashSet<_> = files.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()).collect();
  for row in tree.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
    let tab = row.iter().position(|&b| b == b'\t').expect("ls-tree separates names with a tab");
    let name = &row[tab + 1..];
    if !names.remove(name) || !row.starts_with(b"100") {
      return Ok(false);
    }
    let file = root.join(OsStr::from_bytes(name));
    if !file.symlink_metadata().is_ok_and(|m| m.is_file()) {
      return Ok(false);
    }
    let bytes = std::fs::read(&file)
      .map_err(|e| SourceCheckError::Failed(format!("read {}: {e}", file.display())))?;
    let id =
      output_text(&row[..tab])?.split_ascii_whitespace().next_back().expect("ls-tree object id");
    let actual = if id.len() == 64 { blob_id::<Sha256>(&bytes) } else { blob_id::<Sha1>(&bytes) };
    if actual != id {
      return Ok(false);
    }
  }
  Ok(names.is_empty())
}
