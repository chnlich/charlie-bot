//! The shapes of `metadata.json` and `manifest.json`. `generate` writes both, and `check` reads the manifest back.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::DataVersion;
use crate::Language;
use crate::Shape;

pub const MANIFEST_NAME: &str = "manifest.json";

/// One file that a version 19 manifest declares: its path relative to the home root, and its size in bytes.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DeclaredFile {
  pub path: String,
  pub bytes: u64,
}

/// One session's `metadata.json`, with the fields in the order the server's session list reads them.
#[derive(Serialize)]
pub struct SessionMetadata {
  pub id: String,
  pub name: String,
  pub status: &'static str,
  pub profile: &'static str,
  pub backend: &'static str,
  pub created_at: String,
  pub updated_at: String,
  pub schema_version: u32,
  pub has_unread: bool,
  pub starred: bool,
  /// The task spec of a view session; the other shapes write none.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub task: Option<Value>,
  /// The `web_status` goal of a search match session and of the newest rows of a default home, which a row carries; the
  /// other sessions write none.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub web_status: Option<Value>,
}

/// The home's `manifest.json`: the data version, seed, count, shape and language that produced it, each session's log size
/// and newest message in the order `generate` wrote the sessions, and the scheduled tasks of `.cron.d`. A home of version
/// 9 or older has no `data_version` key. A default home's manifest has no `shape` or `language` key. The views write no
/// tasks, so they have no `cron_tasks` key. A version 19 home also declares its files beside the sessions and its total
/// byte count (`declared_files`); an earlier home has neither key.
#[derive(Serialize, Deserialize)]
pub struct Manifest {
  /// The data version that wrote the home. A home of version 9 or older has none.
  #[serde(default)]
  pub data_version: Option<String>,
  pub seed: u64,
  /// The planned sessions, the version 18 fixture session and the version 20 card target. The task-tree shape's imported chat is a session
  /// directory that the count leaves out.
  pub session_count: usize,
  /// The home's event bytes: the sum of each session's `event_log_bytes` in `sessions`, plus the size of each archive
  /// file under each session directory's `data/archives`, the `chat_events.*.jsonl` files that hold a session's first
  /// events. The check fails when the total differs from that sum (see `event_bytes`). The imported chat is in neither.
  pub event_log_bytes: u64,
  pub sessions: Vec<ManifestSession>,
  #[serde(default, skip_serializing_if = "Shape::is_default")]
  pub shape: Shape,
  #[serde(default, skip_serializing_if = "Language::is_mixed")]
  pub language: Language,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub cron_tasks: Vec<ManifestCronTask>,
  /// The files beside the sessions that a version 19 home declares, each with its path under the home root.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub declared_files: Vec<DeclaredFile>,
  /// The total byte count of `declared_files`: the sum of their sizes. An earlier home writes none.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub total_bytes: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub struct ManifestSession {
  pub id: String,
  /// The bytes of the session's live `data/chat_events.jsonl` as `generate` wrote it, replies and artifact cards
  /// included. The session's archive files are not in this row: the manifest's top-level `event_log_bytes` adds them.
  pub event_log_bytes: u64,
  /// The checkpoint that the session's newest chat message holds. A worker's transcript is built from its run files,
  /// and a worker without a run serves no message, so a worker's entry holds `None` and the check does not read it.
  pub last_message: Option<String>,
}

/// One scheduled task of `.cron.d`, and the manager session that its file binds.
#[derive(Serialize, Deserialize)]
pub struct ManifestCronTask {
  pub name: String,
  pub session_id: String,
}

impl Manifest {
  /// Reads the manifest that `generate` wrote into `home`.
  pub fn read(home: &Path) -> Result<Self> {
    let path = home.join(MANIFEST_NAME);
    let bytes = fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("{} is not a manifest", path.display()))
  }

  /// The sessions that `generate` planned: `session_count` less the sessions beyond the plan, which are the fixture
  /// session of versions 18 to 21 and the card target of versions 20 and 21. A home of version 9 or older names no version and holds no fixture.
  pub fn planned_count(&self) -> Result<usize> {
    let fixture = match self.data_version.as_deref() {
      Some(version) => {
        let version_number = version
          .parse::<u32>()
          .with_context(|| format!("manifest data version {version:?} is not numeric"))?;
        // Versions before 14 are not selectable and hold no fixture.
        if version_number < 14 {
          0
        } else {
          let data_version = DataVersion::from_str(version, false)
            .map_err(|_| anyhow!("manifest data version {version:?} is unknown"))?;
          usize::from(data_version.seeds_bubble_and_pending())
            + usize::from(data_version.seeds_card_target())
        }
      }
      None => 0,
    };
    self.session_count.checked_sub(fixture).with_context(|| {
      format!(
        "the manifest counts {} sessions, fewer than its version's fixture",
        self.session_count
      )
    })
  }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use serde_json::json;

  use super::*;

  /// `Manifest::read` takes the manifest of every home version that the bench still reads: a version 9 or older home
  /// has no `data_version` key, and each later home names its version.
  #[test]
  #[ignore = "integration"]
  fn read_takes_the_manifest_of_every_data_version_the_homes_carry() {
    let dir = tempfile::tempdir().unwrap();
    let versions: [Option<&str>; 14] = [
      None,
      Some("7"),
      Some("8"),
      Some("9"),
      Some("10"),
      Some("11"),
      Some("12"),
      Some("13"),
      Some("14"),
      Some("15"),
      Some("16"),
      Some("17"),
      Some("18"),
      Some("22"),
    ];
    for version in versions {
      let key =
        version.map_or(String::new(), |version| format!("\"data_version\": \"{version}\", "));
      let fixture = usize::from(version == Some("18"));
      let manifest = format!(
        "{{{key}\"seed\": 1, \"session_count\": {fixture}, \"event_log_bytes\": 0, \"sessions\": []}}"
      );
      fs::write(dir.path().join(MANIFEST_NAME), manifest).unwrap();
      let read = Manifest::read(dir.path()).unwrap();
      assert_eq!(read.data_version.as_deref(), version);
      assert_eq!(read.planned_count().unwrap(), 0, "version {version:?}");
    }
  }

  /// Versions 10 to 13 hold no fixture, so `planned_count` returns a nonzero `session_count` unchanged. The subtraction
  /// applies only from version 18.
  #[test]
  #[ignore = "integration"]
  fn planned_count_keeps_a_nonzero_session_count_for_versions_10_to_13() {
    let dir = tempfile::tempdir().unwrap();
    for version in ["10", "11", "12", "13"] {
      let manifest = json!({
        "data_version": version, "seed": 1, "session_count": 1234, "event_log_bytes": 0, "sessions": []
      });
      fs::write(dir.path().join(MANIFEST_NAME), manifest.to_string()).unwrap();
      let read = Manifest::read(dir.path()).unwrap();
      assert_eq!(read.planned_count().unwrap(), 1234, "version {version}");
    }
  }
}
