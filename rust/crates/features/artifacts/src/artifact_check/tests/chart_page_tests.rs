//! A page with `artifact chart` figures under the page assertions.

use crate::chart_html::tests::sample_fragment;

use super::*;

/// One genre's page under one and two figures. Each genre is its own test, so each
/// stays within the unit-time limit.
fn assert_style_verbatim_accepts_chart_figures(genre: Genre) {
  let one = sample_fragment("v,g\n1,a\n2,a\n3,b\n", "rows", None);
  let two = format!("{one}{}", sample_fragment("v,g\n1,a\n2,b\n", "数据", None));
  for figures in [&one, &two] {
    let passed = |body: &str| run_only(genre, &genre_doc(genre, body), &[STYLE_VERBATIM])[0].passed;
    assert!(passed(figures));
    assert!(!passed(&figures.replacen("display:none", "display:block", 1)));
    assert!(!passed(&format!("{figures}<style>body{{color:red}}</style>")));
  }
}

#[test]
fn test_style_verbatim_accepts_chart_figures_on_a_plan_page() {
  assert_style_verbatim_accepts_chart_figures(Genre::Plan);
}

#[test]
fn test_style_verbatim_accepts_chart_figures_on_a_understanding_page() {
  assert_style_verbatim_accepts_chart_figures(Genre::Understanding);
}

#[test]
fn test_style_verbatim_accepts_chart_figures_on_a_sitrep_page() {
  assert_style_verbatim_accepts_chart_figures(Genre::Sitrep);
}

#[test]
fn test_style_verbatim_accepts_chart_figures_on_a_debug_page() {
  assert_style_verbatim_accepts_chart_figures(Genre::Debug);
}

#[test]
fn test_style_verbatim_accepts_chart_figures_on_a_explain_page() {
  assert_style_verbatim_accepts_chart_figures(Genre::Explain);
}

#[test]
fn test_style_verbatim_accepts_chart_figures_on_a_waiting_page() {
  assert_style_verbatim_accepts_chart_figures(Genre::Waiting);
}

#[test]
fn test_one_place_passes_a_sitrep_page_whose_figure_tables_repeat_their_totals() {
  let figure = sample_fragment("v,g\n1,a\n2,a\n3,b\n", "rows", None);
  let doc = genre_doc(Genre::Sitrep, &figure);
  assert!(run_only(Genre::Sitrep, &doc, &[sitrep_one_place::ONE_PLACE])[0].passed);
}
