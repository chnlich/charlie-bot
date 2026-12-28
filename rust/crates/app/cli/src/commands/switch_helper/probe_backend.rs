//! The backend every check session of the switch names: `backends.calls.probe` of the home's configuration. A probe
//! turn that named no backend would fall back to the server's `new_session` backend, whose pool can sit exhausted while
//! the probe's own backend would answer, so the switch refuses before it stops anything.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;
use std::process::exit;

use anyhow::Result;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::config::source::config_path;
use charliebot_core::config::{self, BACKENDS_CALLS_KEY, CallClass};
use serde_json::Value;

use super::common::{exact, failed, read_config};

/// `probe-backend HOME`: prints the probe backend's id. A key that is unset, or an id that no `backends` entry holds
/// outside `calls`, prints the refusal and exits 1.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let [home] = exact::<1>(args)?;
  let file = config_path(Path::new(&home));
  let config = read_config(Path::new(&home)).map_err(failed)?;
  match probe_backend(&config, &file.display().to_string()) {
    Ok(id) => {
      println!("{id}");
      Ok(())
    }
    Err(refusal) => {
      println!("{refusal}");
      exit(1);
    }
  }
}

/// The probe backend's id, or the refusal text: the key is unset, or the id is not a `backends` id outside `calls`.
fn probe_backend(config: &Value, config_path: &str) -> std::result::Result<String, String> {
  let backends = config.get("backends");
  let probe = backends
    .and_then(|backends| backends.get(BACKENDS_CALLS_KEY))
    .and_then(|calls| calls.get(CallClass::Probe.key()))
    .and_then(Value::as_str)
    .filter(|id| !id.is_empty());
  let Some(probe) = probe else {
    return Err(format!(
      "backends.calls.probe is unset in {config_path}; the switch check sessions need it"
    ));
  };
  let expanded = config::expanded_ids_of_document(config);
  let mut ids = BTreeSet::new();
  if let Some(Value::Object(entries)) = backends {
    for (key, value) in entries {
      if key != BACKENDS_CALLS_KEY {
        collect_ids(value, &mut ids);
      }
    }
  }
  ids.extend(expanded.iter().map(|(id, _)| id.as_str()));
  if !ids.contains(probe) {
    return Err(format!(
      "backends.calls.probe names {probe}, which is no backends.options or backends.pools id in {config_path}"
    ));
  }
  Ok(probe.to_string())
}

/// Every non-empty `id` value under `value`, at any depth.
fn collect_ids<'a>(value: &'a Value, ids: &mut BTreeSet<&'a str>) {
  match value {
    Value::Object(entries) => {
      for (key, child) in entries {
        match (key.as_str(), child.as_str()) {
          ("id", Some(id)) if !id.is_empty() => {
            ids.insert(id);
          }
          _ => collect_ids(child, ids),
        }
      }
    }
    Value::Array(items) => {
      for item in items {
        collect_ids(item, ids);
      }
    }
    _ => {}
  }
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn the_probe_names_a_backend_id_from_options_or_pools_and_refuses_the_rest() {
    let config = json!({"backends": {
      "options": [{"id": "claude-code-probe", "type": "cc-claude"}],
      "pools": [{"id": "pool-a", "members": [{"id": "claude-code-probe"}]}],
      "calls": {"probe": "claude-code-probe"},
    }});
    assert_eq!(probe_backend(&config, "home/config.yaml"), Ok("claude-code-probe".to_string()));
    // An id that only the loader makes: the switch reads the raw file, which holds the entry alone.
    let entry = json!({"backends": {"options": [{"id": "opus", "type": "cc-claude"}], "calls": {"probe": "opus-a"}},
      "accounts": {"claude": [{"label": "a"}]}});
    assert_eq!(probe_backend(&entry, "home/config.yaml"), Ok("opus-a".to_string()));

    let unknown =
      json!({"backends": {"options": [{"id": "other"}], "calls": {"probe": "missing"}}});
    assert_eq!(
      probe_backend(&unknown, "home/config.yaml"),
      Err(
        "backends.calls.probe names missing, which is no backends.options or backends.pools id in home/config.yaml"
          .to_string()
      )
    );

    let unset = json!({"backends": {"options": [{"id": "other"}]}});
    assert_eq!(
      probe_backend(&unset, "home/config.yaml"),
      Err(
        "backends.calls.probe is unset in home/config.yaml; the switch check sessions need it"
          .to_string()
      )
    );
  }
}
