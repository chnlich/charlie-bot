//! The guard records a selection reads once, before any class selects: the ids the sessions still resume, and the records
//! that name a path. A record that cannot be read fails the whole selection, so no class selects from a partial list.

use std::collections::HashSet;
use std::path::Path;

use anyhow::Result;
use charliebot_core::config::sessions_dir_in;
use serde_json::Value;

use super::{references, resume_guard};

/// The records the guards of one selection read.
pub(super) struct GuardRecords {
  /// The ids the sessions resume. A transcript that names one is kept.
  pub(super) resume_ids: HashSet<String>,
  /// The records that name paths: each pending trigger, the host config and each cron file.
  pub(super) references: Vec<Value>,
}

impl GuardRecords {
  /// Reads the records of the profile home `home`.
  pub(super) fn load(home: &Path) -> Result<Self> {
    let sessions = sessions_dir_in(home);
    Ok(Self { resume_ids: resume_guard::load(&sessions)?, references: references::load(home, &sessions)? })
  }
}
