// A keyed placement leaves out the short logins that live keyed rounds use, and its refusal names
// them.

use std::time::Duration;

use super::*;

#[tokio::test]
async fn a_keyed_task_whose_short_logins_are_all_in_use_is_refused_and_names_them() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let short_a = root.path().join("short-a");
  let short_b = root.path().join("short-b");
  let expires_at = UtcDateTime::now().into_inner().unix_timestamp();
  token_credentials(&short_a, expires_at * 1000);
  token_credentials(&short_b, expires_at * 1000);
  let fixture = owners(&home, &[("short-a", &short_a), ("short-b", &short_b)]);
  let now = claude_accounts::now_or(None);
  let option = option_of(&fixture);
  // Both short logins are held by live keyed rounds, so the renewal runs no CLI and the placement
  // has no login.
  let _round_a = claude_pool::reserve(
    &fixture.pool,
    &fixture.cfg,
    &claude_pool::login_slot(&option, "short-a"),
    "round-a",
    true,
    None,
    now,
  )
  .unwrap();
  let _round_b = claude_pool::reserve(
    &fixture.pool,
    &fixture.cfg,
    &claude_pool::login_slot(&option, "short-b"),
    "round-b",
    true,
    None,
    now,
  )
  .unwrap();
  let cfg = Arc::clone(&fixture.cfg);

  let refusal = match bound(&fixture).place(&keyed_task_context(cfg)).await {
    Err(refusal) => refusal,
    Ok(_) => panic!("the task started on a login that a live keyed round uses"),
  };

  assert_eq!(refusal.failure, MemberFailure::TokenShort);
  assert!(
    refusal.message.contains("no login of the pool has"),
    "the refusal does not state the token-life condition: {}",
    refusal.message
  );
  assert!(
    refusal.message.contains("a live keyed round uses them: short-a, short-b"),
    "the refusal does not name the logins that live rounds use: {}",
    refusal.message
  );
}

#[tokio::test]
async fn a_second_keyed_placement_waits_for_the_first_and_leaves_out_the_login_it_reserved() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let short_a = root.path().join("short-a");
  let short_b = root.path().join("short-b");
  let expires_at = UtcDateTime::now().into_inner().unix_timestamp();
  token_credentials(&short_a, expires_at * 1000);
  token_credentials(&short_b, expires_at * 1000);
  let fixture = owners(&home, &[("short-a", &short_a), ("short-b", &short_b)]);
  let now = claude_accounts::now_or(None);
  let option = option_of(&fixture);
  let lifecycle = bound(&fixture);
  let cfg = Arc::clone(&fixture.cfg);

  // The first placement holds `pool_choice` while it reserves short-a, so the second one waits.
  let first = fixture.state.pool_choice.lock().await;
  let second = tokio::spawn(async move { lifecycle.place(&keyed_task_context(cfg)).await });
  tokio::time::sleep(Duration::from_millis(50)).await;
  assert!(!second.is_finished(), "the second placement ran while the first holds pool_choice");
  let _first_round = claude_pool::reserve(
    &fixture.pool,
    &fixture.cfg,
    &claude_pool::login_slot(&option, "short-a"),
    "round-a",
    true,
    None,
    now,
  )
  .unwrap();
  drop(first);

  let refusal = match second.await.unwrap() {
    Err(refusal) => refusal,
    Ok(_) => panic!("the second placement started on a login that the first round reserved"),
  };

  assert_eq!(refusal.failure, MemberFailure::TokenShort);
  assert!(
    refusal.message.contains("a live keyed round uses them: short-a"),
    "the refusal does not name the login that the first round reserved: {}",
    refusal.message
  );
}
