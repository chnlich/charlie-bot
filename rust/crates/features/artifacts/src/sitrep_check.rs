//! The sitrep page's own assertion: no visible text holds a raw URL outside a linked anchor, a preformatted block or a
//! script. It reads text, tags and attributes only, so a page in any language passes or fails on its structure alone.

use charliebot_core::text_repr;

use crate::assertion_outcome::{AssertionOutcome, outcome};
use charliebot_html::dom::{Child, Element};

/// The assertion that no visible text holds a raw URL outside a linked anchor, a preformatted block or a script.
pub(crate) const NO_RAW_URL: &str = "sitrep-no-raw-url";

/// The URL schemes that the raw-URL check looks for.
const URL_SCHEMES: [&str; 2] = ["http://", "https://"];

/// Each visible text node that holds a URL sits inside a linked anchor, a `pre`, a `script` or a `style`.
pub(crate) fn check_no_raw_url(nodes: &[Element]) -> Vec<AssertionOutcome> {
  let mut failures = Vec::new();
  for (index, node) in nodes.iter().enumerate() {
    for child in &node.children {
      let Child::Text(text) = child else { continue };
      let Some(url) = raw_url(text) else { continue };
      if inside_exempt_element(nodes, index) {
        continue;
      }
      failures.push(outcome(
        NO_RAW_URL,
        false,
        format!(
          "visible text outside a linked anchor shows the raw URL {}",
          text_repr::str_repr(url)
        ),
      ));
    }
  }
  if failures.is_empty() {
    vec![outcome(NO_RAW_URL, true, "no raw URL in visible text")]
  } else {
    failures
  }
}

/// The element's `href` attribute, trimmed, when it is non-empty.
fn href(node: &Element) -> Option<&str> {
  node.attrs.get("href")?.as_deref().map(str::trim).filter(|href| !href.is_empty())
}

/// The first URL in `text`, up to the next whitespace.
fn raw_url(text: &str) -> Option<&str> {
  let start = URL_SCHEMES.iter().filter_map(|scheme| text.find(scheme)).min()?;
  text[start..].split_whitespace().next()
}

/// Whether `element` or one of its ancestors is a linked anchor, a `pre`, a `script` or a `style`.
fn inside_exempt_element(nodes: &[Element], element: usize) -> bool {
  let mut current = Some(element);
  while let Some(index) = current {
    let node = &nodes[index];
    if (node.tag == "a" && href(node).is_some())
      || matches!(node.tag.as_str(), "pre" | "script" | "style")
    {
      return true;
    }
    current = node.parent;
  }
  false
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_html::dom::parse_dom;

  fn run(body: &str) -> Vec<AssertionOutcome> {
    check_no_raw_url(&parse_dom(&format!("<html><body>{body}</body></html>")).unwrap())
  }

  fn failed(outcomes: &[AssertionOutcome]) -> usize {
    outcomes.iter().filter(|outcome| !outcome.passed).count()
  }

  #[test]
  fn a_raw_url_in_text_or_code_or_an_href_less_anchor_fails_the_check() {
    let url = "https://example.com/report";
    assert_eq!(failed(&run(&format!("<main><p>See {url} for details.</p></main>"))), 1);
    assert_eq!(failed(&run(&format!("<main><p><code>{url}</code></p></main>"))), 1);
    assert_eq!(failed(&run(&format!("<main><p><a>{url}</a></p></main>"))), 1);
    assert_eq!(failed(&run(&format!("<main><p><a href=\"\">{url}</a></p></main>"))), 1);
  }

  #[test]
  fn a_raw_url_inside_a_linked_anchor_a_pre_or_a_script_passes_the_check() {
    let url = "https://example.com/report";
    let body = format!(
      r#"<main><p><a class="dl" href="{url}">Report</a></p><pre>{url}</pre><script>var u = "{url}";</script></main>"#
    );
    assert_eq!(failed(&run(&body)), 0);
  }

  #[test]
  fn a_url_inside_a_label_link_passes_the_check() {
    let body = r#"<main><p>Done.<a class="lb fact" href="https://example.com/r">Fact · run log</a></p></main>"#;
    assert_eq!(failed(&run(body)), 0);
  }

  #[test]
  fn text_without_a_url_passes_the_check() {
    assert_eq!(failed(&run("<main><p>Done.</p></main>")), 0);
  }
}
