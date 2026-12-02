//! The plain-text form of an HTML document.

use serde_json::Value;

use crate::parser::{EventKind, ParseError, parse_with};

/// The elements that start and end a line in the plain text. Text joined across inline elements stays on one line.
const BLOCK_TAGS: &[&str] = &[
  "address",
  "article",
  "aside",
  "blockquote",
  "body",
  "br",
  "dd",
  "details",
  "div",
  "dl",
  "dt",
  "fieldset",
  "figcaption",
  "figure",
  "footer",
  "form",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "head",
  "header",
  "hr",
  "li",
  "main",
  "nav",
  "ol",
  "p",
  "pre",
  "section",
  "summary",
  "table",
  "tbody",
  "td",
  "tfoot",
  "th",
  "thead",
  "tr",
  "ul",
];

/// Ends the plain text's current line, unless it is already at a line start.
fn end_line(text: &mut String) {
  if !text.is_empty() && !text.ends_with('\n') {
    text.push('\n');
  }
}

/// The document's text with every element's content, whether its `details` ancestor opens or not. `script` and
/// `style` text is markup, not document text. Each block element starts and ends its own line.
pub fn document_text(source: &str) -> Result<String, ParseError> {
  let mut hidden = 0usize;
  let mut text = String::new();
  parse_with(source, true, |event| match event.kind {
    EventKind::StartTag | EventKind::StartEndTag => {
      let tag = event.args[0].as_str().expect("a start-tag event has a tag");
      if BLOCK_TAGS.contains(&tag) {
        end_line(&mut text);
      }
      if matches!(tag, "script" | "style") && event.kind == EventKind::StartTag {
        hidden += 1;
      } else if event.kind == EventKind::StartEndTag && BLOCK_TAGS.contains(&tag) {
        end_line(&mut text);
      }
    }
    EventKind::EndTag => {
      let tag = event.args[0].as_str().expect("an end-tag event has a tag");
      if matches!(tag, "script" | "style") {
        hidden = hidden.saturating_sub(1);
      }
      if BLOCK_TAGS.contains(&tag) {
        end_line(&mut text);
      }
    }
    EventKind::Data => {
      if hidden == 0
        && let Value::String(chunk) = &event.args[0]
      {
        text.push_str(chunk);
      }
    }
    EventKind::EntityReference
    | EventKind::CharacterReference
    | EventKind::Comment
    | EventKind::Declaration
    | EventKind::ProcessingInstruction
    | EventKind::UnknownDeclaration => {}
  })?;
  let lines = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>();
  Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn document_text_keeps_folded_bodies_and_drops_script_and_style() {
    let text = document_text(
      r#"<html><head><title>Plan</title><style>.x { color: red }</style></head><body>
      <h1>Plan</h1><p>One <em>line</em>.</p><details><summary>More</summary><p>Folded body.</p></details>
      <script>drop(this)</script></body></html>"#,
    )
    .expect("the document parses");
    assert_eq!(text, "Plan\nPlan\nOne line.\nMore\nFolded body.");
  }

  #[test]
  fn document_text_breaks_block_elements_but_not_inline_elements() {
    let text = document_text("<p>in<b>line</b></p><p>next</p><pre>a\nb</pre>").expect("the document parses");
    assert_eq!(text, "inline\nnext\na\nb");
  }
}
