//! `charliebot google` with a relative profile home: the command exits 2 with a JSON error before any request.

use super::support::{Sandbox, run};

#[test]
#[ignore = "integration"]
fn test_relative_profile_home_is_rejected() {
  let sandbox = Sandbox::new();

  let finished =
    run(sandbox.charliebot(&["google", "list"]).env("CHARLIEBOT_HOME", "relative/profile"));

  assert_eq!(finished.code, 2, "{}", finished.stderr);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  assert!(finished.stderr_json()["error"].is_string(), "{}", finished.stderr);
}
