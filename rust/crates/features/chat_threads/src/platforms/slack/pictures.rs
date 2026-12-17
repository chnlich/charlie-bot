//! The pictures a Slack thread reply attaches, and the checks that refuse a bad picture before anything posts. The upload
//! is `SlackClient::upload_file` and the share is `SlackClient::complete_upload`.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// The largest picture Slack takes in one file, in bytes: 1 GB, per Slack's help article "Add files to Slack". The
/// `files.getUploadURLExternal` reference names no per-file maximum.
pub(crate) const MAX_PICTURE_BYTES: u64 = 1_000_000_000;

/// The header bytes that identify a picture's format: the longest signature checked is WebP's twelve.
const HEADER_BYTES: u64 = 12;

/// Checks each of `paths` in order and refuses the first that fails. The refusal names the path and the reason, and
/// nothing is uploaded or posted for any of them.
pub(crate) fn check_pictures(paths: &[PathBuf]) -> Result<(), String> {
  paths.iter().try_for_each(|path| {
    check_picture(path).map_err(|reason| format!("picture {} refused: {reason}", path.display()))
  })
}

fn check_picture(path: &Path) -> Result<(), String> {
  let metadata = std::fs::metadata(path).map_err(|error| format!("it cannot be read: {error}"))?;
  if !metadata.is_file() {
    return Err("it is not a regular file".to_string());
  }
  if metadata.len() > MAX_PICTURE_BYTES {
    return Err(format!(
      "it is {} bytes, over Slack's limit of {MAX_PICTURE_BYTES} bytes",
      metadata.len()
    ));
  }
  let mut header = Vec::new();
  File::open(path)
    .and_then(|file| file.take(HEADER_BYTES).read_to_end(&mut header))
    .map_err(|error| format!("it cannot be read: {error}"))?;
  if is_picture(&header) {
    Ok(())
  } else {
    Err("it is not a PNG, JPEG, GIF or WebP image by its content".to_string())
  }
}

/// Whether `header` starts with the signature of a PNG, JPEG, GIF or WebP picture.
fn is_picture(header: &[u8]) -> bool {
  header.starts_with(b"\x89PNG\r\n\x1a\n")
    || header.starts_with(&[0xFF, 0xD8, 0xFF])
    || header.starts_with(b"GIF87a")
    || header.starts_with(b"GIF89a")
    || (header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WEBP".as_slice()))
}
