//! The `claim-labels` check: each statement sentence carries exactly one label that names its kind. A fact label is
//! its own source link or local-source marker, an inference names its basis, a guess names what would decide it, and an
//! unchecked statement says so. The page header's sentences that state a result carry labels too, while its headline, a
//! kicker and a meta chip are titles and metadata. Blocks that state no claim carry no label: the requester's quoted
//! words, a fork's question, its option lines, its recommendation and its resolved answer, drawings, table headers and
//! the page foot. A block that states no claim carries the `data-nolabel` attribute: the restatement of the request, a
//! planned step and a source line. A table takes one shared source label under the table, or one label at the end of
//! each row.
//!
//! The check reads classes, attributes and text only. Whether a label is true, or a source supports its sentence, is
//! the Source Check's job.

use charliebot_core::{str_methods, text_repr};
use charliebot_html::dom::{Child, Element, descendants, element_text, find};

use crate::assertion_outcome::{AssertionOutcome, outcome};

/// The assertion's name in its outcomes.
pub(crate) const CLAIM_LABELS: &str = "claim-labels";

/// The class that marks a label, and the four kind classes it carries.
const LABEL_CLASS: &str = "lb";
const KINDS: [&str; 4] = ["fact", "inf", "guess", "unk"];
/// The attribute that marks a block as stating no claim, such as the planned steps of a plan.
const NO_LABEL_ATTRIBUTE: &str = "data-nolabel";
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
      for sentence in &segment_units {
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
    return;
  }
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

/// Whether the element holds exactly one fact label, the source shared by the table's cells.
fn holds_shared_source_label(nodes: &[Element], element: usize) -> bool {
  let labels = std::iter::once(element)
    .chain(descendants(nodes, element))
    .filter(|&index| nodes[index].classes.contains(LABEL_CLASS))
    .collect::<Vec<_>>();
  labels.len() == 1 && nodes[labels[0]].classes.contains("fact")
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

/// Whether the element or an ancestor states no claim.
fn exempt(nodes: &[Element], index: usize) -> bool {
  let mut current = Some(index);
  while let Some(position) = current {
    let node = &nodes[position];
    if node.attrs.contains_key(NO_LABEL_ATTRIBUTE)
      || EXEMPT_TAGS.contains(&node.tag.as_str())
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
    if !terminator(&characters, index, *character) {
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
fn terminator(characters: &[char], index: usize, character: char) -> bool {
  match character {
    '。' | '！' | '？' => true,
    '!' | '?' => sentence_end(characters, index + 1),
    '.' => {
      sentence_end(characters, index + 1)
        && !decimal(characters, index)
        && !abbreviation(characters, index)
    }
    _ => false,
  }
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
mod tests {
  use super::*;
  use charliebot_html::dom::parse_dom;

  fn failures(source: &str) -> Vec<String> {
    check(&parse_dom(source).unwrap())
      .into_iter()
      .filter(|outcome| !outcome.passed)
      .map(|outcome| outcome.detail)
      .collect()
  }

  fn page(body: &str) -> String {
    format!("<html><body><main>{body}</main></body></html>")
  }

  fn page_with_header(header: &str, body: &str) -> String {
    format!("<html><body><header>{header}</header><main>{body}</main></body></html>")
  }

  #[test]
  fn an_unlabelled_statement_fails_and_names_its_sentence() {
    let details =
      failures(&page("<section><h2>1 What changed</h2><p>The job ran on time.</p></section>"));
    assert_eq!(details.len(), 1);
    assert!(details[0].contains("section '1 What changed'"), "{}", details[0]);
    assert!(details[0].contains("The job ran on time."), "{}", details[0]);
  }

  #[test]
  fn a_header_sentence_without_a_label_fails_and_with_one_passes() {
    let bare = failures(&page_with_header(
      r#"<p class="kicker">Sitrep</p><h1>A title</h1><p class="sub">The job ran on time.</p>"#,
      "",
    ));
    assert_eq!(bare.len(), 1, "{bare:#?}");
    assert!(bare[0].contains("the page header"), "{}", bare[0]);
    assert!(bare[0].contains("The job ran on time."), "{}", bare[0]);
    let labelled = failures(&page_with_header(
      r#"<p class="kicker">Sitrep</p><h1>A title</h1><p class="sub">The job ran on time.<a class="lb fact" href="https://example.com/r">Fact · run log</a></p>"#,
      "",
    ));
    assert!(labelled.is_empty(), "{labelled:#?}");
  }

  #[test]
  fn a_meta_chip_carries_no_label() {
    let header = concat!(
      r#"<div class="meta"><span class="mtag">system · example</span></div>"#,
      r#"<p class="sub">The job ran on time.<a class="lb fact" href="https://example.com/r">Fact · run log</a></p>"#,
    );
    assert!(failures(&page_with_header(header, "")).is_empty());
  }

  #[test]
  fn an_explain_you_know_row_without_a_label_fails() {
    let body = concat!(
      r#"<section class="plan-section"><div class="triad">"#,
      r#"<div class="row"><span class="k">You know</span><div>Sixteen bins cap the variants.</div></div>"#,
      r#"</div></section>"#,
    );
    let details = failures(&page(body));
    assert_eq!(details.len(), 1, "{details:#?}");
    assert!(details[0].contains("Sixteen bins cap the variants."), "{}", details[0]);
    let labelled = failures(&page(concat!(
      r#"<section class="plan-section"><div class="triad">"#,
      r#"<div class="row"><span class="k">You know</span><div>Sixteen bins cap the variants.<span class="lb fact dl-local">Fact · requester's message</span></div></div>"#,
      r#"</div></section>"#,
    )));
    assert!(labelled.is_empty(), "{labelled:#?}");
  }

  #[test]
  fn a_sitrep_what_you_decide_answer_without_a_label_fails() {
    let body = concat!(
      r#"<section><h2>3 What you need to know or decide</h2><div class="answers"><div class="answer">"#,
      r#"<p class="q">What you decide</p><p class="a">Two items, in the table below.</p>"#,
      r#"</div></div></section>"#,
    );
    let details = failures(&page(body));
    assert_eq!(details.len(), 1, "{details:#?}");
    assert!(details[0].contains("Two items, in the table below."), "{}", details[0]);
    let labelled = failures(&page(concat!(
      r#"<section><h2>3 What you need to know or decide</h2><div class="answers"><div class="answer">"#,
      r#"<p class="q">What you decide</p><p class="a">Two items, in the table below.<span class="lb fact dl-local">Fact · the table below</span></p>"#,
      r#"</div></div></section>"#,
    )));
    assert!(labelled.is_empty(), "{labelled:#?}");
  }

  #[test]
  fn a_labelled_statement_passes() {
    assert!(failures(&page(
      r#"<section><h2>1 What changed</h2><p>The job ran on time.<a class="lb fact" href="https://example.com/run">Fact · run log</a></p></section>"#
    ))
    .is_empty());
  }

  #[test]
  fn each_kind_without_its_payload_fails_and_names_its_sentence() {
    let body = concat!(
      r#"<section><h2>2 Results</h2>"#,
      r#"<p>One job ran.<span class="lb fact">Fact · run log</span></p>"#,
      r#"<p>Two jobs ran.<span class="lb inf">Inference · basis:</span></p>"#,
      r#"<p>Three jobs ran.<span class="lb guess">Guess ·</span></p></section>"#,
    );
    let details = failures(&page(body));
    assert_eq!(details.len(), 3, "{details:#?}");
    assert!(details.iter().any(|detail| detail.contains("names no source")), "{details:#?}");
    assert!(details.iter().any(|detail| detail.contains("no basis text")), "{details:#?}");
    assert!(details.iter().any(|detail| detail.contains("no deciding text")), "{details:#?}");
  }

  #[test]
  fn a_paragraph_of_two_sentences_with_one_label_fails_and_two_labels_pass() {
    let one = failures(&page(
      r#"<p>First sentence. Second sentence.<a class="lb fact" href="https://example.com/r">Fact · run log</a></p>"#,
    ));
    assert_eq!(one.len(), 2, "{one:#?}");
    assert!(one[0].contains("First sentence."), "{}", one[0]);
    assert!(one[1].contains("Second sentence."), "{}", one[1]);
    let two = failures(&page(
      r#"<p>First sentence.<a class="lb fact" href="https://example.com/r">Fact · run log</a> Second sentence.<a class="lb inf">Inference · basis: the second run</a></p>"#,
    ));
    assert!(two.is_empty(), "{two:#?}");
  }

  #[test]
  fn a_second_label_on_one_sentence_fails() {
    let details = failures(&page(
      r#"<p>One sentence.<a class="lb fact" href="https://example.com/r">Fact · run log</a><span class="lb inf">Inference · basis: the run</span></p>"#,
    ));
    assert_eq!(details.len(), 1, "{details:#?}");
    assert!(details[0].contains("follows no statement"), "{}", details[0]);
  }

  #[test]
  fn a_table_under_one_shared_label_passes_and_an_unlabelled_row_fails() {
    let shared = failures(&page(
      r#"<table><tr><td>Job A</td><td>ran</td></tr></table><p><a class="lb fact" href="https://example.com/r">Fact · run log</a></p>"#,
    ));
    assert!(shared.is_empty(), "{shared:#?}");
    let bare = failures(&page(r#"<table><tr><td>Job A</td><td>ran</td></tr></table>"#));
    assert_eq!(bare.len(), 1, "{bare:#?}");
    assert!(bare[0].contains("table row"), "{}", bare[0]);
  }

  #[test]
  fn a_non_fact_label_does_not_exempt_table_rows() {
    let details = failures(&page(
      r#"<table><tr><td>Job A</td><td>ran</td></tr></table><p><span class="lb unk">Not checked</span></p>"#,
    ));
    assert_eq!(details.len(), 1, "{details:#?}");
    assert!(details[0].contains("table row"), "{}", details[0]);
  }

  #[test]
  fn a_table_inside_a_wrapper_takes_the_label_after_the_wrapper() {
    let body = concat!(
      r#"<div class="tw"><table><tr><td>Job A</td><td>ran</td></tr></table></div>"#,
      r#"<p><a class="lb fact" href="https://example.com/r">Fact · run log</a></p>"#,
    );
    assert!(failures(&page(body)).is_empty());
  }

  #[test]
  fn a_figure_label_in_its_caption_passes() {
    assert!(failures(&page(
      r#"<figure><svg><text>a</text></svg><figcaption>The build time fell.<a class="lb fact" href="https://example.com/r">Fact · run log</a></figcaption></figure>"#
    ))
    .is_empty());
  }

  #[test]
  fn a_fork_question_options_and_recommendation_carry_no_label() {
    let body = concat!(
      r#"<div class="fork"><p class="q"><span class="fn">1</span> Which one?</p>"#,
      r#"<ul><li>「keep」: keep the file.</li><li>「delete」: delete the file.</li></ul>"#,
      r#"<p class="rec">Recommendation: 「keep」.</p></div>"#,
    );
    assert!(failures(&page(body)).is_empty());
  }

  #[test]
  fn an_unlabelled_statement_inside_a_fold_fails() {
    let details =
      failures(&page(r#"<details><summary>More</summary><p>The log was read.</p></details>"#));
    assert_eq!(details.len(), 1, "{details:#?}");
    assert!(details[0].contains("The log was read."), "{}", details[0]);
  }

  #[test]
  fn a_planned_block_marked_with_data_nolabel_carries_no_label() {
    assert!(
      failures(&page(r#"<section data-nolabel><p>Add the command.</p></section>"#)).is_empty()
    );
  }

  #[test]
  fn a_label_with_no_kind_or_two_kinds_fails() {
    let no_kind = failures(&page(r#"<p>Text.<span class="lb">Fact · run log</span></p>"#));
    assert_eq!(no_kind.len(), 1, "{no_kind:#?}");
    assert!(no_kind[0].contains("names no kind"), "{}", no_kind[0]);
    let two = failures(&page(
      r#"<p>Text.<a class="lb fact inf" href="https://example.com/r">Fact · run log</a></p>"#,
    ));
    assert_eq!(two.len(), 1, "{two:#?}");
    assert!(two[0].contains("names 2 kinds"), "{}", two[0]);
  }

  #[test]
  fn a_chinese_fact_label_with_a_local_source_passes() {
    assert!(
      failures(&page(
        r#"<p>任务按时跑完。<span class="lb fact dl-local">事实 · 12-19 运行记录</span></p>"#
      ))
      .is_empty()
    );
  }

  #[test]
  fn a_local_source_marker_inside_the_fact_label_passes() {
    assert!(failures(&page(
      r#"<p>The job ran.<span class="lb fact">Fact · <span class="dl-local">run log</span></span></p>"#
    ))
    .is_empty());
  }

  #[test]
  fn a_fragment_link_does_not_count_as_a_fact_source() {
    let details = failures(&page(
      r##"<p>The job ran.<a class="lb fact" href="#source">Fact · run log</a></p>"##,
    ));
    assert_eq!(details.len(), 1, "{details:#?}");
    assert!(details[0].contains("names no source"), "{}", details[0]);
  }

  #[test]
  fn the_visible_label_text_names_its_kind() {
    let cases = [
      (
        r#"<span class="lb fact dl-local">Inference · basis: the log</span>"#,
        "does not name its kind and source",
      ),
      (r#"<span class="lb inf">Fact · run log</span>"#, "does not name its kind and basis"),
      (r#"<span class="lb guess">Not checked</span>"#, "no deciding text"),
      (
        r#"<span class="lb unk">Not checked because the log was unavailable</span>"#,
        "must read only Not checked or 没有核对",
      ),
    ];
    for (label, problem) in cases {
      let details = failures(&page(&format!("<p>The job ran.{label}</p>")));
      assert_eq!(details.len(), 1, "{label}: {details:#?}");
      assert!(details[0].contains(problem), "{label}: {}", details[0]);
    }
  }

  #[test]
  fn an_inference_basis_in_either_language_passes() {
    for label in [
      r#"<span class="lb inf">Inference · basis: the last line is a timeout</span>"#,
      r#"<span class="lb inf">推断 · 依据：日志末行是连接超时</span>"#,
    ] {
      assert!(
        failures(&page(&format!("<p>The cause is a timeout.{label}</p>"))).is_empty(),
        "{label}"
      );
    }
  }

  #[test]
  fn basis_reads_an_ascii_marker_after_text_whose_lowercase_changes_byte_length() {
    assert_eq!(
      basis("İnference · basis: the log's last line"),
      Some("the log's last line".to_owned())
    );
    assert_eq!(basis("Inference · BASIS: the log"), Some("the log".to_owned()));
    assert_eq!(basis("İnference · no marker"), None);
  }

  #[test]
  fn basis_reads_the_marker_after_unicode_prefixes() {
    for prefix in ["İ", "ẞ", "Ω", "K", "Σ", "ﬁ"] {
      let text = format!("{prefix}nference · basis: the log");
      assert_eq!(basis(&text), Some("the log".to_owned()), "{text}");
    }
  }

  #[test]
  fn a_guess_with_deciding_text_and_an_unchecked_label_pass() {
    assert!(failures(&page(
      r#"<p>The volume doubles.<span class="lb guess">Guess · check next week's schedule</span></p>"#
    ))
    .is_empty());
    for label in ["Not checked", "没有核对"] {
      let page = format!(r#"<p>The summary is complete.<span class="lb unk">{label}</span></p>"#);
      assert!(failures(&page).is_empty(), "{label}");
    }
  }

  #[test]
  fn a_table_row_with_two_labels_fails() {
    let details = failures(&page(concat!(
      r#"<table><tr><td>Job A ran.<a class="lb fact" href="https://example.com/a">Fact · log A</a></td>"#,
      r#"<td>Job B ran.<a class="lb fact" href="https://example.com/b">Fact · log B</a></td></tr></table>"#,
    )));
    assert_eq!(details.len(), 1, "{details:#?}");
    assert!(details[0].contains("carries 2 labels"), "{}", details[0]);
  }

  #[test]
  fn each_genre_template_carries_labels_on_every_statement() {
    for (name, source) in [
      ("sitrep", include_str!("../../../../../prompts/sitrep_template.html")),
      ("explain", include_str!("../../../../../prompts/explain_template.html")),
      ("debug", include_str!("../../../../../prompts/debug_template.html")),
      ("plan", include_str!("../../../../../prompts/plan_template.html")),
    ] {
      let details = failures(source);
      assert!(details.is_empty(), "{name}: {details:#?}");
    }
  }

  #[test]
  fn headings_requester_words_table_headers_and_the_foot_carry_no_label() {
    let body = concat!(
      r#"<h2>1 Heading</h2>"#,
      r#"<blockquote class="asked" data-kind="user">「Why?」</blockquote>"#,
      r#"<table><tr><th>Job</th><th>State</th></tr><tr><td>Job A</td><td>ran</td></tr></table>"#,
      r#"<p><a class="lb fact" href="https://example.com/r">Fact · run log</a></p>"#,
      r#"<div class="foot"><p>How to respond.</p></div>"#,
    );
    assert!(failures(&page(body)).is_empty());
  }
}
