//! Ghost placement tests for a plan page that ends in an element without an end tag.

use super::annotate;

#[test]
fn a_ghost_after_a_void_element_follows_that_element() {
  let base = "<html><body><p>Kept.</p><div>Last words.</div><p>Gone.</p></body></html>";
  for void in ["<br>", "<img src=\"x\">", "<hr>"] {
    let new = format!("<html><body><p>Kept.</p><div>Last words.{void}");
    let annotated = annotate(base, &new).expect("a page ending in a void element renders");
    assert!(
      annotated.contains(&format!("{void}<p class=\"cbd-del\" data-del=\"Gone.\"></p>")),
      "{void}: {annotated}"
    );
  }
}

#[test]
fn a_ghost_after_a_void_element_follows_the_text_that_comes_after_it() {
  let base = "<html><body><p>Kept.</p><div>Last words.</div><p>Gone.</p></body></html>";
  let new = "<html><body><p>Kept.</p><div><br>Last words.";
  let annotated = annotate(base, new).expect("a page with text after a void element renders");
  assert!(
    annotated.contains("Last words.<p class=\"cbd-del\" data-del=\"Gone.\"></p>"),
    "{annotated}"
  );
}

#[test]
fn a_ghost_after_a_closed_element_keeps_its_place() {
  let base = "<html><body><p>Kept.</p><p>Gone.</p></body></html>";
  let new = "<html><body><p>Kept.</p>";
  let annotated = annotate(base, new).expect("a page ending in a closed element renders");
  assert!(
    annotated.contains("<p>Kept.</p><p class=\"cbd-del\" data-del=\"Gone.\"></p>"),
    "{annotated}"
  );
}

#[test]
fn a_deleted_text_leaf_after_an_unclosed_element_anchors_after_its_markup() {
  let base = "<html><body><p>Kept.</p><div>Intro<p>Gone.</p></div></body></html>";
  let new = "<html><body><p>Kept.<br>";
  let annotated = annotate(base, new).expect("a page ending in an unclosed element renders");
  assert!(
    annotated.contains("<br><span class=\"cbd-del\" data-del=\"Intro\"></span>"),
    "{annotated}"
  );
}
