//! A page's user-facing prose under the vocabulary-rule-term and prose-dash checks.

use super::*;

/// The outcomes of only `names` over a genre page whose body is `body`.
fn prose_check(genre: Genre, body: &str, names: &[&str]) -> Vec<AssertionOutcome> {
  run_only(genre, &genre_doc(genre, body), names)
}

#[test]
fn every_genre_refuses_a_rule_term_and_an_em_dash_in_page_prose() {
  for genre in Genre::ALL {
    let term = prose_check(genre, "<p>这次取舍写进了说明。</p>", &[VOCABULARY_RULE_TERM]);
    assert_eq!(term.len(), 1, "{genre}: {term:#?}");
    assert!(!term[0].passed, "{genre}: {term:#?}");
    assert!(term[0].detail.contains("取舍"), "{genre}: {}", term[0].detail);
    assert!(term[0].detail.contains("use everyday words"), "{genre}: {}", term[0].detail);

    for body in ["<p>第一步完成——继续。</p>", "<p>再—停。</p>"] {
      let hits = prose_check(genre, body, &[PROSE_DASH]);
      assert_eq!(hits.len(), 1, "{genre} {body}: {hits:#?}");
      assert!(!hits[0].passed, "{genre} {body}: {hits:#?}");
      assert!(hits[0].detail.contains('—'), "{genre} {body}: {}", hits[0].detail);
      assert!(hits[0].detail.contains("replace the em-dash"), "{genre} {body}: {}", hits[0].detail);
    }
  }
}

#[test]
fn code_quotes_urls_and_hidden_text_stay_out_of_the_prose_checks() {
  for genre in Genre::ALL {
    for body in [
      "<blockquote class=\"asked\">取舍—— 原样引用。</blockquote>",
      "<p><code>取舍——</code></p><pre>取舍——</pre>",
      "<style>/* 取舍—— */</style><script>取舍——</script><p>正文。</p>",
      "<p>见 https://example.invalid/x—y 的记录。</p>",
    ] {
      for name in [VOCABULARY_RULE_TERM, PROSE_DASH] {
        let hits = prose_check(genre, body, &[name]);
        assert_eq!(hits.len(), 1, "{genre} {name} {body}: {hits:#?}");
        assert!(hits[0].passed, "{genre} {name} {body}: {hits:#?}");
      }
    }
  }
}
