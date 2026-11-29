//! The HTML artifact cards of the synthetic sessions.
//!
//! A chat message that links an artifact page renders as a card: the chat page embeds each linked page with an Expand
//! control (`web/features/artifacts/static/artifact-cards.js`). The link is the form an agent writes for a page (the
//! `file-server` skill): a markdown link whose target is the file-server path of the page, `/absolute_filepath/`
//! followed by the page's absolute path. A manager's card message is a web reply, the row that `charliebot web reply`
//! appends (`replies::web_reply_row`). A worker's card message is an assistant text event, the form that the worker's
//! chat log holds for its answers (`session::assistant_text_event`).
//!
//! Every `CARD_SESSION_EVERY`th session in plan order carries card messages. Its artifact pages sit in its own
//! `artifacts/` directory, beside `data/`, where the live server keeps them. Its card messages go ahead of the log's
//! last turn separator, so the checkpoint stays the newest line. A log with no separator takes them ahead of its last
//! line, as `replies` does, when it holds two lines or more. The links name the session directory of the final home, so
//! a served copy opens the pages of its own directory.
//!
//! The pass adds lines only: every other line of the log keeps its bytes. It draws from a stream seeded by the session
//! id, so the other generated content keeps its bytes too.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use charliebot_compat::file_urls::mount_url;
use charliebot_core::event_types::MASTER_DONE;
use charliebot_store::encode_line;
use charliebot_store::metadata::TaskProfile;
use charliebot_store::run_records;
use serde_json::Value;

use crate::Language;
use crate::replies::{self, LINK_LABELS};
use crate::rng::Rng;
use crate::session::{assistant_text_event, session_id};
use crate::text;

/// Every this many sessions, in plan order, carries card messages.
pub(crate) const CARD_SESSION_EVERY: usize = 200;
/// The length in characters of the longest artifact file name in use: the live store's 5,860 `artifacts/*.html` names,
/// measured on 2026-11-28, reach 63 characters. A card's title is its file name, so this is the longest title in use.
pub(crate) const LONGEST_TITLE_CHARS: usize = 63;
/// The directory of a session's artifact pages, beside its `data/` directory.
const ARTIFACTS_DIR: &str = "artifacts";
/// The genres that the live file names begin with (`prompts/manager_workflows.md`).
const GENRES: [&str; 4] = ["explain", "debug", "sitrep", "understanding"];
/// The words that the synthetic topic slugs repeat.
const SLUG_WORDS: [&str; 10] =
  ["queue", "render", "timing", "review", "rollout", "batch", "sidebar", "retry", "digest", "replay"];
/// The lengths of the other pages' names, in characters. The live names run from under 10 to 63 characters, with a
/// mean of 28.
const OTHER_TITLE_CHARS: (u64, u64) = (24, 56);
/// The artifact pages of a manager card session: the first holds the longest title and is linked beside text, and the
/// other three form a list in a second message.
const MANAGER_CARDS: usize = 4;
/// The artifact pages of a worker card session, both linked by one assistant message.
const WORKER_CARDS: usize = 2;

/// The directories and the log of one node that the card pass writes.
pub(crate) struct CardNode<'a> {
  /// The session id: its directory name, and the seed of the pass's stream.
  pub(crate) id: &'a str,
  pub(crate) profile: TaskProfile,
  /// The node's position in plan order, which selects it.
  pub(crate) index: usize,
  pub(crate) language: Language,
  /// The node's chat log, which the card messages join.
  pub(crate) log: &'a Path,
  /// The node's session directory in the home being written, which holds the artifact pages.
  pub(crate) staged: &'a Path,
  /// The node's session directory in the final home, which the links name.
  pub(crate) linked: &'a Path,
}

/// Writes the artifact pages of `node` and adds its card messages to its live log. Returns the bytes that the messages
/// add, which are zero for a node that carries none.
pub(crate) fn add_to_node(node: &CardNode) -> Result<u64> {
  if !node.index.is_multiple_of(CARD_SESSION_EVERY) {
    return Ok(0);
  }
  let text = fs::read(node.log).with_context(|| format!("cannot read {}", node.log.display()))?;
  let Some((offset, stamp)) = insertion_point(&text, node.log)? else {
    return Ok(0);
  };
  let mut rng = Rng::new(replies::fnv1a(node.id.as_bytes()));
  let cards = match node.profile {
    TaskProfile::Manager => MANAGER_CARDS,
    TaskProfile::Worker => WORKER_CARDS,
  };
  let names = write_pages(node, cards, &mut rng)?;
  let links: Vec<String> = names.iter().map(|name| mount_url(&node.linked.join(ARTIFACTS_DIR).join(name))).collect();
  let rows = match node.profile {
    TaskProfile::Manager => manager_rows(&links, &stamp, &mut rng, node.language)?,
    TaskProfile::Worker => worker_rows(&links, &stamp, &mut rng, node.language),
  };
  splice(node.log, &text, offset, &rows)
}

/// The byte offset that the card messages go to, and the timestamp they take: the offset of the log's last turn
/// separator, or else of its last line when the log holds two lines or more. `None` for a log of one line, which holds
/// no turn to answer.
fn insertion_point(text: &[u8], log: &Path) -> Result<Option<(usize, String)>> {
  let mut offset = 0;
  let mut separator = None;
  let mut last = None;
  let mut lines = 0;
  for line in text.split_inclusive(|byte| *byte == b'\n') {
    lines += 1;
    if line.windows(MASTER_DONE.len()).any(|window| window == MASTER_DONE.as_bytes()) {
      let event = parse_line(line, log)?;
      if event["type"] == MASTER_DONE {
        separator = Some((offset, stamp_of(&event, log)?));
      }
    }
    last = Some((offset, line));
    offset += line.len();
  }
  if let Some(found) = separator {
    return Ok(Some(found));
  }
  match last {
    Some((offset, line)) if lines >= 2 => {
      let event = parse_line(line, log)?;
      Ok(Some((offset, stamp_of(&event, log)?)))
    }
    _ => Ok(None),
  }
}

/// Writes `cards` artifact pages into the node's artifact directory, and returns their file names. The first name holds
/// `LONGEST_TITLE_CHARS` characters.
fn write_pages(node: &CardNode, cards: usize, rng: &mut Rng) -> Result<Vec<String>> {
  let dir = node.staged.join(ARTIFACTS_DIR);
  fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
  let mut names = Vec::with_capacity(cards);
  for ordinal in 0..cards {
    let chars = match ordinal {
      0 => LONGEST_TITLE_CHARS,
      _ => rng.range(OTHER_TITLE_CHARS.0, OTHER_TITLE_CHARS.1) as usize,
    };
    let name = artifact_name(rng, ordinal, chars);
    let path = dir.join(&name);
    fs::write(&path, page_html(&name, rng, node.language))
      .with_context(|| format!("cannot write {}", path.display()))?;
    names.push(name);
  }
  Ok(names)
}

/// A file name of `chars` characters in the live form: a genre, a topic slug and a version. The slug repeats the
/// synthetic words and is cut to its length.
fn artifact_name(rng: &mut Rng, ordinal: usize, chars: usize) -> String {
  let genre = rng.choose(&GENRES);
  let suffix = format!("_v{}.html", ordinal + 1);
  let slug_chars = chars - genre.len() - 1 - suffix.len();
  let mut slug = String::new();
  while slug.len() < slug_chars {
    if !slug.is_empty() {
      slug.push('-');
    }
    slug.push_str(rng.choose(&SLUG_WORDS));
  }
  slug.truncate(slug_chars);
  if slug.ends_with('-') {
    slug.pop();
    slug.push('x');
  }
  format!("{genre}_{slug}{suffix}")
}

/// A synthetic artifact page: a title, a heading and two to four paragraphs, in the document form of an artifact page.
fn page_html(name: &str, rng: &mut Rng, language: Language) -> String {
  let mut html = format!(
    "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>{name}</title>\n\
     <style>body {{ font-family: sans-serif; line-height: 1.5; margin: 16px; }}</style>\n</head>\n<body>\n\
     <h1>{name}</h1>\n"
  );
  for _ in 0..rng.range(2, 4) {
    html.push_str(&format!("<p>{}</p>\n", escape(&text::paragraph(rng, language))));
  }
  html.push_str("</body>\n</html>\n");
  html
}

/// The text with its markup characters escaped, for a text node of a page.
fn escape(text: &str) -> String {
  text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// A markdown link to `url` with a label from the reply labels.
fn link(label: &str, url: &str) -> String {
  format!("[{label}]({url})")
}

/// The manager's card messages: a card in a sentence, and a list of the other cards after an opening sentence.
fn manager_rows(links: &[String], stamp: &str, rng: &mut Rng, language: Language) -> Result<Vec<u8>> {
  let beside_text = format!(
    "{} {} {}",
    text::phrase(rng, language),
    link(rng.choose(&LINK_LABELS), &links[0]),
    text::phrase(rng, language)
  );
  let mut listed = format!("{}\n", text::phrase(rng, language));
  for url in &links[1..] {
    listed.push_str(&format!("\n- {}", link(rng.choose(&LINK_LABELS), url)));
  }
  listed.push_str(&format!("\n\n{}", text::phrase(rng, language)));

  let mut encoded = Vec::new();
  for content in [beside_text, listed] {
    let id = session_id(rng);
    encoded.extend_from_slice(encode_line(&replies::web_reply_row(content, stamp, id)?).as_bytes());
  }
  Ok(encoded)
}

/// The worker's card message: two cards in one assistant text, with sentences around them.
fn worker_rows(links: &[String], stamp: &str, rng: &mut Rng, language: Language) -> Vec<u8> {
  let body = format!(
    "{} {} {}\n\n{}",
    text::phrase(rng, language),
    link(rng.choose(&LINK_LABELS), &links[0]),
    text::phrase(rng, language),
    link(rng.choose(&LINK_LABELS), &links[1])
  );
  run_records::event_line(&assistant_text_event(&body, stamp))
}

/// Splices `rows` into the log at `offset`, with the log's `text` before and after it, and returns the bytes added. The
/// log is rewritten beside itself and renamed over it, so every other line keeps its bytes.
fn splice(log: &Path, text: &[u8], offset: usize, rows: &[u8]) -> Result<u64> {
  let mut out = Vec::with_capacity(text.len() + rows.len());
  out.extend_from_slice(&text[..offset]);
  out.extend_from_slice(rows);
  out.extend_from_slice(&text[offset..]);
  let staged = log.with_extension("cards");
  fs::write(&staged, out).with_context(|| format!("cannot write {}", staged.display()))?;
  fs::rename(&staged, log).with_context(|| format!("cannot replace {}", log.display()))?;
  Ok(rows.len() as u64)
}

/// The JSON value of one log line.
fn parse_line(line: &[u8], log: &Path) -> Result<Value> {
  serde_json::from_slice(line).with_context(|| format!("{} holds a line that is not JSON", log.display()))
}

/// The `timestamp` of a log line.
fn stamp_of(event: &Value, log: &Path) -> Result<String> {
  event["timestamp"]
    .as_str()
    .map(str::to_string)
    .with_context(|| format!("{} holds a line without a timestamp", log.display()))
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::{Path, PathBuf};
  use std::sync::Arc;

  use charliebot_compat::file_urls::FILE_SERVER_MOUNT;
  use charliebot_core::config::sessions_dir_in;
  use charliebot_core::event_types::{MASTER_DONE, USER, WEB_REPLY};
  use charliebot_registry::Registry;
  use charliebot_registry::store_hooks::store_hooks;
  use charliebot_store::{Store, encode_line, layout};
  use serde_json::json;

  use super::*;
  use crate::generate::generate;
  use crate::manifest::Manifest;
  use crate::{DEFAULT_SEED, Shape};

  const STAMP: &str = "2026-11-19T00:00:05Z";

  /// The artifact file names that a link target names, and the links of a message's content, in order.
  fn link_targets(content: &str) -> Vec<&str> {
    content.split("](").skip(1).filter_map(|rest| rest.split_once(')').map(|(target, _)| target)).collect()
  }

  /// The file name of a link target.
  fn file_name_of(target: &str) -> &str {
    Path::new(target).file_name().unwrap().to_str().unwrap()
  }

  /// A log of three turns, each a question, an answer and a turn separator.
  fn turn_log(path: &Path) -> String {
    let mut lines = String::new();
    for turn in 0..3 {
      lines.push_str(&encode_line(&json!({"type": USER, "content": format!("question {turn}"), "timestamp": STAMP})));
      lines.push_str(&encode_line(&json!({"type": "assistant", "message": {"content": []}, "timestamp": STAMP})));
      lines.push_str(&encode_line(&json!({"type": MASTER_DONE, "timestamp": format!("2026-11-19T00:00:{turn:02}Z")})));
    }
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, &lines).unwrap();
    lines
  }

  #[test]
  fn a_card_pass_adds_rows_ahead_of_the_last_separator_and_writes_the_pages() {
    for profile in [TaskProfile::Manager, TaskProfile::Worker] {
      let dir = tempfile::tempdir().unwrap();
      let session_dir: PathBuf = dir.path().join("session");
      let log = layout::chat_events_path(&session_dir);
      let original = turn_log(&log);

      let node = CardNode {
        id: "session-card",
        profile,
        index: 0,
        language: Language::English,
        log: &log,
        staged: &session_dir,
        linked: &session_dir,
      };
      let added = add_to_node(&node).unwrap();

      let grown = fs::read_to_string(&log).unwrap();
      assert_eq!(grown.len() as u64, original.len() as u64 + added, "{profile:?}");
      let original_lines: Vec<&str> = original.lines().collect();
      let rows: Vec<&str> = grown.lines().collect();
      let kept: Vec<&str> = rows.iter().copied().filter(|line| original_lines.contains(line)).collect();
      assert_eq!(kept, original_lines, "{profile:?}: every other line keeps its bytes");

      let last_separator = rows.iter().rposition(|line| line.contains(MASTER_DONE)).unwrap();
      let first_card = rows.iter().position(|line| !original_lines.contains(line)).unwrap();
      assert!(first_card < last_separator, "{profile:?}: the messages sit ahead of the last separator");
      let card_event: Value = serde_json::from_str(rows[first_card]).unwrap();
      let separator: Value = serde_json::from_str(rows[last_separator]).unwrap();
      assert_eq!(card_event["timestamp"], separator["timestamp"], "{profile:?}: a message takes its separator's stamp");

      let pages: Vec<String> = fs::read_dir(session_dir.join(ARTIFACTS_DIR))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
      let cards = match profile {
        TaskProfile::Manager => MANAGER_CARDS,
        TaskProfile::Worker => WORKER_CARDS,
      };
      assert_eq!(pages.len(), cards, "{profile:?}");
      assert!(pages.iter().any(|page| page.len() == LONGEST_TITLE_CHARS), "{profile:?}: the longest title is written");
    }
  }

  #[test]
  fn the_for_you_path_shows_the_card_messages_of_a_generated_home() {
    let dir = tempfile::tempdir().unwrap();
    let charliebot_home = dir.path().join("home");
    let sessions = sessions_dir_in(&charliebot_home);
    generate(&sessions, 1, DEFAULT_SEED, Shape::Default, Language::Mixed).unwrap();
    let manifest = Manifest::read(&sessions).unwrap();
    let id = manifest.sessions[0].id.clone();
    let log = layout::chat_events_path(&sessions.join(&id));
    let lines = fs::read_to_string(&log).unwrap().lines().count();

    let mut registry = Registry::new();
    registry.register_package("features.web_reply", charliebot_web_reply::register).unwrap();
    let registry = Arc::new(registry);
    let config = registry.load_config(&charliebot_home).unwrap();
    let store = Store::new(config, registry.metadata_slots(), store_hooks(Arc::clone(&registry))).unwrap();
    let shown = store.for_you_rows_before(&id, lines).unwrap();

    let cards: Vec<&str> = shown
      .iter()
      .filter(|row| row["role"] == WEB_REPLY)
      .map(|row| row["content"].as_str().unwrap())
      .filter(|content| content.contains(FILE_SERVER_MOUNT))
      .collect();
    assert_eq!(cards.len(), 2, "the two manager card messages reach the For-you view");
    let targets: Vec<&str> = cards.iter().flat_map(|content| link_targets(content)).collect();
    assert_eq!(targets.len(), MANAGER_CARDS, "the card messages link the four pages");
    for target in &targets {
      let path = target.strip_prefix(FILE_SERVER_MOUNT).expect("a card links the file server");
      assert!(Path::new(path).is_file(), "the linked page exists: {path}");
      assert!(path.contains("/artifacts/") && path.ends_with(".html"), "{path}");
    }
    let longest = targets.iter().any(|target| file_name_of(target).len() == LONGEST_TITLE_CHARS);
    assert!(longest, "one card links the longest title in use");
  }
}
