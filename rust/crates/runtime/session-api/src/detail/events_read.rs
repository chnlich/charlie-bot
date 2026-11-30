//! The read every events answer shares from the events file's handle, and the store-error answer of the session detail
//! routes. This module imports nothing from `detail`, so `detail` and its events submodules can all import it.

use std::fs::{File, Metadata};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use axum::response::Response;
use bytes::Bytes;
use charliebot_compat::static_files::file_identity_etag;
use charliebot_store::{StoreError, StoreResult, path_error};

pub(super) fn store_error(error: StoreError) -> Response {
  crate::route_support::store_error(error)
}

/// The read every events answer shares: exactly `metadata.size()` bytes of `file` from its start, and the identity tag
/// of that fstat.
///
/// The read stops at the fstat's size, so an append after the fstat stays out of the bytes, and the tag names the same
/// fstat. A file that holds fewer bytes than its fstat fails with the cause, since no answer may go out under a tag its
/// bytes do not match. `precompressed` selects the tag form of a `.br` sibling. An I/O failure names `path`.
pub(super) fn read_fstat(
  path: &Path,
  file: &File,
  metadata: &Metadata,
  precompressed: bool,
) -> StoreResult<(Bytes, String)> {
  let size = metadata.size();
  let capacity = usize::try_from(size)
    .map_err(|_| StoreError::new(format!("the events file of {size} bytes is too large to read")))?;
  let mut bytes = Vec::with_capacity(capacity);
  // The handle's position is shared by every read through it, so each read starts at the file's first byte.
  let mut reader = file;
  reader.seek(SeekFrom::Start(0)).map_err(|error| path_error(path, error))?;
  let read = reader.take(size).read_to_end(&mut bytes).map_err(|error| path_error(path, error))?;
  if read as u64 != size {
    return Err(StoreError::new(format!("the events file is shorter than its stat: read {read} of {size} bytes")));
  }
  Ok((Bytes::from(bytes), file_identity_etag(metadata, precompressed)))
}
