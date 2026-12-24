use super::*;
use charliebot_html::dom::parse_dom;

fn failures(source: &str) -> Vec<String> {
  check(&parse_dom(source).unwrap())
    .into_iter()
    .filter(|outcome| !outcome.passed)
    .map(|outcome| outcome.detail)
    .collect()
}

fn page(body: &str) -> String {
  format!("<html><body><main>{body}</main></body></html>")
}

fn page_with_header(header: &str, body: &str) -> String {
  format!("<html><body><header>{header}</header><main>{body}</main></body></html>")
}

#[test]
fn an_unlabelled_statement_fails_and_names_its_sentence() {
  let details =
    failures(&page("<section><h2>1 What changed</h2><p>The job ran on time.</p></section>"));
  assert_eq!(details.len(), 1);
  assert!(details[0].contains("section '1 What changed'"), "{}", details[0]);
  assert!(details[0].contains("The job ran on time."), "{}", details[0]);
}

#[test]
fn a_header_sentence_without_a_label_fails_and_with_one_passes() {
  let bare = failures(&page_with_header(
    r#"<p class="kicker">Sitrep</p><h1>A title</h1><p class="sub">The job ran on time.</p>"#,
    "",
  ));
  assert_eq!(bare.len(), 1, "{bare:#?}");
  assert!(bare[0].contains("the page header"), "{}", bare[0]);
  assert!(bare[0].contains("The job ran on time."), "{}", bare[0]);
  let labelled = failures(&page_with_header(
    r#"<p class="kicker">Sitrep</p><h1>A title</h1><p class="sub">The job ran on time.<a class="lb fact" href="https://example.com/r">Fact · run log</a></p>"#,
    "",
  ));
  assert!(labelled.is_empty(), "{labelled:#?}");
}

#[test]
fn a_meta_chip_carries_no_label() {
  let header = concat!(
    r#"<div class="meta"><span class="mtag">system · example</span></div>"#,
    r#"<p class="sub">The job ran on time.<a class="lb fact" href="https://example.com/r">Fact · run log</a></p>"#,
  );
  assert!(failures(&page_with_header(header, "")).is_empty());
}

#[test]
fn an_explain_you_know_row_without_a_label_fails() {
  let body = concat!(
    r#"<section class="plan-section"><div class="triad">"#,
    r#"<div class="row"><span class="k">You know</span><div>Sixteen bins cap the variants.</div></div>"#,
    r#"</div></section>"#,
  );
  let details = failures(&page(body));
  assert_eq!(details.len(), 1, "{details:#?}");
  assert!(details[0].contains("Sixteen bins cap the variants."), "{}", details[0]);
  let labelled = failures(&page(concat!(
    r#"<section class="plan-section"><div class="triad">"#,
    r#"<div class="row"><span class="k">You know</span><div>Sixteen bins cap the variants.<span class="lb fact dl-local">Fact · requester's message</span></div></div>"#,
    r#"</div></section>"#,
  )));
  assert!(labelled.is_empty(), "{labelled:#?}");
}

#[test]
fn a_sitrep_what_you_decide_answer_without_a_label_fails() {
  let body = concat!(
    r#"<section><h2>3 What you need to know or decide</h2><div class="answers"><div class="answer">"#,
    r#"<p class="q">What you decide</p><p class="a">Two items, in the table below.</p>"#,
    r#"</div></div></section>"#,
  );
  let details = failures(&page(body));
  assert_eq!(details.len(), 1, "{details:#?}");
  assert!(details[0].contains("Two items, in the table below."), "{}", details[0]);
  let labelled = failures(&page(concat!(
    r#"<section><h2>3 What you need to know or decide</h2><div class="answers"><div class="answer">"#,
    r#"<p class="q">What you decide</p><p class="a">Two items, in the table below.<span class="lb fact dl-local">Fact · the table below</span></p>"#,
    r#"</div></div></section>"#,
  )));
  assert!(labelled.is_empty(), "{labelled:#?}");
}

#[test]
fn a_labelled_statement_passes() {
  assert!(failures(&page(
    r#"<section><h2>1 What changed</h2><p>The job ran on time.<a class="lb fact" href="https://example.com/run">Fact · run log</a></p></section>"#
  ))
  .is_empty());
}

#[test]
fn each_kind_without_its_payload_fails_and_names_its_sentence() {
  let body = concat!(
    r#"<section><h2>2 Results</h2>"#,
    r#"<p>One job ran.<span class="lb fact">Fact · run log</span></p>"#,
    r#"<p>Two jobs ran.<span class="lb inf">Inference · basis:</span></p>"#,
    r#"<p>Three jobs ran.<span class="lb guess">Guess ·</span></p></section>"#,
  );
  let details = failures(&page(body));
  assert_eq!(details.len(), 3, "{details:#?}");
  assert!(details.iter().any(|detail| detail.contains("names no source")), "{details:#?}");
  assert!(details.iter().any(|detail| detail.contains("no basis text")), "{details:#?}");
  assert!(details.iter().any(|detail| detail.contains("no deciding text")), "{details:#?}");
}

#[test]
fn a_paragraph_of_two_sentences_with_one_label_fails_and_two_labels_pass() {
  let one = failures(&page(
    r#"<p>First sentence. Second sentence.<a class="lb fact" href="https://example.com/r">Fact · run log</a></p>"#,
  ));
  assert_eq!(one.len(), 1, "{one:#?}");
  assert!(one[0].contains("First sentence."), "{}", one[0]);
  assert!(!one[0].contains("Second sentence."), "{}", one[0]);
  let two = failures(&page(
    r#"<p>First sentence.<a class="lb fact" href="https://example.com/r">Fact · run log</a> Second sentence.<a class="lb inf">Inference · basis: the second run</a></p>"#,
  ));
  assert!(two.is_empty(), "{two:#?}");
}

#[test]
fn a_numbered_list_marker_does_not_split_its_statement() {
  let details = failures(&page(
    r#"<li>2. Plan 3: ship the fix.<span class="lb inf">Inference · basis: the test fixture states the planned shape</span></li>"#,
  ));
  assert!(details.is_empty(), "{details:#?}");
}

#[test]
fn a_second_label_on_one_sentence_fails() {
  let details = failures(&page(
    r#"<p>One sentence.<a class="lb fact" href="https://example.com/r">Fact · run log</a><span class="lb inf">Inference · basis: the run</span></p>"#,
  ));
  assert_eq!(details.len(), 1, "{details:#?}");
  assert!(details[0].contains("follows no statement"), "{}", details[0]);
}

#[test]
fn a_table_under_one_shared_label_passes_and_an_unlabelled_row_fails() {
  let shared = failures(&page(
    r#"<table><tr><td>Job A</td><td>ran</td></tr></table><p><a class="lb fact" href="https://example.com/r">Fact · run log</a></p>"#,
  ));
  assert!(shared.is_empty(), "{shared:#?}");
  let bare = failures(&page(r#"<table><tr><td>Job A</td><td>ran</td></tr></table>"#));
  assert_eq!(bare.len(), 1, "{bare:#?}");
  assert!(bare[0].contains("table row"), "{}", bare[0]);
}

#[test]
fn a_labelled_sentence_after_a_table_does_not_share_its_label_with_the_rows() {
  let details = failures(&page(
    r#"<table><tr><td>Job A</td><td>ran</td></tr></table><p>The totals were checked.<a class="lb fact" href="https://example.com/r">Fact · run log</a></p>"#,
  ));
  assert_eq!(details.len(), 1, "{details:#?}");
  assert!(details[0].contains("table row"), "{}", details[0]);
}

#[test]
fn an_unlabelled_table_caption_fails_even_when_each_row_has_a_label() {
  let details = failures(&page(
    r#"<table><caption>The job ran on time.</caption><tr><td>Job A ran.<a class="lb fact" href="https://example.com/a">Fact · log A</a></td></tr></table>"#,
  ));
  assert_eq!(details.len(), 1, "{details:#?}");
  assert!(details[0].contains("The job ran on time."), "{}", details[0]);
}

#[test]
fn a_shared_table_source_does_not_exempt_an_unlabelled_caption() {
  let details = failures(&page(
    r#"<table><caption>The job ran on time.</caption><tr><td>Job A ran.</td></tr></table><p><a class="lb fact" href="https://example.com/a">Fact · log A</a></p>"#,
  ));
  assert_eq!(details.len(), 1, "{details:#?}");
  assert!(details[0].contains("The job ran on time."), "{}", details[0]);
}

#[test]
fn a_non_fact_label_does_not_exempt_table_rows() {
  let details = failures(&page(
    r#"<table><tr><td>Job A</td><td>ran</td></tr></table><p><span class="lb unk">Not checked</span></p>"#,
  ));
  assert_eq!(details.len(), 1, "{details:#?}");
  assert!(details[0].contains("table row"), "{}", details[0]);
}

#[test]
fn a_table_inside_a_wrapper_takes_the_label_after_the_wrapper() {
  let body = concat!(
    r#"<div class="tw"><table><tr><td>Job A</td><td>ran</td></tr></table></div>"#,
    r#"<p><a class="lb fact" href="https://example.com/r">Fact · run log</a></p>"#,
  );
  assert!(failures(&page(body)).is_empty());
}

#[test]
fn a_figure_label_in_its_caption_passes() {
  assert!(failures(&page(
    r#"<figure><svg><text>a</text></svg><figcaption>The build time fell.<a class="lb fact" href="https://example.com/r">Fact · run log</a></figcaption></figure>"#
  ))
  .is_empty());
}

#[test]
fn a_fork_question_options_and_recommendation_carry_no_label() {
  let body = concat!(
    r#"<div class="fork"><p class="q"><span class="fn">1</span> Which one?</p>"#,
    r#"<ul><li>「keep」: keep the file.</li><li>「delete」: delete the file.</li></ul>"#,
    r#"<p class="rec">Recommendation: 「keep」.</p></div>"#,
  );
  assert!(failures(&page(body)).is_empty());
}

#[test]
fn an_unlabelled_statement_inside_a_fold_fails() {
  let details =
    failures(&page(r#"<details><summary>More</summary><p>The log was read.</p></details>"#));
  assert_eq!(details.len(), 1, "{details:#?}");
  assert!(details[0].contains("The log was read."), "{}", details[0]);
}

#[test]
fn a_paragraph_that_holds_only_a_draft_card_carries_no_label() {
  let card = r#"<a class="draft-card" href="/?session=s#draft-d">The draft card</a>"#;
  assert!(failures(&page(&format!("<p>{card}</p>"))).is_empty());
  assert!(!failures(&page(&format!("<p>The job ran on time. {card}</p>"))).is_empty());
}

#[test]
fn a_nonclaim_paragraph_marked_with_data_nolabel_carries_no_label() {
  assert!(failures(&page(r#"<p data-nolabel>Add the command.</p>"#)).is_empty());
}

#[test]
fn a_wrapper_marker_is_rejected_and_does_not_exempt_its_descendant_claim() {
  let details = failures(&page(r#"<div data-nolabel><p>The job ran on time.</p></div>"#));
  assert_eq!(details.len(), 2, "{details:#?}");
  assert!(details.iter().any(|detail| detail.contains("data-nolabel must mark one content block")));
  assert!(details.iter().any(|detail| detail.contains("The job ran on time.")), "{details:#?}");
}

#[test]
fn a_wrapper_marker_cannot_hide_a_block_inside_an_inline_wrapper() {
  let details =
    failures(&page(r#"<div data-nolabel><span><p>The job ran on time.</p></span></div>"#));
  assert_eq!(details.len(), 2, "{details:#?}");
  assert!(details.iter().any(|detail| detail.contains("data-nolabel must mark one content block")));
  assert!(details.iter().any(|detail| detail.contains("The job ran on time.")), "{details:#?}");
}

#[test]
fn an_inline_marker_is_rejected_and_does_not_hide_its_claim() {
  let details = failures(&page(r#"<p><span data-nolabel>The job ran on time.</span></p>"#));
  assert_eq!(details.len(), 2, "{details:#?}");
  assert!(details.iter().any(|detail| detail.contains("data-nolabel must mark one content block")));
  assert!(details.iter().any(|detail| detail.contains("The job ran on time.")), "{details:#?}");
}

#[test]
fn a_section_marker_is_rejected_and_does_not_hide_its_claim() {
  let details = failures(&page(
    r#"<section data-nolabel><h2>1 Results</h2><p>The job ran on time.</p></section>"#,
  ));
  assert_eq!(details.len(), 2, "{details:#?}");
  assert!(details.iter().any(|detail| detail.contains("data-nolabel must mark one content block")));
  assert!(details.iter().any(|detail| detail.contains("The job ran on time.")));
}

#[test]
fn a_label_with_no_kind_or_two_kinds_fails() {
  let no_kind = failures(&page(r#"<p>Text.<span class="lb">Fact · run log</span></p>"#));
  assert_eq!(no_kind.len(), 1, "{no_kind:#?}");
  assert!(no_kind[0].contains("names no kind"), "{}", no_kind[0]);
  let two = failures(&page(
    r#"<p>Text.<a class="lb fact inf" href="https://example.com/r">Fact · run log</a></p>"#,
  ));
  assert_eq!(two.len(), 1, "{two:#?}");
  assert!(two[0].contains("names 2 kinds"), "{}", two[0]);
}

#[test]
fn a_chinese_fact_label_with_a_local_source_passes() {
  assert!(
    failures(&page(
      r#"<p>任务按时跑完。<span class="lb fact dl-local">事实 · 12-19 运行记录</span></p>"#
    ))
    .is_empty()
  );
}

#[test]
fn a_local_source_marker_inside_the_fact_label_passes() {
  assert!(failures(&page(
    r#"<p>The job ran.<span class="lb fact">Fact · <span class="dl-local">run log</span></span></p>"#
  ))
  .is_empty());
}

#[test]
fn a_fragment_link_does_not_count_as_a_fact_source() {
  let details =
    failures(&page(r##"<p>The job ran.<a class="lb fact" href="#source">Fact · run log</a></p>"##));
  assert_eq!(details.len(), 1, "{details:#?}");
  assert!(details[0].contains("names no source"), "{}", details[0]);
}

#[test]
fn the_visible_label_text_names_its_kind() {
  let cases = [
    (
      r#"<span class="lb fact dl-local">Inference · basis: the log</span>"#,
      "does not name its kind and source",
    ),
    (r#"<span class="lb inf">Fact · run log</span>"#, "does not name its kind and basis"),
    (r#"<span class="lb guess">Not checked</span>"#, "no deciding text"),
    (
      r#"<span class="lb unk">Not checked because the log was unavailable</span>"#,
      "must read only Not checked or 没有核对",
    ),
  ];
  for (label, problem) in cases {
    let details = failures(&page(&format!("<p>The job ran.{label}</p>")));
    assert_eq!(details.len(), 1, "{label}: {details:#?}");
    assert!(details[0].contains(problem), "{label}: {}", details[0]);
  }
}

#[test]
fn an_inference_basis_in_either_language_passes() {
  for label in [
    r#"<span class="lb inf">Inference · basis: the last line is a timeout</span>"#,
    r#"<span class="lb inf">推断 · 依据：日志末行是连接超时</span>"#,
  ] {
    assert!(
      failures(&page(&format!("<p>The cause is a timeout.{label}</p>"))).is_empty(),
      "{label}"
    );
  }
}

#[test]
fn basis_reads_an_ascii_marker_after_text_whose_lowercase_changes_byte_length() {
  assert_eq!(
    basis("İnference · basis: the log's last line"),
    Some("the log's last line".to_owned())
  );
  assert_eq!(basis("Inference · BASIS: the log"), Some("the log".to_owned()));
  assert_eq!(basis("İnference · no marker"), None);
}

#[test]
fn basis_reads_the_marker_after_unicode_prefixes() {
  for prefix in ["İ", "ẞ", "Ω", "K", "Σ", "ﬁ"] {
    let text = format!("{prefix}nference · basis: the log");
    assert_eq!(basis(&text), Some("the log".to_owned()), "{text}");
  }
}

#[test]
fn a_guess_with_deciding_text_and_an_unchecked_label_pass() {
  assert!(failures(&page(
    r#"<p>The volume doubles.<span class="lb guess">Guess · check next week's schedule</span></p>"#
  ))
  .is_empty());
  for label in ["Not checked", "没有核对"] {
    let page = format!(r#"<p>The summary is complete.<span class="lb unk">{label}</span></p>"#);
    assert!(failures(&page).is_empty(), "{label}");
  }
}

#[test]
fn a_table_row_with_two_labels_fails() {
  let details = failures(&page(concat!(
    r#"<table><tr><td>Job A ran.<a class="lb fact" href="https://example.com/a">Fact · log A</a></td>"#,
    r#"<td>Job B ran.<a class="lb fact" href="https://example.com/b">Fact · log B</a></td></tr></table>"#,
  )));
  assert_eq!(details.len(), 1, "{details:#?}");
  assert!(details[0].contains("carries 2 labels"), "{}", details[0]);
}

#[test]
fn each_genre_template_carries_labels_on_every_statement() {
  for (name, source) in [
    ("sitrep", include_str!("../../../../../prompts/sitrep_template.html")),
    ("explain", include_str!("../../../../../prompts/explain_template.html")),
    ("debug", include_str!("../../../../../prompts/debug_template.html")),
    ("plan", include_str!("../../../../../prompts/plan_template.html")),
  ] {
    let details = failures(source);
    assert!(details.is_empty(), "{name}: {details:#?}");
  }
}

#[test]
fn headings_requester_words_table_headers_and_the_foot_carry_no_label() {
  let body = concat!(
    r#"<h2>1 Heading</h2>"#,
    r#"<blockquote class="asked" data-kind="user">「Why?」</blockquote>"#,
    r#"<table><tr><th>Job</th><th>State</th></tr><tr><td>Job A</td><td>ran</td></tr></table>"#,
    r#"<p><a class="lb fact" href="https://example.com/r">Fact · run log</a></p>"#,
    r#"<div class="foot"><p>How to respond.</p></div>"#,
  );
  assert!(failures(&page(body)).is_empty());
}
