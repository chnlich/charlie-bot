//! The web replies of the synthetic manager sessions.
//!
//! A reply is the `web_reply` row that the live server appends for `charliebot web reply`
//! (`post_web_reply_with_identity` in `features/web_reply/src/reply.rs`): its type, its text as `content`, its visible
//! character count under `web_reply.chars`, and the `id` and `timestamp` that the store stamps on each appended event. The
//! line is written by the live writer's encoder (`charliebot_store::encode_line`), so its bytes are the live bytes.
//!
//! A reply sits ahead of the `master_done` line that closes its turn, so the For-you view shows it in the round whose
//! button group it carries. A log whose turns close no separator (a session under the turn threshold holds a filler
//! message and its checkpoint) takes one reply ahead of its last line. A reply takes the stamp of the line it precedes and
//! does not advance the event clock, so every other line keeps its bytes. A session's replies come from their own seeded
//! stream, so the generator's other draws do not change.
//!
//! Each manager session gets at least one reply. A turn after the session's first turn gets one with even odds. The
//! first reply is the longest whole-sentence reply within the 500-character budget, and the second carries markdown
//! links and a list, so each session that has two replies shows both forms. The generator writes no over-budget reply:
//! a live reply over the budget posts whole, and its readback sets `over_budget`.

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use anyhow::{Context, Result};
use charliebot_core::event_types::{MASTER_DONE, WEB_REPLY};
use charliebot_core::fsutil;
use charliebot_core::reply::REPLY_BUDGET_CHARS;
use charliebot_store::encode_line;
use charliebot_store::metadata::TaskProfile;
use charliebot_web_reply::visible_reply_chars;
use serde_json::{Value, json};

use crate::Language;
use crate::rng::Rng;
use crate::session::session_id;
use crate::text;

/// The chance that a turn after a session's first turn gets a reply.
const LATER_TURN_REPLY_ODDS: f64 = 0.5;
/// The labels of a reply's markdown links. Each link's URL names the reserved example domain.
pub(crate) const LINK_LABELS: [&str; 6] =
  ["build log", "review thread", "queue entry", "design note", "test report", "rollout plan"];

/// The form of a reply's text.
#[derive(Clone, Copy)]
enum Form {
  /// One sentence.
  Short,
  /// Two to four sentences.
  Medium,
  /// An intro, two links and a plain item in a list, and a closing sentence.
  Linked,
  /// Whole sentences within `REPLY_BUDGET_CHARS` visible characters.
  Longest,
}

/// The replies of one manager session, drawn in the order of its log.
pub(crate) struct ReplyStream {
  rng: Rng,
  language: Language,
  turns: u64,
  replies: u64,
}

impl ReplyStream {
  /// The reply stream of the manager session `id`.
  pub(crate) fn new(id: &str, language: Language) -> Self {
    Self { rng: Rng::new(fnv1a(id.as_bytes())), language, turns: 0, replies: 0 }
  }

  /// The reply row of the turn that the separator stamped `timestamp` closes, or `None` when the turn gets no reply.
  fn for_turn(&mut self, timestamp: &str) -> Result<Option<Value>> {
    let turn = self.turns;
    self.turns += 1;
    if turn > 0 && self.rng.unit() >= LATER_TURN_REPLY_ODDS {
      return Ok(None);
    }
    self.row(timestamp).map(Some)
  }

  /// The reply row stamped `timestamp`, in the next form of the session's replies.
  fn row(&mut self, timestamp: &str) -> Result<Value> {
    let form = match self.replies {
      0 => Form::Longest,
      1 => Form::Linked,
      _ => self.later_form(),
    };
    self.replies += 1;
    let content = match form {
      Form::Short => text::phrase(&mut self.rng, self.language).to_string(),
      Form::Medium => text::paragraph(&mut self.rng, self.language),
      Form::Linked => linked(&mut self.rng, self.language),
      Form::Longest => longest(&mut self.rng, self.language),
    };
    let id = session_id(&mut self.rng);
    web_reply_row(content, timestamp, id)
  }

  /// The form of a reply after the first two: mostly short or medium, with some linked and longest replies.
  fn later_form(&mut self) -> Form {
    let unit = self.rng.unit();
    if unit < 0.6 {
      Form::Short
    } else if unit < 0.85 {
      Form::Medium
    } else if unit < 0.95 {
      Form::Linked
    } else {
      Form::Longest
    }
  }
}

/// The `web_reply` row that `charliebot web reply` appends for `content`: its text, its visible character count, and
/// the `id` and `timestamp` that the store stamps on each appended event.
pub(crate) fn web_reply_row(content: String, timestamp: &str, id: String) -> Result<Value> {
  let chars = visible_reply_chars(&content)?;
  Ok(json!({
    "type": WEB_REPLY,
    "content": content,
    WEB_REPLY: {"chars": chars},
    "id": id,
    "timestamp": timestamp,
  }))
}

/// A reply of whole sentences within `REPLY_BUDGET_CHARS` visible characters. A sentence is added while it still fits,
/// and the reply ends at the last one that does. An English sentence follows the last with a space. A sentence that does
/// not fit is still drawn and then dropped, so the stream advances past each sentence the reply reads.
fn longest(rng: &mut Rng, language: Language) -> String {
  let mut content = String::new();
  while content.chars().count() < REPLY_BUDGET_CHARS {
    let sentence = text::phrase(rng, language);
    let separator = if !content.is_empty() && sentence.is_ascii() { " " } else { "" };
    let fitted = content.chars().count() + separator.chars().count() + sentence.chars().count();
    if fitted > REPLY_BUDGET_CHARS {
      break;
    }
    content.push_str(separator);
    content.push_str(sentence);
  }
  content
}

/// A reply with an intro, two markdown links and a plain item in a list, and a closing sentence.
fn linked(rng: &mut Rng, language: Language) -> String {
  let mut lines = vec![text::phrase(rng, language).to_string(), String::new()];
  for _ in 0..2 {
    let label = rng.choose(&LINK_LABELS);
    lines.push(format!("- [{label}](https://example.com/synthetic/{:08x})", rng.next_u64() as u32));
  }
  lines.push(format!("- {}", text::phrase(rng, language)));
  lines.push(String::new());
  lines.push(text::phrase(rng, language).to_string());
  lines.join("\n")
}

/// The 64-bit FNV-1a hash of `bytes`: the seed of a session's reply stream.
pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
  bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
    (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
  })
}

/// The reply pass of one node: the archive's event count and the live log's bytes after the pass, and the bytes the pass
/// added to the node's logs in all.
pub(crate) struct NodeReplies {
  pub(crate) archive_events: usize,
  pub(crate) live_bytes: u64,
  pub(crate) added_bytes: u64,
}

/// Inserts the replies of the node `id` into its logs and returns the pass's counts. The archive, when the node has one,
/// comes first and then the live log; both draw from one stream, so the turns count across the split. Only a manager
/// node gets replies, and a worker's counts come back unchanged.
pub(crate) fn add_to_node(
  live: &Path,
  archive: Option<&Path>,
  profile: TaskProfile,
  id: &str,
  language: Language,
  archive_events: usize,
  live_bytes: u64,
) -> Result<NodeReplies> {
  if profile != TaskProfile::Manager {
    return Ok(NodeReplies { archive_events, live_bytes, added_bytes: 0 });
  }
  let mut stream = ReplyStream::new(id, language);
  let (archive_events, archive_bytes) = match archive {
    Some(archive) => {
      let (bytes, lines) = insert_into_log(archive, &mut stream, false)?;
      (archive_events + lines, bytes)
    }
    None => (archive_events, 0),
  };
  let (live_bytes_added, _) = insert_into_log(live, &mut stream, true)?;
  Ok(NodeReplies {
    archive_events,
    live_bytes: live_bytes + live_bytes_added,
    added_bytes: archive_bytes + live_bytes_added,
  })
}

/// The reply row to insert ahead of `line`, if the stream takes one there. A separator closes a turn. A log whose turns
/// close no separator takes its reply ahead of its last line, which `last` marks.
fn reply_ahead_of(
  line: &[u8],
  last: bool,
  stream: &mut ReplyStream,
  path: &Path,
) -> Result<Option<Value>> {
  let mut parsed = None;
  if line.windows(MASTER_DONE.len()).any(|window| window == MASTER_DONE.as_bytes()) {
    let event = parse_line(line, path)?;
    if event["type"] == MASTER_DONE {
      return stream.for_turn(stamp_of(&event, path)?);
    }
    parsed = Some(event);
  }
  if last && stream.turns == 0 {
    let event = match parsed {
      Some(event) => event,
      None => parse_line(line, path)?,
    };
    return stream.row(stamp_of(&event, path)?).map(Some);
  }
  Ok(None)
}

/// The JSON value of one log line.
fn parse_line(line: &[u8], path: &Path) -> Result<Value> {
  serde_json::from_slice(line)
    .with_context(|| format!("{} holds a line that is not JSON", path.display()))
}

/// The `timestamp` of a log line.
fn stamp_of<'a>(event: &'a Value, path: &Path) -> Result<&'a str> {
  event["timestamp"]
    .as_str()
    .with_context(|| format!("{} holds a line without a timestamp", path.display()))
}

/// Reads the next line of `input` into `line`, and returns whether it read one.
fn read_line(input: &mut impl BufRead, line: &mut Vec<u8>, path: &Path) -> Result<bool> {
  line.clear();
  Ok(input.read_until(b'\n', line).with_context(|| format!("cannot read {}", path.display()))? > 0)
}

/// Inserts the stream's reply rows into the log at `path` and returns the bytes and the lines added. The log is rewritten
/// through a sibling and swapped in, so every other line keeps its bytes. `last` marks the node's last log.
fn insert_into_log(path: &Path, stream: &mut ReplyStream, last: bool) -> Result<(u64, usize)> {
  let mut input =
    BufReader::new(File::open(path).with_context(|| format!("cannot read {}", path.display()))?);
  let mut bytes = 0;
  let mut lines = 0;
  let mut current = Vec::new();
  let mut ahead = Vec::new();
  fsutil::atomic_write_stream(path, |output| -> Result<()> {
    let mut has_current = read_line(&mut input, &mut current, path)?;
    while has_current {
      let has_ahead = read_line(&mut input, &mut ahead, path)?;
      if let Some(reply) = reply_ahead_of(&current, last && !has_ahead, stream, path)? {
        let encoded = encode_line(&reply);
        output.write_all(encoded.as_bytes())?;
        bytes += encoded.len() as u64;
        lines += 1;
      }
      output.write_all(&current)?;
      std::mem::swap(&mut current, &mut ahead);
      has_current = has_ahead;
    }
    Ok(())
  })
  .with_context(|| format!("cannot replace {}", path.display()))?;
  Ok((bytes, lines))
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeSet;
  use std::fs;
  use std::path::{Path, PathBuf};
  use std::sync::Arc;

  use charliebot_compat::file_urls::FILE_SERVER_MOUNT;
  use charliebot_core::config::sessions_dir_in;
  use charliebot_core::event_types::{MASTER_DONE, USER};
  use charliebot_core::reply::is_over_budget;
  use charliebot_services::RuntimeHooks;
  use charliebot_store::{Store, encode_line, layout};
  use serde_json::json;
  use uuid::Uuid;

  use super::*;
  use crate::generate::generate;
  use crate::manifest::{Manifest, SessionMetadata};
  use crate::session::{EventLog, first_session_time, stamp, write_json};
  use crate::text::SyntheticText;
  use crate::{DEFAULT_SEED, Shape};

  const STAMP: &str = "2026-11-19T00:00:05Z";

  /// The reply rows that a stream of `turns` separators draws, in order.
  fn replies_of(id: &str, turns: usize) -> Vec<Value> {
    let mut stream = ReplyStream::new(id, Language::Mixed);
    (0..turns).filter_map(|_| stream.for_turn(STAMP).unwrap()).collect()
  }

  /// The first two reply rows of a session.
  fn first_two(id: &str) -> (Value, Value) {
    let rows = replies_of(id, 50);
    (rows[0].clone(), rows[1].clone())
  }

  /// Whether `content` ends at a sentence end: an English full stop or a Chinese full stop.
  fn ends_at_sentence_end(content: &str) -> bool {
    content.ends_with('.') || content.ends_with('。')
  }

  /// The length of the longest sentence the generator draws, over a seeded run long enough to draw every sentence.
  fn longest_sentence_chars() -> usize {
    let mut rng = Rng::new(1);
    (0..2_000).map(|_| text::phrase(&mut rng, Language::Mixed).chars().count()).max().unwrap()
  }

  /// A log of about `bytes` bytes of turns, written by the generator's turn writer.
  fn turn_log(path: &Path, bytes: i64) {
    let mut rng = Rng::new(7);
    let text = SyntheticText::new(&mut rng, Language::Mixed);
    let mut log = EventLog::create(path, first_session_time()).unwrap();
    log.write_turns(bytes, &mut rng, &text, &mut |_, _| {}).unwrap();
    log.finish().unwrap();
  }

  /// A manager session of `bytes` bytes of turns in `sessions`, with its metadata: its directory and its id.
  fn turn_session(sessions: &Path, bytes: i64) -> (PathBuf, String) {
    let id = "00000000-0000-4000-8000-00000000c0de".to_string();
    let session_dir = sessions.join(&id);
    fs::create_dir_all(layout::data_dir(&session_dir)).unwrap();
    turn_log(&layout::chat_events_path(&session_dir), bytes);
    let metadata = SessionMetadata {
      id: id.clone(),
      name: "synthetic".to_string(),
      status: "active",
      profile: TaskProfile::Manager.as_str(),
      backend: "mock-backend",
      created_at: stamp(first_session_time()),
      updated_at: stamp(first_session_time()),
      schema_version: 2,
      has_unread: false,
      starred: false,
      task: None,
      web_status: None,
    };
    write_json(&layout::metadata_path(&session_dir), &metadata, b"  ").unwrap();
    (session_dir, id)
  }

  #[test]
  fn a_reply_row_has_the_live_form() {
    let (row, _) = first_two("session-a");
    let fields: BTreeSet<&str> = row.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(fields, BTreeSet::from(["content", "id", "timestamp", "type", WEB_REPLY]));
    assert_eq!(row["type"], WEB_REPLY);
    assert_eq!(row["timestamp"], STAMP);
    assert_eq!(row[WEB_REPLY].as_object().unwrap().keys().collect::<Vec<_>>(), ["chars"]);
    Uuid::parse_str(row["id"].as_str().unwrap()).expect("the id is a UUID, as the store stamps it");
    let content = row["content"].as_str().unwrap();
    assert_eq!(row[WEB_REPLY]["chars"], visible_reply_chars(content).unwrap());
  }

  #[test]
  fn the_first_reply_is_the_longest_whole_sentence_reply_within_the_budget() {
    let longest_sentence = longest_sentence_chars();
    for index in 0..20 {
      let (row, _) = first_two(&format!("longest-{index}"));
      let content = row["content"].as_str().unwrap();
      let chars = content.chars().count();
      assert!(ends_at_sentence_end(content), "the reply ends mid-sentence: {content}");
      assert_eq!(row[WEB_REPLY]["chars"], chars);
      assert!(!is_over_budget(chars), "{chars} characters");
      assert!(
        REPLY_BUDGET_CHARS - chars <= longest_sentence,
        "{chars} characters leave room for another sentence: {content}"
      );
    }
  }

  #[test]
  fn the_second_reply_carries_markdown_links_and_a_list() {
    let (_, row) = first_two("session-a");
    let content = row["content"].as_str().unwrap();
    assert!(content.contains("](https://example.com/synthetic/"), "{content}");
    assert!(content.lines().any(|line| line.starts_with("- [")), "{content}");
    assert!(
      content.lines().any(|line| line.starts_with("- ") && !line.contains("](")),
      "{content}"
    );
  }

  #[test]
  fn every_reply_ends_at_a_sentence_within_the_budget_and_some_turns_get_none() {
    let replies = replies_of("session-b", 300);
    assert!(
      replies.len() > 100 && replies.len() < 250,
      "about half the turns reply: {}",
      replies.len()
    );
    for row in &replies {
      let content = row["content"].as_str().unwrap();
      let chars = row[WEB_REPLY]["chars"].as_u64().unwrap() as usize;
      assert!(!is_over_budget(chars), "{chars} characters");
      assert!(ends_at_sentence_end(content), "the reply ends mid-sentence: {content}");
    }
  }

  #[test]
  #[ignore = "integration"]
  fn an_insertion_keeps_every_other_line_and_places_each_reply_ahead_of_its_separator() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat_events.jsonl");
    let mut lines: Vec<String> = Vec::new();
    for turn in 0..6 {
      lines.push(encode_line(
        &json!({"type": USER, "content": format!("question {turn}"), "timestamp": STAMP}),
      ));
      lines.push(encode_line(
        &json!({"type": "assistant", "message": {"content": []}, "timestamp": STAMP}),
      ));
      lines.push(encode_line(
        &json!({"type": MASTER_DONE, "timestamp": format!("2026-11-19T00:00:{turn:02}Z")}),
      ));
    }
    let original: String = lines.concat();
    fs::write(&path, &original).unwrap();

    let mut stream = ReplyStream::new("session-c", Language::English);
    let (added_bytes, added_lines) = insert_into_log(&path, &mut stream, true).unwrap();

    let grown = fs::read_to_string(&path).unwrap();
    assert_eq!(grown.len() as u64, original.len() as u64 + added_bytes);
    let rows: Vec<&str> = grown.lines().collect();
    let kept: Vec<&str> = rows.iter().copied().filter(|line| !line.contains(WEB_REPLY)).collect();
    assert_eq!(kept, original.lines().collect::<Vec<_>>(), "every other line keeps its bytes");
    assert_eq!(rows.len() - kept.len(), added_lines);
    assert!(added_lines >= 2, "a six-turn log gets replies");
    let indexed_rows = rows.iter().enumerate();
    for (index, row) in indexed_rows {
      let reply: Value = serde_json::from_str(row).unwrap();
      if reply["type"] == WEB_REPLY {
        let separator: Value = serde_json::from_str(rows[index + 1]).unwrap();
        assert_eq!(separator["type"], MASTER_DONE, "a reply sits ahead of a turn's separator");
        assert_eq!(
          reply["timestamp"], separator["timestamp"],
          "a reply takes its separator's stamp"
        );
      }
    }
  }

  #[test]
  #[ignore = "integration"]
  fn a_log_without_a_separator_takes_its_reply_ahead_of_its_last_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat_events.jsonl");
    let filler = encode_line(&json!({"type": USER, "content": "filler", "timestamp": STAMP}));
    let checkpoint = encode_line(
      &json!({"type": USER, "content": "checkpoint", "timestamp": "2026-11-19T00:00:09Z"}),
    );
    fs::write(&path, format!("{filler}{checkpoint}")).unwrap();

    let mut stream = ReplyStream::new("session-d", Language::English);
    let (_, added_lines) = insert_into_log(&path, &mut stream, true).unwrap();

    assert_eq!(added_lines, 1);
    let rows: Vec<Value> = fs::read_to_string(&path)
      .unwrap()
      .lines()
      .map(|line| serde_json::from_str(line).unwrap())
      .collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["content"], "filler");
    assert_eq!(rows[1]["type"], WEB_REPLY);
    assert_eq!(
      rows[1]["timestamp"], "2026-11-19T00:00:09Z",
      "the reply takes the stamp of the line it precedes"
    );
    assert_eq!(rows[2]["content"], "checkpoint", "the checkpoint stays the newest line");
  }

  #[test]
  #[ignore = "integration"]
  fn a_worker_node_gets_no_replies() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat_events.jsonl");
    let original = encode_line(&json!({"type": MASTER_DONE, "timestamp": STAMP}));
    fs::write(&path, &original).unwrap();

    let node =
      add_to_node(&path, None, TaskProfile::Worker, "worker", Language::Mixed, 3, 40).unwrap();
    assert_eq!((node.archive_events, node.live_bytes, node.added_bytes), (3, 40, 0));
    assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
  }

  #[test]
  #[ignore = "integration"]
  fn a_generated_one_session_home_holds_its_reply_in_the_live_form() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    generate(&sessions, 1, DEFAULT_SEED, Shape::Default, Language::Mixed, crate::DATA_VERSION)
      .unwrap();
    let manifest = Manifest::read(&sessions).unwrap();
    let log =
      fs::read_to_string(layout::chat_events_path(&sessions.join(&manifest.sessions[0].id)))
        .unwrap();
    let rows: Vec<Value> = log.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    // A card message is a web reply too, so the reply count leaves out the rows that link an artifact page.
    let replies: Vec<&Value> = rows
      .iter()
      .filter(|row| {
        row["type"] == WEB_REPLY && !row["content"].as_str().unwrap().contains(FILE_SERVER_MOUNT)
      })
      .collect();
    assert_eq!(replies.len(), 1, "the session's filler message gets its reply");
    let reply = replies[0];
    let content = reply["content"].as_str().unwrap();
    let chars = content.chars().count();
    assert!(ends_at_sentence_end(content), "the reply ends mid-sentence: {content}");
    assert_eq!(reply[WEB_REPLY]["chars"], chars);
    assert!(
      REPLY_BUDGET_CHARS - chars <= longest_sentence_chars(),
      "{chars} characters leave room for a sentence"
    );
    assert_eq!(rows.last().unwrap()["type"], USER, "the checkpoint stays the newest line");
  }

  #[test]
  #[ignore = "integration"]
  fn the_for_you_path_returns_the_replies_of_a_session_of_turns() {
    let dir = tempfile::tempdir().unwrap();
    let charliebot_home = dir.path().join("home");
    let sessions = sessions_dir_in(&charliebot_home);
    let (session_dir, id) = turn_session(&sessions, 40_000);
    let log_path = layout::chat_events_path(&session_dir);
    let node =
      add_to_node(&log_path, None, TaskProfile::Manager, &id, Language::Mixed, 0, 40_000).unwrap();
    assert!(node.added_bytes > 0, "the turns close with replies");

    let log = fs::read_to_string(&log_path).unwrap();
    let rows: Vec<Value> = log.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let written: Vec<&Value> = rows.iter().filter(|row| row["type"] == WEB_REPLY).collect();
    assert!(written.len() >= 2, "the session holds several replies");
    let first_chars = written[0][WEB_REPLY]["chars"].as_u64().unwrap() as usize;
    assert!(
      REPLY_BUDGET_CHARS - first_chars <= longest_sentence_chars(),
      "the first reply is the longest"
    );
    for row in &written {
      assert_eq!(
        row[WEB_REPLY]["chars"],
        visible_reply_chars(row["content"].as_str().unwrap()).unwrap()
      );
    }

    let mut registry = RuntimeHooks::new();
    registry.install_package("features.web_reply", charliebot_web_reply::register).unwrap();
    let registry = Arc::new(registry);
    let config = registry.load_config(&charliebot_home).unwrap();
    let store = Store::new(config, registry.metadata_slots(), registry.store_hooks()).unwrap();
    let shown = store.for_you_rows_before(&id, rows.len()).unwrap();

    let shown_replies: Vec<&str> = shown
      .iter()
      .filter(|row| row["role"] == WEB_REPLY)
      .map(|row| row["content"].as_str().unwrap())
      .collect();
    let written_replies: Vec<&str> =
      written.iter().map(|row| row["content"].as_str().unwrap()).collect();
    assert!(!shown_replies.is_empty(), "the For-you path shows the replies");
    assert_eq!(
      shown_replies,
      written_replies[written_replies.len() - shown_replies.len()..],
      "the For-you path shows the newest replies in log order"
    );
  }
}
