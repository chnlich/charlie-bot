// A resumed manager turn continues on the login its survivor process ran on: the lifecycle chooses no login for it, and
// moves no transcript.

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

/// Two logins: `survivor`, in overflow with one run's reservation on it, and `fresh`, below the line. Returns the fixture,
/// the two config directories and the reservation that keeps `survivor` in overflow.
fn survivor_fixture(root: &Path) -> (PoolFixture, PathBuf, PathBuf, Arc<charliebot_agents::slot_reservation::ReservationHandle>) {
  let survivor = root.join("survivor");
  let fresh = root.join("fresh");
  account_credentials(&survivor);
  account_credentials(&fresh);
  let fixture = owners(&root.join("home"), &[("survivor", &survivor), ("fresh", &fresh)]);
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
    now,
  )
  .unwrap();
  (fixture, survivor, fresh, hold)
}

#[tokio::test]
async fn a_resumed_turn_pins_to_its_survivor_login_and_moves_no_transcript() {
  let root = tempfile::tempdir().unwrap();
  let (fixture, survivor, fresh, _hold) = survivor_fixture(root.path());
  write_transcript(&survivor, SESSION);
  let lifecycle = bound(&fixture);
  let mut ctx = context(Arc::clone(&fixture.cfg), LaunchKind::Turn, Some("survivor"), Some(SESSION), Some(Arc::new(Vec::new)));
  ctx.resumed = true;

  let launch = lifecycle.place(&ctx).await.unwrap();

  assert_eq!(launch.account_label.as_deref(), Some("survivor"));
  assert!(holds_transcript(&survivor, SESSION), "the transcript stays where the survivor ran");
  assert!(!holds_transcript(&fresh, SESSION), "no transcript is moved to the healthy login");
  assert_eq!(claude_metadata::account_of(&ctx.session_meta.lock().unwrap()).as_deref(), Some("survivor"));
  let pooled = ClaudeCodeLifecycle::pooled_state(&launch).unwrap();
  assert_eq!(pooled.account.label, "survivor");
  assert!(lifecycle.watch(&ctx, &launch).is_some(), "the relay watch attaches to the pinned login");
  let now = UtcDateTime::now();
  let reserved = fixture.pool.reservations().reserved_headroom(&account_bucket("survivor", claude_accounts::ALL_MODELS), now);
  assert!((reserved - 2.0 * charliebot_agents::slot_reservation::RESERVED_HEADROOM_PER_RUN).abs() < 1e-12);
  let on_fresh = fixture.pool.reservations().reserved_headroom(&account_bucket("fresh", claude_accounts::ALL_MODELS), now);
  assert_eq!(on_fresh, 0.0, "the resumed run reserves no other login");
}

#[tokio::test]
async fn a_turn_that_is_not_resumed_still_chooses_its_login_and_moves_the_transcript() {
  let root = tempfile::tempdir().unwrap();
  let (fixture, survivor, fresh, _hold) = survivor_fixture(root.path());
  write_transcript(&survivor, SESSION);
  let lifecycle = bound(&fixture);
  let ctx = context(Arc::clone(&fixture.cfg), LaunchKind::Turn, Some("survivor"), Some(SESSION), Some(Arc::new(Vec::new)));
  assert!(!ctx.resumed, "a fresh launch context is not a resumed turn");

  let launch = lifecycle.place(&ctx).await.unwrap();

  assert_eq!(launch.account_label.as_deref(), Some("fresh"));
  // The move copies the transcript to the chosen login; the survivor's copy is retired when the turn ends.
  assert!(holds_transcript(&fresh, SESSION), "the transcript moved to the chosen login");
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
