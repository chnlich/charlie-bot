//! The `claim-labels` check: each statement sentence carries exactly one label that names its kind. A fact label is
//! its own source link or local-source marker, an inference names its basis, a guess names what would decide it, and an
//! unchecked statement says so. The page header's sentences that state a result carry labels too, while its headline, a
//! kicker and a meta chip are titles and metadata. Blocks that state no claim carry no label: the requester's quoted
//! words, a fork's question, its option lines, its recommendation and its resolved answer, drawings, table headers and
//! the page foot. A block that states only what the page intends — on a plan, the goal, the proposed solution, the
//! schema to build, non-goals, design steps and chosen options — carries the `data-nolabel` attribute, as do the
//! restatement of the request, a planned step and a source line; `data-nolabel` marks one block, never a whole
//! section, and a block that mixes intended work with a claim is split. A table takes one shared source label under
//! the table, or one label at the end of each row.
//!
//! The check reads classes, attributes and text only. Whether a label is true, or a source supports its sentence, is
//! the Source Check's job.

use charliebot_core::{str_methods, text_repr};
use charliebot_html::dom::{Child, Element, descendants, element_text, find};
use charliebot_html::draft_card::DRAFT_CARD_CLASS;

use crate::assertion_outcome::{AssertionOutcome, outcome};

/// The assertion's name in its outcomes.
pub(crate) const CLAIM_LABELS: &str = "claim-labels";

/// The class that marks a label, and the four kind classes it carries.
const LABEL_CLASS: &str = "lb";
const KINDS: [&str; 4] = ["fact", "inf", "guess", "unk"];
/// The attribute that marks a block as stating no claim, such as the planned steps of a plan.
const NO_LABEL_ATTRIBUTE: &str = "data-nolabel";
/// Page and section containers cannot use `data-nolabel` to exempt all of their descendant claims.
const NO_LABEL_CONTAINER_TAGS: [&str; 5] = ["body", "header", "html", "main", "section"];
/// The separator between a label's kind and its payload.
const SEPARATOR: char = '·';
/// The markers that open an inference label's basis text.
const BASIS_MARKERS: [&str; 2] = ["依据：", "依据:"];
const BASIS_MARKER_EN: &str = "basis:";
/// The elements whose text joins the sentence around them instead of forming a block of its own.
const INLINE_TAGS: [&str; 21] = [
  "a", "abbr", "b", "bdi", "bdo", "br", "cite", "code", "data", "dfn", "em", "i", "img", "kbd",
  "mark", "q", "s", "samp", "small", "span", "strong",
];
/// The elements whose text states no claim of its own.
const EXEMPT_TAGS: [&str; 13] =
  ["footer", "h1", "h2", "h3", "h4", "h5", "h6", "pre", "script", "style", "summary", "svg", "th"];
/// The classes whose text states no claim: a key name, a KPI label and a KPI value.
const KEY_CLASSES: [&str; 3] = ["k", "kl", "kv"];
/// The most characters of a sentence that a failure names.
const SNIPPET_CHARS: usize = 60;
/// The words whose trailing period does not end a sentence.
const ABBREVIATIONS: [&str; 6] = ["e.g", "i.e", "vs", "approx", "no", "fig"];

/// The `claim-labels` outcomes of a page: one failing outcome for each statement sentence without a label, or each
/// label that breaks its kind's form, and one passing outcome when none does.
pub(crate) fn check(nodes: &[Element]) -> Vec<AssertionOutcome> {
  let mut failures = Vec::new();
  for (index, node) in nodes.iter().enumerate() {
    if node.attrs.contains_key(NO_LABEL_ATTRIBUTE) && !is_no_label_block(nodes, index) {
      failures.push(format!(
        "{}: data-nolabel must mark one content block, not a <{}> container or inline element",
        section(nodes, index),
        node.tag,
      ));
    }
  }
  if let Some(root) = scope(nodes) {
    walk(nodes, root, &mut failures);
  }
  if failures.is_empty() {
    vec![outcome(CLAIM_LABELS, true, "every statement sentence carries one label")]
  } else {
    failures.into_iter().map(|detail| outcome(CLAIM_LABELS, false, detail)).collect()
  }
}

/// The page's `body`, whose `header` and `main` carry the statements.
fn scope(nodes: &[Element]) -> Option<usize> {
  find(nodes, 0, "body", &[]).first().copied()
}

/// Walks one element: checks the text runs between its block children, then each block child.
fn walk(nodes: &[Element], index: usize, failures: &mut Vec<String>) {
  if exempt(nodes, index) {
    return;
  }
  if nodes[index].tag == "table" {
    check_table(nodes, index, failures);
    return;
  }
  let mut pieces = Vec::new();
  let mut blocks = Vec::new();
  collect(nodes, index, &mut pieces, &mut blocks);
  check_run(nodes, index, &pieces, failures);
  for block in blocks {
    walk(nodes, block, failures);
  }
}

/// The pieces of one text run, in order: text that joins the sentence, and the labels that end its sentences.
enum Piece {
  Text(String),
  Label(usize),
}

/// Collects the inline content directly under `element` into `pieces`, and its block children into `blocks`.
fn collect(nodes: &[Element], element: usize, pieces: &mut Vec<Piece>, blocks: &mut Vec<usize>) {
  for child in &nodes[element].children {
    match child {
      Child::Text(text) => pieces.push(Piece::Text(text.clone())),
      Child::Element(index) => {
        let node = &nodes[*index];
        if node.classes.contains(LABEL_CLASS) {
          pieces.push(Piece::Label(*index));
        } else if exempt(nodes, *index)
          || KEY_CLASSES.iter().any(|class| node.classes.contains(*class))
        {
        } else if INLINE_TAGS.contains(&node.tag.as_str()) {
          collect(nodes, *index, pieces, blocks);
        } else {
          blocks.push(*index);
        }
      }
    }
  }
}

/// Checks one text run: every sentence carries exactly one label, and every label holds its kind's payload.
fn check_run(nodes: &[Element], element: usize, pieces: &[Piece], failures: &mut Vec<String>) {
  let mut segments = vec![String::new()];
  let mut labels = Vec::new();
  for piece in pieces {
    match piece {
      Piece::Text(text) => {
        segments.last_mut().expect("a run starts with one segment").push_str(text);
      }
      Piece::Label(label) => {
        labels.push(*label);
        segments.push(String::new());
      }
    }
  }
  let has_text = segments.iter().any(|segment| !units(segment).is_empty());
  if !has_text {
    validate_labels(nodes, &labels, &vec![None; labels.len()], failures);
    return;
  }
  if labels.is_empty() {
    for sentence in units(&segments[0]) {
      failures.push(missing_label(nodes, element, &sentence));
    }
    return;
  }
  let mut contexts = Vec::with_capacity(labels.len());
  for (position, label) in labels.iter().enumerate() {
    let segment_units = units(&segments[position]);
    if segment_units.len() > 1 {
      // The label covers the sentence it follows; each sentence before that one needs its own label.
      for sentence in &segment_units[..segment_units.len() - 1] {
        failures.push(missing_label(nodes, element, sentence));
      }
    } else if segment_units.is_empty() {
      failures.push(format!(
        "{}: label {} follows no statement",
        section(nodes, element),
        label_text(nodes, *label)
      ));
    }
    contexts.push(segment_units.last().cloned());
  }
  for sentence in units(segments.last().expect("a run ends with one segment")) {
    failures.push(missing_label(nodes, element, &sentence));
  }
  validate_labels(nodes, &labels, &contexts, failures);
}

/// Checks a table: a shared source label exempts its cells; otherwise each body row carries one label.
fn check_table(nodes: &[Element], table: usize, failures: &mut Vec<String>) {
  let shared = table_shared_label(nodes, table);
  let rows = find(nodes, table, "tr", &[]);
  if shared {
    let labels = descendants(nodes, table)
      .into_iter()
      .filter(|&index| nodes[index].classes.contains(LABEL_CLASS))
      .collect::<Vec<_>>();
    validate_labels(nodes, &labels, &vec![None; labels.len()], failures);
  } else {
    for row in rows {
      let header_row = nodes[row].parent.is_some_and(|parent| nodes[parent].tag == "thead")
        || find(nodes, row, "td", &[]).is_empty();
      if header_row {
        continue;
      }
      let labels = descendants(nodes, row)
        .into_iter()
        .filter(|&index| nodes[index].classes.contains(LABEL_CLASS))
        .collect::<Vec<_>>();
      let text = text_without_labels(nodes, row);
      if text.trim().is_empty() {
        continue;
      }
      if labels.is_empty() {
        failures.push(format!(
          "{}: table row {} has no label; put one label at the end of the row",
          section(nodes, row),
          snippet(&text)
        ));
      } else if labels.len() > 1 {
        failures.push(format!(
          "{}: table row {} carries {} labels; a row carries one shared source label",
          section(nodes, row),
          snippet(&text),
          labels.len()
        ));
      }
      let context = Some(snippet(&text));
      validate_labels(nodes, &labels, &vec![context; labels.len()], failures);
    }
  }
  for caption in find(nodes, table, "caption", &[]) {
    walk(nodes, caption, failures);
  }
}

/// Whether the table shares one source label: a label in its caption or foot, or in the block just after the table
/// or just after the wrapper that holds only the table.
fn table_shared_label(nodes: &[Element], table: usize) -> bool {
  let inside = find(nodes, table, "caption", &[])
    .into_iter()
    .chain(find(nodes, table, "tfoot", &[]))
    .any(|part| holds_shared_source_label(nodes, part));
  if inside {
    return true;
  }
  let mut current = table;
  loop {
    let Some(parent) = nodes[current].parent else { return false };
    if let Some(next) = next_element_sibling(nodes, current) {
      return holds_shared_source_label(nodes, next);
    }
    if !wrapper_holds_only(nodes, parent, current) {
      return false;
    }
    current = parent;
  }
}

/// The element sibling just after `element`, or `None` when no element follows it.
fn next_element_sibling(nodes: &[Element], element: usize) -> Option<usize> {
  let parent = nodes[element].parent?;
  let siblings = nodes[parent]
    .children
    .iter()
    .filter_map(|child| match child {
      Child::Element(index) => Some(*index),
      Child::Text(_) => None,
    })
    .collect::<Vec<_>>();
  let position = siblings.iter().position(|&index| index == element)?;
  siblings.get(position + 1).copied()
}

/// Whether the element is a wrapper that holds only `child`: a `div` with no text of its own and one element child.
fn wrapper_holds_only(nodes: &[Element], element: usize, child: usize) -> bool {
  let node = &nodes[element];
  if node.tag != "div" {
    return false;
  }
  let text_holds_content = node.children.iter().any(|item| match item {
    Child::Text(text) => text.chars().any(char::is_alphanumeric),
    Child::Element(_) => false,
  });
  let elements = node
    .children
    .iter()
    .filter_map(|item| match item {
      Child::Element(index) => Some(*index),
      Child::Text(_) => None,
    })
    .collect::<Vec<_>>();
  !text_holds_content && elements == [child]
}

/// Whether the element holds exactly one fact label and no other text, the source shared by the table's cells. A
/// statement that carries its own label is not a shared source: its claim would exempt the table's rows.
fn holds_shared_source_label(nodes: &[Element], element: usize) -> bool {
  let labels = std::iter::once(element)
    .chain(descendants(nodes, element))
    .filter(|&index| nodes[index].classes.contains(LABEL_CLASS))
    .collect::<Vec<_>>();
  let stands_alone = nodes[element].classes.contains(LABEL_CLASS)
    || text_without_labels(nodes, element).trim().is_empty();
  labels.len() == 1 && nodes[labels[0]].classes.contains("fact") && stands_alone
}

/// Checks each label's kind and payload.
fn validate_labels(
  nodes: &[Element],
  labels: &[usize],
  sentences: &[Option<String>],
  failures: &mut Vec<String>,
) {
  for (&label, sentence) in labels.iter().zip(sentences) {
    if let Some(detail) = label_problem(nodes, label, sentence.as_deref()) {
      failures.push(detail);
    }
  }
}

/// The problem with one label, or `None` when its kind and payload hold.
fn label_problem(nodes: &[Element], label: usize, sentence: Option<&str>) -> Option<String> {
  let node = &nodes[label];
  let kinds = KINDS.iter().filter(|kind| node.classes.contains(**kind)).collect::<Vec<_>>();
  let raw = str_methods::collapse_whitespace(&element_text(nodes, label));
  let text = text_repr::str_repr(&raw);
  let place = match sentence {
    Some(sentence) => format!(
      "{}: statement {} with label {text}",
      section(nodes, label),
      text_repr::str_repr(&snippet(sentence))
    ),
    None => format!("{}: label {text}", section(nodes, label)),
  };
  if raw.is_empty() {
    return Some(format!("{place} is empty"));
  }
  match kinds.as_slice() {
    [] => Some(format!("{place} names no kind; use one of fact, inf, guess, unk")),
    [kind] => match **kind {
      "fact" => {
        if !is_source(nodes, label) {
          return Some(format!(
            "{place} names no source; make the label its own link, or carry a span.dl-local marker"
          ));
        }
        if kind_payload(&raw, "Fact", "事实").is_none_or(str::is_empty) {
          return Some(format!(
            "{place} does not name its kind and source; write Fact · source or 事实 · 来源"
          ));
        }
        None
      }
      "inf" => {
        let Some(label_payload) = kind_payload(&raw, "Inference", "推断") else {
          return Some(format!("{place} does not name its kind and basis"));
        };
        if !starts_with_basis_marker(label_payload) {
          return Some(format!("{place} has no basis; write the basis after 依据： or basis:"));
        }
        let Some(basis) = basis(label_payload) else {
          return Some(format!("{place} has no basis; write the basis after 依据： or basis:"));
        };
        if basis.is_empty() {
          return Some(format!("{place} has no basis text after its marker"));
        }
        None
      }
      "guess" => {
        if kind_payload(&raw, "Guess", "猜测").is_none_or(str::is_empty) {
          return Some(format!("{place} has no deciding text; name what would settle it"));
        }
        None
      }
      "unk" if ["Not checked", "没有核对"].contains(&raw.as_str()) => None,
      "unk" => Some(format!("{place} must read only Not checked or 没有核对")),
      _ => unreachable!("the label kind was selected from KINDS"),
    },
    many => Some(format!("{place} names {} kinds; use one of fact, inf, guess, unk", many.len())),
  }
}

/// The payload after a visible kind name, or `None` when the text names another kind.
fn kind_payload<'a>(text: &'a str, english: &str, chinese: &str) -> Option<&'a str> {
  [english, chinese].into_iter().find_map(|kind| {
    let prefix = format!("{kind} {SEPARATOR}");
    text.strip_prefix(&prefix).map(str::trim)
  })
}

/// Whether an inference payload starts with an English or Chinese basis marker.
fn starts_with_basis_marker(text: &str) -> bool {
  BASIS_MARKERS.iter().any(|marker| text.starts_with(marker))
    || text
      .get(..BASIS_MARKER_EN.len())
      .is_some_and(|marker| marker.eq_ignore_ascii_case(BASIS_MARKER_EN))
}

/// The basis text after the first basis marker, trimmed, or `None` when the text carries no marker.
fn basis(text: &str) -> Option<String> {
  let chinese = BASIS_MARKERS
    .iter()
    .filter_map(|marker| text.find(marker).map(|start| start + marker.len()))
    .min();
  let english =
    find_ascii_case_insensitive(text, BASIS_MARKER_EN).map(|start| start + BASIS_MARKER_EN.len());
  chinese
    .into_iter()
    .chain(english)
    .min()
    .map(|start| str_methods::collapse_whitespace(&text[start..]))
}

/// The byte offset of the first ASCII `needle` in `text`, ignoring case. A match starts on a character boundary because
/// every byte of an ASCII needle lies below 0x80 and no byte of a multibyte character does.
fn find_ascii_case_insensitive(text: &str, needle: &str) -> Option<usize> {
  text
    .as_bytes()
    .windows(needle.len())
    .position(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

/// Whether the label is its own source: a linked anchor, or a local-source marker it carries.
fn is_source(nodes: &[Element], label: usize) -> bool {
  let node = &nodes[label];
  if node.tag == "a" {
    return href(node).is_some_and(|href| !href.starts_with('#'));
  }
  if node.tag == "span" && node.classes.contains("dl-local") {
    return true;
  }
  descendants(nodes, label).into_iter().any(|index| {
    let node = &nodes[index];
    (node.tag == "a" && href(node).is_some_and(|href| !href.starts_with('#')))
      || (node.tag == "span" && node.classes.contains("dl-local"))
  })
}

/// The element's `href` attribute, trimmed, when it is non-empty.
fn href(node: &Element) -> Option<&str> {
  node.attrs.get("href")?.as_deref().map(str::trim).filter(|href| !href.is_empty())
}

/// Whether `data-nolabel` marks one content block rather than a container or inline element.
fn is_no_label_block(nodes: &[Element], index: usize) -> bool {
  let node = &nodes[index];
  if NO_LABEL_CONTAINER_TAGS.contains(&node.tag.as_str())
    || INLINE_TAGS.contains(&node.tag.as_str())
  {
    return false;
  }
  if ["figure", "table"].contains(&node.tag.as_str()) {
    return true;
  }
  !descendants(nodes, index)
    .into_iter()
    .any(|child| !INLINE_TAGS.contains(&nodes[child].tag.as_str()))
}

/// Whether the element is a block whose only content is a draft card's link, which states no claim: the card shows the
/// registered message.
fn holds_only_a_draft_card(nodes: &[Element], index: usize) -> bool {
  let mut cards = 0;
  for child in &nodes[index].children {
    match child {
      Child::Element(child) if nodes[*child].classes.contains(DRAFT_CARD_CLASS) => cards += 1,
      Child::Text(text) if str_methods::strip(text).is_empty() => {}
      _ => return false,
    }
  }
  cards > 0
}

/// Whether the element or an ancestor's semantic region states no claim.
fn exempt(nodes: &[Element], index: usize) -> bool {
  let node = &nodes[index];
  if node.attrs.contains_key(NO_LABEL_ATTRIBUTE) && is_no_label_block(nodes, index) {
    return true;
  }
  if holds_only_a_draft_card(nodes, index) {
    return true;
  }
  let mut current = Some(index);
  while let Some(position) = current {
    let node = &nodes[position];
    if EXEMPT_TAGS.contains(&node.tag.as_str())
      || node.classes.contains("foot")
      || node.classes.contains("flow")
      || node.classes.contains("kicker")
      || node.classes.contains("meta")
      || (node.tag == "blockquote" && node.classes.contains("asked"))
      || (node.tag == "p" && (node.classes.contains("q") || node.classes.contains("rec")))
      || (node.tag == "p" && node.classes.contains("resolved"))
    {
      return true;
    }
    current = node.parent;
  }
  is_fork_option(nodes, index)
}

/// Whether the element sits in a fork's option line: a list item inside a `div.fork`, above any fold.
fn is_fork_option(nodes: &[Element], index: usize) -> bool {
  let mut current = Some(index);
  let mut in_item = false;
  while let Some(position) = current {
    let node = &nodes[position];
    if node.tag == "details" {
      return false;
    }
    if node.tag == "li" {
      in_item = true;
    }
    if node.tag == "div" && node.classes.contains("fork") {
      return in_item;
    }
    current = node.parent;
  }
  false
}

/// The collapsed text of the nearest section's h2, or the part of the page that holds the element.
fn section(nodes: &[Element], element: usize) -> String {
  let mut ancestor = nodes[element].parent;
  let mut in_header = false;
  while let Some(index) = ancestor {
    if nodes[index].tag == "section" {
      let heading = find(nodes, index, "h2", &[])
        .first()
        .map(|&heading| str_methods::collapse_whitespace(&element_text(nodes, heading)));
      let heading = heading.unwrap_or_else(|| "<no section>".to_owned());
      return format!("section {}", text_repr::str_repr(&heading));
    }
    in_header |= nodes[index].tag == "header";
    ancestor = nodes[index].parent;
  }
  if in_header { "the page header".to_owned() } else { "the page body".to_owned() }
}

/// A failure that names the unlabelled sentence and its section.
fn missing_label(nodes: &[Element], element: usize, sentence: &str) -> String {
  format!(
    "{}: statement {} has no label; add one label of fact, inference, guess or not checked",
    section(nodes, element),
    text_repr::str_repr(&snippet(sentence))
  )
}

/// The first `SNIPPET_CHARS` characters of a collapsed text.
fn snippet(text: &str) -> String {
  let collapsed = str_methods::collapse_whitespace(text);
  collapsed.chars().take(SNIPPET_CHARS).collect()
}

/// The label's collapsed text, as a quoted value.
fn label_text(nodes: &[Element], label: usize) -> String {
  text_repr::str_repr(&str_methods::collapse_whitespace(&element_text(nodes, label)))
}

/// The sentence units of one segment: each run up to a sentence terminator, and the last run when it holds text.
fn units(text: &str) -> Vec<String> {
  let characters = text.chars().collect::<Vec<_>>();
  let mut units: Vec<String> = Vec::new();
  let mut start = 0;
  for (index, character) in characters.iter().enumerate() {
    if !terminator(&characters, start, index, *character) {
      continue;
    }
    units.push(characters[start..=index].iter().collect());
    start = index + 1;
  }
  if start < characters.len() {
    units.push(characters[start..].iter().collect());
  }
  units
    .into_iter()
    .map(|unit| str_methods::collapse_whitespace(&unit))
    .filter(|unit| unit.chars().any(char::is_alphanumeric))
    .collect()
}

/// Whether the character at `index` ends a sentence.
fn terminator(characters: &[char], sentence_start: usize, index: usize, character: char) -> bool {
  match character {
    '。' | '！' | '？' => true,
    '!' | '?' => sentence_end(characters, index + 1),
    '.' => {
      sentence_end(characters, index + 1)
        && !decimal(characters, index)
        && !ordinal_marker(characters, sentence_start, index)
        && !abbreviation(characters, index)
    }
    _ => false,
  }
}

/// Whether the period follows only a number since the current sentence started, as in a list marker.
fn ordinal_marker(characters: &[char], sentence_start: usize, index: usize) -> bool {
  let marker = characters[sentence_start..index].iter().collect::<String>();
  let marker = marker.trim();
  !marker.is_empty() && marker.chars().all(|character| character.is_ascii_digit())
}

/// Whether the position after a terminator reaches whitespace, the end, or closing marks before one of them.
fn sentence_end(characters: &[char], mut index: usize) -> bool {
  while let Some(character) = characters.get(index) {
    if !"”\"」』）)]".contains(*character) {
      break;
    }
    index += 1;
  }
  characters.get(index).is_none_or(|character| character.is_whitespace())
}

/// Whether the period at `index` sits between two digits.
fn decimal(characters: &[char], index: usize) -> bool {
  index > 0
    && characters[index - 1].is_ascii_digit()
    && characters.get(index + 1).is_some_and(char::is_ascii_digit)
}

/// Whether the period at `index` closes one of the abbreviations that does not end a sentence.
fn abbreviation(characters: &[char], index: usize) -> bool {
  let mut start = index;
  while start > 0 && (characters[start - 1].is_alphanumeric() || characters[start - 1] == '.') {
    start -= 1;
  }
  let word = characters[start..index].iter().collect::<String>().to_lowercase();
  ABBREVIATIONS.contains(&word.as_str())
}

/// The text of an element and its descendants, leaving out the labels.
fn text_without_labels(nodes: &[Element], element: usize) -> String {
  fn append(nodes: &[Element], element: usize, text: &mut String) {
    for child in &nodes[element].children {
      match child {
        Child::Element(index)
          if nodes[*index].classes.contains(LABEL_CLASS) || nodes[*index].tag == "th" => {}
        Child::Element(index) => {
          text.push(' ');
          append(nodes, *index, text);
          text.push(' ');
        }
        Child::Text(value) => text.push_str(value),
      }
    }
  }
  let mut text = String::new();
  append(nodes, element, &mut text);
  text
}

#[cfg(test)]
#[path = "claim_labels_tests.rs"]
mod tests;
