//! Records on a run's record the keys that its raw output names. A feature registers the reader that finds the keys
//! in one line (`RuntimeHooks::output_keys`); every follow of a run's output hands its lines to a
//! [`KeyRecorder`]. A failed write is logged and the run goes on.

use std::io::{self, BufRead, BufReader, ErrorKind, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

use charliebot_store::Store;

/// The keys that one raw output line names, or none. It runs on every line of every run, so its common answer must
/// be cheap.
pub type OutputKeysFn = fn(&[u8]) -> Vec<String>;

/// The recorder of one run's output.
#[derive(Clone)]
pub struct KeyRecorder {
  read_keys: OutputKeysFn,
  store: Arc<Store>,
  session_id: String,
  run_id: String,
}

impl KeyRecorder {
  pub fn new(read_keys: OutputKeysFn, store: Arc<Store>, session_id: &str, run_id: &str) -> Self {
    Self { read_keys, store, session_id: session_id.to_string(), run_id: run_id.to_string() }
  }

  /// Record what one complete raw line names.
  pub async fn observe(&self, line: &[u8]) {
    let keys = (self.read_keys)(line);
    if !keys.is_empty() {
      self.record(keys).await;
    }
  }

  /// Record what the complete lines of `raw_path` from byte `offset` on name, for output that no follow may read:
  /// what a run wrote while no server followed it. A missing log holds nothing.
  pub async fn catch_up(&self, raw_path: &Path, offset: u64) {
    let (path, read_keys) = (raw_path.to_path_buf(), self.read_keys);
    let found = tokio::task::spawn_blocking(move || keys_from(&path, offset, read_keys)).await;
    match found.map_err(io::Error::other).and_then(|found| found) {
      Ok(keys) if keys.is_empty() => {}
      Ok(keys) => self.record(keys).await,
      Err(error) => {
        tracing::warn!(log = %raw_path.display(), %error, "run_output_keys_unread");
      }
    }
  }

  async fn record(&self, keys: Vec<String>) {
    let written = self.store.record_output_keys(&self.session_id, &self.run_id, keys.clone()).await;
    if let Err(error) = written {
      tracing::error!(
        session_id = %self.session_id,
        run_id = %self.run_id,
        ?keys,
        %error,
        "run_output_keys_unrecorded"
      );
    }
  }
}

fn keys_from(path: &Path, offset: u64, read_keys: OutputKeysFn) -> io::Result<Vec<String>> {
  let mut file = match std::fs::File::open(path) {
    Ok(file) => file,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => return Err(error),
  };
  file.seek(SeekFrom::Start(offset))?;
  let mut reader = BufReader::new(file);
  let mut keys = Vec::new();
  let mut line = Vec::new();
  // A line with no newline is still being written: a cut id would read as another job's.
  while reader.read_until(b'\n', &mut line)? > 0 && line.ends_with(b"\n") {
    keys.extend(read_keys(&line));
    line.clear();
  }
  Ok(keys)
}
