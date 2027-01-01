//! The answered page questions that the server keeps: one line of JSON each in `data/page_asks.jsonl` of the session
//! that owns the page, appended when the answer is ready. A line holds what the comment box may show, with secrets
//! already masked. The file lives and goes with its session directory.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use charliebot_core::{fsutil, ndjson};
use charliebot_store::layout;
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "page_asks.jsonl";
/// The file holds the operator's questions.
const FILE_MODE: u32 = 0o600;

/// Where the records of one page are.
#[derive(Debug)]
pub(super) struct PageRecords {
  file: PathBuf,
  /// The page's path inside its session directory, so a record outlives a move of the profile home.
  page: String,
}

/// One lookup that a run made, as the note under its answer shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Lookup {
  pub text: String,
  /// The file-server link of a file that was read.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub href: Option<String>,
}

/// The passage a question is about, as the page finds it again.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Passage {
  pub quote: String,
  /// The passage's section.
  pub context: String,
  /// The words before the passage, for a quote that repeats on the page.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub before: Option<String>,
  /// The passage's index among those with the same quote.
  pub occurrence: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Record {
  pub page: String,
  #[serde(flatten)]
  pub passage: Passage,
  pub question: String,
  pub answer: String,
  pub seconds: u64,
  pub lookups: Vec<Lookup>,
  /// RFC 3339, in UTC. The page knows an exchange it already holds by this value.
  pub answered_at: String,
}

impl PageRecords {
  /// The records of the page at `page`, a path inside `session_dir`.
  pub(super) fn new(session_dir: &Path, page: String) -> Self {
    Self { file: layout::data_dir(session_dir).join(FILE_NAME), page }
  }

  pub(super) fn page(&self) -> &str {
    &self.page
  }

  /// Appends `record`. It makes the session's `data` directory and never the session directory, so a question that
  /// ends after its session was deleted brings nothing back.
  pub(super) fn append(&self, record: &Record) -> io::Result<()> {
    let data = self.file.parent().expect("the record file is in a data directory");
    if let Err(error) = fs::create_dir(data)
      && error.kind() != ErrorKind::AlreadyExists
    {
      return Err(error);
    }
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    fsutil::append_line(&self.file, &line, FILE_MODE)?;
    Ok(())
  }

  /// The records of the page and of its older versions, in the order they were written. A line that does not read is
  /// skipped with a log entry.
  pub(super) fn read(&self) -> io::Result<Vec<Record>> {
    let bytes = match fs::read(&self.file) {
      Ok(bytes) => bytes,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
      Err(error) => return Err(error),
    };
    let mut records = Vec::new();
    for (index, line) in bytes.split(|byte| *byte == b'\n').enumerate() {
      let Some(text) = ndjson::line_text(line) else { continue };
      match serde_json::from_str::<Record>(&text) {
        Ok(record) if record.page == self.page || is_older_version(&record.page, &self.page) => {
          records.push(record);
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(
          file = %self.file.display(), line = index + 1, error = %error, "page_ask_record_unreadable"
        ),
      }
    }
    Ok(records)
  }
}

/// Whether `other` is `<slug>_v<m>.html` beside `page`, a `<slug>_v<n>.html` with m < n.
fn is_older_version(other: &str, page: &str) -> bool {
  match (version(other), version(page)) {
    (Some((other_stem, m)), Some((stem, n))) => other_stem == stem && m < n,
    _ => false,
  }
}

/// The path up to `_v<n>.html`, its directory included, and n.
fn version(page: &str) -> Option<(&str, u64)> {
  let (stem, number) = page.strip_suffix(".html")?.rsplit_once("_v")?;
  Some((stem, number.parse().ok()?))
}
