//! A home whose configuration is `config.star`: hot reload follows it, and home provisioning leaves it alone.

use std::fs;
use std::path::Path;

use charliebot_core::config::{CharlieBotConfig, ConfigSchema, load_config};
use charliebot_core::home_init::init_charliebot_home;
use charliebot_core::hot_reload::HotReload;

fn load(home: &Path) -> Result<CharlieBotConfig, charliebot_core::config::ConfigError> {
  let schema =
    ConfigSchema { sections: Vec::new(), legacy_keys: Vec::new(), backend_types: vec![] };
  load_config(home, &schema)
}

fn config_cache(home: &Path) -> HotReload<CharlieBotConfig> {
  let owned = home.to_path_buf();
  HotReload::for_config(home.to_path_buf(), "reload_failed", Box::new(move || load(&owned)))
}

#[test]
fn hot_reload_follows_config_star_and_keeps_the_old_value_on_a_broken_edit() {
  let home = tempfile::tempdir().unwrap();
  let yaml = home.path().join("config.yaml");
  let star = home.path().join("config.star");
  fs::write(&yaml, "server:\n  port: 1001\n").unwrap();
  let cache = config_cache(home.path());
  assert_eq!(cache.get().unwrap().server.port, 1001);

  fs::write(&star, "{\"server\": {\"port\": 1002}}\n").unwrap();
  load(home.path()).unwrap();
  assert_eq!(cache.get().unwrap().server.port, 1002, "config.star appearing is followed");
  fs::write(&star, "{\"server\": {\"port\": 10030}}\n").unwrap();
  assert_eq!(cache.get().unwrap().server.port, 10030);
  fs::write(&star, "{\"server\": {\"port\": \"1\"}}\n").unwrap();
  assert_eq!(cache.get().unwrap().server.port, 10030, "a broken edit keeps the old value");
  // A size no earlier write had: two writes within one mtime tick differ by size alone.
  fs::write(&star, "{\"server\": {\"port\": 1004}}\n\n\n\n").unwrap();
  assert_eq!(cache.get().unwrap().server.port, 1004);
  fs::remove_file(&star).unwrap();
  assert_eq!(cache.get().unwrap().server.port, 1001, "config.star disappearing is followed");
}

#[test]
fn a_home_with_only_config_star_gains_no_config_yaml() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let repo = root.path().join("repo");
  fs::create_dir_all(&home).unwrap();
  fs::create_dir_all(repo.join("configs")).unwrap();
  fs::write(repo.join("configs/config.example.yaml"), "server:\n  port: 1\n").unwrap();
  fs::write(repo.join("configs/credentials.example.yaml"), "{}\n").unwrap();
  fs::write(home.join("config.star"), "{}\n").unwrap();
  init_charliebot_home(&load(&home).unwrap(), &repo).unwrap();
  assert!(!home.join("config.yaml").exists());
  assert!(home.join("credentials.yaml").exists());
}
