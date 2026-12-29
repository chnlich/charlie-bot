//! The `fork-kind` check: each open question of a plan page states the kind of user-only item that keeps it with the
//! user. Its `div.fork` carries `data-kind`, one of four values. `takeoff`, `user_action` and `review` are the three
//! Waiting on you kinds. `precedent` marks a question that the user's earlier choices cannot settle; such
//! a question names the taste rows it cites, as `T<id>` inside the question. The check reads the markup only. Whether
//! a stated kind is true is for the Taste Check and the delivery gate to judge.

use charliebot_core::text_repr;
use charliebot_core::waiting_kind::{REVIEW, TAKEOFF, USER_ACTION};

use crate::assertion_outcome::AssertionOutcome;
use crate::fork_resolved::is_resolved;
use crate::fork_resolved_shape::question_text;
use charliebot_html::dom::{Element, element_text, find};

/// The assertion's name in its outcomes and in the refusal of a plan registration.
pub(crate) const FORK_KIND: &str = "fork-kind";
/// The attribute on each open `div.fork` that holds the question's kind.
const KIND_ATTRIBUTE: &str = "data-kind";
/// The four kinds, in the order a refusal names them.
const KINDS: [&str; 4] = [TAKEOFF, USER_ACTION, REVIEW, PRECEDENT];
/// The kind of a question that the user's earlier choices cannot settle, which names its taste rows.
const PRECEDENT: &str = "precedent";

/// The `fork-kind` outcomes of a page: one failing outcome for each open question that breaks the rule, or one passing
/// outcome when none does. Forks are numbered as the other fork checks number them, resolved ones included.
pub(crate) fn check(nodes: &[Element]) -> Vec<AssertionOutcome> {
  let mut problems = Vec::new();
  for (index, fork) in find(nodes, 0, "div", &["fork"]).into_iter().enumerate() {
    if is_resolved(nodes, fork) {
      continue;
    }
    problems.extend(problem(nodes, index + 1, fork));
  }
  if problems.is_empty() {
    return vec![AssertionOutcome {
      name: FORK_KIND.to_owned(),
      passed: true,
      detail: String::new(),
    }];
  }
  problems
    .into_iter()
    .map(|detail| AssertionOutcome { name: FORK_KIND.to_owned(), passed: false, detail })
    .collect()
}

/// The problem with the open question at `fork`, which is number `number` on the page, or `None` when its kind is
/// stated and holds up. Each problem names the question, the attribute and the four kinds.
fn problem(nodes: &[Element], number: usize, fork: usize) -> Option<String> {
  let question = question_text(nodes, fork);
  let kinds = KINDS.join(", ");
  let kind = match nodes[fork].attrs.get(KIND_ATTRIBUTE) {
    Some(Some(kind)) => kind,
    _ => {
      return Some(format!(
        "fork #{number} {question} has no {KIND_ATTRIBUTE}; {KIND_ATTRIBUTE} takes one of {kinds}"
      ));
    }
  };
  if !KINDS.contains(&kind.as_str()) {
    return Some(format!(
      "fork #{number} {question} has {KIND_ATTRIBUTE} {}; {KIND_ATTRIBUTE} takes one of {kinds}",
      text_repr::str_repr(kind)
    ));
  }
  if kind == PRECEDENT && !names_taste_row(nodes, fork) {
    return Some(format!(
      "fork #{number} {question} has {KIND_ATTRIBUTE} \"precedent\" but names no T<id> inside its question; name the \
       taste rows it cites as T<id>; {KIND_ATTRIBUTE} takes one of {kinds}"
    ));
  }
  None
}

/// Whether the fork's question paragraphs name a taste row.
fn names_taste_row(nodes: &[Element], fork: usize) -> bool {
  find(nodes, fork, "p", &["q"])
    .into_iter()
    .any(|question| names_taste_id(&element_text(nodes, question)))
}

/// Whether `text` holds a taste id: a `T` that starts a token, followed by a number that starts with 1 to 9.
fn names_taste_id(text: &str) -> bool {
  text.char_indices().any(|(index, character)| {
    character == 'T'
      && !text[..index]
        .ends_with(|previous: char| previous.is_ascii_alphanumeric() || previous == '_')
      && text[index + 1..].starts_with(|digit: char| ('1'..='9').contains(&digit))
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_html::dom::parse_dom;

  /// The `fork-kind` outcomes of `source`, as (passed, detail) pairs.
  fn outcomes_of(source: &str) -> Vec<(bool, String)> {
    check(&parse_dom(source).unwrap())
      .into_iter()
      .map(|outcome| (outcome.passed, outcome.detail))
      .collect()
  }

  fn fork(attributes: &str, question: &str) -> String {
    format!(
      "<div class=\"fork\"{attributes}><p class=\"q\"><span class=\"fn\">1</span> {question}</p>\
       <p class=\"rec\">Recommendation: 「keep」.</p></div>"
    )
  }

  #[test]
  fn each_of_the_four_kinds_passes_an_open_question() {
    for kind in ["takeoff", "user_action", "review"] {
      let source = fork(&format!(" data-kind=\"{kind}\""), "Which one?");
      assert_eq!(outcomes_of(&source), [(true, String::new())], "{kind}");
    }
    let source = fork(" data-kind=\"precedent\"", "Which one? Settled by T101 before.");
    assert_eq!(outcomes_of(&source), [(true, String::new())]);
  }

  #[test]
  fn a_missing_kind_fails_and_names_the_question_its_number_and_the_four_kinds() {
    let source =
      format!("{}{}", fork("", "Which one?"), fork(" data-kind=\"review\"", "Which two?"));
    let outcomes = outcomes_of(&source);
    assert_eq!(outcomes.len(), 1);
    assert!(!outcomes[0].0);
    assert_eq!(
      outcomes[0].1,
      "fork #1 'Which one?' has no data-kind; data-kind takes one of takeoff, user_action, review, \
       precedent"
    );
  }

  #[test]
  fn a_bare_kind_attribute_counts_as_no_kind() {
    let outcomes = outcomes_of(&fork(" data-kind", "Which one?"));
    assert!(!outcomes[0].0);
    assert!(outcomes[0].1.starts_with("fork #1 'Which one?' has no data-kind;"), "{outcomes:?}");
  }

  #[test]
  fn a_kind_outside_the_four_fails_and_quotes_the_value() {
    // `open_cause` is refused too: a Waiting on you kind that the plan page can no longer state.
    for kind in ["other", "open_cause"] {
      let outcomes = outcomes_of(&fork(&format!(" data-kind=\"{kind}\""), "Which one?"));
      assert_eq!(outcomes.len(), 1, "{kind}");
      assert!(!outcomes[0].0, "{kind}");
      assert_eq!(
        outcomes[0].1,
        format!(
          "fork #1 'Which one?' has data-kind '{kind}'; data-kind takes one of takeoff, user_action, review, \
           precedent"
        ),
        "{kind}"
      );
    }
  }

  #[test]
  fn a_precedent_question_must_name_a_taste_row_inside_the_question() {
    let bare = "<div class=\"fork\" data-kind=\"precedent\"><p class=\"q\"><span class=\"fn\">1</span> Which one?</p>\
       <p class=\"rec\">Recommendation: 「keep」, as T101 did.</p></div>";
    let outcomes = outcomes_of(bare);
    assert!(!outcomes[0].0, "a T id outside the question does not count: {outcomes:?}");
    assert!(outcomes[0].1.contains("names no T<id> inside its question"), "{outcomes:?}");
    let named = fork(" data-kind=\"precedent\"", "Which one? Compare T101 and T102.");
    assert_eq!(outcomes_of(&named), [(true, String::new())]);
  }

  #[test]
  fn a_taste_id_needs_a_token_start_and_a_number_from_one_to_nine() {
    assert!(names_taste_id("记录按T101排"));
    assert!(names_taste_id("T101、T102"));
    assert!(names_taste_id("(T2)"));
    assert!(!names_taste_id("TODO list"));
    assert!(!names_taste_id("ToT101"));
    assert!(!names_taste_id("AT101"));
    assert!(!names_taste_id("T0 is not an id"));
    assert!(!names_taste_id("Type 1"));
  }

  #[test]
  fn a_resolved_question_is_outside_the_check() {
    let resolved = "<div class=\"fork resolved\"><p class=\"q\"><span class=\"fn\">1</span> Which?</p>\
       <p class=\"resolved\" data-approver-answer>Resolved: keep.</p></div>";
    assert!(outcomes_of(resolved).iter().all(|(passed, _)| *passed));
    let resolved_by_paragraph = "<div class=\"fork\"><p class=\"q\">Which?</p>\
       <p class=\"resolved\">Resolved: keep.</p></div>";
    assert_eq!(outcomes_of(resolved_by_paragraph), [(true, String::new())]);
  }

  #[test]
  fn a_page_without_open_questions_passes() {
    assert_eq!(
      outcomes_of("<html><body><p>No trade-offs.</p></body></html>"),
      [(true, String::new())]
    );
  }

  #[test]
  fn the_plan_template_passes_its_own_check() {
    let template = include_str!("../../../../../prompts/plan_template.html");
    assert_eq!(outcomes_of(template), [(true, String::new())]);
  }

  /// A made-up plan page with two open questions, neither of which carries a kind.
  const TWO_QUESTION_PAGE: &str = include_str!("../tests/data/two_open_questions_page.html");
  /// Five made-up taste rows that a routing question names inside its question.
  const ROUTING_ROWS: &str = "以前的选择互相不一致：T11（01-02：订单送到前台打印机）、\
    T12（01-03：清单在仓库打印）、T13（01-04：发票在收银台打印）；\
    类比的 T14（01-05：标签在包装台打印）、T15（01-06：回执送到前台打印机）。";

  /// The template with its trade-off question changed to a `precedent` question. The routing text follows the question
  /// so the fixture passes the taste-row check as well as the page's other assertions.
  fn kinded_page(routing: &str) -> String {
    include_str!("../../../../../prompts/plan_template.html")
      .replace(
        "Scope: list triggers for the current session only, or across all sessions?",
        &format!("Which printer should receive the summary?{routing}"),
      )
      .replace("data-kind=\"user_action\"", "data-kind=\"precedent\"")
  }

  #[test]
  fn the_two_question_page_fails_on_both_open_questions_and_names_the_kinds() {
    let outcomes = check(&parse_dom(TWO_QUESTION_PAGE).unwrap());
    assert_eq!(outcomes.len(), 2, "{outcomes:#?}");
    assert!(
      outcomes.iter().all(|outcome| !outcome.passed && outcome.name == FORK_KIND),
      "{outcomes:#?}"
    );
    assert!(
      outcomes[0].detail.starts_with(
        "fork #1 'print 按钮点了算不算确认？说明文档的第 1、2 处怎么改？' has no data-kind;"
      ),
      "{outcomes:#?}"
    );
    assert!(
      outcomes[1].detail.starts_with("fork #2 '汇总页上的清单，在哪里打印？' has no data-kind;"),
      "{outcomes:#?}"
    );
    for outcome in &outcomes {
      assert!(outcome.detail.ends_with("takes one of takeoff, user_action, review, precedent"));
    }
  }

  #[test]
  fn the_kinded_page_passes_when_the_routing_question_names_its_five_rows() {
    let outcomes = check(&parse_dom(&kinded_page(&format!(" {ROUTING_ROWS}"))).unwrap());
    assert_eq!(
      outcomes,
      [AssertionOutcome { name: FORK_KIND.to_owned(), passed: true, detail: String::new() }]
    );
  }

  #[test]
  fn the_kinded_page_fails_on_the_routing_question_once_its_rows_are_removed() {
    let outcomes = check(&parse_dom(&kinded_page("")).unwrap());
    assert_eq!(outcomes.len(), 1, "{outcomes:#?}");
    assert!(!outcomes[0].passed);
    assert!(
      outcomes[0].detail.starts_with(
        "fork #1 'Which printer should receive the summary?' has data-kind \"precedent\" but names no T<id>"
      ),
      "{outcomes:#?}"
    );
  }

  #[test]
  fn a_kind_outside_the_four_on_the_two_question_page_fails_only_its_question() {
    let page = TWO_QUESTION_PAGE.replacen(
      "<div class=\"fork\">",
      "<div class=\"fork\" data-kind=\"other\">",
      1,
    );
    let outcomes = check(&parse_dom(&page).unwrap());
    assert_eq!(outcomes.len(), 2, "{outcomes:#?}");
    assert!(outcomes[0].detail.starts_with("fork #1 'print"), "{outcomes:#?}");
    assert!(outcomes[0].detail.contains("has data-kind 'other'"), "{outcomes:#?}");
    assert!(outcomes[1].detail.starts_with("fork #2 '汇总页上的清单"), "{outcomes:#?}");
  }

  mod registration {
    use serde_json::{Value, json};

    use super::*;
    use crate::plan_verbs::{Amendment, SessionLocks, amend, present};
    use crate::plans::{PLANS_FILE, VerbError};
    use crate::test_support::{plan_session, write_plan_artifact};

    fn amendment(note: &str) -> Amendment {
      Amendment {
        plan_id: Some(json!(1)),
        trigger: "feedback".to_string(),
        note: note.to_string(),
        base: Value::Null,
      }
    }

    #[tokio::test]
    #[ignore = "integration"]
    async fn present_refuses_the_two_question_page_and_registers_no_plan() {
      let (_home, features) = plan_session("sess", None);
      write_plan_artifact(&features, "sess", "plan_01.html", TWO_QUESTION_PAGE);
      let error = present(
        &features,
        &SessionLocks::default(),
        "sess",
        "artifacts/plan_01.html",
        "P1".to_string(),
        Value::Null,
      )
      .await
      .unwrap_err();
      let VerbError::Refused(detail) = error else { panic!("the page is refused: {error:?}") };
      assert!(detail.contains("fork-kind: fork #1 'print 按钮点了算不算确认？"), "{detail}");
      assert!(
        detail.contains("fork-kind: fork #2 '汇总页上的清单，在哪里打印？' has no data-kind;"),
        "{detail}"
      );
      assert!(!features.store.session_dir("sess").join(PLANS_FILE).exists());
    }

    #[tokio::test]
    #[ignore = "integration"]
    async fn present_and_amend_register_the_kinded_page() {
      let (_home, features) = plan_session("sess", None);
      let locks = SessionLocks::default();
      write_plan_artifact(
        &features,
        "sess",
        "plan_01.html",
        &kinded_page(&format!(" {ROUTING_ROWS}")),
      );
      present(&features, &locks, "sess", "artifacts/plan_01.html", "P1".to_string(), Value::Null)
        .await
        .expect("the kinded page registers");
      write_plan_artifact(
        &features,
        "sess",
        "plan_02.html",
        &kinded_page(&format!(" {ROUTING_ROWS}")),
      );
      amend(
        &features,
        &locks,
        "sess",
        "artifacts/plan_02.html",
        amendment("the same page, amended"),
      )
      .await
      .expect("the kinded page amends");
    }

    #[tokio::test]
    #[ignore = "integration"]
    async fn amend_refuses_a_registered_question_that_loses_its_kind() {
      let (_home, features) = plan_session("sess", None);
      let locks = SessionLocks::default();
      write_plan_artifact(
        &features,
        "sess",
        "plan_01.html",
        &kinded_page(&format!(" {ROUTING_ROWS}")),
      );
      present(&features, &locks, "sess", "artifacts/plan_01.html", "P1".to_string(), Value::Null)
        .await
        .expect("the kinded page registers");
      let lost =
        kinded_page(&format!(" {ROUTING_ROWS}")).replacen(" data-kind=\"precedent\"", "", 1);
      write_plan_artifact(&features, "sess", "plan_02.html", &lost);
      let error =
        amend(&features, &locks, "sess", "artifacts/plan_02.html", amendment("the kind removed"))
          .await
          .unwrap_err();
      let VerbError::Refused(detail) = error else { panic!("the amendment is refused: {error:?}") };
      assert!(
        detail.contains("fork-kind: fork #1 'Which printer should receive the summary?"),
        "{detail}"
      );
      assert!(detail.contains("has no data-kind;"), "{detail}");
    }
  }
}
