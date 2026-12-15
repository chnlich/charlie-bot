//! Renders the due sources of one turn into the on-demand block. A source is inlined in full while it is at most
//! [`SINGLE_ITEM_INLINE_BYTES`] and the turn's inline bodies stay within [`TURN_INLINE_BYTES`]. Any other document or
//! skill gets an outline with its path, and any other memory entry is named by a topic pointer. The block ends with the
//! marker line that records each source's form. The order is the repository documents, then the memory entries by topic,
//! then the skills with the repository-private ones first.

use std::collections::{BTreeMap, HashSet};

use anyhow::Context;

use super::catalog::{Item, Kind};
use super::state::{Form, marker_line};

/// The largest body that one source is inlined with.
pub const SINGLE_ITEM_INLINE_BYTES: usize = 4_096;
/// The largest total of inlined bodies in one turn.
pub const TURN_INLINE_BYTES: usize = 8_192;
/// The most headings that an outline lists.
pub const OUTLINE_MAX_LINES: usize = 30;

/// The rendered block of one turn and the form of each source in it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Rendered {
  /// The block, or an empty string when no source is due.
  pub text: String,
  /// The marker line that records the block's deliveries, or an empty string when no source is due. The block's last line
  /// is this marker.
  pub marker: String,
  /// Each rendered source's key and form, in rendering order.
  pub delivered: Vec<(String, Form)>,
}

/// Render the due items, which the caller gives in catalog order. `words` are the words of the turn's signals, which
/// rank a topic's entries by their overlap with the signals.
pub fn render(items: &[&Item], words: &HashSet<String>) -> anyhow::Result<Rendered> {
  let mut docs = Vec::new();
  let mut memory: BTreeMap<&str, Vec<&Item>> = BTreeMap::new();
  let mut skills = Vec::new();
  for item in items {
    match item.kind {
      Kind::RepoDoc => docs.push(*item),
      Kind::Memory => memory.entry(item.topic.as_deref().unwrap_or_default()).or_default().push(*item),
      Kind::RepoSkill | Kind::GlobalSkill => skills.push(*item),
    }
  }
  let mut out = Output::default();
  for item in docs {
    out.document(item)?;
  }
  for (topic, mut entries) in memory {
    entries.sort_by(|left, right| overlap(right, words).cmp(&overlap(left, words)).then(left.key.cmp(&right.key)));
    out.memory_topic(topic, &entries);
  }
  for item in skills {
    out.document(item)?;
  }
  out.finish()
}

/// The output being assembled: the sections in order, the bytes inlined so far, and the forms.
#[derive(Default)]
struct Output {
  sections: Vec<String>,
  inline_bytes: usize,
  delivered: Vec<(String, Form)>,
}

impl Output {
  /// A document or a skill: inlined when it fits, otherwise its outline and its path.
  fn document(&mut self, item: &Item) -> anyhow::Result<()> {
    if self.fits(item.bytes) {
      let section = format!("### {} ({})\n\n{}", item.title, item.key, item.text.trim_end());
      self.inline(item, section);
      return Ok(());
    }
    let path =
      item.path.as_ref().with_context(|| format!("on-demand source {} has no path for its outline", item.key))?;
    let mut section =
      format!("### {} ({})\nNot inlined: {} B. Path: {}\n", item.title, item.key, item.bytes, path.display());
    let outline = outline_lines(&item.text);
    if outline.is_empty() {
      section.push_str("Outline: no headings.\n");
    } else {
      section.push_str("Outline (line numbers in the file):\n");
      for line in outline {
        section.push_str(&line);
        section.push('\n');
      }
    }
    self.sections.push(section);
    self.delivered.push((item.key.clone(), Form::Pointer));
    Ok(())
  }

  /// A topic's entries, in rank order: those that fit are inlined, and the rest are named by one pointer to the topic.
  fn memory_topic(&mut self, topic: &str, entries: &[&Item]) {
    let mut overflow = Vec::new();
    for item in entries {
      if self.fits(item.bytes) {
        let section = format!("### Memory {topic}: {} ({})\n\n{}", item.title, item.key, item.text.trim_end());
        self.inline(item, section);
      } else {
        overflow.push(item.key.clone());
      }
    }
    if !overflow.is_empty() {
      self.sections.push(format!(
        "### Memory {topic}: {} more entries\nQuery them with: charliebot memory query --topic {topic}\n",
        overflow.len()
      ));
      self.delivered.extend(overflow.into_iter().map(|key| (key, Form::Pointer)));
    }
  }

  fn fits(&self, bytes: usize) -> bool {
    bytes <= SINGLE_ITEM_INLINE_BYTES && self.inline_bytes + bytes <= TURN_INLINE_BYTES
  }

  fn inline(&mut self, item: &Item, section: String) {
    self.inline_bytes += item.bytes;
    self.sections.push(section);
    self.delivered.push((item.key.clone(), Form::Full));
  }

  fn finish(self) -> anyhow::Result<Rendered> {
    if self.delivered.is_empty() {
      return Ok(Rendered::default());
    }
    let marker = marker_line(&self.delivered)?;
    let mut text = String::from("## On-demand context for this turn\n\n");
    text.push_str(&self.sections.join("\n"));
    text.push('\n');
    text.push_str(&marker);
    text.push('\n');
    Ok(Rendered { text, marker, delivered: self.delivered })
  }
}

/// How many of the item's ranking tokens are words of the signal text. A topic's entries rank by it.
fn overlap(item: &Item, words: &HashSet<String>) -> usize {
  item.ranking_tokens.iter().filter(|token| words.contains(token.as_str())).count()
}

/// The outline of a document: its `#` to `###` headings outside fenced code blocks, each with its 1-based line number in
/// the file. The YAML front matter is skipped, and at most [`OUTLINE_MAX_LINES`] headings are listed.
pub fn outline_lines(text: &str) -> Vec<String> {
  let body_start = front_matter_end(text);
  let mut lines = Vec::new();
  let mut fenced = false;
  for (index, line) in text.lines().enumerate().skip(body_start) {
    let trimmed = line.trim_start();
    if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
      fenced = !fenced;
      continue;
    }
    if fenced {
      continue;
    }
    if let Some(heading) = heading_text(line) {
      lines.push(format!("L{}: {heading}", index + 1));
      if lines.len() == OUTLINE_MAX_LINES {
        break;
      }
    }
  }
  lines
}

/// The index of the first body line after a YAML front matter block, or 0 when the text has none.
fn front_matter_end(text: &str) -> usize {
  if text.lines().next() != Some("---") {
    return 0;
  }
  text.lines().enumerate().skip(1).find(|(_, line)| *line == "---").map_or(0, |(index, _)| index + 1)
}

/// The text of a line that is a `#`, `##` or `###` heading.
fn heading_text(line: &str) -> Option<&str> {
  let hashes = line.bytes().take_while(|byte| *byte == b'#').count();
  ((1..=3).contains(&hashes) && line[hashes..].starts_with(' ')).then(|| line[hashes..].trim())
}
