//! Tests for the renderer sweep's home gate: a renderer that another home started stays running.

use charliebot_core::proc_identity::{parse_stat_fields, read_stat_text};

use super::*;
use crate::renderer_owner::RendererOwner;
use crate::test_support::chrome_program;

/// The owner that names a process by its pid and start tick, read while the process runs.
fn owner_of(pid: u32) -> RendererOwner {
  let fields = parse_stat_fields(&read_stat_text(pid).expect("the owner has a stat"))
    .expect("the owner stat parses");
  RendererOwner { pid, pid_start: fields.start_tick.to_string() }
}

/// A renderer that another home started stays running when its owner has ended: the sweep ends none of it and keeps
/// its profile.
#[test]
fn the_sweep_leaves_a_renderer_of_another_home_running() {
  // SAFETY: geteuid has no preconditions.
  assert_ne!(
    unsafe { libc::geteuid() },
    0,
    "non-dumpable process checks require a non-root test user"
  );
  let directory = tempfile::tempdir().expect("the test directory exists");
  let home = charliebot_home_dir().expect("the test home resolves");
  let other_home = tempfile::tempdir().expect("the other home exists");
  let mut gone_owner = Command::new("sleep").arg("60").spawn().expect("the owner that ends starts");
  let gone_owner_record = owner_of(gone_owner.id());
  let orphan_profile = Builder::new()
    .prefix(&renderer_owner::profile_prefix(&gone_owner_record))
    .tempdir()
    .expect("the orphan profile exists");
  let browser_bin = chrome_program(directory.path(), json!([{"sleep_ms": 60000}, {"exit": 0}]));
  let mut foreign_browser = Command::new(browser_bin)
    .arg("--headless")
    .env(CHARLIEBOT_HOME_ENV, other_home.path())
    .arg(format!("--user-data-dir={}", orphan_profile.path().display()))
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .expect("the foreign browser starts");
  gone_owner.kill().expect("the owner that ends stops");
  gone_owner.wait().expect("the owner that ends is reaped");
  let deadline = Instant::now() + Duration::from_secs(5);
  let scan = loop {
    let scan = read_process_scan().expect("the process table is readable");
    if scan.records.iter().any(|process| process.pid == foreign_browser.id()) {
      break scan;
    }
    assert!(Instant::now() < deadline, "the foreign browser appears in the process table");
    std::thread::sleep(Duration::from_millis(20));
  };

  assert_eq!(
    end_orphaned_renderers_from(&scan, &home).unwrap(),
    0,
    "the sweep ends no renderer of another home"
  );
  assert!(
    foreign_browser.try_wait().unwrap().is_none(),
    "the renderer of another home is left running"
  );
  assert!(orphan_profile.path().is_dir(), "the profile of another home's renderer is kept");
  foreign_browser.kill().expect("the foreign browser stops");
  foreign_browser.wait().expect("the foreign browser is reaped");
}
