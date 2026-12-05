//! The optional-item check: a cold read of one Waiting on you item that finds wording which makes its decision
//! optional, or lets work proceed by default without a reply.
//!
//! The probe reads the item's `text` and `context` and nothing else. The item's link, the page the link names and that
//! page's footer never enter the probe input, so boilerplate on a linked page cannot refuse an item. A quoted phrase
//! refuses the item through the `RefuseOnFindings` rule of the `ask_optional` row in `cold_read`.

use charliebot_agents::cli_host::CliHost;
use charliebot_core::text_repr;
use serde_json::{Map, Value};

use crate::cold_read::{self, ASK_OPTIONAL, LightProbe};
use crate::cold_read_answer;
use crate::cold_read_format::ITEM_JSON;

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

/// Runs the optional probe on one item: the probe outcome, whose answer names each phrase the item quotes.
pub async fn probe(host: &CliHost, item: &Value) -> anyhow::Result<LightProbe> {
  let (system_prompt, questions) =
    cold_read::row(ASK_OPTIONAL).expect("the ask-optional row is registered").prompt_pair(&host.repo_root)?;
  cold_read::run_probe(host, &probe_input(item, &questions), &system_prompt).await
}

/// The verbatim phrases that a probe answer quotes, in order. An answer that reads `none` quotes none.
pub fn findings(answer: &str) -> anyhow::Result<Vec<String>> {
  Ok(cold_read_answer::parse_questions(answer, QUESTION_COUNT)?.concat())
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn probe_input_carries_only_the_text_and_context_and_never_the_linked_page() {
    let page_dir = tempfile::tempdir().unwrap();
    let page_path = page_dir.path().join("linked-page.html");
    std::fs::write(&page_path, r#"<html><body><p>Plan body.</p><div class="foot">不回复即照做</div></body></html>"#)
      .unwrap();
    let link = format!("file://{}", page_path.display());
    let item = json!({
      "text": "Decide the release window.",
      "context": "Options are now or later; now is recommended.",
      "link": link,
    });

    let input = probe_input(&item, "questions");

    let (fields, questions) = input.split_once("\n\n").expect("the fields come before the questions");
    assert_eq!(
      serde_json::from_str::<Value>(fields).unwrap(),
      json!({"text": "Decide the release window.", "context": "Options are now or later; now is recommended."})
    );
    assert_eq!(questions, "questions");
    assert!(std::fs::read_to_string(&page_path).unwrap().contains("不回复即照做"));
    assert!(!input.contains(&link) && !input.contains("不回复即照做") && !input.contains("Plan body."), "{input}");
  }

  #[test]
  fn an_item_without_context_probes_its_text_alone() {
    let input = probe_input(&json!({"text": "Decide.", "link": "file:///x.html"}), "questions");
    assert_eq!(input, "{\n  \"text\": \"Decide.\"\n}\n\nquestions");
  }

  #[test]
  fn findings_are_the_phrases_the_answer_quotes_and_none_quotes_nothing() {
    assert!(findings("(1) none").unwrap().is_empty());
    assert_eq!(findings("(1) 「可选」: the review is optional.").unwrap(), ["「可选」: the review is optional"]);
    assert_eq!(findings("(1) optional").unwrap(), ["optional"]);
    assert_eq!(findings("(1) 不回复即照做").unwrap(), ["不回复即照做"]);
    assert_eq!(
      findings("(1) proceeds by default without waiting for a reply").unwrap(),
      ["proceeds by default without waiting for a reply"]
    );
  }

  #[test]
  fn an_unnumbered_answer_is_the_answer_to_the_one_question() {
    assert!(
      findings("None. Neither the text nor the context says the review is optional; keep is recommended.")
        .unwrap()
        .is_empty()
    );
    assert_eq!(findings("The review is optional.").unwrap(), ["The review is optional"]);
    assert_eq!(findings("不回复即照做").unwrap(), ["不回复即照做"]);
  }
}
