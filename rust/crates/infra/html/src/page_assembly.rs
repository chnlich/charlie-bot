//! The page assembly of a genre template: the template's head and style around a body fragment. `charliebot artifact
//! wrap` writes its pages through it, and so do the mock home's synthetic pages.

use crate::heading::heading_text;
use crate::{EscapeContext, EventKind, escape, parse_with};

/// The byte offsets of a template's body content: the end of its `<body>` tag and the start of its `</body>` tag.
fn body_bounds(template: &str) -> Result<(usize, usize), String> {
  let body_open =
    template.find("<body").ok_or_else(|| "genre template has no <body> tag".to_string())?;
  let open_end = template[body_open..]
    .find('>')
    .map(|index| body_open + index + 1)
    .ok_or_else(|| "genre template has an incomplete <body> tag".to_string())?;
  let close =
    template.find("</body>").ok_or_else(|| "genre template has no </body> tag".to_string())?;
  Ok((open_end, close))
}

/// The content between a template's `<body>` tag and its `</body>` tag.
pub fn template_body(template: &str) -> Result<&str, String> {
  let (open_end, close) = body_bounds(template)?;
  Ok(&template[open_end..close])
}

/// The byte range of a template head's `<title>` text: the end of its start tag and the start of its end tag.
fn title_bounds(head: &str) -> Option<(usize, usize)> {
  let mut in_head = false;
  let mut open = None;
  let mut bounds = None;
  parse_with(head, true, |event| match event.kind {
    EventKind::StartTag if event.tag() == "head" => in_head = true,
    EventKind::StartTag if event.tag() == "title" && in_head && open.is_none() => {
      open =
        Some(event.byte_offset + event.starttag_text.expect("a start tag carries its text").len());
    }
    EventKind::EndTag if event.tag() == "title" => {
      if let Some(start) = open.take() {
        bounds.get_or_insert((start, event.byte_offset));
      }
    }
    EventKind::EndTag if event.tag() == "head" => in_head = false,
    _ => {}
  })
  .ok()?;
  bounds
}

/// The template head with its `<title>` text replaced by the escaped text of `fragment`'s first heading. The head stays
/// as the template has it when the fragment has no heading or the head has no `<title>`.
fn titled_head(head: &str, fragment: &str) -> String {
  let Some(heading) = heading_text(fragment) else { return head.to_owned() };
  let Some((start, end)) = title_bounds(head) else { return head.to_owned() };
  format!("{}{}{}", &head[..start], escape(&heading, EscapeContext::Text), &head[end..])
}

/// The page of `template` with its body content replaced by `fragment` and its head `<title>` set to the fragment's
/// first heading: the style and the document's closing tags stay as the template has them. A fragment without a heading
/// keeps the template's title. `genre` names the page in a failure. Fails when the template has no body, or when the
/// assembled page holds a control byte other than a line feed, and then nothing is written.
pub fn assemble_page(genre: &str, template: &str, fragment: &str) -> Result<String, String> {
  let (open_end, close) = body_bounds(template)?;
  let assembled = format!(
    "{}\n{}\n{}",
    titled_head(&template[..open_end], fragment),
    fragment.trim_end_matches('\n'),
    &template[close..]
  );
  let bad: Vec<(usize, u8)> = assembled
    .bytes()
    .enumerate()
    .filter_map(|(offset, byte)| (byte < 0x20 && byte != b'\n').then_some((offset, byte)))
    .collect();
  if !bad.is_empty() {
    let named = bad
      .iter()
      .map(|(offset, byte)| format!("0x{byte:02x} at offset {offset}"))
      .collect::<Vec<_>>()
      .join(", ");
    return Err(format!(
      "assembled {genre} page has {} non-LF control bytes; write aborted: {named}",
      bad.len()
    ));
  }
  Ok(assembled)
}

#[cfg(test)]
mod tests {
  use super::*;

  const TEMPLATE: &str = concat!(
    "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n",
    "<title>CharlieBot Explain Template</title>\n</head>\n<body>\n</body>\n</html>\n",
  );

  /// The assembled page's head `<title>` text.
  fn title(page: &str) -> &str {
    let open = page.find("<title>").expect("the page has a title") + "<title>".len();
    let close = page.find("</title>").expect("the page closes its title");
    &page[open..close]
  }

  fn page(fragment: &str) -> String {
    assemble_page("explain", TEMPLATE, fragment).expect("the page assembles")
  }

  #[test]
  fn a_plain_heading_becomes_the_title() {
    assert_eq!(
      title(&page("<h1>Why the tint ramp took 47 minutes</h1>")),
      "Why the tint ramp took 47 minutes"
    );
  }

  #[test]
  fn a_heading_with_nested_tags_and_entities_gives_its_text_escaped() {
    assert_eq!(
      title(&page(r#"<h1>A &amp; B <code>&lt;fast&gt;</code></h1>"#)),
      "A &amp; B &lt;fast&gt;"
    );
  }

  #[test]
  fn a_multi_line_heading_collapses_its_whitespace() {
    assert_eq!(
      title(&page("<h1>\n  The batched\n   loader reads\n</h1>")),
      "The batched loader reads"
    );
  }

  #[test]
  fn a_fragment_without_a_heading_keeps_the_template_title() {
    assert_eq!(title(&page("<p>no heading</p>")), "CharlieBot Explain Template");
    assert_eq!(title(&page("<h1></h1>")), "CharlieBot Explain Template");
    assert_eq!(title(&page("<!-- <h1>Hidden</h1> -->")), "CharlieBot Explain Template");
  }

  #[test]
  fn a_body_title_is_left_alone() {
    let page = page("<svg><title>Flow</title></svg><h1>The real heading</h1>");
    assert_eq!(title(&page), "The real heading");
    assert!(page.contains("<svg><title>Flow</title></svg>"), "{page}");
    assert_eq!(page.matches("</title>").count(), 2);
  }

  #[test]
  fn a_heading_cannot_break_out_of_the_title_element() {
    let page = page(r#"<h1>a &lt;/title&gt; &amp; "b"</h1>"#);
    assert_eq!(title(&page), r#"a &lt;/title&gt; &amp; "b""#);
    assert_eq!(page.matches("<title>").count(), 1);
  }
}
