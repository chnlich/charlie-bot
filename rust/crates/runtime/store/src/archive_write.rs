//! The archive write of a recycle: the archived lines join their ISO week's archive file through one rename. The whole
//! file is written to a sibling and renamed over the old one, so a reader sees the old archive or the new one, never a
//! line that is only partly written.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use charliebot_core::fsutil;

use crate::{StoreResult, path_error};

/// Append `lines`, each followed by a newline, to the archive file at `path`, creating it when absent. The file is
/// replaced by a rename of a sibling that holds its old text and the new lines. The sibling takes the access bits that
/// a create gives under the process umask, as the live log's rewrite does.
pub(crate) fn append_archive_lines(path: &Path, lines: &[&str]) -> StoreResult<()> {
  let mut text = match fs::read_to_string(path) {
    Ok(text) => text,
    Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
    Err(error) => return Err(path_error(path, error)),
  };
  for line in lines {
    text.push_str(line);
    text.push('\n');
  }
  fsutil::atomic_write_text_renamed(path, &text).map_err(|error| path_error(path, error))
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::MetadataExt;
  use std::path::Path;

  use serde_json::Value;

  use crate::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
  use crate::task_tree::tests::make_store;

  /// The ids of the events in an archive file, in file order.
  fn archived_ids(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
      .unwrap()
      .lines()
      .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].as_str().unwrap().to_string())
      .collect()
  }

  /// A second recycle into a week whose archive file exists replaces that file by a rename, so the archive has a new
  /// inode and holds both recycles' events in order. An in-place append would keep the inode.
  #[tokio::test]
  async fn a_second_recycle_into_a_week_replaces_its_archive_by_rename() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let session_id = "archive-write-rename";
    let metadata = SessionMetadata::new(session_id, "archive write fixture", TaskProfile::Manager);
    let live = store.chat_events_path(session_id);
    std::fs::create_dir_all(live.parent().unwrap()).unwrap();
    std::fs::write(store.metadata_path(session_id), metadata.to_json_string(&[], true)).unwrap();
    let cutoff = UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap();

    std::fs::write(
      &live,
      concat!(
        "{\"id\": \"first\", \"timestamp\": \"2025-02-01T00:00:00+00:00\"}\n",
        "{\"id\": \"kept\", \"timestamp\": \"2025-02-05T00:00:00+00:00\"}\n",
      ),
    )
    .unwrap();
    let archive = store.archive_events_before(session_id, cutoff).await.unwrap().unwrap();
    let first_inode = std::fs::metadata(&archive).unwrap().ino();
    let control = home.path().join("umask-control");
    std::fs::File::create(&control).unwrap();
    let mode = |path: &Path| std::fs::metadata(path).unwrap().mode() & 0o777;
    assert_eq!(
      mode(&archive),
      mode(&control),
      "the archive takes the mode a create gives under the umask"
    );

    std::fs::write(
      &live,
      concat!(
        "{\"id\": \"second\", \"timestamp\": \"2025-02-02T00:00:00+00:00\"}\n",
        "{\"id\": \"kept\", \"timestamp\": \"2025-02-05T00:00:00+00:00\"}\n",
      ),
    )
    .unwrap();
    let again = store.archive_events_before(session_id, cutoff).await.unwrap().unwrap();

    assert_eq!(again, archive);
    assert_ne!(
      std::fs::metadata(&archive).unwrap().ino(),
      first_inode,
      "the recycle writes the archive by rename"
    );
    assert_eq!(archived_ids(&archive), vec!["first", "second"]);
  }
}
