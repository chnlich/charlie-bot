use charliebot_agents::quota_ledger::CooldownReason;

use super::*;

/// The pool login `invite-1` under `root`, with its credentials written when `credentials` is set, and the entry it
/// caches: a weekly window at full utilization that resets on 2026-12-10.
fn invite_login(root: &Path, credentials: bool) -> (Arc<ClaudeQuotaAccount>, PathBuf, Map<String, Value>) {
  let host = host_at(root);
  let pool_dir = root.join(".claude-invite-1");
  if credentials {
    fs::create_dir_all(&pool_dir).unwrap();
    fs::write(pool_dir.join(CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#).unwrap();
  }
  let cfg = pool_config(root, &[("invite-1", &pool_dir)]);
  let accounts = accounts();
  accounts.derive(&host, &cfg).unwrap();
  let invite = accounts.by_dir.lock().unwrap().get(&pool_dir).cloned().unwrap();
  let entry = json!({
    "provider": "claude",
    "account": "invite-1",
    "fetched_at": "2026-12-07T12:00:00+00:00",
    "windows": [{"window_minutes": 10080, "utilization": 100.0, "resets_at": "2026-12-10T07:00:00+00:00"}],
  });
  (invite, pool_dir, entry.as_object().unwrap().clone())
}

#[test]
fn a_quota_paused_login_with_its_credentials_is_not_marked() {
  let root = tempfile::tempdir().unwrap();
  let (invite, _, mut entry) = invite_login(root.path(), true);
  let now = UtcDateTime::parse("2026-12-07T12:00:00Z").unwrap();
  let reset = UtcDateTime::parse("2026-12-10T07:00:00Z").unwrap();
  invite
    .ledger
    .record(account_bucket("invite-1", ALL_MODELS), CooldownReason::QuotaError, "rate limit rejected", Some(reset), now)
    .unwrap();

  invite.mark_login_required(&mut entry, now).unwrap();

  assert!(!entry.contains_key("login_required"), "a quota pause shows the row's usage and reset, not a login");
}

#[test]
fn a_login_refused_for_authentication_is_marked_with_its_credentials_present() {
  let root = tempfile::tempdir().unwrap();
  let (invite, pool_dir, mut entry) = invite_login(root.path(), true);
  let now = UtcDateTime::parse("2026-12-07T12:00:00Z").unwrap();
  let bucket = account_bucket("invite-1", ALL_MODELS);
  let refused =
    invite.ledger.record(bucket.clone(), CooldownReason::AuthRefused, "authentication refused", None, now).unwrap();
  // The run that ended on the refused login records its access refusal, ending when the refusal ends.
  invite.ledger.record(bucket, CooldownReason::AccessRefused, "refused access", Some(refused.out_until), now).unwrap();

  invite.mark_login_required(&mut entry, now).unwrap();

  assert_eq!(entry["login_required"], json!(pool_dir.display().to_string()));
}

#[test]
fn an_auth_refusal_during_a_quota_pause_is_visible_only_until_its_auth_cooldown_ends() {
  let root = tempfile::tempdir().unwrap();
  let (invite, pool_dir, mut entry) = invite_login(root.path(), true);
  let now = UtcDateTime::parse("2026-12-07T12:00:00Z").unwrap();
  let auth_refused_at = UtcDateTime::parse("2026-12-07T12:01:00Z").unwrap();
  let after_auth_cooldown = UtcDateTime::parse("2026-12-07T12:32:00Z").unwrap();
  let reset = UtcDateTime::parse("2026-12-10T07:00:00Z").unwrap();
  let bucket = account_bucket("invite-1", ALL_MODELS);
  invite.ledger.record(bucket.clone(), CooldownReason::QuotaError, "weekly quota", Some(reset), now).unwrap();
  invite
    .ledger
    .record(bucket.clone(), CooldownReason::AuthRefused, "authentication refused", None, auth_refused_at)
    .unwrap();
  // The failed run records its access refusal on the same bucket, which must not erase the authentication hold.
  invite
    .ledger
    .record(
      bucket.clone(),
      CooldownReason::AccessRefused,
      "refused access",
      Some(reset),
      UtcDateTime::parse("2026-12-07T12:01:01Z").unwrap(),
    )
    .unwrap();

  invite.mark_login_required(&mut entry, UtcDateTime::parse("2026-12-07T12:10:00Z").unwrap()).unwrap();
  assert_eq!(entry["login_required"], json!(pool_dir.display().to_string()));

  invite.mark_login_required(&mut entry, after_auth_cooldown).unwrap();
  assert!(!entry.contains_key("login_required"), "the active quota hold does not imply a login is required");
  assert!(invite.ledger.active(&bucket, after_auth_cooldown).unwrap().is_some());
}

#[test]
fn a_login_without_credentials_is_marked_even_under_a_quota_pause() {
  let root = tempfile::tempdir().unwrap();
  let (invite, pool_dir, mut entry) = invite_login(root.path(), false);
  let now = UtcDateTime::parse("2026-12-07T12:00:00Z").unwrap();
  let reset = UtcDateTime::parse("2026-12-10T07:00:00Z").unwrap();
  invite
    .ledger
    .record(account_bucket("invite-1", ALL_MODELS), CooldownReason::QuotaError, "rate limit rejected", Some(reset), now)
    .unwrap();

  invite.mark_login_required(&mut entry, now).unwrap();

  assert_eq!(entry["login_required"], json!(pool_dir.display().to_string()));
}
