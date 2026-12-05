//! The reference guard: a unit that a pending trigger, a cron file or the host config names is kept. The guard matches the
//! paths a record writes literally, as `references::names` does (`~/…`, the absolute path or the real path). A record
//! that cannot be read fails the whole run.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use charliebot_core::config::{CONFIG_D_DIR_NAME, CONFIG_FILENAME, CRON_D_DIR_NAME};
use charliebot_triggers::pending_scan::pending_in_sessions;
use serde_json::Value;

use super::types::Candidate;

/// A record that names paths, with the file it was read from: the file is what a keep report names.
pub(super) struct NamingRecord {
  pub(super) source: PathBuf,
  pub(super) value: Value,
}

/// The records the guard matches: each pending trigger, the host config file if present, and every YAML file directly
/// under `config.d/cron.d/`. A missing host config or cron directory names nothing.
pub(super) fn load(home: &Path, sessions: &Path) -> Result<Vec<NamingRecord>> {
  let mut records = Vec::new();
  for (source, trigger) in pending_in_sessions(sessions)? {
    let value = serde_json::to_value(&trigger).context("encoding a pending trigger")?;
    records.push(NamingRecord { source, value });
  }
  let host_config = home.join(CONFIG_FILENAME);
  if let Some(value) = read_optional_yaml(&host_config)? {
    records.push(NamingRecord { source: host_config, value });
  }
  for file in cron_files(&home.join(CONFIG_D_DIR_NAME).join(CRON_D_DIR_NAME))? {
    let value = read_yaml(&file)?;
    records.push(NamingRecord { source: file, value });
  }
  Ok(records)
}

/// The file of the first record that names a member of `unit`, or `None` when no record names one. A member is named
/// when a record writes its path, as `~/…`, absolutely or by its real path.
pub(super) fn naming(records: &[NamingRecord], unit: &[Candidate]) -> Option<PathBuf> {
  unit.iter().find_map(|candidate| {
    let forms = crate::references::path_forms(&candidate.path);
    records
      .iter()
      .find(|record| crate::references::value_names(&record.value, &forms))
      .map(|record| record.source.clone())
  })
}

/// The YAML file at `path` as a JSON value. A file that cannot be read or parsed is an error.
fn read_yaml(path: &Path) -> Result<Value> {
  let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
  yaml_value(path, &text)
}

/// The host config as a JSON value, or `None` when the config file is absent.
fn read_optional_yaml(path: &Path) -> Result<Option<Value>> {
  let text = match fs::read_to_string(path) {
    Ok(text) => text,
    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
  };
  yaml_value(path, &text).map(Some)
}

fn yaml_value(path: &Path, text: &str) -> Result<Value> {
  let yaml: serde_yaml::Value = serde_yaml::from_str(text).with_context(|| format!("parsing {}", path.display()))?;
  serde_json::to_value(yaml).with_context(|| format!("reading {} as a document", path.display()))
}

/// The direct `.yaml` files under the cron task directory, sorted by path. A missing directory has none; any other
/// directory or entry read failure fails the run.
fn cron_files(dir: &Path) -> Result<Vec<PathBuf>> {
  let mut files = Vec::new();
  let entries = match fs::read_dir(dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => return Err(error).with_context(|| format!("reading cron directory {}", dir.display())),
  };
  for entry in entries {
    let entry = entry.with_context(|| format!("reading cron directory {}", dir.display()))?;
    if !entry.file_name().to_string_lossy().ends_with(".yaml") {
      continue;
    }
    let path = entry.path();
    let metadata = fs::metadata(&path).with_context(|| format!("inspecting cron file {}", path.display()))?;
    if metadata.is_file() {
      files.push(path);
    }
  }
  files.sort();
  Ok(files)
}
