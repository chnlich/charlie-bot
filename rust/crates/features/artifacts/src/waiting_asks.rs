//! The block a waiting page that `charliebot artifact wrap` writes carries under its `h1`: one line for each open
//! `div.fork`, with the fork's question and recommendation, linking to the fork. Every word comes from the fork, so
//! the block reads in the page's language; a source label (`.lb`) stays on the fork, where it can be followed. It uses none of the fork grammar's class names, so no check or page script
//! reads it as a second fork.

use charliebot_core::str_methods;
use charliebot_html::dom::{Child, Element, find, parse_dom};
use charliebot_html::{EscapeContext, EventKind, escape, parse_with};

use crate::artifact_check::open_forks;

/// The fragment with the block after its first `h1`. A fragment without an open fork or without `</h1>` comes back
/// unchanged: only the heading marks a place inside the page column. Each fork already carries its id
/// (`fork_ids::with_fork_ids`).
pub(crate) fn with_waiting_asks(fragment: &str) -> Result<String, String> {
  let nodes = parse_dom(fragment).map_err(|error| format!("{error:#}"))?;
  let lines: String =
    open_forks(&nodes).into_iter().map(|(_, fork)| ask_line(&nodes, fork)).collect();
  if lines.is_empty() {
    return Ok(fragment.to_owned());
  }
  let mut after_heading = None;
  parse_with(fragment, true, |event| {
    if event.kind == EventKind::EndTag && event.tag() == "h1" && after_heading.is_none() {
      let close = fragment[event.byte_offset..].find('>').expect("an end tag closes with `>`");
      after_heading = Some(event.byte_offset + close + 1);
    }
  })
  .map_err(|error| format!("{}: {}", error.exception, error.message))?;
  let Some(at) = after_heading else {
    return Ok(fragment.to_owned());
  };
  Ok(format!("{}\n<nav class=\"asks\">\n{lines}</nav>{}", &fragment[..at], &fragment[at..]))
}

/// The block's line for the open fork at `fork`.
fn ask_line(nodes: &[Element], fork: usize) -> String {
  let id = nodes[fork].attrs.get("id").and_then(Option::as_deref).unwrap_or_default();
  let text = |element: usize| str_methods::collapse_whitespace(&unlabelled_text(nodes, element));
  // The question is the `p.q` that carries the fork's number, which need not be the first `p.q`.
  let questions = find(nodes, fork, "p", &["q"]);
  let numbered = questions
    .iter()
    .find_map(|&q| find(nodes, q, "span", &["fn"]).first().map(|&number| (q, text(number))));
  let (question, number) = match numbered {
    Some((question, number)) => (Some(question), number),
    None => (questions.first().copied(), String::new()),
  };
  let asked = question.map(text).unwrap_or_default();
  let asked = str_methods::strip(asked.strip_prefix(&number).unwrap_or(&asked)).to_owned();
  let recommended =
    find(nodes, fork, "p", &["rec"]).first().map(|&rec| text(rec)).unwrap_or_default();
  let shown = |text: &str| escape(text, EscapeContext::Text).to_string();
  format!(
    "<p data-nolabel><a href=\"#{id}\"><span class=\"an\">{}</span><b>{}</b><span class=\"ar\">{}</span></a></p>\n",
    shown(&number),
    shown(&asked),
    shown(&recommended)
  )
}

/// The text of `element` without its source labels.
fn unlabelled_text(nodes: &[Element], element: usize) -> String {
  nodes[element]
    .children
    .iter()
    .map(|child| match child {
      Child::Text(text) => text.clone(),
      Child::Element(child) if nodes[*child].classes.contains("lb") => String::new(),
      Child::Element(child) => unlabelled_text(nodes, *child),
    })
    .collect()
}
