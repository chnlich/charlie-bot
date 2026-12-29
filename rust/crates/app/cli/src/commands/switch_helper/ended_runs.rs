//! The run records a live-run scan has already read as ended, kept in `state/switch_ended_runs` so that the next scan
//! does not read them again. A switch scans three times, and a home keeps every run it ever had, so nearly all records
//! a scan would read ended long ago.
//!
//! Only the ended verdict is kept, because it is the one that cannot change: every writer of a run record reads it,
//! changes it and writes it back, so a record's `ended_at` is never cleared, and a run id is registered once. A record
//! with no `ended_at` is read by every scan. A kept row names the run directory and its inode, so a directory that was
//! replaced or copied in (a restored home) is read again. A kept record is not opened again, so damage to an ended
//! run's record after a scan read it no longer stops a later switch. The file carries a digest of its rows: a missing,
//! torn or edited file keeps nothing, and the scan reads every record.
//!
//! The switch `USE_SWITCH_SCAN_CACHE` turns the file off: the scan then neither reads nor writes it.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use charliebot_core::env_switch;
use charliebot_core::fsutil;
use charliebot_core::home::switch_ended_runs_path;
use charliebot_core::text_repr::sha256_hex;

/// The environment switch for the file.
const USE_SWITCH_SCAN_CACHE: &str = "USE_SWITCH_SCAN_CACHE";

/// The first word of the file's header line. A file of another format keeps nothing.
const FORMAT: &str = "1";

/// One ended run: the session's directory name, the run's directory name, and that directory's inode.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EndedRun {
  pub session: String,
  pub run: String,
  pub inode: u64,
}

/// The rows the home's file holds, and where the next rows go. Both are empty when the switch is off.
pub struct EndedRuns {
  path: Option<PathBuf>,
  rows: HashMap<String, HashMap<String, u64>>,
  count: usize,
}

impl EndedRuns {
  /// The rows of `home`'s file. A file that cannot serve is logged and keeps nothing.
  pub fn read(home: &Path) -> Self {
    let path =
      env_switch::on_unless_off(USE_SWITCH_SCAN_CACHE).then(|| switch_ended_runs_path(home));
    let mut ended = Self { path, rows: HashMap::new(), count: 0 };
    let Some(path) = &ended.path else {
      return ended;
    };
    let text = match fs::read_to_string(path) {
      Ok(text) => text,
      Err(error) if error.kind() == ErrorKind::NotFound => return ended,
      Err(error) => {
        eprintln!("home scan: every record is read: cannot read {}: {error}", path.display());
        return ended;
      }
    };
    let Some(rows) = parse(&text) else {
      eprintln!("home scan: every record is read: {} is damaged", path.display());
      return ended;
    };
    for row in rows {
      ended.count += usize::from(
        ended.rows.entry(row.session).or_default().insert(row.run, row.inode).is_none(),
      );
    }
    ended
  }

  /// Whether ended runs are kept: the switch is on and the file has a path.
  pub fn keeps(&self) -> bool {
    self.path.is_some()
  }

  /// Whether an earlier scan read this run directory's record as ended.
  pub fn holds(&self, session: &str, run: &str, inode: u64) -> bool {
    self.rows.get(session).and_then(|runs| runs.get(run)) == Some(&inode)
  }

  /// Keep `rows`, every ended run this scan saw: the ones the file served and the ones it read. The file is rewritten
  /// only when the set changed. A failed write costs the next scan its shortcut and nothing else, so it is logged.
  pub fn write(&self, mut rows: Vec<EndedRun>) {
    let Some(path) = &self.path else {
      return;
    };
    let unchanged = rows.len() == self.count
      && rows.iter().all(|row| self.holds(&row.session, &row.run, row.inode));
    if unchanged {
      return;
    }
    rows.sort();
    let mut body = String::new();
    for row in &rows {
      writeln!(body, "{}\t{}\t{}", row.session, row.run, row.inode).expect("a string takes writes");
    }
    let text = format!("{FORMAT} {}\n{body}", sha256_hex(&body));
    let written = path
      .parent()
      .map_or(Ok(()), fs::create_dir_all)
      .and_then(|()| fsutil::atomic_write_text_renamed(path, &text));
    if let Err(error) = written {
      eprintln!("home scan: cannot write {}: {error}", path.display());
    }
  }
}

/// The rows of a file whose header names this format and the digest of the rows, or `None`.
fn parse(text: &str) -> Option<Vec<EndedRun>> {
  let (header, body) = text.split_once('\n')?;
  let (format, digest) = header.split_once(' ')?;
  if format != FORMAT || digest != sha256_hex(body) {
    return None;
  }
  body
    .lines()
    .map(|line| {
      let mut fields = line.split('\t');
      let row = EndedRun {
        session: fields.next()?.to_string(),
        run: fields.next()?.to_string(),
        inode: fields.next()?.parse().ok()?,
      };
      fields.next().is_none().then_some(row)
    })
    .collect()
}
