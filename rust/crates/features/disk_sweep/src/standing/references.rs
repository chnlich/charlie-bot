//! The reference guard: a unit that a pending trigger, the host config, a cron file, a systemd unit or a crontab names
//! is kept. The guard matches the paths a record writes literally, in the forms `references::path_forms` gives (`~/…`,
//! the absolute path or the real path). A record that cannot be read fails the whole run, and so does one that is gone
//! after the load found it present.

use std::borrow::Cow;
use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use charliebot_core::config::source::{config_path, is_star, read_config_document};
use charliebot_core::config::{CONFIG_D_DIR_NAME, CRON_D_DIR_NAME};
use charliebot_core::paths;
use charliebot_triggers::pending_scan::pending_in_sessions;
use serde_json::Value;

use super::observed;
use super::types::{Candidate, HostServices, Inputs};
use crate::mention_index::MentionIndex;

/// The command that prints the user's crontab. With no crontab it exits 1 and says `no crontab for <user>` on stderr.
pub(super) const USER_CRONTAB_COMMAND: &str = "crontab -l";

/// The directory of the user's systemd units, under the user's home.
const USER_UNIT_DIR: &str = ".config/systemd/user";
/// The directory of the system's systemd units, under `/etc`.
const SYSTEM_UNIT_DIR: &str = "systemd/system";
/// The suffixes of the unit files systemd loads from a unit directory.
const UNIT_SUFFIXES: [&str; 11] = [
  ".service",
  ".socket",
  ".timer",
  ".path",
  ".target",
  ".mount",
  ".automount",
  ".slice",
  ".scope",
  ".swap",
  ".device",
];

/// A record that names paths, with the file it was read from: the file is what a keep report names.
struct NamingRecord {
  source: PathBuf,
  value: Value,
}

/// The records the guard matches, indexed for lookup by path.
pub(super) struct ReferenceIndex {
  /// The file of each record, in record order.
  sources: Vec<PathBuf>,
  mentions: MentionIndex,
}

impl ReferenceIndex {
  fn new(records: Vec<NamingRecord>) -> Self {
    let (sources, values): (Vec<_>, Vec<_>) =
      records.into_iter().map(|record| (record.source, record.value)).unzip();
    Self { sources, mentions: MentionIndex::new(values) }
  }
}

/// The records the guard matches: each pending trigger, the host config file if present, every YAML file directly
/// under `config.d/cron.d/`, the systemd units of the user and the system, and the crontabs. A file or directory that
/// the load finds absent names nothing; one it finds present and then cannot read fails the run.
pub(super) fn load(inputs: &Inputs, sessions: &Path) -> Result<ReferenceIndex> {
  let home = &inputs.home;
  let mut records = Vec::new();
  for (source, trigger) in pending_in_sessions(sessions)? {
    let value = serde_json::to_value(&trigger).context("encoding a pending trigger")?;
    records.push(NamingRecord { source, value });
  }
  let host_config = config_path(home);
  if let Some(value) = read_host_config(&host_config)? {
    records.push(NamingRecord { source: host_config, value });
  }
  for file in cron_files(&home.join(CONFIG_D_DIR_NAME).join(CRON_D_DIR_NAME))? {
    let value = read_yaml(&file)?;
    records.push(NamingRecord { source: file, value });
  }
  records.extend(unit_records(&inputs.services)?);
  records.extend(crontab_records(&inputs.services)?);
  Ok(ReferenceIndex::new(records))
}

/// The file of the first record that names a member of `unit`, or `None` when no record names one. A member is named
/// when a record writes its path, as `~/…`, absolutely or by its real path.
pub(super) fn naming(records: &ReferenceIndex, unit: &[Candidate]) -> Option<PathBuf> {
  unit.iter().find_map(|candidate| {
    let forms = crate::references::path_forms(&candidate.path);
    records.mentions.first_naming(&forms).map(|record| records.sources[record].clone())
  })
}

/// The records of the systemd units: each unit file, drop-in and `*.wants` link under the user's unit directory and the
/// system's. `%h` names the user's home, so it is written out before a record is matched.
fn unit_records(services: &HostServices) -> Result<Vec<NamingRecord>> {
  let home = paths::display(&services.user_home);
  let mut records = Vec::new();
  for dir in [services.user_home.join(USER_UNIT_DIR), services.etc_dir.join(SYSTEM_UNIT_DIR)] {
    for source in unit_dir_files(&dir)? {
      let value = Value::String(read_text(&source)?.replace("%h", &home));
      records.push(NamingRecord { source, value });
    }
  }
  Ok(records)
}

/// The files of one unit directory the guard reads, sorted by path: each unit file directly in it, each `.conf`
/// drop-in under a `<name>.d` directory one level down, and each unit a `<name>.wants` directory links. A link is read
/// as the unit it points to; the other entries of a `.wants` directory are not units.
fn unit_dir_files(dir: &Path) -> Result<Vec<PathBuf>> {
  let mut files =
    regular_files(dir, |name| UNIT_SUFFIXES.iter().any(|suffix| name.ends_with(suffix)))?;
  for sub in subdirectories(dir)? {
    let name = name_of(&sub);
    if name.ends_with(".wants") {
      files.extend(unit_links(&sub)?);
    } else if name.ends_with(".d") {
      files.extend(regular_files(&sub, |file| file.ends_with(".conf"))?);
    }
  }
  files.sort();
  Ok(files)
}

/// The records of the crontabs: the user's crontab as `USER_CRONTAB_COMMAND` prints it, `/etc/crontab`, and each file
/// under `/etc/cron.d/`. `~/`, `$HOME` and `${HOME}` name the user's home, so they are written out before a record is
/// matched.
fn crontab_records(services: &HostServices) -> Result<Vec<NamingRecord>> {
  let home = paths::display(&services.user_home);
  let mut records = Vec::new();
  if let Some(text) = user_crontab(&services.crontab_command)? {
    let source = PathBuf::from(&services.crontab_command);
    records.push(NamingRecord { source, value: Value::String(expand_home_refs(&text, &home)) });
  }
  let system_crontab = services.etc_dir.join("crontab");
  if let Some(text) = read_optional_text(&system_crontab)? {
    records.push(NamingRecord {
      source: system_crontab,
      value: Value::String(expand_home_refs(&text, &home)),
    });
  }
  for source in regular_files(&services.etc_dir.join(CRON_D_DIR_NAME), |_| true)? {
    let value = Value::String(expand_home_refs(&read_text(&source)?, &home));
    records.push(NamingRecord { source, value });
  }
  Ok(records)
}

/// The text of a crontab or a script with its home references written out: `${HOME}`, `$HOME` and every `~/`.
pub(super) fn expand_home_refs(text: &str, home: &str) -> String {
  text.replace("${HOME}", home).replace("$HOME", home).replace("~/", &format!("{home}/"))
}

/// The user's crontab text, or `None` when the command reports that the user has no crontab. The command runs with
/// `LC_ALL=C`, so that report is in English. Any other failure is an error.
fn user_crontab(command: &str) -> Result<Option<String>> {
  let output = Command::new("sh")
    .arg("-c")
    .arg(command)
    .env("LC_ALL", "C")
    .output()
    .with_context(|| format!("running the crontab command {command:?}"))?;
  if output.status.success() {
    let text = String::from_utf8(output.stdout)
      .with_context(|| format!("reading the output of the crontab command {command:?} as text"))?;
    return Ok(Some(text));
  }
  let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
  if output.status.code() == Some(1) && stderr.contains("no crontab for") {
    return Ok(None);
  }
  bail!("the crontab command {command:?} exited with {}: {stderr}", output.status);
}

/// The YAML file at `path` as a JSON value. A file that cannot be read or parsed is an error.
fn read_yaml(path: &Path) -> Result<Value> {
  let text = read_text(path)?;
  yaml_value(path, &text)
}

/// The host config's evaluated value, or `None` when the config file is absent: a path that `config.star` builds from
/// parts is named as it evaluates. A config that cannot be read or evaluated is an error.
fn read_host_config(path: &Path) -> Result<Option<Value>> {
  if is_star(path) {
    let document = read_config_document(path)?;
    return Ok(if document.is_null() { None } else { Some(serde_json::to_value(document)?) });
  }
  let Some(text) = read_optional_text(path)? else {
    return Ok(None);
  };
  yaml_value(path, &text).map(Some)
}

/// The text of the file at `path`. A file that cannot be read, or is not UTF-8, is an error.
fn read_text(path: &Path) -> Result<String> {
  fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

/// The text of the file at `path`, or `None` when the file is absent when the load looks at it.
fn read_optional_text(path: &Path) -> Result<Option<String>> {
  observed::read_if_present(path, |path: &Path| fs::read_to_string(path))
}

fn yaml_value(path: &Path, text: &str) -> Result<Value> {
  let yaml: serde_yaml::Value =
    serde_yaml::from_str(text).with_context(|| format!("parsing {}", path.display()))?;
  serde_json::to_value(yaml).with_context(|| format!("reading {} as a document", path.display()))
}

/// The `.yaml` files directly under the cron task directory, sorted by path.
fn cron_files(dir: &Path) -> Result<Vec<PathBuf>> {
  regular_files(dir, |name| name.ends_with(".yaml"))
}

/// The paths directly under `dir`, sorted. A directory that is absent when the load looks at it has none; one that is
/// present and then cannot be listed is an error.
fn entries(dir: &Path) -> Result<Vec<PathBuf>> {
  if !observed::present(dir)? {
    return Ok(Vec::new());
  }
  #[cfg(test)]
  super::age::vanish_if_armed(dir);
  let listing =
    fs::read_dir(dir).with_context(|| format!("reading directory {}", dir.display()))?;
  let mut paths = Vec::new();
  for entry in listing {
    let entry = entry.with_context(|| format!("reading directory {}", dir.display()))?;
    paths.push(entry.path());
  }
  paths.sort();
  Ok(paths)
}

/// The unit files one `*.wants` directory links, sorted by path. A dangling link names no unit: the unit it would
/// enable is not installed, so there is no unit text whose paths the guard can keep. The link itself is a listed entry:
/// its disappearance fails the run, and so does a target that exists but cannot be inspected or read.
fn unit_links(dir: &Path) -> Result<Vec<PathBuf>> {
  let mut files = Vec::new();
  for path in entries(dir)? {
    let own = match fs::symlink_metadata(&path) {
      Ok(metadata) => metadata,
      Err(error) if error.kind() == ErrorKind::NotFound => {
        bail!("{} vanished after the sweep listed it", path.display())
      }
      Err(error) => return Err(error).with_context(|| format!("inspecting {}", path.display())),
    };
    let metadata = match fs::metadata(&path) {
      Ok(metadata) => metadata,
      Err(error) if error.kind() == ErrorKind::NotFound && own.file_type().is_symlink() => continue,
      Err(error) if error.kind() == ErrorKind::NotFound => {
        bail!("{} vanished while the sweep read its guard records", path.display())
      }
      Err(error) => return Err(error).with_context(|| format!("inspecting {}", path.display())),
    };
    if metadata.is_file() {
      files.push(path);
    }
  }
  files.sort();
  Ok(files)
}

/// The regular files directly under `dir` whose names `keep` accepts, sorted by path. A symbolic link is judged by its
/// target, and a link whose target cannot be inspected is an error.
fn regular_files(dir: &Path, keep: impl Fn(&str) -> bool) -> Result<Vec<PathBuf>> {
  let mut files = Vec::new();
  for path in entries(dir)? {
    if keep(&name_of(&path)) && metadata_of(&path)?.is_file() {
      files.push(path);
    }
  }
  Ok(files)
}

/// The directories directly under `dir`, sorted by path. A symbolic link is judged by its target.
fn subdirectories(dir: &Path) -> Result<Vec<PathBuf>> {
  let mut dirs = Vec::new();
  for path in entries(dir)? {
    if metadata_of(&path)?.is_dir() {
      dirs.push(path);
    }
  }
  Ok(dirs)
}

fn metadata_of(path: &Path) -> Result<Metadata> {
  fs::metadata(path).with_context(|| format!("inspecting {}", path.display()))
}

fn name_of(path: &Path) -> Cow<'_, str> {
  path.file_name().unwrap_or_default().to_string_lossy()
}
