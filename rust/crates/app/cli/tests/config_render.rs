//! `charliebot release-helper config-render`: its YAML must hold what `config.star` holds, since a home goes back to
//! `config.yaml` through it and configurations are compared through it.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use charliebot_core::config::source::{read_config_document, set_config_star_evaluator};

const FULL_SAMPLE: &str = include_str!("../../wiring/tests/fixtures/config_star/full.star");

fn render(path: &Path) -> Output {
  Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args(["release-helper", "config-render"])
    .arg(path)
    .output()
    .expect("charliebot runs")
}

/// The document as JSON text, which keeps each value's type and each mapping's order.
fn document(path: &Path) -> String {
  serde_json::to_string(&read_config_document(path).expect("the file reads")).expect("JSON")
}

#[test]
fn the_rendered_yaml_loads_to_the_same_document_and_configuration() {
  set_config_star_evaluator(charliebot_config_star::evaluate);
  let strings =
    r#"["on", "off", "yes", "1e3", "0123", "0x1A", "2026-12-26", "null", "~", "true", "1.0", ""]"#;
  let sample = FULL_SAMPLE
    .replace(
      r#""known_terms": ["Harbor"]"#,
      r#""known_terms": ["on", "1e3", "0123", "2026-12-26", "null"]"#,
    )
    .replace(
      r#"extra_body = {"tag": "synthetic"}"#,
      &format!(r#"extra_body = {{"z": {strings}, "a": ""}}"#),
    );
  assert!(sample.contains("0x1A") && sample.contains(r#""2026-12-26""#));
  let home = tempfile::tempdir().unwrap();
  let star = home.path().join("config.star");
  fs::write(&star, sample).unwrap();

  let output = render(&star);
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  let yaml = home.path().join("rendered.yaml");
  fs::write(&yaml, &output.stdout).unwrap();
  assert_eq!(document(&yaml), document(&star));

  let registry = charliebot_wiring::hooks().unwrap();
  let from_star = registry.load_config(home.path()).expect("config.star loads");
  fs::remove_file(&star).unwrap();
  fs::rename(&yaml, home.path().join("config.yaml")).unwrap();
  let from_yaml = registry.load_config(home.path()).expect("config.yaml loads");
  assert_eq!(from_star.backends, from_yaml.backends);
}

#[test]
fn a_broken_file_is_an_error_with_its_place_and_no_yaml() {
  let home = tempfile::tempdir().unwrap();
  let star = home.path().join("config.star");
  for (text, place) in [("{\n  \"timezone\": ,\n}\n", "config.star:2"), ("{\"nope\": 1}\n", "nope")]
  {
    fs::write(&star, text).unwrap();
    let output = render(&star);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains(place), "{error}");
  }
}
