use super::main_verdict::{Failed, Finding, Reds, classify};

#[test]
fn a_shared_failed_step_stays_inherited_when_another_step_fails() {
  let shared = Failed::Step("shared failure".to_string());
  let mut main = Reds::default();
  main.add("job", vec![shared.clone()]);
  let findings = ["shared failure", "head-only failure"].map(|step| Finding {
    check: "job".to_string(),
    failed: Some(Failed::Step(step.to_string())),
    url: Some("https://example.test/run/1".to_string()),
    pull_request_only: false,
    cut_off: None,
  });

  let verdict = classify(&findings, &main, true, None);

  assert_eq!(verdict.new.len(), 1);
  assert_eq!(verdict.new[0].check, "job");
  assert_eq!(verdict.new[0].step.as_deref(), Some("head-only failure"));
}
