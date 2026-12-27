//! The scroll box of each drawn figure without a narrow version on a page that `charliebot artifact wrap` writes. A
//! figure is an outermost `svg` with a `viewBox` and text; its minimum width, `--fw`, keeps its smallest text at
//! `MIN_TEXT_PX` on screen. The genre templates apply it below 859 px inside a box that scrolls; from 859 px up the box
//! is `display:contents`, so it changes no layout.

use std::sync::LazyLock;

use charliebot_core::str_methods;
use charliebot_html::dom::{Child, Element, descendants, parse_dom};
use charliebot_html::{EventKind, parse_with};
use regex::Regex;

const MIN_TEXT_PX: f64 = 11.0;
/// A figure whose minimum width is at most this fits the 292 px sitrep chart at 411 px and takes no box, because a box
/// stops the figure's margins from collapsing with its neighbours'.
const FITS_PX: f64 = 292.0;
/// The size taken for text that no `svg` element sizes: below the templates' body sizes, so it errs toward a wider
/// figure.
const INHERITED_TEXT: f64 = 12.0;

static FONT_SIZE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(?i)\bfont(-size)?\s*:\s*[^;{}]*?([0-9]*\.?[0-9]+)px")
    .expect("the font size pattern compiles")
});

/// The fragment with each such figure inside a `span.fscroll`, a phrasing element so that a figure in a `p` stays there.
pub(crate) fn with_figure_scroll(fragment: &str) -> Result<String, String> {
  let nodes = parse_dom(fragment).map_err(|error| format!("{error:#}"))?;

  // The end of each outermost `svg`, in the order of their start tags, which is the order of `nodes`.
  let mut spans: Vec<(usize, usize)> = Vec::new();
  let mut depth = 0usize;
  let mut start = 0;
  parse_with(fragment, true, |event| {
    if event.args[0].as_str() != Some("svg") {
      return;
    }
    match event.kind {
      EventKind::StartTag => {
        if depth == 0 {
          start = event.byte_offset;
        }
        depth += 1;
      }
      EventKind::StartEndTag if depth == 0 => spans.push((event.byte_offset, event.byte_offset)),
      EventKind::EndTag if depth > 0 => {
        depth -= 1;
        if depth == 0 {
          let close = fragment[event.byte_offset..].find('>').expect("an end tag closes with `>`");
          spans.push((start, event.byte_offset + close + 1));
        }
      }
      _ => {}
    }
  })
  .map_err(|error| format!("{}: {}", error.exception, error.message))?;
  if depth > 0 {
    return Err("an <svg> has no </svg>; close it so its scroll box can close".to_owned());
  }

  let outermost =
    (0..nodes.len()).filter(|&index| nodes[index].tag == "svg" && !inside_svg(&nodes, index));
  let mut page = String::with_capacity(fragment.len());
  let mut copied = 0;
  for (index, (start, end)) in outermost.zip(spans) {
    let Some(width) = min_width(&nodes, index) else { continue };
    if has_narrow_pair(&nodes, index) {
      continue;
    }
    page.push_str(&fragment[copied..start]);
    page.push_str(&format!("<span class=\"fscroll\" style=\"--fw:{width}px\">"));
    page.push_str(&fragment[start..end]);
    page.push_str("</span>");
    copied = end;
  }
  page.push_str(&fragment[copied..]);
  Ok(page)
}

fn inside_svg(nodes: &[Element], index: usize) -> bool {
  std::iter::successors(nodes[index].parent, |&parent| nodes[parent].parent)
    .any(|parent| nodes[parent].tag == "svg")
}

/// Whether the figure is one of a `svg.wide` and `svg.narrow` pair of siblings, which the templates switch between.
fn has_narrow_pair(nodes: &[Element], index: usize) -> bool {
  let classes = &nodes[index].classes;
  let other = if classes.contains("wide") {
    "narrow"
  } else if classes.contains("narrow") {
    "wide"
  } else {
    return false;
  };
  let parent = nodes[index].parent.expect("an element below the root has a parent");
  nodes[parent].children.iter().any(|child| match child {
    Child::Element(child) => nodes[*child].tag == "svg" && nodes[*child].classes.contains(other),
    Child::Text(_) => false,
  })
}

/// The width in px below which the figure's smallest text is under `MIN_TEXT_PX`, or `None` for a figure that needs no
/// box.
fn min_width(nodes: &[Element], svg: usize) -> Option<u32> {
  let view_box = nodes[svg].attrs.get("viewbox")?.as_deref()?;
  let view_width: f64 = view_box
    .split(|c: char| c == ',' || c.is_ascii_whitespace())
    .filter(|part| !part.is_empty())
    .nth(2)?
    .parse()
    .ok()?;

  let mut smallest = f64::INFINITY;
  for index in std::iter::once(svg).chain(descendants(nodes, svg)) {
    let node = &nodes[index];
    let text = node.children.iter().filter_map(|child| match child {
      Child::Text(text) => Some(text.as_str()),
      Child::Element(_) => None,
    });
    if node.tag == "style" {
      for size in text.flat_map(|css| FONT_SIZE.captures_iter(css)) {
        smallest = smallest.min(size[2].parse().expect("the pattern matches a number"));
      }
    } else if !["title", "desc"].contains(&node.tag.as_str())
      && text.into_iter().any(|text| !str_methods::strip(text).is_empty())
    {
      smallest = smallest.min(font_size(nodes, index));
    }
  }
  let width = (MIN_TEXT_PX * view_width / smallest).ceil();
  (width.is_finite() && width > FITS_PX).then_some(width as u32)
}

/// The element's font size in user units: its own `style`, else its `font-size` attribute, else its parent's.
fn font_size(nodes: &[Element], index: usize) -> f64 {
  let node = &nodes[index];
  let attribute = |name: &str| node.attrs.get(name).and_then(Option::as_deref);
  let styled = attribute("style")
    .and_then(|style| FONT_SIZE.captures(style))
    .map(|size| size[2].parse().expect("the pattern matches a number"));
  let own = styled.or_else(|| attribute("font-size")?.trim().trim_end_matches("px").parse().ok());
  match (own, node.parent) {
    (Some(size), _) => size,
    (None, Some(parent)) => font_size(nodes, parent),
    (None, None) => INHERITED_TEXT,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_figure_without_a_narrow_version_takes_the_width_its_smallest_text_needs() {
    let fragment = "<p><svg viewBox=\"0 0 930 110\" style=\"width:100%\"><g font-size=\"12\"><text>a</text>\
       <text font-size=\"10.5\">b</text></g></svg></p>";
    assert_eq!(
      with_figure_scroll(fragment).unwrap(),
      fragment
        .replace("<svg", "<span class=\"fscroll\" style=\"--fw:975px\"><svg")
        .replace("</svg>", "</svg></span>")
    );
  }

  #[test]
  fn a_300_px_figure_needs_a_scroll_box_in_the_292_px_sitrep_chart() {
    let fragment = "<svg viewBox=\"0 0\n300 90\"><text font-size=\"11\">a</text></svg>";
    assert!(with_figure_scroll(fragment).unwrap().contains("--fw:300px"));
  }

  #[test]
  fn paired_small_and_textless_figures_stay_as_written() {
    let fragment = "<figure><svg class=\"wide\" viewBox=\"0 0 960 90\"><text>a</text></svg>\
       <svg class=\"narrow\" viewBox=\"0 0 334 90\"><text>a</text></svg></figure>\
       <svg viewBox=\"0 0 200 20\"><text>a</text></svg><svg viewBox=\"0 0 900 9\"><path d=\"M0 0\"/></svg>";
    assert_eq!(with_figure_scroll(fragment).unwrap(), fragment);
  }
}
