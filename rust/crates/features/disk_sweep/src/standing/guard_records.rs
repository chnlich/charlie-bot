//! The guard records a selection reads once, before any class selects: the ids the sessions still resume, and the records
//! that name a path. A record that cannot be read fails the whole selection, so no class selects from a partial list.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use charliebot_core::config::sessions_dir_in;

use super::{references, resume_guard};

/// The records the guards of one selection read.
pub(super) struct GuardRecords {
  /// The ids the sessions resume, each with the record file that names it. A transcript that names one is kept.
  pub(super) resume_ids: HashMap<String, PathBuf>,
  /// The records that name paths: each pending trigger, the host config and each cron file, with its file.
  pub(super) references: Vec<references::NamingRecord>,
}

impl GuardRecords {
  /// Reads the records of the profile home `home`.
  pub(super) fn load(home: &Path) -> Result<Self> {
    let sessions = sessions_dir_in(home);
    Ok(Self { resume_ids: resume_guard::load(&sessions)?, references: references::load(home, &sessions)? })
  }
}
