//! Tests for the renderer sweep's home gate: a renderer that another home started stays running.

use std::process::Child;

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

/// A renderer that another home started, orphaned: its browser runs and the owner its profile names has ended.
struct ForeignRenderer {
  browser: Child,
  profile: TempDir,
  /// The scan's records of this profile alone. Other tests of this process start orphans under the test home, so a
  /// sweep of the whole scan would end them and count them.
  scan: ProcessScan,
  _directory: TempDir,
  _other_home: TempDir,
}

fn start_foreign_renderer() -> ForeignRenderer {
  let directory = tempfile::tempdir().expect("the test directory exists");
  let other_home = tempfile::tempdir().expect("the other home exists");
  let mut gone_owner = Command::new("sleep").arg("60").spawn().expect("the owner that ends starts");
  let gone_owner_record = owner_of(gone_owner.id());
  let profile = Builder::new()
    .prefix(&renderer_owner::profile_prefix(&gone_owner_record))
    .tempdir()
    .expect("the orphan profile exists");
  let browser_bin = chrome_program(directory.path(), json!([{"sleep_ms": 60000}, {"exit": 0}]));
  let browser = Command::new(browser_bin)
    .arg("--headless")
    .env(CHARLIEBOT_HOME_ENV, other_home.path())
    .arg(format!("--user-data-dir={}", profile.path().display()))
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .expect("the foreign browser starts");
  gone_owner.kill().expect("the owner that ends stops");
  gone_owner.wait().expect("the owner that ends is reaped");
  let deadline = Instant::now() + Duration::from_secs(5);
  let scan = loop {
    let mut scan = read_process_scan().expect("the process table is readable");
    scan.records.retain(|process| process_uses_renderer_profile(process, profile.path()));
    if scan.records.iter().any(|process| process.pid == browser.id()) {
      break scan;
    }
    assert!(Instant::now() < deadline, "the foreign browser appears in the process table");
    std::thread::sleep(Duration::from_millis(20));
  };
  ForeignRenderer { browser, profile, scan, _directory: directory, _other_home: other_home }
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
  let home = charliebot_home_dir().expect("the test home resolves");
  let mut foreign = start_foreign_renderer();

  assert_eq!(
    end_orphaned_renderers_from(&foreign.scan, &home).unwrap(),
    0,
    "the sweep ends no renderer of another home"
  );
  assert!(
    foreign.browser.try_wait().unwrap().is_none(),
    "the renderer of another home is left running"
  );
  assert!(foreign.profile.path().is_dir(), "the profile of another home's renderer is kept");
  foreign.browser.kill().expect("the foreign browser stops");
  foreign.browser.wait().expect("the foreign browser is reaped");
}

/// A browser that exits after the scan and is not reaped has no environment to name its home, so the sweep keeps its
/// profile.
#[test]
fn the_sweep_keeps_the_profile_of_a_browser_that_exited_after_the_scan() {
  let home = charliebot_home_dir().expect("the test home resolves");
  let mut foreign = start_foreign_renderer();
  foreign.browser.kill().expect("the foreign browser stops");
  let deadline = Instant::now() + Duration::from_secs(5);
  while !parse_stat_fields(&read_stat_text(foreign.browser.id()).expect("the zombie has a stat"))
    .expect("the zombie stat parses")
    .has_ended()
  {
    assert!(Instant::now() < deadline, "the foreign browser exits");
    std::thread::sleep(Duration::from_millis(5));
  }

  assert_eq!(end_orphaned_renderers_from(&foreign.scan, &home).unwrap(), 0);
  assert!(foreign.profile.path().is_dir(), "the profile of an unproven home is kept");
  foreign.browser.wait().expect("the foreign browser is reaped");
}
