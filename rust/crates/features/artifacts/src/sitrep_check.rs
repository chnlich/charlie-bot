//! The sitrep page's own assertions: four checks on the element tree that `Genre::Sitrep` runs beside the shared ones.
//! They read tags, classes, attributes and text only, so a page in any language passes or fails on its structure alone.

use charliebot_core::{str_methods, text_repr};

use crate::assertion_outcome::{AssertionOutcome, outcome};
use charliebot_html::dom::{Child, Element, descendants, element_text};

/// The assertion that no element carries the `tag` and `fact` classes.
pub(crate) const NO_FACT_BADGE: &str = "sitrep-no-fact-badge";
/// The assertion that no visible text holds a raw URL outside a linked anchor, a preformatted block or a script.
pub(crate) const NO_RAW_URL: &str = "sitrep-no-raw-url";
/// The assertion that `main` links a source: an anchor to a URL, or a `span.dl-local` local source marker.
pub(crate) const SOURCE_ANCHORED: &str = "sitrep-source-anchored";
/// The assertion that each list item holding an inference also holds a deciding check or an evidence anchor.
pub(crate) const INF_GROUNDED: &str = "sitrep-inf-grounded";

/// The most characters of a list item's text that a failure names.
const SNIPPET_CHARS: usize = 60;
/// The URL schemes that the raw-URL check looks for.
const URL_SCHEMES: [&str; 2] = ["http://", "https://"];

/// No element carries both the `tag` and `fact` classes: body text is verified by default and carries no fact badge.
pub(crate) fn check_no_fact_badge(nodes: &[Element]) -> Vec<AssertionOutcome> {
  let badges = (0..nodes.len())
    .filter(|&index| nodes[index].classes.contains("tag") && nodes[index].classes.contains("fact"));
  let failures = badges
    .map(|index| {
      let text = str_methods::collapse_whitespace(&element_text(nodes, index));
      outcome(
        NO_FACT_BADGE,
        false,
        format!("fact badge {} is not allowed", text_repr::str_repr(&text)),
      )
    })
    .collect::<Vec<_>>();
  if failures.is_empty() {
    vec![outcome(NO_FACT_BADGE, true, "no fact badge on the page")]
  } else {
    failures
  }
}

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

/// `main` holds an anchor to a URL or a local source marker, so the page names where its facts come from.
pub(crate) fn check_source_anchored(nodes: &[Element]) -> Vec<AssertionOutcome> {
  let Some(main) = nodes.iter().position(|node| node.tag == "main") else {
    return vec![outcome(SOURCE_ANCHORED, false, "the page has no main element to hold a source")];
  };
  let anchored = descendants(nodes, main).into_iter().any(|index| {
    let node = &nodes[index];
    (node.tag == "a" && href(node).is_some_and(|href| !href.starts_with('#')))
      || is_local_source(node)
  });
  if anchored {
    vec![outcome(SOURCE_ANCHORED, true, "main links a source")]
  } else {
    vec![outcome(
      SOURCE_ANCHORED,
      false,
      "main links no source: no anchor to a URL and no span.dl-local marker",
    )]
  }
}

/// Each list item that holds an `inf` element also holds a `check` element, an anchor with an `href`, a
/// `span.dl-local`, or a `code` element.
pub(crate) fn check_inf_grounded(nodes: &[Element]) -> Vec<AssertionOutcome> {
  let mut failures = Vec::new();
  for index in (0..nodes.len()).filter(|&index| nodes[index].tag == "li") {
    let below = descendants(nodes, index);
    if !below.iter().any(|&child| nodes[child].classes.contains("inf")) {
      continue;
    }
    if !below.iter().any(|&child| grounds(&nodes[child])) {
      let text = str_methods::collapse_whitespace(&element_text(nodes, index));
      let snippet = text.chars().take(SNIPPET_CHARS).collect::<String>();
      failures.push(outcome(
        INF_GROUNDED,
        false,
        format!(
          "list item {} holds an inference with no deciding check or evidence anchor",
          text_repr::str_repr(&snippet)
        ),
      ));
    }
  }
  if failures.is_empty() {
    vec![outcome(INF_GROUNDED, true, "every inference names its check or source")]
  } else {
    failures
  }
}

/// The element's `href` attribute, trimmed, when it is non-empty.
fn href(node: &Element) -> Option<&str> {
  node.attrs.get("href")?.as_deref().map(str::trim).filter(|href| !href.is_empty())
}

/// A `span.dl-local` marker: a source that the reader holds locally and read-only.
fn is_local_source(node: &Element) -> bool {
  node.tag == "span" && node.classes.contains("dl-local")
}

/// The element names its evidence: a `check`, a non-empty anchor, a local source marker, or inline code.
fn grounds(node: &Element) -> bool {
  node.classes.contains("check")
    || (node.tag == "a" && href(node).is_some())
    || is_local_source(node)
    || node.tag == "code"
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

  fn run(check: fn(&[Element]) -> Vec<AssertionOutcome>, body: &str) -> Vec<AssertionOutcome> {
    check(&parse_dom(&format!("<html><body>{body}</body></html>")).unwrap())
  }

  fn failed(outcomes: &[AssertionOutcome]) -> usize {
    outcomes.iter().filter(|outcome| !outcome.passed).count()
  }

  #[test]
  fn a_fact_badge_fails_the_check_and_a_page_without_one_passes() {
    assert_eq!(
      failed(&run(check_no_fact_badge, r#"<main><span class="tag fact">Fact</span> Done.</main>"#)),
      1
    );
    assert_eq!(
      failed(&run(check_no_fact_badge, r#"<main><span class="tag hyp">Hyp</span> Done.</main>"#)),
      0
    );
  }

  #[test]
  fn a_raw_url_in_text_or_code_or_an_href_less_anchor_fails_the_check() {
    let url = "https://example.com/report";
    assert_eq!(
      failed(&run(check_no_raw_url, &format!("<main><p>See {url} for details.</p></main>"))),
      1
    );
    assert_eq!(
      failed(&run(check_no_raw_url, &format!("<main><p><code>{url}</code></p></main>"))),
      1
    );
    assert_eq!(failed(&run(check_no_raw_url, &format!("<main><p><a>{url}</a></p></main>"))), 1);
    assert_eq!(
      failed(&run(check_no_raw_url, &format!("<main><p><a href=\"\">{url}</a></p></main>"))),
      1
    );
  }

  #[test]
  fn a_raw_url_inside_a_linked_anchor_a_pre_or_a_script_passes_the_check() {
    let url = "https://example.com/report";
    let body = format!(
      r#"<main><p><a class="dl" href="{url}">Report</a></p><pre>{url}</pre><script>var u = "{url}";</script></main>"#
    );
    assert_eq!(failed(&run(check_no_raw_url, &body)), 0);
  }

  #[test]
  fn a_page_with_no_source_link_fails_and_an_anchor_to_a_fragment_alone_does_not_count() {
    assert_eq!(failed(&run(check_source_anchored, "<main><p>No source here.</p></main>")), 1);
    assert_eq!(
      failed(&run(check_source_anchored, r##"<main><a href="#s1">Section 1</a></main>"##)),
      1
    );
    assert_eq!(
      failed(&run(
        check_source_anchored,
        r#"<main><a href="https://example.com/r">Report</a></main>"#
      )),
      0
    );
    assert_eq!(
      failed(&run(
        check_source_anchored,
        r#"<main><span class="dl-local">Local record</span></main>"#
      )),
      0
    );
  }

  #[test]
  fn a_local_source_marker_outside_main_does_not_anchor_the_page() {
    let body = r#"<p><span class="dl-local">Local record</span></p><main><p>Text.</p></main>"#;
    assert_eq!(failed(&run(check_source_anchored, body)), 1);
  }

  #[test]
  fn an_inference_item_without_a_grounding_element_fails_the_check() {
    let bare = r#"<ul><li><span class="inf">Inference</span> The cause is unknown.</li></ul>"#;
    assert_eq!(failed(&run(check_inf_grounded, bare)), 1);
  }

  #[test]
  fn an_inference_item_with_a_check_a_link_a_local_marker_or_code_passes_the_check() {
    let grounded = [
      r#"<span class="check">Deciding check: the job log.</span>"#,
      r#"<a class="dl" href="https://example.com/log">Log</a>"#,
      r#"<span class="dl-local">host log</span>"#,
      "<code>job.log</code>",
    ];
    for ground in grounded {
      let body = format!(r#"<ul><li><span class="inf">Inference</span> Cause. {ground}</li></ul>"#);
      assert_eq!(failed(&run(check_inf_grounded, &body)), 0, "{ground}");
    }
  }

  #[test]
  fn an_inference_item_with_an_href_less_anchor_fails_and_a_list_item_without_an_inference_passes()
  {
    let body =
      r#"<ul><li><span class="inf">Inference</span> <a>Log</a></li><li>Plain item.</li></ul>"#;
    assert_eq!(failed(&run(check_inf_grounded, body)), 1);
  }
}
