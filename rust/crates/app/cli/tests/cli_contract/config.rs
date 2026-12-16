//! `config get` through a real process: a key that is neither a config field nor a registered section is refused
//! before anything is printed.

use super::support::{Sandbox, run};

#[test]
#[ignore = "integration"]
fn test_config_get_refuses_an_unknown_key_with_exit_two() {
  let sandbox = Sandbox::new();

  let finished = run(&mut sandbox.charliebot(&["config", "get", "server.port"]));

  assert_eq!(finished.code, 2, "{}", finished.stderr);
  assert_eq!(finished.stdout, "", "a refused key printed a value");
  assert!(finished.stderr.contains("server.port"), "{}", finished.stderr);
}
