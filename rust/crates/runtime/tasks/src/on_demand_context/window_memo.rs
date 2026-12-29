//! What a session's window delivered and read, kept in memory between turns. A turn reads the log back to the newest
//! event the previous turn saw, and reads a run's launch prompt again only when the file changed. A server restart drops
//! the memory, so the next turn walks back to the window's start once.
//!
//! The memory holds the window's distinct tool-read targets and delivery markers. A new conversation or a boundary drops
//! them, and [`Store::session_slot`] drops them with the session.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Context;
use charliebot_core::event_types::ASSISTANT;
use charliebot_core::off_worker::off_worker;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_store::Store;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::run_records::{LAUNCH_TEXT_FILENAME, RunRecord};

use super::read_events::{self, Candidate, ToolRead};
use super::state::{self, Form};

/// The session's slot.
#[derive(Default)]
struct WindowMemo(Mutex<Held>);

#[derive(Default)]
struct Held {
  /// The [`state::first_window_input`] the reads below were walked for.
  first_input: Option<String>,
  /// The newest event the last walk saw, where the next one stops.
  newest: Option<String>,
  from_window_start: bool,
  boundary_at: Option<UtcDateTime>,
  /// Each read target since the window start, with its latest event time; `None` when one of its events has no time.
  reads: BTreeMap<Candidate, Option<UtcDateTime>>,
  /// The deliveries in the launch prompt of each window run, with the file's identity when it was read.
  launches: HashMap<String, (FileMark, Vec<(String, Form)>)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileMark {
  inode: u64,
  len: u64,
  mtime: (i64, i64),
}

/// The deliveries and tool reads of the session's current window.
pub struct WindowRecord {
  pub deliveries: Vec<(String, Form)>,
  pub reads: Vec<ToolRead>,
}

pub fn read(store: &Store, meta: &SessionMetadata) -> anyhow::Result<WindowRecord> {
  let native_started = meta.cc_session_started_at;
  let native_id = meta.cc_session_id.as_deref();
  // A run of the window ended at or after the native start, or records no end. So the runs that ended before it, which
  // a long-lived session has by the thousand, stay unread.
  let runs = match native_started {
    Some(started) => {
      let facts = store.node_state(&meta.id)?;
      store.run_records_written_since(&meta.id, started, |run_id| {
        !facts.runs.has_terminal_fact(run_id)
      })?
    }
    None => store.list_run_records_sync(&meta.id)?,
  };
  let first_input = state::first_window_input(native_started, native_id, &runs);
  let slot = store.session_slot::<WindowMemo>(&meta.id);
  off_worker(|| {
    let mut held = slot.0.lock().expect("window memo mutex is not poisoned");
    held.advance(store, &meta.id, first_input)?;
    let window =
      state::window(held.boundary_at, held.from_window_start, native_started, native_id, runs);
    let deliveries = held.launch_deliveries(store, &meta.id, &window.runs)?;
    let reads = held
      .reads
      .iter()
      .filter(|(_, at)| window.cutoff.is_none_or(|cutoff| at.is_none_or(|at| at >= cutoff)))
      .filter_map(|(candidate, _)| read_events::resolve(candidate))
      .collect();
    Ok(WindowRecord { deliveries, reads })
  })
}

impl Held {
  /// Bring the reads and the latest boundary up to the log's end.
  fn advance(
    &mut self,
    store: &Store,
    session_id: &str,
    first_input: Option<String>,
  ) -> anyhow::Result<()> {
    let since = self.newest.as_deref().filter(|_| self.first_input == first_input);
    let read = store.load_window_facts_sync(
      session_id,
      &state::WINDOW_TYPES,
      first_input.as_deref(),
      since,
      state::is_boundary,
    )?;
    // The walk found nothing to add to, or passed the point where the last one ended: it stands alone.
    if !read.reached_since {
      self.reads.clear();
      self.boundary_at = None;
      self.from_window_start = read.from_window_start;
    }
    for event in &read.events {
      if state::is_boundary(event) {
        // Only the walk's oldest event can be a boundary, and everything held is older.
        self.reads.clear();
        self.from_window_start = true;
        self.boundary_at = Some(
          state::event_time(event)?
            .ok_or_else(|| anyhow::anyhow!("a context boundary event has no timestamp"))?,
        );
      } else if state::type_of(event) == Some(ASSISTANT) {
        let found = read_events::candidates(&event.to_value());
        if found.is_empty() {
          continue;
        }
        let at = state::event_time(event)?;
        for candidate in found {
          self
            .reads
            .entry(candidate)
            .and_modify(|held| *held = held.zip(at).map(|(held, at)| held.max(at)))
            .or_insert(at);
        }
      }
    }
    self.newest = read.newest;
    self.first_input = first_input;
    Ok(())
  }

  /// The deliveries recorded in the launch prompts of `runs`. A run whose launch prompt does not exist was never
  /// launched and delivered nothing.
  fn launch_deliveries(
    &mut self,
    store: &Store,
    session_id: &str,
    runs: &[RunRecord],
  ) -> anyhow::Result<Vec<(String, Form)>> {
    let mut kept = HashMap::new();
    let mut delivered = Vec::new();
    for run in runs {
      let path = store.run_dir(session_id, &run.id).join(LAUNCH_TEXT_FILENAME);
      let Some(mark) = file_mark(&path)? else { continue };
      let entry = match self.launches.remove(&run.id) {
        Some(entry) if entry.0 == mark => entry,
        _ => {
          let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
          (mark, state::markers_in(&text))
        }
      };
      delivered.extend(entry.1.iter().cloned());
      kept.insert(run.id.clone(), entry);
    }
    self.launches = kept;
    Ok(delivered)
  }
}

fn file_mark(path: &Path) -> anyhow::Result<Option<FileMark>> {
  match fs::metadata(path) {
    Ok(metadata) => Ok(Some(FileMark {
      inode: metadata.ino(),
      len: metadata.len(),
      mtime: (metadata.mtime(), metadata.mtime_nsec()),
    })),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
  }
}
