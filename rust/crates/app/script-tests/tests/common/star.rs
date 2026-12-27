//! The `config.star` form of a fixture's `config.yaml`, for the suites that run a script on a Starlark home.

/// `yaml` as a Starlark literal: JSON with Starlark's `True`, `False` and `None`.
pub fn star_config(yaml: &str) -> String {
  let value: serde_json::Value = serde_yaml::from_str(yaml).expect("the fixture config is YAML");
  let mut text = serde_json::to_string_pretty(&value).expect("the fixture config is JSON");
  for (json, star) in [(": true", ": True"), (": false", ": False"), (": null", ": None")] {
    text = text.replace(json, star);
  }
  text + "\n"
}
