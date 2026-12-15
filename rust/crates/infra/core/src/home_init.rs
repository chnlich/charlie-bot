//! The profile home's directories and seeded files. The server's startup and
//! `charliebot setup` both run this one provisioning path.

use std::fs;
use std::io;
use std::path::Path;

use crate::config::CharlieBotConfig;
use crate::credentials::write_credentials;
use crate::repo_root::{CONFIG_EXAMPLE_FILE_NAME, CONFIGS_DIR_NAME, CREDENTIALS_EXAMPLE_FILE_NAME};
use crate::str_methods::universal_newlines;

/// The default `config.yaml` for a checkout without the template.
const DEFAULT_CONFIG_YAML: &str =
  "paths:\n  workspace_dirs:\n  - ~/workspace\n  worktree_dir: ~/worktrees\n";

/// The status a seed reports for an item that already exists.
pub const SEED_EXISTS: &str = "exists";
/// The status a dry-run seed reports for an item it would create.
pub const SEED_WOULD_CREATE: &str = "would-create";
/// The status a seed reports for an item this run created.
pub const SEED_CREATED: &str = "created";
/// The status a seed reports for an item it leaves unwritten because the host config lacks a backend it names.
pub const SEED_SKIPPED: &str = "skipped";

/// The provisioned home: `sessions/` and `config.d/` created, and `config.yaml` and `credentials.yaml` (mode 0600)
/// seeded from the checkout's `configs/` templates when missing.
pub fn init_charliebot_home(cfg: &CharlieBotConfig, repo_root: &Path) -> io::Result<()> {
  for directory in [cfg.charliebot_home.clone(), cfg.sessions_dir(), cfg.config_d_dir()] {
    fs::create_dir_all(&directory)?;
  }
  let config_file = cfg.config_file();
  if !config_file.exists() {
    let template = repo_root.join(CONFIGS_DIR_NAME).join(CONFIG_EXAMPLE_FILE_NAME);
    let text = if template.exists() {
      universal_newlines(&fs::read_to_string(&template)?)
    } else {
      DEFAULT_CONFIG_YAML.to_string()
    };
    fs::write(&config_file, text)?;
  }
  let credentials_file = cfg.credentials_file();
  if !credentials_file.exists() {
    let example = fs::read(repo_root.join(CONFIGS_DIR_NAME).join(CREDENTIALS_EXAMPLE_FILE_NAME))?;
    write_credentials(&cfg.charliebot_home, &example).map_err(io::Error::other)?;
  }
  Ok(())
}
