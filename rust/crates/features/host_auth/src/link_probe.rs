//! The link probe of a login row: the login process that a row's 09:00 self-check runs to read the approval link.
//!
//! The probe holds its login's process slot from its claim until it drops, on every path. A Start on the row ends the
//! probe: the probe's process tree is killed, and the Start waits until the slot is released. A probe that a Start ended
//! records nothing, so the row keeps its last link result.

use std::collections::HashMap;
use std::io;
use std::io::ErrorKind;
use std::sync::{LazyLock, Mutex};

use tokio::sync::watch;
use tokio::sync::watch::Sender;

use crate::process_tree;

/// One probe in progress: its login process's pid once it started, whether a Start ended it, and the signal its slot
/// sends when it is released.
struct Probe {
  pid: Option<u32>,
  ended_by_start: bool,
  done: Sender<bool>,
}

/// The probes in progress, by login name. A login has at most one.
static PROBES: LazyLock<Mutex<HashMap<String, Probe>>> =
  LazyLock::new(|| Mutex::new(HashMap::new()));

/// The slot of one probe. It is released when it drops, so the probe's login is free for a Start.
pub struct ProbeSlot(String);

impl Drop for ProbeSlot {
  fn drop(&mut self) {
    let probe = PROBES.lock().expect("the link-probe map is never poisoned").remove(&self.0);
    if let Some(probe) = probe {
      probe.done.send_replace(true);
    }
  }
}

/// `claim`: the probe slot of `name`, or `WouldBlock` when a probe already holds it.
pub fn claim(name: &str) -> io::Result<ProbeSlot> {
  let mut probes = PROBES.lock().expect("the link-probe map is never poisoned");
  if probes.contains_key(name) {
    return Err(io::Error::new(ErrorKind::WouldBlock, "a link probe is already in progress"));
  }
  let (done, _) = watch::channel(false);
  probes.insert(name.to_string(), Probe { pid: None, ended_by_start: false, done });
  Ok(ProbeSlot(name.to_string()))
}

/// `is_running`: whether a link probe holds the slot of `name`.
pub fn is_running(name: &str) -> bool {
  PROBES.lock().expect("the link-probe map is never poisoned").contains_key(name)
}

/// `track`: record the pid of the login process that the probe of `name` started. A Start that ended the probe before
/// its process started finds the process here and ends it.
pub fn track(name: &str, pid: u32) -> io::Result<()> {
  let ended = {
    let mut probes = PROBES.lock().expect("the link-probe map is never poisoned");
    let probe = probes.get_mut(name).expect("a probe is claimed before its login process starts");
    probe.pid = Some(pid);
    probe.ended_by_start
  };
  if ended {
    process_tree::kill_tree(pid)?;
  }
  Ok(())
}

/// `ended_by_start`: whether a Start ended the probe of `name`.
pub fn ended_by_start(name: &str) -> bool {
  PROBES
    .lock()
    .expect("the link-probe map is never poisoned")
    .get(name)
    .is_some_and(|probe| probe.ended_by_start)
}

/// `end`: end the probe of `name`, a Start's own row. Its process tree is killed, and the call returns once the probe has
/// released its slot, so the login starts with no probe holding its router.
pub async fn end(name: &str) -> io::Result<()> {
  let mut released = {
    let mut probes = PROBES.lock().expect("the link-probe map is never poisoned");
    let Some(probe) = probes.get_mut(name) else {
      return Ok(());
    };
    probe.ended_by_start = true;
    if let Some(pid) = probe.pid {
      process_tree::kill_tree(pid)?;
    }
    probe.done.subscribe()
  };
  released.wait_for(|released| *released).await.map_err(|_| {
    io::Error::other(format!("the link probe of {name} ended without releasing its slot"))
  })?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::Path;
  use std::time::Duration;

  use charliebot_core::config::BrowserLoginConfig;
  use tempfile::TempDir;
  use tokio::time::Instant;

  use super::*;
  use crate::browser_login::probe_link;
  use crate::process_tree;

  /// A login whose command records its pid and then prints no link, so its probe runs until something ends it.
  fn silent_login(dir: &Path, name: &str) -> BrowserLoginConfig {
    let script = dir.join(format!("{name}-login"));
    charliebot_shell_harness::write_executable(
      &script,
      "#!/bin/sh\necho $$ > \"$0.root.new\"\nmv \"$0.root.new\" \"$0.root\"\nsleep 600\n",
    );
    BrowserLoginConfig {
      name: name.to_string(),
      label: name.to_string(),
      host: Some("host1".to_string()),
      login_command: vec![script.to_str().expect("the temp path is UTF-8").to_string()],
      approval_url_pattern: r"https://device\.example\S*".to_string(),
      readback_command: vec!["/bin/true".to_string()],
      use_pty: false,
      enter_after_pattern: None,
      user_code_pattern: None,
      input_prompt: None,
      lifetime_sec: None,
      on_demand: false,
      claude_config_dir: None,
    }
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_start_ends_its_rows_link_probe_and_the_probe_records_no_result() {
    let dir = TempDir::new().expect("temporary directory exists");
    let login = silent_login(dir.path(), "probe-ended");
    let root = format!("{}.root", login.login_command[0]);
    let probing = login.clone();
    let probe = tokio::spawn(async move { probe_link(&probing).await });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !Path::new(&root).exists() {
      assert!(Instant::now() < deadline, "the probe's login did not start");
      tokio::time::sleep(Duration::from_millis(10)).await;
    }

    end("probe-ended").await.expect("the Start ends the probe");

    assert_eq!(
      probe.await.expect("the probe task joins").expect("the probe ends"),
      None,
      "no link result is recorded"
    );
    assert!(!is_running("probe-ended"), "the probe released its slot");
    let pid: u32 = fs::read_to_string(&root)
      .expect("the login recorded its pid")
      .trim()
      .parse()
      .expect("the pid parses");
    assert!(!process_tree::is_running(pid), "the probe's process tree ended");
  }

  #[test]
  fn a_claimed_name_is_running_until_its_slot_drops() {
    let slot = claim("probe-slot-name").expect("the slot is free");
    assert!(is_running("probe-slot-name"));
    assert!(claim("probe-slot-name").is_err_and(|error| error.kind() == ErrorKind::WouldBlock));
    drop(slot);
    assert!(!is_running("probe-slot-name"));
  }

  #[tokio::test]
  async fn ending_a_name_with_no_probe_returns_at_once() {
    end("probe-slot-absent").await.expect("no probe to end");
    assert!(!ended_by_start("probe-slot-absent"));
  }
}
