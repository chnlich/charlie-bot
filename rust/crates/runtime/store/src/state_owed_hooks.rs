//! What a test of the owed rows reads: the rows against a log cut to its synced length, and what stays unsettled.

use std::path::Path;

use charliebot_state_db::FileMark;

use crate::Store;
use crate::lock::lock;

impl Store {
  /// The owed lines of session `id`'s committed rows in offset order, and the fact lines that a cut of its log to
  /// the synced length removes. The two are equal while the log's sync is held.
  pub fn owed_against_cut_for_test(&self, id: &str) -> (Vec<String>, Vec<String>) {
    self.owed.flush();
    let path = self.chat_events_path(id);
    let entry = self.events_cache_entry(id);
    // No append writes or queues while the session's lock is held.
    let _order = lock(&entry, "session event cache mutex");
    let synced = self.append_syncs.synced_len(&path) as usize;
    let log = std::fs::read(&path).unwrap_or_default();
    let cut = fact_lines(&log[synced.min(log.len())..]).collect();
    let mut owed: Vec<(u64, String)> = self
      .owed_rows_for_test(id)
      .iter()
      .flat_map(|row| row.text.split('\n'))
      .map(|entry| {
        let (offset, line) = entry.split_once(' ').expect("an owed entry starts with its offset");
        (offset.parse().expect("an owed offset is a number"), line.to_string())
      })
      .collect();
    owed.sort();
    (owed.into_iter().map(|(_, line)| line).collect(), cut)
  }

  /// The committed rows of session `id` with an owed text.
  pub fn owed_rows_for_test(&self, id: &str) -> Vec<charliebot_state_db::OwedRow> {
    let id = id.to_string();
    let db = self.state_db().expect("the state database opens");
    db.write(move |tx| tx.owed_rows(&id)).expect("the owed rows read")
  }

  /// Everything of session `id` that is not settled: an owed row, or a mark that differs from its file. The log's
  /// mark may stop short of chat content at the log's end, which needs no settle step.
  pub fn unsettled_for_test(&self, id: &str) -> Vec<String> {
    let db = self.state_db().expect("the state database opens");
    let mut found: Vec<String> =
      self.owed_rows_for_test(id).iter().map(|row| format!("owed {row:?}")).collect();
    let of = |path: &Path| FileMark::of(path).expect("the file's mark reads");
    let reader = db.reader();
    let session = reader.get_session(id).expect("the session row reads").expect("a session row");
    let log = self.chat_events_path(id);
    let bytes = std::fs::read(&log).unwrap_or_default();
    let agreed = session.log_sig.map_or(0, |mark| mark.size as usize);
    let short = agreed < bytes.len() && fact_lines(&bytes[agreed..]).next().is_none();
    if session.log_sig != of(&log) && !short {
      found.push(format!("log mark {:?} file {:?}", session.log_sig, of(&log)));
    }
    if session.meta_sig != of(&self.metadata_path(id)) {
      found.push(format!("meta mark {:?}", session.meta_sig));
    }
    for run in reader.session_runs(id).expect("the run rows read") {
      if run.file_sig != of(&self.run_metadata_path(id, &run.id)) {
        found.push(format!("run {} mark {:?}", run.id, run.file_sig));
      }
    }
    found
  }
}

/// The lines of `log` that are no chat content.
fn fact_lines(log: &[u8]) -> impl Iterator<Item = String> {
  String::from_utf8_lossy(log)
    .lines()
    .filter(|line| {
      let event: serde_json::Value = serde_json::from_str(line).expect("a log line parses");
      let kind = event["type"].as_str().unwrap_or_default();
      !crate::chat_event_type::is_chat_content(kind, event["content"].is_string())
    })
    .map(str::to_string)
    .collect::<Vec<_>>()
    .into_iter()
}
