//! The improve launcher's exit contract: a marked exit eight on a remote launch is a token shortage, and a keyed
//! run's access refusal is one too.

use super::*;

#[test]
fn a_marked_exit_eight_on_a_remote_launch_maps_to_token_short() {
  let stderr = "improve launch: token-short: access token life is short";
  let failure = improve_token_short_failure(8, stderr, true)
    .expect("the launcher refusal maps to a member failure");

  assert_eq!(failure.failure(), MemberFailure::TokenShort);
  assert_eq!(failure.resets_at, None);
  assert_eq!(failure.to_string(), stderr);
}

#[test]
fn an_unmarked_exit_eight_or_a_local_exit_does_not_map_to_token_short() {
  assert!(improve_token_short_failure(8, "agent finished with exit code 8", true).is_none());
  assert!(
    improve_token_short_failure(8, "improve launch: token-short: short", false).is_none(),
    "a local agent does not use the improve launcher's exit contract"
  );
  assert!(
    improve_token_short_failure(1, "improve launch: token-short: short", true).is_none(),
    "the stderr marker cannot override another exit code"
  );
}

#[test]
fn a_keyed_access_refusal_is_a_token_shortage_and_the_other_classes_keep_theirs() {
  let text = "Failed to authenticate: OAuth token revoked.";
  let failure_of = |error: anyhow::Error| {
    let quota =
      error.downcast_ref::<QuotaExhaustedError>().expect("the run ends in a member failure");
    (quota.failure(), quota.resets_at, quota.to_string())
  };

  let keyed = keyed_run_failure(QuotaExhaustedError::refused(text).into(), true);
  assert_eq!(failure_of(keyed), (MemberFailure::TokenShort, None, text.to_string()));
  let unkeyed = keyed_run_failure(QuotaExhaustedError::refused(text).into(), false);
  assert_eq!(failure_of(unkeyed).0, MemberFailure::AccessRefused);
  let quota = keyed_run_failure(QuotaExhaustedError::new("quota spent", None).into(), true);
  assert_eq!(
    failure_of(quota).0,
    MemberFailure::Quota,
    "a keyed spent quota keeps its quota class"
  );
}
