use super::*;
use crate::test_support::repo_root;

/// A page in the explain template's head and style around `body`.
fn templated(body: &str) -> String {
  let template = fs::read_to_string(repo_root().join("prompts/explain_template.html")).unwrap();
  charliebot_html::assemble_page("explain", &template, body).unwrap()
}

fn page(main: &str, after: &str) -> String {
  templated(&format!(
    "<div class=\"wrap\"><header><h1>Title</h1></header><main>\
     <section class=\"plan-section\"><h2><span class=\"n\">1</span> First</h2>{main}</section></main>{after}</div>"
  ))
}

fn chrome() -> String {
  std::env::var("CHARLIEBOT_TEST_CHROME_BIN").expect("a headless Chrome path is set")
}

fn layout_of(renderer: &RendererSlot, source: &str) -> AssertionOutcome {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("explain_case.html");
  fs::write(&path, source).unwrap();
  layout_outcome(&measure(renderer, &chrome(), &path).unwrap())
}

#[test]
#[ignore = "integration"]
fn a_section_outside_main_and_a_wide_block_fail_and_the_legal_cases_pass() {
  let renderer = RendererSlot::new();
  let astray = layout_of(
    &renderer,
    &page("<p>a</p>", "<section><h2><span class=\"n\">2</span> Loose</h2><p>b</p></section>"),
  );
  assert!(!astray.passed, "{astray:?}");
  assert!(astray.detail.contains("section 2 「Loose」 is not inside <main>"), "{}", astray.detail);

  let footnote =
    layout_of(&renderer, &page("<p>a</p>", "<div class=\"foot\"><p>sources</p></div>"));
  assert!(footnote.passed, "a source note inside the column passes: {footnote:?}");
  let loose = layout_of(&renderer, &page("<p>a</p>", "<div class=\"answer\">b</div>"));
  assert!(loose.detail.contains("div.answer is not inside <main>"), "{loose:?}");

  let wide = "<div class=\"banner\" style=\"width:700px;height:20px\"></div>";
  let bare = layout_of(&renderer, &page(wide, ""));
  assert!(!bare.passed, "{bare:?}");
  assert!(bare.detail.contains("at 411 px, section 1 「First」"), "{}", bare.detail);
  assert!(bare.detail.contains("div.banner"), "{}", bare.detail);
  assert!(bare.detail.contains("scrolls sideways"), "{}", bare.detail);
  assert!(!bare.detail.contains("at 1920 px"), "{}", bare.detail);

  let long_word = layout_of(
    &renderer,
    &page(&format!("<p style=\"white-space:nowrap\">{}</p>", "w ".repeat(900)), ""),
  );
  assert!(long_word.detail.contains("at 1920 px"), "{long_word:?}");

  for legal in [
    format!("<div style=\"overflow-x:auto\">{wide}</div>"),
    format!("<details><summary>Fold</summary>{wide}</details>"),
    format!("<div style=\"display:none\">{wide}</div><div hidden>{wide}</div>"),
    "<p style=\"position:absolute;left:-9999px\">for screen readers</p>".to_owned(),
  ] {
    let outcome = layout_of(&renderer, &page(&legal, ""));
    assert!(outcome.passed, "{legal}: {outcome:?}");
  }
  renderer.close().unwrap();
}

#[test]
#[ignore = "integration"]
fn every_genre_template_passes_both_assertions() {
  let renderer = RendererSlot::new();
  for template in ["plan", "debug", "explain", "sitrep"] {
    let path = repo_root().join(format!("prompts/{template}_template.html"));
    let outcomes = assertions(&renderer, &chrome(), &path).unwrap();
    assert!(outcomes.iter().all(|outcome| outcome.passed), "{template}: {outcomes:#?}");
  }
  renderer.close().unwrap();
}

#[test]
#[ignore = "integration"]
fn long_unbroken_strings_in_a_template_slot_stay_inside_the_column() {
  let renderer = RendererSlot::new();
  let long = "x".repeat(120);
  let body =
    format!("<div class=\"meta\"><span class=\"mtag\">{long}</span></div><pre>{long} {long}</pre>");
  for genre in ["plan", "debug", "explain", "sitrep"] {
    let template =
      fs::read_to_string(repo_root().join(format!("prompts/{genre}_template.html"))).unwrap();
    let fragment = if genre == "sitrep" {
      format!(
        "<header class=\"hero\"><h1>T</h1><p><a class=\"dl\" href=\"#\">{long}</a></p></header><main>{body}</main>"
      )
    } else {
      format!("<div class=\"wrap\"><header>{body}</header><main><p>a</p></main></div>")
    };
    let outcome =
      layout_of(&renderer, &charliebot_html::assemble_page(genre, &template, &fragment).unwrap());
    assert!(outcome.passed, "{genre}: {outcome:?}");
  }
  renderer.close().unwrap();
}

#[test]
fn a_missing_renderer_leaves_the_layout_unmeasured_and_the_tags_still_checked() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("explain_case.html");
  fs::write(&path, "<main>\n</div>\n</main>").unwrap();
  let missing = directory.path().join("no-chrome");
  let outcomes = assertions(&RendererSlot::new(), missing.to_str().unwrap(), &path).unwrap();
  assert!(!outcomes[0].passed, "{outcomes:#?}");
  assert!(outcomes[1].passed && outcomes[1].detail.starts_with("not measured:"), "{outcomes:#?}");
}

#[test]
#[ignore = "integration"]
fn the_page_gate_refuses_a_broken_genre_page_and_passes_other_files() {
  let directory = tempfile::tempdir().unwrap();
  for (name, refused) in [("explain_case.html", true), ("notes.html", false)] {
    let path = directory.path().join(name);
    fs::write(&path, "<main>\n</div>\n</main>").unwrap();
    let failures = registered_page_gate(&path, &chrome(), false).unwrap();
    assert_eq!(!failures.is_empty(), refused, "{name}: {failures:?}");
  }
}
