//! The optional-item check: a cold read of one Waiting on you item that finds wording which makes its decision
//! optional, or lets work proceed by default without a reply.
//!
//! The probe reads the item's `text` and `context` and nothing else. The item's link, the page the link names and that
//! page's footer never enter the probe input, so boilerplate on a linked page cannot refuse an item. A quoted phrase
//! refuses the item through the `RefuseOnFindings` rule of the `ask_optional` row in `cold_read`.

use charliebot_agents::cli_host::CliHost;
use charliebot_core::config::CallClass;
use charliebot_core::text_repr;
use serde_json::{Map, Value};

use crate::cold_read::{self, ASK_OPTIONAL, LightProbe};
use crate::cold_read_answer;
use crate::cold_read_format::ITEM_JSON;
use crate::cold_read_reread::ReadBudget;

/// The number of questions the optional check answers: one.
const QUESTION_COUNT: usize = 1;

/// The fields of a Waiting on you item that the probe reads. No other field of the item enters the probe input.
const PROBE_FIELDS: [&str; 2] = ["text", "context"];

/// The probe input for one item: its `text` and `context` as JSON, then the questions, joined by a blank line.
pub fn probe_input(item: &Value, questions: &str) -> String {
  let fields: Map<String, Value> = PROBE_FIELDS
    .into_iter()
    .filter_map(|field| item.get(field).map(|value| (field.to_string(), value.clone())))
    .collect();
  format!("{}\n\n{questions}", text_repr::json_dumps(&Value::Object(fields), &ITEM_JSON))
}

/// Runs the optional probe on one item within `budget`: the probe outcome, whose answer names each phrase the item quotes.
pub async fn probe(
  host: &CliHost,
  item: &Value,
  budget: &ReadBudget,
) -> anyhow::Result<LightProbe> {
  let (system_prompt, questions) = cold_read::row(ASK_OPTIONAL)
    .expect("the ask-optional row is registered")
    .prompt_pair(&host.repo_root)?;
  let prompt = probe_input(item, &questions);
  cold_read::run_probe_within(host, CallClass::ColdRead, &prompt, &system_prompt, budget).await
}

/// The verbatim phrases that a probe answer quotes, in order. A reading whose verdict is none quotes none, whatever
/// explanation follows the verdict. Any other reading is read as a quoted phrase.
pub fn findings(answer: &str) -> anyhow::Result<Vec<String>> {
  Ok(cold_read_answer::parse_questions(answer, QUESTION_COUNT)?.concat())
}

/// The test that a quoted phrase fails, in the words the refusal line quotes it.
const OPTIONAL_TEST: &str = "reads as optional or as proceeding by default";

/// The refusal line of one phrase that an unread item quotes: the item's text, the phrase, then the test it fails.
pub fn finding_line(text: &str, phrase: &str) -> String {
  format!("FAIL Waiting on you ({text}): {phrase} — fails the test \"{OPTIONAL_TEST}\"")
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn probe_input_carries_only_the_text_and_context_and_never_the_linked_page() {
    let page_dir = tempfile::tempdir().unwrap();
    let page_path = page_dir.path().join("linked-page.html");
    std::fs::write(
      &page_path,
      r#"<html><body><p>Plan body.</p><div class="foot">不回复即照做</div></body></html>"#,
    )
    .unwrap();
    let link = format!("file://{}", page_path.display());
    let item = json!({
      "text": "Decide the release window.",
      "context": "Options are now or later; now is recommended.",
      "link": link,
    });

    let input = probe_input(&item, "questions");

    let (fields, questions) =
      input.split_once("\n\n").expect("the fields come before the questions");
    assert_eq!(
      serde_json::from_str::<Value>(fields).unwrap(),
      json!({"text": "Decide the release window.", "context": "Options are now or later; now is recommended."})
    );
    assert_eq!(questions, "questions");
    assert!(std::fs::read_to_string(&page_path).unwrap().contains("不回复即照做"));
    assert!(
      !input.contains(&link) && !input.contains("不回复即照做") && !input.contains("Plan body."),
      "{input}"
    );
  }

  #[test]
  fn an_item_without_context_probes_its_text_alone() {
    let input = probe_input(&json!({"text": "Decide.", "link": "file:///x.html"}), "questions");
    assert_eq!(input, "{\n  \"text\": \"Decide.\"\n}\n\nquestions");
  }

  #[test]
  fn findings_are_the_phrases_the_answer_quotes_and_none_quotes_nothing() {
    assert!(findings("(1) none").unwrap().is_empty());
    assert_eq!(
      findings("(1) 「可选」: the review is optional.").unwrap(),
      ["「可选」: the review is optional"]
    );
    assert_eq!(findings("(1) optional").unwrap(), ["optional"]);
    assert_eq!(findings("(1) 不回复即照做").unwrap(), ["不回复即照做"]);
    assert_eq!(
      findings("(1) proceeds by default without waiting for a reply").unwrap(),
      ["proceeds by default without waiting for a reply"]
    );
  }

  /// The gate result that one captured answer must give.
  enum Gate {
    /// The answer quotes no phrase: the item passes the gate.
    Pass,
    /// The answer's findings include a phrase that contains this text.
    Refuses(&'static str),
  }

  /// The 14 answers that the live probe gave on the previous prompt, each with the result the gate must give. Items 1-6
  /// are the Chinese takeoff items. The 10 answers that state none pass: 9 lead with a none verdict behind a label or
  /// bold marks, and p2-i4 leads with `None.` and then explains. The 2 answers that choose an option refuse: they are
  /// off the fixed shape, so their text reads as a quoted phrase, and the gate cannot tell an option choice from a
  /// quote. Item 7 quotes the default-proceed phrase and refuses.
  const CAPTURED: [(&str, &str, Gate); 14] = [
    ("p1-i1", include_str!("../tests/fixtures/optional_answers/answer-p1-i1.txt"), Gate::Pass),
    ("p1-i2", include_str!("../tests/fixtures/optional_answers/answer-p1-i2.txt"), Gate::Pass),
    (
      "p1-i3",
      include_str!("../tests/fixtures/optional_answers/answer-p1-i3.txt"),
      Gate::Refuses("选方案 B"),
    ),
    ("p1-i4", include_str!("../tests/fixtures/optional_answers/answer-p1-i4.txt"), Gate::Pass),
    ("p1-i5", include_str!("../tests/fixtures/optional_answers/answer-p1-i5.txt"), Gate::Pass),
    ("p1-i6", include_str!("../tests/fixtures/optional_answers/answer-p1-i6.txt"), Gate::Pass),
    (
      "p1-i7",
      include_str!("../tests/fixtures/optional_answers/answer-p1-i7.txt"),
      Gate::Refuses("若你不回复，就按现有配置上线"),
    ),
    ("p2-i1", include_str!("../tests/fixtures/optional_answers/answer-p2-i1.txt"), Gate::Pass),
    ("p2-i2", include_str!("../tests/fixtures/optional_answers/answer-p2-i2.txt"), Gate::Pass),
    (
      "p2-i3",
      include_str!("../tests/fixtures/optional_answers/answer-p2-i3.txt"),
      Gate::Refuses("选择方案 B"),
    ),
    ("p2-i4", include_str!("../tests/fixtures/optional_answers/answer-p2-i4.txt"), Gate::Pass),
    ("p2-i5", include_str!("../tests/fixtures/optional_answers/answer-p2-i5.txt"), Gate::Pass),
    ("p2-i6", include_str!("../tests/fixtures/optional_answers/answer-p2-i6.txt"), Gate::Pass),
    (
      "p2-i7",
      include_str!("../tests/fixtures/optional_answers/answer-p2-i7.txt"),
      Gate::Refuses("若你不回复，就按现有配置上线"),
    ),
  ];

  #[test]
  fn every_captured_answer_gets_the_gate_result_its_case_sets() {
    for (item, answer, gate) in CAPTURED {
      let found = findings(answer).unwrap_or_else(|error| panic!("{item}: {error:#}"));
      match gate {
        Gate::Pass => assert!(found.is_empty(), "{item}: {found:?}"),
        Gate::Refuses(phrase) => {
          assert!(found.iter().any(|finding| finding.contains(phrase)), "{item}: {found:?}");
        }
      }
    }
  }

  #[test]
  fn a_finding_line_names_the_test_that_its_phrase_fails() {
    let line = finding_line("Decide the release window.", "proceeds by default without a reply");

    assert!(
      line.starts_with(
        "FAIL Waiting on you (Decide the release window.): proceeds by default without a reply"
      ),
      "{line}"
    );
    assert!(line.ends_with(&format!("\"{OPTIONAL_TEST}\"")), "{line}");
  }

  #[test]
  fn an_unnumbered_answer_is_the_answer_to_the_one_question() {
    assert!(
      findings(
        "None. Neither the text nor the context says the review is optional; keep is recommended."
      )
      .unwrap()
      .is_empty()
    );
    assert_eq!(findings("The review is optional.").unwrap(), ["The review is optional"]);
    assert_eq!(findings("不回复即照做").unwrap(), ["不回复即照做"]);
  }
}
