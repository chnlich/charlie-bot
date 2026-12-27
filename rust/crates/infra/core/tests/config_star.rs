//! A program that never set the `config.star` evaluator: the read of a `config.star` home is an error that names the
//! setup call, never an empty configuration and never `config.yaml`. This binary must not set the evaluator.

use std::fs;

use charliebot_core::config::source::{config_path, evaluate_config_text, read_config_document};

#[test]
fn a_config_star_read_without_the_evaluator_names_the_setup_call() {
  let home = tempfile::tempdir().unwrap();
  fs::write(home.path().join("config.yaml"), "server:\n  port: 1001\n").unwrap();
  fs::write(home.path().join("config.star"), "{}\n").unwrap();
  let path = config_path(home.path());

  for error in [
    evaluate_config_text(&path, "{}\n".to_string()).unwrap_err(),
    read_config_document(&path).unwrap_err(),
  ] {
    assert!(error.0.contains("set_config_star_evaluator"), "{error}");
  }
}
