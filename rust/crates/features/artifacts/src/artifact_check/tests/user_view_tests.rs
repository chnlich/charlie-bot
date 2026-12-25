use super::*;

#[test]
fn user_view_is_required_only_on_new_understanding_pages() {
  use charliebot_html::assemble_page;

  let template = fs::read_to_string(repo_root().join(PLAN_TEMPLATE_PATH)).unwrap();
  let passes = |body: &str| {
    let page = assemble_page("understanding", &template, body).unwrap();
    let results =
      run_only(Genre::Understanding, &page, &[crate::user_view::NAME, claim_labels::CLAIM_LABELS]);
    assert!(results.iter().any(|result| result.name == crate::user_view::NAME));
    results.iter().all(|result| result.passed)
  };
  let row = "<tr><td>Owner</td><td>At launch</td><td>No status</td><td>Show progress</td></tr>";
  let table = |rows: &str| {
    format!(
      r#"<table class="user-view"><tr><th>Who</th><th>When</th><th>Risk</th><th>Fix</th></tr>
      {rows}</table><p><span class="lb fact dl-local">Fact · issue log</span></p>"#
    )
  };
  assert!(passes(&table(row)));
  let grouped =
    row.replace("<td>Owner", r#"<td rowspan="2">Owner"#) + &row.replace("<td>Owner</td>", "");
  assert!(passes(&table(&grouped)));
  assert!(passes(
    r#"<p class="no-user-view">Unused fixture.<span class="lb fact dl-local">Fact · diff</span></p>"#
  ));
  assert!(!passes(""));
  assert!(!passes(&table("")));
  assert!(!passes(&table(&row.replace("No status", " "))));
  assert!(!passes(&format!("<details>{}</details>", table(row))));
  assert!(!passes(&format!("{}{}", table(row), table(row))));
  let old_template = template.replace(" data-user-view", "");
  let old = assemble_page("understanding", &old_template, "<main></main>").unwrap();
  assert!(run_only(Genre::Understanding, &old, &[crate::user_view::NAME]).is_empty());
  for genre in Genre::ALL {
    assert_eq!(
      assertion_set(genre).contains(&crate::user_view::NAME),
      genre == Genre::Understanding
    );
  }
}
