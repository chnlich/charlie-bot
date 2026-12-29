//! A page with `artifact chart` figures under the page assertions.

use crate::chart_html::tests::sample_fragment;

use super::*;

/// The figures' tables repeat their total row, which a page's own rows may not.
#[test]
fn a_page_passes_with_chart_figures_whose_styles_are_unchanged_and_with_no_other_style() {
  let one = sample_fragment("v,g\n1,a\n2,a\n3,b\n", "rows");
  let two = format!("{one}{}", sample_fragment("v,g\n1,a\n2,b\n", "数据"));
  let checks = [STYLE_VERBATIM, sitrep_one_place::ONE_PLACE];
  for (figures, style_passes) in [
    (&one, true),
    (&two, true),
    (&two.replacen("display:none", "display:block", 1), false),
    (&format!("{two}<style>body{{color:red}}</style>"), false),
  ] {
    let outcomes = run_only(Genre::Sitrep, &genre_doc(Genre::Sitrep, figures), &checks);
    let passed = outcomes.iter().map(|outcome| outcome.passed).collect::<Vec<_>>();
    assert_eq!(passed, [style_passes, true]);
  }
}
