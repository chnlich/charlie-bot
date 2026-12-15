//! The top-level `charliebot --help`: it exits 0 and lists each subcommand a caller can run.

use super::support::{Sandbox, run};

#[test]
#[ignore = "integration"]
fn test_help_lists_discord() {
  let sandbox = Sandbox::new();

  let finished = run(&mut sandbox.charliebot(&["--help"]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert!(finished.stdout.lines().any(|line| line.trim() == "discord"), "{}", finished.stdout);
}
