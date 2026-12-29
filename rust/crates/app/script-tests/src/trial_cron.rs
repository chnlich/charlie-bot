//! What the stand-in servers of the serve trials answer for the scheduled task list.

use std::fs;
use std::path::Path;

use charliebot_core::config::{CONFIG_D_DIR_NAME, CRON_D_DIR_NAME};
use serde_json::json;

/// The trial home's cron tasks as the started server lists them: one disabled entry per task file.
pub fn cron_tasks(home: &Path) -> String {
  let mut tasks = Vec::new();
  for entry in fs::read_dir(home.join(CONFIG_D_DIR_NAME).join(CRON_D_DIR_NAME))
    .expect("the cron task directory")
  {
    let path = entry.expect("a cron task entry").path();
    let name = path.file_stem().expect("a task name").to_string_lossy().into_owned();
    tasks.push(json!({"name": name, "enabled": false}));
  }
  serde_json::to_string(&tasks).expect("the task list")
}
