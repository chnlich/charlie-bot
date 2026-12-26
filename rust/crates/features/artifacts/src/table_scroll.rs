//! The scroll box of each table on a page that `charliebot artifact wrap` writes, and each cell's minimum width. The
//! genre templates style both below 859 px: a column keeps a readable width, and a table that no longer fits scrolls
//! inside its box while the page does not. From 859 px up the box is `display:contents`, so it changes no layout.

use charliebot_core::str_methods;
use charliebot_html::dom::{element_text, parse_dom};
use charliebot_html::{EventKind, parse_with};

/// A cell's `data-w` names its minimum width in em: the width of its text, at most this. A column of short text so
/// keeps its own width, and only a column narrower than its text needs grows. The templates carry one rule per value
/// from 2 up to this.
const MAX_CELL_EM: usize = 8;

/// The fragment with each `table` inside a `div.tscroll` and a `data-w` on each cell of two or more characters.
pub(crate) fn with_table_scroll(fragment: &str) -> Result<String, String> {
  let mut insertions: Vec<(usize, String)> = Vec::new();
  let mut open_tables = 0usize;
  parse_with(fragment, true, |event| {
    let is_table = event.args[0].as_str() == Some("table");
    match event.kind {
      EventKind::StartTag if is_table => {
        open_tables += 1;
        insertions.push((event.byte_offset, "<div class=\"tscroll\">".to_owned()));
      }
      EventKind::EndTag if is_table && open_tables > 0 => {
        open_tables -= 1;
        let close = fragment[event.byte_offset..].find('>').expect("an end tag closes with `>`");
        insertions.push((event.byte_offset + close + 1, "</div>".to_owned()));
      }
      _ => {}
    }
  })
  .map_err(|error| format!("{}: {}", error.exception, error.message))?;
  if open_tables > 0 {
    return Err("a <table> has no </table>; close it so its scroll box can close".to_owned());
  }

  let nodes = parse_dom(fragment).map_err(|error| format!("{error:#}"))?;
  for (index, node) in nodes.iter().enumerate() {
    if node.tag == "td" || node.tag == "th" {
      let em = text_em(&element_text(&nodes, index));
      if em >= 2 {
        insertions.push((node.open_end - 1, format!(" data-w=\"{em}\"")));
      }
    }
  }
  insertions.sort_by_key(|(at, _)| *at);

  let mut page = String::with_capacity(fragment.len());
  let mut copied = 0;
  for (at, text) in insertions {
    page.push_str(&fragment[copied..at]);
    page.push_str(&text);
    copied = at;
  }
  page.push_str(&fragment[copied..]);
  Ok(page)
}

/// The width of `text` in whole em, rounded down and capped: a CJK or other wide character takes 1 em, any other half.
fn text_em(text: &str) -> usize {
  let halves: usize = str_methods::collapse_whitespace(text)
    .chars()
    .map(|character| if character >= '\u{2E80}' { 2 } else { 1 })
    .sum();
  (halves / 2).min(MAX_CELL_EM)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn tables_take_a_scroll_box_and_cells_the_width_of_their_text() {
    let fragment = "<p>a</p><table class=\"t\"><tr><th>#</th><td data-h=\"x\">四个汉字</td></tr>\
       <tr><td><table><tr><td>a long latin sentence here</td></tr></table></td></tr></table>";
    let page = with_table_scroll(fragment).unwrap();
    assert!(page.starts_with("<p>a</p><div class=\"tscroll\"><table class=\"t\"><tr><th>#</th>"));
    assert!(page.contains("<td data-h=\"x\" data-w=\"4\">四个汉字</td>"));
    assert!(page.contains("<div class=\"tscroll\"><table><tr><td data-w=\"8\">"));
    assert!(page.ends_with("</table></div></td></tr></table></div>"));
  }

  #[test]
  fn a_table_left_open_is_refused() {
    assert!(with_table_scroll("<table><tr><td>a</td></tr>").is_err());
  }
}
