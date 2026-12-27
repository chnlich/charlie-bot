//! Reads a Codex home's state database into the page cache while `codex exec` starts.
//!
//! Every start of codex-cli 0.177.1 runs `PRAGMA quick_check` on `state_<n>.sqlite` before its first event, which takes
//! thousands of small random reads when the file is not in memory. One sequential read is far faster. The files are
//! only read, and nothing here can fail or delay a launch.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};

const CHUNK_BYTES: usize = 1024 * 1024;

/// Starts reading ahead for the Codex home `home` on its own thread. A launch drops the handle, so the read goes on
/// detached; the handle returns the bytes read. `None` when the host refuses the thread.
pub(super) fn start(home: &Path) -> Option<JoinHandle<u64>> {
  let home = home.to_path_buf();
  thread::Builder::new()
    .name("codex-read-ahead".to_string())
    .spawn(move || read_state_databases(&home))
    .ok()
}

/// The bytes read from the state databases of `home`. A missing or unreadable home or file is skipped.
fn read_state_databases(home: &Path) -> u64 {
  let mut chunk = vec![0; CHUNK_BYTES];
  let mut total = 0;
  for path in state_databases(home) {
    let Ok(mut file) = File::open(path) else { continue };
    loop {
      match file.read(&mut chunk) {
        Ok(0) | Err(_) => break,
        Ok(read) => total += read as u64,
      }
    }
  }
  total
}

/// The `state_*.sqlite` files of `home`. The number in the name is Codex's schema version, so it is not fixed here.
fn state_databases(home: &Path) -> Vec<PathBuf> {
  let Ok(entries) = fs::read_dir(home) else { return Vec::new() };
  entries
    .flatten()
    .filter(|entry| {
      entry
        .file_name()
        .to_str()
        .is_some_and(|name| name.starts_with("state_") && name.ends_with(".sqlite"))
    })
    .map(|entry| entry.path())
    // A FIFO of that name would block the thread in its open.
    .filter(|path| path.is_file())
    .collect()
}

#[cfg(test)]
mod tests {
  use charliebot_agents::transport::cgroup::SessionCgroupConfig;
  use charliebot_core::home::CODEX_HOME_ENV;
  use charliebot_services::backend::{Env, LaunchArgs};

  use super::*;
  use crate::drivers::codex::{CodexBackend, CodexOptions};
  use crate::shared::cli_driver::CliDriver;

  #[test]
  fn the_read_covers_the_login_home_and_a_home_without_a_database_still_launches() {
    let root = tempfile::tempdir().unwrap();
    let login_home = root.path().join("login");
    fs::create_dir(&login_home).unwrap();
    fs::write(login_home.join("state_5.sqlite"), vec![7u8; 3 * CHUNK_BYTES]).unwrap();
    fs::write(login_home.join("logs_2.sqlite"), "not the state database").unwrap();
    let base = Env::from([("HOME".to_string(), root.path().to_string_lossy().into_owned())]);
    let read_by_a_launch = |home: PathBuf| {
      let backend = CodexBackend::from_launch(
        PathBuf::from("/synthetic/codex"),
        Path::new("/synthetic/bin"),
        "gpt-5.5",
        &CodexOptions::default(),
        Some(home),
        LaunchArgs::default(),
        SessionCgroupConfig::disabled(),
      )
      .unwrap()
      .into_driver();
      let env = CliDriver::child_env(&backend, base.clone()).unwrap();
      start(Path::new(&env[CODEX_HOME_ENV])).unwrap().join().unwrap()
    };

    assert_eq!(read_by_a_launch(login_home), 3 * CHUNK_BYTES as u64);
    assert_eq!(read_by_a_launch(root.path().join("absent")), 0);
  }
}
