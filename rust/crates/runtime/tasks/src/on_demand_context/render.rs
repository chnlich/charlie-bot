//! Renders the due sources of one turn into the on-demand block. A document or skill is inlined in full while it is at
//! most [`SINGLE_ITEM_INLINE_BYTES`]. Otherwise it gets an outline with its path, shortened to the room that is left, or
//! else a one-line path pointer. A memory entry that does not fit is named by a topic pointer. Every section counts
//! against [`TURN_BLOCK_BYTES`] together with the header and the trailing marker line that records each source's form,
//! so the block as returned never exceeds that cap. The model-text genre comes first, followed by
//! repository documents, memory entries by topic, repository skills and global skills.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use anyhow::Context;

use super::catalog::{Item, Kind};
use super::state::{Form, marker_line};

/// The largest body that one source is inlined with.
pub const SINGLE_ITEM_INLINE_BYTES: usize = 4_096;
/// The largest rendered block of one turn: its header, every section and its marker line together.
pub const TURN_BLOCK_BYTES: usize = 8_192;
/// The most headings that an outline lists.
pub const OUTLINE_MAX_LINES: usize = 30;
/// The first line of a rendered block.
const BLOCK_HEADER: &str = "## On-demand context for this turn\n\n";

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
  let mut out = Output::default();
  let mut docs = Vec::new();
  let mut memory: BTreeMap<&str, Vec<&Item>> = BTreeMap::new();
  let mut skills = Vec::new();
  for item in items {
    match item.kind {
      Kind::GlobalSkill if item.key == super::catalog::MODEL_TEXT => out.document(item)?,
      Kind::RepoDoc => docs.push(*item),
      Kind::Memory => {
        memory.entry(item.topic.as_deref().unwrap_or_default()).or_default().push(*item)
      }
      Kind::RepoSkill | Kind::GlobalSkill => skills.push(*item),
    }
  }
  for item in docs {
    out.document(item)?;
  }
  for (topic, mut entries) in memory {
    entries.sort_by(|left, right| {
      overlap(right, words).cmp(&overlap(left, words)).then(left.key.cmp(&right.key))
    });
    out.memory_topic(topic, &entries)?;
  }
  for item in skills {
    out.document(item)?;
  }
  out.finish()
}

/// The sections assembled so far, and the form of each source that they render.
#[derive(Default)]
struct Output {
  sections: Vec<String>,
  delivered: Vec<(String, Form)>,
}

impl Output {
  /// A document or a skill: inlined when it is small enough and fits, otherwise an outline with its path, shortened to
  /// the room that is left, and failing that a one-line path pointer. It is skipped when even the pointer does not fit.
  fn document(&mut self, item: &Item) -> anyhow::Result<()> {
    let full = [(item.key.clone(), Form::Full)];
    if item.bytes <= SINGLE_ITEM_INLINE_BYTES {
      let section = format!("### {} ({})\n\n{}", item.title, item.key, item.text.trim_end());
      if self.fits(&section, &full)? {
        self.push(section, &full);
        return Ok(());
      }
    }
    let path = item
      .path
      .as_ref()
      .with_context(|| format!("on-demand source {} has no path for its outline", item.key))?;
    let pointer = [(item.key.clone(), Form::Pointer)];
    let outline = outline_lines(&item.text);
    let counts: Vec<usize> =
      if outline.is_empty() { vec![0] } else { (1..=outline.len()).rev().collect() };
    for count in counts {
      let section = outline_section(item, path, &outline[..count]);
      if self.fits(&section, &pointer)? {
        self.push(section, &pointer);
        return Ok(());
      }
    }
    let line = format!("- {} ({} B): {}\n", item.key, item.bytes, path.display());
    if self.fits(&line, &pointer)? {
      self.push(line, &pointer);
    }
    Ok(())
  }

  /// A topic's entries, in rank order: those that are small enough and fit are inlined, and the rest are named by one
  /// pointer to the topic, which is skipped when it does not fit either.
  fn memory_topic(&mut self, topic: &str, entries: &[&Item]) -> anyhow::Result<()> {
    let mut overflow = Vec::new();
    for item in entries {
      let full = [(item.key.clone(), Form::Full)];
      let section =
        format!("### Memory {topic}: {} ({})\n\n{}", item.title, item.key, item.text.trim_end());
      if item.bytes <= SINGLE_ITEM_INLINE_BYTES && self.fits(&section, &full)? {
        self.push(section, &full);
      } else {
        overflow.push(item.key.clone());
      }
    }
    if !overflow.is_empty() {
      let section = format!(
        "### Memory {topic}: {} more entries\nQuery them with: charliebot memory query --topic {topic}\n",
        overflow.len()
      );
      let pointers: Vec<(String, Form)> =
        overflow.into_iter().map(|key| (key, Form::Pointer)).collect();
      if self.fits(&section, &pointers)? {
        self.push(section, &pointers);
      }
    }
    Ok(())
  }

  /// Whether the block still fits [`TURN_BLOCK_BYTES`] with `section` appended and `added` delivered.
  fn fits(&self, section: &str, added: &[(String, Form)]) -> anyhow::Result<bool> {
    let sections: Vec<&str> = self.sections.iter().map(String::as_str).chain([section]).collect();
    let delivered: Vec<(String, Form)> = self.delivered.iter().chain(added).cloned().collect();
    Ok(assemble(&sections, &delivered)?.text.len() <= TURN_BLOCK_BYTES)
  }

  fn push(&mut self, section: String, added: &[(String, Form)]) {
    self.sections.push(section);
    self.delivered.extend_from_slice(added);
  }

  fn finish(self) -> anyhow::Result<Rendered> {
    let sections: Vec<&str> = self.sections.iter().map(String::as_str).collect();
    assemble(&sections, &self.delivered)
  }
}

/// The block of the sections and their deliveries: the header, the sections, and the marker line. No deliveries render
/// no block.
fn assemble(sections: &[&str], delivered: &[(String, Form)]) -> anyhow::Result<Rendered> {
  if delivered.is_empty() {
    return Ok(Rendered::default());
  }
  let marker = marker_line(delivered)?;
  let mut text = String::from(BLOCK_HEADER);
  text.push_str(&sections.join("\n"));
  text.push('\n');
  text.push_str(&marker);
  text.push('\n');
  Ok(Rendered { text, marker, delivered: delivered.to_vec() })
}

/// The section of a document that is not inlined: its title, key, size and path, then the given heading outline.
fn outline_section(item: &Item, path: &Path, outline: &[String]) -> String {
  let mut section = format!(
    "### {} ({})\nNot inlined: {} B. Path: {}\n",
    item.title,
    item.key,
    item.bytes,
    path.display()
  );
  if outline.is_empty() {
    section.push_str("Outline: no headings.\n");
  } else {
    section.push_str("Outline (line numbers in the file):\n");
    for line in outline {
      section.push_str(line);
      section.push('\n');
    }
  }
  section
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
  text
    .lines()
    .enumerate()
    .skip(1)
    .find(|(_, line)| *line == "---")
    .map_or(0, |(index, _)| index + 1)
}

/// The text of a line that is a `#`, `##` or `###` heading.
fn heading_text(line: &str) -> Option<&str> {
  let hashes = line.bytes().take_while(|byte| *byte == b'#').count();
  ((1..=3).contains(&hashes) && line[hashes..].starts_with(' ')).then(|| line[hashes..].trim())
}
