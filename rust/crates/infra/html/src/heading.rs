//! The heading that names a page: the text of its first `h1`. The page's browser tab and the page picker both read
//! it, so the two name a page alike.

use charliebot_core::str_methods;

use crate::dom::{self, Child, Element};

/// The text of `source`'s first `h1`: its tags removed, its character references decoded, the `span.status` badge left
/// out, and every whitespace run collapsed to one space. `None` when the source holds no `h1`, or its first `h1` has no
/// text. A `h1` inside a comment, a script or a style is no element, so it is never read.
pub fn heading_text(source: &str) -> Option<String> {
  let nodes = dom::parse_dom(source).ok()?;
  let heading = *dom::find(&nodes, 0, "h1", &[]).first()?;
  let mut text = String::new();
  append_text(&nodes, heading, &mut text);
  let collapsed = str_methods::collapse_whitespace(&text);
  (!collapsed.is_empty()).then_some(collapsed)
}

/// Appends the text below `element` to `output`, leaving out the genre badge that a genre template writes in its `h1`.
fn append_text(nodes: &[Element], element: usize, output: &mut String) {
  for child in &nodes[element].children {
    match child {
      Child::Element(child) if !is_genre_badge(&nodes[*child]) => {
        append_text(nodes, *child, output)
      }
      Child::Element(_) => {}
      Child::Text(text) => output.push_str(text),
    }
  }
}

/// Whether `element` is the page's genre badge: the `span.status` that a genre template puts in its `h1`, which labels
/// the genre rather than naming the page.
fn is_genre_badge(element: &Element) -> bool {
  element.tag == "span" && element.classes.contains("status")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_plain_heading_is_its_text() {
    assert_eq!(
      heading_text("<h1>Why the tint ramp took 47 minutes</h1>").as_deref(),
      Some("Why the tint ramp took 47 minutes")
    );
  }

  #[test]
  fn nested_tags_give_their_text_and_entities_give_their_characters() {
    assert_eq!(
      heading_text(r#"<h1>A &amp; B <code>&lt;fast&gt;</code> "two"</h1>"#).as_deref(),
      Some(r#"A & B <fast> "two""#)
    );
  }

  #[test]
  fn a_multi_line_heading_collapses_each_whitespace_run() {
    assert_eq!(
      heading_text("<h1>\n  The batched\n\tloader reads\n</h1>").as_deref(),
      Some("The batched loader reads")
    );
  }

  #[test]
  fn the_genre_badge_stays_out_of_the_heading() {
    assert_eq!(
      heading_text(r#"<h1>List Scheduled Triggers<span class="status">PLAN</span></h1>"#)
        .as_deref(),
      Some("List Scheduled Triggers")
    );
  }

  #[test]
  fn a_page_without_a_heading_has_none() {
    assert_eq!(heading_text("<p>no heading</p>"), None);
    assert_eq!(heading_text("<h1></h1>"), None);
    assert_eq!(heading_text("<h1> \n </h1>"), None);
    assert_eq!(heading_text(r#"<h1><span class="status">PLAN</span></h1>"#), None);
  }

  #[test]
  fn a_heading_in_a_comment_script_or_style_is_not_the_heading() {
    assert_eq!(heading_text("<!-- <h1>Hidden</h1> --><p>text</p>"), None);
    assert_eq!(heading_text("<script>const note = '<h1>Hidden</h1>';</script>"), None);
    assert_eq!(heading_text("<style>/* <h1>Hidden</h1> */</style>"), None);
  }

  #[test]
  fn the_first_heading_wins_and_an_svg_title_is_no_heading() {
    assert_eq!(heading_text("<h1>First</h1><h1>Second</h1>").as_deref(), Some("First"));
    assert_eq!(heading_text("<h1></h1><h1>Second</h1>"), None);
    assert_eq!(
      heading_text("<svg><title>Flow</title></svg><h1>Real heading</h1>").as_deref(),
      Some("Real heading")
    );
  }
}
