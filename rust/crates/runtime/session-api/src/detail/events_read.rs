//! The reads the events answers take from the events file's handle, and the store-error answer of the session detail
//! routes. This module imports nothing from `detail`, so `detail` and its events submodules can all import it.

use std::fs::{File, Metadata};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;

use axum::response::Response;
use bytes::Bytes;
use charliebot_compat::static_files::file_identity_etag;
use charliebot_store::{StoreError, StoreResult, path_error};

pub(super) fn store_error(error: StoreError) -> Response {
  crate::route_support::store_error(error)
}

#[cfg(test)]
thread_local! {
  /// The bytes that events reads have taken from files on this thread. A test resets it before a request and reads
  /// it back after, so reads on other test threads do not count into that request.
  pub(super) static BYTES_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The handle's current length must be at least `size`, the length its fstat named. A shorter file fails with `path`
/// and both lengths. Each read of `size` bytes calls this before it reads, so a shrunk file fails the answer
/// instead of serving bytes under the fstat's tag.
fn ensure_handle_holds(path: &Path, file: &File, size: u64) -> StoreResult<()> {
  let held = file.metadata().map_err(|error| path_error(path, error))?.len();
  if held < size {
    return Err(path_error(path, format!("the file holds {held} bytes, its fstat said {size}")));
  }
  Ok(())
}

/// The whole-file read: exactly `metadata.size()` bytes of `file` from its start, and the identity tag of that fstat.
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
  ensure_handle_holds(path, file, size)?;
  let capacity = usize::try_from(size).map_err(|_| {
    StoreError::new(format!("the events file of {size} bytes is too large to read"))
  })?;
  let mut bytes = Vec::with_capacity(capacity);
  // The handle's position is shared by every read through it, so each read starts at the file's first byte.
  let mut reader = file;
  reader.seek(SeekFrom::Start(0)).map_err(|error| path_error(path, error))?;
  let read = reader.take(size).read_to_end(&mut bytes).map_err(|error| path_error(path, error))?;
  #[cfg(test)]
  BYTES_READ.with(|count| count.set(count.get() + read));
  if read as u64 != size {
    return Err(StoreError::new(format!(
      "the events file is shorter than its stat: read {read} of {size} bytes"
    )));
  }
  Ok((Bytes::from(bytes), file_identity_etag(metadata, precompressed)))
}

/// The bytes `[start, end)` of `file`, read from the handle at offset `start`. The handle must hold `size`, the length
/// of its fstat, and the caller keeps the range within `size`. A read that comes up short fails with its cause, and the
/// error names `path`.
pub(super) fn read_range(
  path: &Path,
  file: &File,
  size: u64,
  start: u64,
  end: u64,
) -> StoreResult<Bytes> {
  ensure_handle_holds(path, file, size)?;
  let len = usize::try_from(end - start).map_err(|error| path_error(path, error))?;
  let mut bytes = vec![0u8; len];
  file.read_exact_at(&mut bytes, start).map_err(|error| path_error(path, error))?;
  #[cfg(test)]
  BYTES_READ.with(|count| count.set(count.get() + len));
  Ok(Bytes::from(bytes))
}
