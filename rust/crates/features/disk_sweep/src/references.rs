//! The external reference check: the records `disk_sweep.reference_command` prints, and the forms a record may write a
//! path in. `mention_index` matches the two.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use charliebot_core::config::DISK_SWEEP_REFERENCE_COMMAND_PATH;
use charliebot_core::paths;
use serde_json::Value;

/// Runs the reference command once and returns its records. Any failure is an error for the whole sweep.
pub(crate) fn load(command: &str) -> Result<Vec<Value>> {
  let output = Command::new("sh")
    .arg("-c")
    .arg(command)
    .output()
    .with_context(|| format!("running {DISK_SWEEP_REFERENCE_COMMAND_PATH} {command:?}"))?;
  if !output.status.success() {
    bail!(
      "{DISK_SWEEP_REFERENCE_COMMAND_PATH} {command:?} exited with {}: {}",
      output.status,
      String::from_utf8_lossy(&output.stderr).trim()
    );
  }
  let value: Value = serde_json::from_slice(&output.stdout).with_context(|| {
    format!("{DISK_SWEEP_REFERENCE_COMMAND_PATH} {command:?} did not print JSON")
  })?;
  match value {
    Value::Array(records) => Ok(records),
    _ => bail!("{DISK_SWEEP_REFERENCE_COMMAND_PATH} {command:?} must print a JSON array"),
  }
}

/// The forms a record may write `path` in: `~/…` when it lies under the home, then the absolute and the real path.
pub(crate) fn path_forms(path: &Path) -> Vec<String> {
  let absolute = path.to_string_lossy().into_owned();
  let real = paths::realpath(path).to_string_lossy().into_owned();
  let home = paths::expanduser("~");
  let mut forms = Vec::new();
  for form in [absolute.clone(), real.clone()] {
    if let Some(rest) = form
      .strip_prefix(home.trim_end_matches('/'))
      .filter(|rest| rest.is_empty() || rest.starts_with('/'))
    {
      forms.push(format!("~{rest}"));
    }
  }
  forms.push(absolute);
  forms.push(real);
  forms.sort();
  forms.dedup();
  forms
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use serde_json::json;

  use super::path_forms;
  use crate::mention_index::MentionIndex;

  #[test]
  fn test_home_relative_record_names_a_path_only_as_whole_components() {
    let home = std::env::var("HOME").expect("the test runs with HOME set");
    let candidate = PathBuf::from(home).join("scripts/zz-candidate");
    let forms = path_forms(&candidate);
    let whole = json!({"remote_workdir": "~/scripts/zz-candidate/repo-submit"});
    let sibling = json!({"remote_workdir": "~/scripts/zz-candidate2"});
    assert_eq!(MentionIndex::new([whole]).first_naming(&forms), Some(0));
    assert_eq!(MentionIndex::new([sibling]).first_naming(&forms), None);
  }
}
