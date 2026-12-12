//! The guard records a selection reads once, before any class selects: the ids the sessions still resume, and the records
//! that name a path. A record that cannot be read fails the whole selection, so no class selects from a partial list.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Result;
use charliebot_core::config::sessions_dir_in;

use super::references::NamingRecord;
use super::types::Inputs;
use super::{references, resume_guard};

/// The records the guards of one selection read.
pub(super) struct GuardRecords {
  /// The ids the sessions resume, each with the record file that names it. A transcript that names one is kept.
  pub(super) resume_ids: HashMap<String, PathBuf>,
  /// The records that name paths: each pending trigger, the host config, each cron file, each systemd unit and each
  /// crontab, with its file.
  pub(super) references: Vec<NamingRecord>,
}

impl GuardRecords {
  /// Reads the records of the profile home and of the host services `inputs` locates.
  pub(super) fn load(inputs: &Inputs) -> Result<Self> {
    let sessions = sessions_dir_in(&inputs.home);
    Ok(Self {
      resume_ids: resume_guard::load(&sessions)?,
      references: references::load(inputs, &sessions)?,
    })
  }
}
