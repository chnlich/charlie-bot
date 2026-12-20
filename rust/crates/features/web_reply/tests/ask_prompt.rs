//! The request cold read's question list: the status set prints these questions' answers in this order.

use std::path::Path;

use charliebot_core::RepoRoot;
use charliebot_tasks::cold_read;

#[test]
fn the_ask_prompt_asks_each_question_once_in_the_order_the_status_set_prints_it() {
  let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let checkout = RepoRoot::new(Some(repo.into_os_string())).expect("repo root is valid");
  let (system, questions) = cold_read::row(cold_read::ASK)
    .expect("the ask row is registered")
    .prompt_pair(&checkout)
    .expect("the ask prompt loads");
  assert!(system.contains("Answer every question from the request"), "{system}");
  assert!(questions.contains("Answer nine questions"), "{questions}");
  let lines = questions.lines().map(str::trim_start).collect::<Vec<_>>();
  for number in 1..=9 {
    let marker = format!("({number}) ");
    assert_eq!(
      lines.iter().filter(|line| line.starts_with(&marker)).count(),
      1,
      "({number}): {questions}"
    );
  }
  assert!(questions.contains("from the request text and context alone"), "{questions}");
  assert!(questions.contains("What problem or goal does the decision serve?"), "{questions}");
  assert!(questions.contains("What does each answer change?"), "{questions}");
  assert!(questions.contains("each bare identifier"), "{questions}");
  assert!(questions.contains("each coined label"), "{questions}");
  assert!(questions.contains("Write `NOT STATED`"), "{questions}");
}
