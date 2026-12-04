use charliebot_agents::backend_availability::{self, BackendAvailability};
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::model_pool::RotationPositions;
use charliebot_core::test_support::LogCapture;

use super::*;
use crate::master_queue::MasterQueue;
use crate::test_fixtures;

#[tokio::test]
async fn an_unresolved_pool_turn_logs_each_member_with_the_reason_the_selector_rejects_it() {
  let home = tempfile::tempdir().unwrap();
  let config = concat!(
    "backends:\n",
    "  options:\n",
    "    - id: alpha-opus\n",
    "      label: Alpha\n",
    "      type: cc-claude\n",
    "      model: claude-alpha-1\n",
    "      billing: subscription\n",
    "    - id: beta-haiku\n",
    "      label: Beta\n",
    "      type: cc-claude\n",
    "      model: claude-beta-1\n",
    "      billing: payg\n",
    "  pools:\n",
    "    - id: human-communication\n",
    "      label: Human communication\n",
    "      rule: priority\n",
    "      members: [alpha-opus, beta-haiku]\n",
  );
  let features = test_fixtures::claude_features(home.path(), config);
  let cfg = features.config.get().unwrap();
  features.startup.insert(BackendAvailability::load(home.path()).unwrap()).unwrap();
  let availability = backend_availability::backend_availability(&features).unwrap();
  let reset = UtcDateTime::parse("2999-01-02T03:04:05Z").unwrap();
  availability
    .record(
      &cfg,
      &features.registry,
      "alpha-opus",
      Some(reset),
      backend_availability::REASON_QUOTA_ERROR,
      "API Error: 402",
    )
    .unwrap();
  availability
    .record(
      &cfg,
      &features.registry,
      "beta-haiku",
      Some(reset),
      backend_availability::REASON_TIMEOUT,
      "request timed out",
    )
    .unwrap();
  // The session names the pool but records no member, so the resolver has none to run the turn on.
  let meta =
    test_fixtures::manager_session(&features, "unresolved-pool-turn", "human-communication", None, "unresolved-cc")
      .await;
  let pool =
    BackendPool::new(Arc::clone(&availability), Arc::clone(&features.registry), Arc::new(RotationPositions::default()));
  let queue = Arc::new(MasterQueue::new(Arc::new(pool)));
  let tracking: Arc<dyn RunTracking> = queue.clone();
  let mut item = test_fixtures::work_item(&queue, &features, meta.clone());

  let logs = LogCapture::default();
  let _capture = logs.install();
  let outcome = run_cc(tracking, &mut item, None).await.unwrap();
  assert_eq!(outcome.exit_code, 1, "the turn is refused and no member runs it");

  let text = logs.text();
  let line =
    text.lines().find(|line| line.contains("master_cc_backend_unresolved")).unwrap_or_else(|| panic!("{text}"));
  assert!(line.contains(&format!("session={}", meta.id)), "{line}");
  assert!(line.contains("requested=human-communication"), "{line}");
  assert!(line.contains(&format!("alpha-opus [{}, recovers at", backend_availability::REASON_QUOTA_ERROR)), "{line}");
  assert!(line.contains("API Error: 402"), "{line}");
  assert!(line.contains(&format!("beta-haiku [{}, recovers at", backend_availability::REASON_TIMEOUT)), "{line}");
}
