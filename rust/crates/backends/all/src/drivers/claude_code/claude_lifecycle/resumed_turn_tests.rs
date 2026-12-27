// A resumed manager turn runs on its option's login. Its survivor transcript is copied there when the survivor ran under
// a different login.

use charliebot_agents::slot_reservation::ReservationHandle;
use time::Duration;

use super::*;

const SESSION: &str = "resumed-session";

/// A transcript of `session_id` in the config directory `directory`, as a login keeps its copies.
fn write_transcript(directory: &Path, session_id: &str) {
  let project = directory.join("projects/work");
  fs::create_dir_all(&project).unwrap();
  fs::write(project.join(format!("{session_id}.jsonl")), "synthetic transcript\n").unwrap();
}

fn holds_transcript(directory: &Path, session_id: &str) -> bool {
  directory.join("projects/work").join(format!("{session_id}.jsonl")).exists()
}

/// The option names `fresh`; `survivor` holds the transcript and is in overflow with one other run's reservation.
/// Returns the fixture, both config directories and the reservation that keeps `survivor` in overflow.
fn survivor_fixture(root: &Path) -> (PoolFixture, PathBuf, PathBuf, Arc<ReservationHandle>) {
  let survivor = root.join("survivor");
  let fresh = root.join("fresh");
  account_credentials(&survivor);
  account_credentials(&fresh);
  let fixture = owners(&root.join("home"), &[("fresh", &fresh), ("survivor", &survivor)]);
  let now = UtcDateTime::now();
  let reset = UtcDateTime::from(now.into_inner() + Duration::hours(3));
  let info = json!({"unifiedWindows": {"five_hour": {"utilization": 0.97}}, "resetsAt": reset.into_inner().unix_timestamp() as f64});
  claude_accounts::observe_rate_limit(&fixture.state, "survivor", &info, Some(now));
  let other = json!({"unifiedWindows": {"five_hour": {"utilization": 0.20}}});
  claude_accounts::observe_rate_limit(&fixture.state, "fresh", &other, Some(now));
  let hold = claude_pool::reserve(
    &fixture.pool,
    &fixture.cfg,
    &claude_pool::login_slot(&option_of(&fixture), "survivor"),
    "other-run",
    false,
    None,
    now,
  )
  .unwrap();
  (fixture, survivor, fresh, hold)
}

#[tokio::test]
async fn a_resumed_turn_runs_on_its_option_login_and_copies_the_survivor_transcript() {
  let root = tempfile::tempdir().unwrap();
  let (fixture, survivor, fresh, _hold) = survivor_fixture(root.path());
  write_transcript(&survivor, SESSION);
  let lifecycle = bound(&fixture);
  let mut ctx = context(Arc::clone(&fixture.cfg), LaunchKind::Turn, Some("survivor"), Some(SESSION), Some(Arc::new(Vec::new)));
  ctx.resumed = true;

  let launch = lifecycle.place(&ctx).await.unwrap();

  assert_eq!(launch.account_label.as_deref(), Some("fresh"));
  assert!(holds_transcript(&survivor, SESSION), "the source transcript stays on the survivor's login");
  assert!(holds_transcript(&fresh, SESSION), "a copy goes to the option's login");
  assert_eq!(claude_metadata::account_of(&ctx.session_meta.lock().unwrap()).as_deref(), Some("fresh"));
  let pooled = ClaudeCodeLifecycle::pooled_state(&launch).unwrap();
  assert_eq!(pooled.account.label, "fresh");
  assert!(lifecycle.watch(&ctx, &launch).is_some(), "the lifecycle watch attaches to the option's login");
  let now = UtcDateTime::now();
  let reserved = fixture.pool.reservations().reserved_headroom(&account_bucket("survivor", ALL_MODELS), now);
  assert!((reserved - charliebot_agents::slot_reservation::RESERVED_HEADROOM_PER_RUN).abs() < 1e-12);
  let on_fresh = fixture.pool.reservations().reserved_headroom(&account_bucket("fresh", ALL_MODELS), now);
  assert!((on_fresh - charliebot_agents::slot_reservation::RESERVED_HEADROOM_PER_RUN).abs() < 1e-12);
}

#[tokio::test]
async fn a_resumed_turn_without_a_transcript_on_any_login_fails_fast() {
  let root = tempfile::tempdir().unwrap();
  let (fixture, _survivor, fresh, _hold) = survivor_fixture(root.path());
  let lifecycle = bound(&fixture);
  let mut ctx = context(Arc::clone(&fixture.cfg), LaunchKind::Turn, Some("survivor"), Some(SESSION), Some(Arc::new(Vec::new)));
  ctx.resumed = true;

  let refusal = match lifecycle.place(&ctx).await {
    Ok(_) => panic!("a resumed turn with no survivor transcript must not start on another login"),
    Err(refusal) => refusal,
  };

  assert!(refusal.message.contains("has no transcript on any pool login"), "{}", refusal.message);
  assert!(!holds_transcript(&fresh, SESSION), "no transcript is copied to another login");
}

#[tokio::test]
async fn a_resumed_turn_without_a_conversation_id_fails_fast() {
  let root = tempfile::tempdir().unwrap();
  let (fixture, _survivor, _fresh, _hold) = survivor_fixture(root.path());
  let lifecycle = bound(&fixture);
  let mut ctx = context(Arc::clone(&fixture.cfg), LaunchKind::Turn, Some("survivor"), None, Some(Arc::new(Vec::new)));
  ctx.resumed = true;

  let refusal = match lifecycle.place(&ctx).await {
    Ok(_) => panic!("a resumed turn names no conversation, so no survivor login is known"),
    Err(refusal) => refusal,
  };

  assert!(refusal.message.contains("names no conversation id"), "{}", refusal.message);
}
