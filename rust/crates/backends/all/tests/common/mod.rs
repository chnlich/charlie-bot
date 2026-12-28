//! The server configuration that the golden suites run their drivers under: a synthetic home and worktree tree, with no
//! backend options and the server's defaults.

use std::path::PathBuf;

use charliebot_core::accounts::AccountsConfig;
use charliebot_core::config::{
  BackendsConfig, CallsConfig, CharlieBotConfig, PathsConfig, RemoteRunConfig, Sections,
  ServerConfig, TelegramConfig, UiConfig,
};

/// The main-module configuration, served on `port`.
pub fn main_module(port: u16) -> CharlieBotConfig {
  CharlieBotConfig {
    charliebot_home: PathBuf::from("/synthetic/home"),
    headless_chrome_bin: String::new(),
    timezone: "UTC".to_string(),
    server: ServerConfig {
      host: "127.0.0.1".to_string(),
      port,
      subprocess_buffer_limit_mb: 1024,
      session_memory_max_mb: 0,
      session_swap_max_mb: 0,
      public_url: None,
      session_tasks_max: 4096,
      min_free_disk_gib: 10,
      enable_session_cpu_weight: true,
      enable_session_io_weight: true,
      enable_local_work_guard: false,
      backend_check_exempt_files: Vec::new(),
      enable_foreground_guard_alert: false,
      enable_offline_shell: false,
    },
    paths: PathsConfig {
      workspace_dirs: Vec::new(),
      worktree_dir: "/synthetic/worktrees".to_string(),
      scratch_dir: "/synthetic/scripts".to_string(),
    },
    backends: BackendsConfig {
      entries: Default::default(),
      routing: None,
      options: Vec::new(),
      pools: Vec::new(),
      calls: CallsConfig::default(),
    },
    ui: UiConfig { home_services: Vec::new(), user_name: None, known_terms: Vec::new() },
    telegram: TelegramConfig { chat_id: None },
    remote_run: RemoteRunConfig::default(),
    github: Default::default(),
    linear: Default::default(),
    accounts: AccountsConfig::default(),
    sections: Sections::default(),
  }
}
