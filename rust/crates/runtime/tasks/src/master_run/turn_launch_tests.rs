use std::path::Path;

use charliebot_core::config::BackendOption;
use charliebot_core::test_support::LogCapture;
use charliebot_services::backend::{Launch, LoginRecord};
use serde_json::Map;

use super::turn_launch::log_turn_start;

fn fable() -> BackendOption {
  BackendOption {
    id: "fable".to_string(),
    label: "Fable".to_string(),
    model: "claude-fable-5-1".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "cc-claude".to_string(),
    type_fields: Default::default(),
    visible: true,
    manager_turns_only: false,
  }
}

#[test]
fn the_turn_start_line_names_the_login_its_reading_and_the_sessions_holding_it() {
  let logs = LogCapture::default();
  let _capture = logs.install();
  let launch = Launch {
    backend_kwargs: Map::new(),
    resume_id: None,
    prompt: None,
    account_label: Some("main".to_string()),
    login_record: Some(LoginRecord {
      utilization: Some(0.42),
      holders: vec!["other-session".to_string()],
    }),
    private: None,
  };

  log_turn_start("turn-session", &fable(), 12, false, Path::new("/synthetic/cwd"), &launch);
  let unrecorded = Launch { login_record: None, account_label: None, ..launch };
  log_turn_start("unpooled-session", &fable(), 12, false, Path::new("/synthetic/cwd"), &unrecorded);

  let text = logs.text();
  let lines = text.lines().filter(|line| line.contains("master_cc_starting")).collect::<Vec<_>>();
  let [pooled, unpooled] = lines.as_slice() else { panic!("two launch lines expected:\n{text}") };
  assert!(pooled.contains("session=turn-session"), "{pooled}");
  assert!(pooled.contains("account=\"main\""), "{pooled}");
  assert!(pooled.contains("utilization=Some(0.42)"), "{pooled}");
  assert!(pooled.contains("holders=[\"other-session\"]"), "{pooled}");
  assert!(unpooled.contains("utilization=None"), "{unpooled}");
  assert!(unpooled.contains("holders=[]"), "{unpooled}");
}
