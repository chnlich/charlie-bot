//! Session cgroups: one delegated directory per session, under the agents' leaf slice.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicBool, Ordering};

use cgfs::{Cgroup, EntryKind, Hierarchy, LeafSpec};
use charliebot_core::cgroup::{
  AGENTS_SLICE, CPU_WEIGHT_FILE_NAME, IO_WEIGHT_FILE_NAME, MEMORY_EVENTS_FILE_NAME,
  MEMORY_MAX_FILE_NAME, MEMORY_SWAP_MAX_FILE_NAME, OOM_SCORE_ADJ_FILE_NAME, PIDS_MAX_FILE_NAME,
  PROCS_FILE_NAME, SESSION_CGROUP_CREATED_EVENT, SESSION_CGROUP_ENABLED_EVENT,
  SESSION_CGROUP_OOM_SCORE_ADJ, SESSION_CGROUP_PREFIX, SESSION_CGROUP_SWEEP_REMOVED_EVENT,
  SESSION_CGROUP_SWEEP_RETAINED_EVENT, agents_slice_dir, session_cgroup_name, session_cgroup_path,
  session_slice_dirs,
};
pub use charliebot_core::cgroup::{SESSION_WEIGHT, SessionCgroupConfig};
use charliebot_core::proc_identity;
use charliebot_services::StartupStop;

/// The pre-spawn memory counter snapshot for one session cgroup.
#[derive(Clone, Debug)]
pub struct SessionCgroup {
  /// Session cgroup directory.
  pub path: PathBuf,
  /// Configured memory cap in megabytes.
  pub memory_max_mb: i64,
  /// `memory.events` counters recorded before spawn.
  pub events_before: Option<(u64, u64)>,
  /// The placement that created the cgroup, which creates it again with the same limits when the sweep removed it.
  config: SessionCgroupConfig,
  session_id: String,
}

impl SessionCgroup {
  /// Classify an exited process against this spawn's memory event counters.
  pub fn classify_exit(&self, returncode: Option<i32>) -> Option<String> {
    classify_cgroup_exit(
      returncode,
      self.events_before,
      read_memory_events(&self.path),
      self.memory_max_mb,
    )
  }
}

/// Create or refresh the session's cgroup under the agents' slice, returning the cgroup directory. A missing or
/// unwritable slice is an error that names the slice: an unbounded spawn is the failure this guard exists to prevent.
pub fn ensure_session_cgroup(
  config: &SessionCgroupConfig,
  session_id: &str,
) -> io::Result<PathBuf> {
  let base_dir = &config.base_dir;
  let slice = agents_slice_dir(base_dir);
  if !slice.is_dir() || !is_writable(&slice) {
    return Err(io::Error::other(format!(
      "session cgroup slice {AGENTS_SLICE} ({}) is missing or not writable; install and start the slice from \
       scripts/systemd/ with scripts/setup.sh",
      slice.display()
    )));
  }
  let hierarchy = open_hierarchy(base_dir).map_err(|error| {
    io::Error::other(format!("session cgroup slice {AGENTS_SLICE} cannot be opened: {error}"))
  })?;
  let slice_cgroup = hierarchy.at_path(relative(base_dir, &slice)?)?;
  // systemd enables a slice's controllers for the units inside it only, and a session cgroup is no unit: without this
  // its limit files would not exist.
  let mut desired: Vec<String> = vec!["memory".to_string(), "pids".to_string()];
  slice_cgroup.enable_subtree_control(&desired).map_err(|error| {
    io::Error::other(format!(
      "session cgroup slice {AGENTS_SLICE} cannot enable memory and pids for its children: {error}"
    ))
  })?;
  // Each weight controller joins the enablement command through its own call, so a refusal names the one that
  // failed. The kernel takes a repeated `+controller` as a no-op, so the refresh path of an existing session
  // stays valid.
  if config.enable_cpu_weight {
    enable_weight_controller(
      &slice_cgroup,
      &mut desired,
      "cpu",
      "server.enable_session_cpu_weight",
    )?;
  }
  if config.enable_io_weight {
    enable_weight_controller(&slice_cgroup, &mut desired, "io", "server.enable_session_io_weight")?;
  }
  let path = session_cgroup_path(&slice, session_id);
  let leaf = slice_cgroup.child(OsStr::new(&session_cgroup_name(session_id)))?;
  let created = !path.exists();
  create_leaf(&leaf).map_err(|error| {
    io::Error::other(format!(
      "session cgroup slice {AGENTS_SLICE} cannot hold {}: {error}",
      path.display()
    ))
  })?;
  #[cfg(any(test, feature = "test-support"))]
  publish_test_control_files(&path)?;
  let limits = [
    (MEMORY_MAX_FILE_NAME, (config.memory_max_mb * 1024 * 1024).to_string()),
    (MEMORY_SWAP_MAX_FILE_NAME, (config.swap_max_mb * 1024 * 1024).to_string()),
    (
      PIDS_MAX_FILE_NAME,
      if config.tasks_max > 0 { config.tasks_max.to_string() } else { "max".to_string() },
    ),
  ];
  for (file, value) in limits {
    leaf.control(file)?.write(value).map_err(|error| {
      io::Error::other(format!(
        "session cgroup slice {AGENTS_SLICE} cannot take the limit files in {}: {error}",
        path.display()
      ))
    })?;
  }
  // `io.weight` names its target: `default` is the cgroup-wide weight the kernel divides per device.
  let weights = [
    (CPU_WEIGHT_FILE_NAME, config.enable_cpu_weight.then(|| SESSION_WEIGHT.to_string())),
    (IO_WEIGHT_FILE_NAME, config.enable_io_weight.then(|| format!("default {SESSION_WEIGHT}"))),
  ];
  for (file, value) in weights {
    let Some(value) = value else { continue };
    leaf.control(file)?.write(value).map_err(|error| {
      let controller = file.split_once('.').map_or(file, |(name, _)| name);
      io::Error::other(format!(
        "session cgroup slice {AGENTS_SLICE} cannot take the weight file {file} in {}: {error}; set {} = false to \
         turn the {controller} weight off",
        path.display(),
        weight_switch(controller)
      ))
    })?;
  }
  if created {
    tracing::info!(
      target: AGENTS_LOG_TARGET,
      path = %path.display(),
      memory_max_mb = config.memory_max_mb,
      swap_max_mb = config.swap_max_mb,
      tasks_max = config.tasks_max,
      cpu_weight = config.enable_cpu_weight,
      io_weight = config.enable_io_weight,
      message = %SESSION_CGROUP_CREATED_EVENT
    );
  }
  Ok(path)
}

/// Enable `controller` for the slice's children, joining the controllers already enabled. A refusal is an error that
/// names the controller, the slice and the switch that turns the controller's weight off.
fn enable_weight_controller(
  slice_cgroup: &Cgroup,
  desired: &mut Vec<String>,
  controller: &str,
  switch: &str,
) -> io::Result<()> {
  desired.push(controller.to_string());
  slice_cgroup.enable_subtree_control(desired).map_err(|error| {
    io::Error::other(format!(
      "session cgroup slice {AGENTS_SLICE} cannot enable {controller} for its children: {error}; set {switch} = \
       false to turn the {controller} weight off"
    ))
  })
}

/// The switch of the server configuration that turns the `controller` weight off, for the error texts.
fn weight_switch(controller: &str) -> &'static str {
  match controller {
    "cpu" => "server.enable_session_cpu_weight",
    "io" => "server.enable_session_io_weight",
    other => unreachable!("no weight switch for the controller {other}"),
  }
}

/// Open `path` as a cgroup hierarchy root, which a delegated subtree is.
fn open_hierarchy(path: &Path) -> io::Result<Hierarchy> {
  #[cfg(any(test, feature = "test-support"))]
  if cfg!(test) || FAKE_HIERARCHY.load(Ordering::Relaxed) {
    // SAFETY: unit tests and the tests that call `use_fake_cgroup_hierarchy` pass a private temporary directory that
    // stands in for cgroupfs. The server never turns the flag on.
    return unsafe { Hierarchy::open_for_test(path) };
  }
  Hierarchy::open(path)
}

/// Whether the cgroup handles name a test tree. The tests' temporary directories hold the control files a cgroupfs
/// would publish, but they are not cgroup2.
#[cfg(any(test, feature = "test-support"))]
static FAKE_HIERARCHY: AtomicBool = AtomicBool::new(false);

/// Mark this process's cgroup bases as fake test trees. Integration tests call this before their first cgroup call.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn use_fake_cgroup_hierarchy() {
  FAKE_HIERARCHY.store(true, Ordering::Relaxed);
}

/// The path of `path` relative to the hierarchy root `base_dir`, which is what a cgroup handle names.
fn relative(base_dir: &Path, path: &Path) -> io::Result<PathBuf> {
  path.strip_prefix(base_dir).map(Path::to_path_buf).map_err(|_| {
    io::Error::other(format!(
      "{} is outside the cgroup base {}",
      path.display(),
      base_dir.display()
    ))
  })
}

/// Create the leaf cgroup, keeping an existing one, as `mkdir` with `exist_ok` does.
fn create_leaf(leaf: &Cgroup) -> io::Result<()> {
  leaf.apply(&LeafSpec::new(), None)
}

/// On a test tree, which is a plain directory, publish the control files that the kernel gives a new leaf: the spawn
/// writes the limit files of a leaf that a test removed and created again. A file that is already there stays.
#[cfg(any(test, feature = "test-support"))]
fn publish_test_control_files(leaf_dir: &Path) -> io::Result<()> {
  if !(cfg!(test) || FAKE_HIERARCHY.load(Ordering::Relaxed)) {
    return Ok(());
  }
  for name in [
    PROCS_FILE_NAME,
    "cgroup.threads",
    "cgroup.subtree_control",
    MEMORY_MAX_FILE_NAME,
    MEMORY_SWAP_MAX_FILE_NAME,
    PIDS_MAX_FILE_NAME,
    CPU_WEIGHT_FILE_NAME,
    IO_WEIGHT_FILE_NAME,
  ] {
    let file = leaf_dir.join(name);
    if !file.exists() {
      fs::write(file, "")?;
    }
  }
  Ok(())
}

/// Whether this user may write to `path`, by the `access(2)` check that the startup log also makes.
fn is_writable(path: &Path) -> bool {
  let path = CString::new(path.as_os_str().as_encoded_bytes()).expect("path has no NUL byte");
  // SAFETY: `path` is a NUL-terminated CString that lives through the call, and `access` reads only that path.
  unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

/// Read `(max, oom_kill)` from `memory.events`, or `None` when either counter is unavailable.
pub fn read_memory_events(cgroup_dir: &Path) -> Option<(u64, u64)> {
  let hierarchy = open_hierarchy(cgroup_dir).ok()?;
  let cgroup = hierarchy.root();
  let events = cgroup.control(MEMORY_EVENTS_FILE_NAME).ok()?.read_kv().ok()?;
  let mut max = None;
  let mut oom_kill = None;
  for (key, value) in events {
    if key == "max" {
      max = Some(value.parse().ok()?);
    } else if key == "oom_kill" {
      oom_kill = Some(value.parse().ok()?);
    }
  }
  Some((max?, oom_kill?))
}

/// Return a session-cap or host-OOM message for a SIGKILL, or `None` for other exits.
pub fn classify_cgroup_exit(
  returncode: Option<i32>,
  before: Option<(u64, u64)>,
  after: Option<(u64, u64)>,
  memory_max_mb: i64,
) -> Option<String> {
  if returncode != Some(-libc::SIGKILL) {
    return None;
  }
  let (Some(before), Some(after)) = (before, after) else {
    return None;
  };
  if after.0 > before.0 {
    Some(format!(
      "session memory limit reached (limit {memory_max_mb} MB); heavy jobs go through the cluster's three entry \
       points: gpuq (submit to the cluster task queue), ssh gate (run the gate tests on a remote host over ssh), \
       remote start (the charliebot command that starts a long job on a remote host)"
    ))
  } else if after.1 > before.1 {
    Some(format!(
      "process was killed by the kernel for lack of memory (agent group or machine memory full; \
       session memory limit {memory_max_mb} MB not reached)"
    ))
  } else {
    None
  }
}

/// The session cgroup of one spawn, ensured under the agents' slice with its counters snapshot. `None` when cgroup
/// control is off for the spawn: no session, or a memory limit of zero or below. An unavailable slice fails the spawn.
pub fn prepare_session_cgroup(
  config: &SessionCgroupConfig,
  session_id: Option<&str>,
) -> io::Result<Option<SessionCgroup>> {
  let session_id = match session_id {
    Some(session_id) if !session_id.is_empty() && config.memory_max_mb > 0 => session_id,
    Some(_) | None => return Ok(None),
  };
  let path = ensure_session_cgroup(config, session_id)?;
  Ok(Some(SessionCgroup {
    events_before: read_memory_events(&path),
    path,
    memory_max_mb: config.memory_max_mb,
    config: config.clone(),
    session_id: session_id.to_string(),
  }))
}

/// Move a spawned process into its cgroup and set its OOM priority. A cgroup that the startup sweep removed after its
/// creation is created again with its limits, and the attach is repeated. Failures log their warnings and do not fail
/// the spawn.
pub fn move_process_to_cgroup(pid: u32, cgroup: &mut SessionCgroup) {
  let path = cgroup.path.join(PROCS_FILE_NAME);
  if let Err(error) = attach_recreating(pid, cgroup) {
    tracing::warn!(target: AGENTS_LOG_TARGET, pid, path = %path.display(), error = %error, "session_cgroup_move_failed");
  }
  let oom_path = proc_identity::process_dir(pid).join(OOM_SCORE_ADJ_FILE_NAME);
  if let Err(error) = fs::write(&oom_path, SESSION_CGROUP_OOM_SCORE_ADJ.to_string()) {
    tracing::warn!(
      target: AGENTS_LOG_TARGET,
      pid,
      path = %oom_path.display(),
      error = %error,
      "session_cgroup_oom_adjust_failed"
    );
  }
}

/// Attach `pid` by writing the leaf's `cgroup.procs` control file.
fn attach_pid(cgroup_dir: &Path, pid: u32) -> io::Result<()> {
  open_hierarchy(cgroup_dir)?.root().attach(pid)
}

/// Attach `pid`. When the cgroup directory is gone, the startup sweep removed it after its creation: it is created again
/// with its limits, its counters restart from zero, and the attach is repeated once.
fn attach_recreating(pid: u32, cgroup: &mut SessionCgroup) -> io::Result<()> {
  match attach_pid(&cgroup.path, pid) {
    Err(error) if error.kind() == ErrorKind::NotFound && !cgroup.path.is_dir() => {
      cgroup.path = ensure_session_cgroup(&cgroup.config, &cgroup.session_id)?;
      cgroup.events_before = read_memory_events(&cgroup.path);
      attach_pid(&cgroup.path, pid)
    }
    result => result,
  }
}

/// Remove every empty `charliebot-sess-*` cgroup in the session slices, whichever home made it. A populated one stays and
/// is counted in one retained line. Other entries stay.
pub fn sweep_stale_session_cgroups(base_dir: &Path) -> io::Result<usize> {
  sweep_stale_session_cgroups_until_stopped(base_dir, &StartupStop::default())
}

/// Remove empty session cgroups until the startup stop request reaches a safe boundary.
pub fn sweep_stale_session_cgroups_until_stopped(
  base_dir: &Path,
  stop: &StartupStop,
) -> io::Result<usize> {
  let is_stopped = || stop.is_cancelled();
  let hierarchy = match open_hierarchy(base_dir) {
    Ok(hierarchy) => hierarchy,
    Err(error) => {
      tracing::info!(target: AGENTS_LOG_TARGET, base = %base_dir.display(), error = %error, "session_cgroup_sweep_unavailable");
      return Ok(0);
    }
  };
  let mut removed = Vec::new();
  let mut retained = 0usize;
  'slices: for slice in session_slice_dirs(base_dir) {
    let slice_cgroup = match relative(base_dir, &slice).and_then(|path| hierarchy.at_path(path)) {
      Ok(cgroup) => cgroup,
      Err(error) => {
        tracing::info!(target: AGENTS_LOG_TARGET, base = %slice.display(), error = %error, "session_cgroup_sweep_unavailable");
        continue;
      }
    };
    let entries = match slice_cgroup.entries() {
      Ok(entries) => entries,
      Err(error) => {
        tracing::info!(target: AGENTS_LOG_TARGET, base = %slice.display(), error = %error, "session_cgroup_sweep_unavailable");
        continue;
      }
    };
    for entry in entries {
      if is_stopped() {
        break 'slices;
      }
      if entry.kind != EntryKind::Directory || !is_session_cgroup_name(&entry.name) {
        continue;
      }
      let leaf = match slice_cgroup.child(&entry.name) {
        Ok(leaf) => leaf,
        Err(error) => {
          tracing::warn!(target: AGENTS_LOG_TARGET, path = %slice.join(&entry.name).display(), error = %error, "session_cgroup_sweep_failed");
          continue;
        }
      };
      match leaf.delete_leaf() {
        Ok(()) => removed.push(entry.name.to_string_lossy().into_owned()),
        Err(error) if is_populated_error(&error) => retained += 1,
        Err(error) => {
          tracing::warn!(target: AGENTS_LOG_TARGET, path = %slice.join(&entry.name).display(), error = %error, "session_cgroup_sweep_failed")
        }
      }
    }
  }
  removed.sort();
  if !removed.is_empty() {
    tracing::info!(
      target: AGENTS_LOG_TARGET,
      count = removed.len(),
      names = ?removed,
      message = %SESSION_CGROUP_SWEEP_REMOVED_EVENT
    );
  }
  if retained > 0 {
    tracing::info!(target: AGENTS_LOG_TARGET, count = retained, message = %SESSION_CGROUP_SWEEP_RETAINED_EVENT);
  }
  Ok(removed.len())
}

/// Whether a cgroup directory is a session cgroup by name, whichever home named it.
fn is_session_cgroup_name(name: &OsStr) -> bool {
  name.as_encoded_bytes().starts_with(SESSION_CGROUP_PREFIX.as_bytes())
}

/// Whether `rmdir` failed because the cgroup still holds a process or a child cgroup: the kernel answers `EBUSY`, and
/// a directory with entries answers `ENOTEMPTY`.
fn is_populated_error(error: &io::Error) -> bool {
  matches!(error.raw_os_error(), Some(libc::EBUSY) | Some(libc::ENOTEMPTY))
}

/// The one startup line that states whether session cgroup control is on. A memory limit of zero or below turns it off.
/// The agents' slice that is missing or unwritable is a warning, because every spawn with a session then fails.
pub fn log_session_cgroup_startup(
  base_dir: &Path,
  memory_max_mb: i64,
  swap_max_mb: i64,
  tasks_max: i64,
  enable_cpu_weight: bool,
  enable_io_weight: bool,
) {
  if memory_max_mb <= 0 {
    tracing::info!(target: AGENTS_LOG_TARGET, reason = "server.session_memory_max_mb is 0", "session_cgroup_disabled");
    return;
  }
  let slice = agents_slice_dir(base_dir);
  if !slice.is_dir() {
    tracing::warn!(target: AGENTS_LOG_TARGET, reason = %format!("{} not present on this host; spawns with a session fail", slice.display()), "session_cgroup_unavailable");
    return;
  }
  if !is_writable(&slice) {
    tracing::warn!(target: AGENTS_LOG_TARGET, reason = %format!("{} not writable by this user; spawns with a session fail", slice.display()), "session_cgroup_unavailable");
    return;
  }
  tracing::info!(
    target: AGENTS_LOG_TARGET,
    memory_max_mb,
    swap_max_mb,
    tasks_max,
    cpu_weight = enable_cpu_weight,
    io_weight = enable_io_weight,
    message = %SESSION_CGROUP_ENABLED_EVENT
  );
}

#[cfg(test)]
mod tests {
  use std::fs::Permissions;
  use std::os::unix::fs::PermissionsExt;

  use super::*;

  const SESSION_ID: &str = "abcd1234-ef56-7890-abcd-ef1234567890";
  const CHARLIEBOT_SLICE: &str = "charliebot.slice";

  /// The user service directory with the agents' leaf slice, standing in for the delegated cgroup base.
  fn fake_slices() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join(CHARLIEBOT_SLICE);
    let slice = parent.join(AGENTS_SLICE);
    fs::create_dir_all(&slice).unwrap();
    fs::write(slice.join("cgroup.subtree_control"), "").unwrap();
    root
  }

  fn leaf_slice(root: &Path, name: &str) -> PathBuf {
    root.join(CHARLIEBOT_SLICE).join(name)
  }

  fn leaf_path(root: &Path, slice: &str) -> PathBuf {
    leaf_slice(root, slice).join(session_cgroup_name(SESSION_ID))
  }

  #[test]
  #[ignore = "integration"]
  fn move_creates_the_session_cgroup_again_when_the_sweep_removed_it_before_the_attach() {
    let root = fake_slices();
    let config = SessionCgroupConfig {
      base_dir: root.path().to_path_buf(),
      memory_max_mb: 64,
      swap_max_mb: 32,
      tasks_max: 0,
      enable_cpu_weight: false,
      enable_io_weight: false,
    };
    let mut cgroup = prepare_session_cgroup(&config, Some(SESSION_ID)).unwrap().unwrap();
    fs::remove_dir_all(&cgroup.path).unwrap();
    let mut child = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let pid = child.id();

    move_process_to_cgroup(pid, &mut cgroup);

    child.kill().unwrap();
    child.wait().unwrap();
    assert!(cgroup.path.is_dir());
    assert_eq!(
      fs::read_to_string(cgroup.path.join(MEMORY_MAX_FILE_NAME)).unwrap(),
      format!("{}\n", 64 * 1024 * 1024)
    );
    assert!(
      fs::read_to_string(cgroup.path.join(PROCS_FILE_NAME)).unwrap().contains(&pid.to_string())
    );
  }

  /// A leaf as the kernel publishes one: the core control files, the limit files the spawn writes and the weight
  /// files the controllers publish.
  fn fake_leaf(root: &Path, slice: &str) -> PathBuf {
    let leaf = leaf_path(root, slice);
    fs::create_dir_all(&leaf).unwrap();
    for name in [
      "cgroup.procs",
      "cgroup.threads",
      "cgroup.subtree_control",
      "memory.max",
      "memory.swap.max",
      "pids.max",
      "cpu.weight",
      "io.weight",
    ] {
      fs::write(leaf.join(name), "").unwrap();
    }
    leaf
  }

  fn cgroup_config(base_dir: &Path, memory_max_mb: i64) -> SessionCgroupConfig {
    cgroup_config_with(base_dir, memory_max_mb, true, true)
  }

  fn cgroup_config_with(
    base_dir: &Path,
    memory_max_mb: i64,
    enable_cpu_weight: bool,
    enable_io_weight: bool,
  ) -> SessionCgroupConfig {
    SessionCgroupConfig {
      base_dir: base_dir.to_path_buf(),
      memory_max_mb,
      swap_max_mb: 32,
      tasks_max: 4096,
      enable_cpu_weight,
      enable_io_weight,
    }
  }

  #[test]
  fn the_leaf_is_created_under_the_chosen_slice() {
    let root = fake_slices();
    let hierarchy = open_hierarchy(root.path()).unwrap();
    let slice = hierarchy.at_path(format!("{CHARLIEBOT_SLICE}/{AGENTS_SLICE}")).unwrap();
    let leaf = slice.child(OsStr::new(&session_cgroup_name(SESSION_ID))).unwrap();

    create_leaf(&leaf).unwrap();

    let path = leaf_path(root.path(), AGENTS_SLICE);
    assert!(path.is_dir());
    assert!(path.join("cgroup.procs").is_file());
  }

  #[test]
  fn ensure_session_cgroup_creates_with_limit_and_weight_files_under_the_agents_slice() {
    let root = fake_slices();
    fake_leaf(root.path(), AGENTS_SLICE);
    let path = ensure_session_cgroup(&cgroup_config(root.path(), 64), SESSION_ID).unwrap();
    assert_eq!(path, leaf_path(root.path(), AGENTS_SLICE));
    assert_eq!(
      fs::read_to_string(leaf_slice(root.path(), AGENTS_SLICE).join("cgroup.subtree_control"))
        .unwrap(),
      "+memory +pids +cpu +io\n"
    );
    assert_eq!(
      fs::read_to_string(path.join("memory.max")).unwrap(),
      format!("{}\n", 64 * 1024 * 1024)
    );
    assert_eq!(
      fs::read_to_string(path.join("memory.swap.max")).unwrap(),
      format!("{}\n", 32 * 1024 * 1024)
    );
    assert_eq!(fs::read_to_string(path.join("pids.max")).unwrap(), "4096\n");
    assert_eq!(
      fs::read_to_string(path.join("cpu.weight")).unwrap(),
      format!("{}\n", SESSION_WEIGHT)
    );
    assert_eq!(
      fs::read_to_string(path.join("io.weight")).unwrap(),
      format!("default {}\n", SESSION_WEIGHT)
    );
  }

  #[test]
  fn a_switched_off_weight_enables_no_controller_and_writes_no_weight() {
    let root = fake_slices();
    fake_leaf(root.path(), AGENTS_SLICE);
    let path =
      ensure_session_cgroup(&cgroup_config_with(root.path(), 64, false, false), SESSION_ID)
        .unwrap();
    assert_eq!(
      fs::read_to_string(leaf_slice(root.path(), AGENTS_SLICE).join("cgroup.subtree_control"))
        .unwrap(),
      "+memory +pids\n"
    );
    assert_eq!(fs::read_to_string(path.join("cpu.weight")).unwrap(), "");
    assert_eq!(fs::read_to_string(path.join("io.weight")).unwrap(), "");
  }

  #[test]
  fn an_io_switch_off_with_the_cpu_on_enables_only_cpu() {
    let root = fake_slices();
    fake_leaf(root.path(), AGENTS_SLICE);
    let config = SessionCgroupConfig {
      base_dir: root.path().to_path_buf(),
      memory_max_mb: 64,
      swap_max_mb: 32,
      tasks_max: 50,
      enable_cpu_weight: true,
      enable_io_weight: false,
    };
    let path = ensure_session_cgroup(&config, SESSION_ID).unwrap();
    assert_eq!(
      fs::read_to_string(leaf_slice(root.path(), AGENTS_SLICE).join("cgroup.subtree_control"))
        .unwrap(),
      "+memory +pids +cpu\n"
    );
    assert_eq!(fs::read_to_string(path.join("pids.max")).unwrap(), "50\n");
    assert_eq!(
      fs::read_to_string(path.join("cpu.weight")).unwrap(),
      format!("{}\n", SESSION_WEIGHT)
    );
    assert_eq!(fs::read_to_string(path.join("io.weight")).unwrap(), "");
  }

  #[test]
  fn a_failing_weight_enable_names_the_controller_the_slice_and_the_switch() {
    // A directory where the control file belongs makes the write fail, as a refused controller does on cgroupfs.
    let root = fake_slices();
    let control = leaf_slice(root.path(), AGENTS_SLICE).join("cgroup.subtree_control");
    fs::remove_file(&control).unwrap();
    fs::create_dir(&control).unwrap();
    let hierarchy = open_hierarchy(root.path()).unwrap();
    let slice_cgroup = hierarchy.at_path(format!("{CHARLIEBOT_SLICE}/{AGENTS_SLICE}")).unwrap();
    let mut desired = vec!["memory".to_string(), "pids".to_string()];
    let result = enable_weight_controller(
      &slice_cgroup,
      &mut desired,
      "io",
      "server.enable_session_io_weight",
    );
    assert!(
      matches!(
        &result,
        Err(error) if error.to_string().contains(AGENTS_SLICE)
          && error.to_string().contains("cannot enable io for its children")
          && error.to_string().contains("server.enable_session_io_weight")
      ),
      "a refused io enablement must name the controller, the slice and the switch, got {result:?}"
    );
  }

  #[test]
  fn a_failing_weight_write_names_the_controller_the_slice_and_the_switch() {
    let root = fake_slices();
    let leaf = fake_leaf(root.path(), AGENTS_SLICE);
    fs::remove_file(leaf.join("io.weight")).unwrap();
    fs::create_dir(leaf.join("io.weight")).unwrap();
    let result = ensure_session_cgroup(&cgroup_config(root.path(), 64), SESSION_ID);
    assert!(
      matches!(
        &result,
        Err(error) if error.to_string().contains(AGENTS_SLICE)
          && error.to_string().contains("io.weight")
          && error.to_string().contains("server.enable_session_io_weight")
      ),
      "a refused io weight write must name the controller, the slice and the switch, got {result:?}"
    );
  }

  #[test]
  fn ensure_session_cgroup_names_the_failed_subtree_control_write() {
    // A directory where the control file belongs makes the write fail, as a read-only cgroup file system does.
    let root = fake_slices();
    let control = leaf_slice(root.path(), AGENTS_SLICE).join("cgroup.subtree_control");
    fs::remove_file(&control).unwrap();
    fs::create_dir(&control).unwrap();
    let result = ensure_session_cgroup(&cgroup_config(root.path(), 64), SESSION_ID);
    assert!(
      matches!(
        &result,
        Err(error) if error.to_string().contains(AGENTS_SLICE)
          && error.to_string().contains("cannot enable memory and pids for its children")
      ),
      "a refused controller enablement must fail the spawn and name the slice, got {result:?}"
    );
  }

  #[test]
  fn ensure_session_cgroup_zero_lifts_a_preexisting_task_cap() {
    let root = fake_slices();
    let path = fake_leaf(root.path(), AGENTS_SLICE);
    fs::write(path.join("pids.max"), "50").unwrap();
    let config = SessionCgroupConfig {
      base_dir: root.path().to_path_buf(),
      memory_max_mb: 64,
      swap_max_mb: 32,
      tasks_max: 0,
      enable_cpu_weight: true,
      enable_io_weight: false,
    };
    assert_eq!(ensure_session_cgroup(&config, SESSION_ID).unwrap(), path);
    assert_eq!(fs::read_to_string(path.join("pids.max")).unwrap(), "max\n");
  }

  #[test]
  fn ensure_session_cgroup_names_the_missing_slice() {
    let root = tempfile::tempdir().unwrap();
    let result = ensure_session_cgroup(&cgroup_config(root.path(), 64), SESSION_ID);
    assert!(
      matches!(&result, Err(error) if error.to_string().contains(AGENTS_SLICE)),
      "a missing slice must fail the spawn and name the slice, got {result:?}"
    );
  }

  #[test]
  fn ensure_session_cgroup_names_the_unwritable_slice() {
    let root = fake_slices();
    let agents = leaf_slice(root.path(), AGENTS_SLICE);
    fs::set_permissions(&agents, Permissions::from_mode(0o500)).unwrap();
    let result = ensure_session_cgroup(&cgroup_config(root.path(), 64), SESSION_ID);
    fs::set_permissions(&agents, Permissions::from_mode(0o755)).unwrap();
    assert!(
      matches!(&result, Err(error) if error.to_string().contains(AGENTS_SLICE)),
      "an unwritable slice must fail the spawn and name the slice, got {result:?}"
    );
  }

  #[test]
  fn memory_events_are_read_from_the_cgroup_directory() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("memory.events"), "low 0\nmax 2\noom_kill 1\n").unwrap();
    assert_eq!(read_memory_events(root.path()), Some((2, 1)));
  }

  #[test]
  fn classify_cap_kill_on_max_growth() {
    let message = classify_cgroup_exit(Some(-9), Some((0, 0)), Some((1, 0)), 12288).unwrap();
    assert!(message.contains("session memory limit reached"));
    assert!(message.contains("12288"));
    assert!(message.contains("gpuq"));
  }

  #[test]
  fn classify_group_limit_kill_on_oom_kill_growth_with_a_flat_max() {
    let message = classify_cgroup_exit(Some(-9), Some((0, 0)), Some((0, 1)), 12288);
    assert_eq!(
      message.as_deref(),
      Some(
        "process was killed by the kernel for lack of memory (agent group or machine memory full; \
         session memory limit 12288 MB not reached)"
      )
    );
  }

  #[test]
  fn cleanup_removes_only_an_empty_session_group() {
    let root = fake_slices();
    let path = fake_leaf(root.path(), AGENTS_SLICE);
    ensure_session_cgroup(&cgroup_config(root.path(), 64), SESSION_ID).unwrap();
    // The kernel drops a cgroup's control files with the directory. The fake tree must lose them first.
    for name in [
      "cgroup.procs",
      "cgroup.threads",
      "cgroup.subtree_control",
      "memory.max",
      "memory.swap.max",
      "pids.max",
      "cpu.weight",
      "io.weight",
    ] {
      fs::remove_file(path.join(name)).unwrap();
    }
    assert!(charliebot_core::cgroup::cleanup_session_cgroup(root.path(), SESSION_ID));
    assert!(!path.exists());
  }

  #[test]
  fn negative_memory_limit_starts_no_session_cgroup() {
    let root = fake_slices();
    let config = cgroup_config(root.path(), -1);
    assert!(prepare_session_cgroup(&config, Some(SESSION_ID)).unwrap().is_none());
    assert!(!session_cgroup_path(&leaf_slice(root.path(), AGENTS_SLICE), SESSION_ID).exists());
  }

  #[test]
  fn negative_swap_limit_is_written_as_a_negative_number() {
    // The kernel refuses this write, so the spawn runs without its cgroup. The temporary directory accepts any text,
    // so the test checks the bytes that the refusal depends on.
    let root = fake_slices();
    fake_leaf(root.path(), AGENTS_SLICE);
    let config = SessionCgroupConfig {
      base_dir: root.path().to_path_buf(),
      memory_max_mb: 64,
      swap_max_mb: -32,
      tasks_max: 4096,
      enable_cpu_weight: true,
      enable_io_weight: true,
    };
    let path = ensure_session_cgroup(&config, SESSION_ID).unwrap();
    assert_eq!(fs::read_to_string(path.join("memory.swap.max")).unwrap(), "-33554432\n");
  }

  #[test]
  fn negative_task_limit_writes_no_task_cap() {
    let root = fake_slices();
    fake_leaf(root.path(), AGENTS_SLICE);
    let config = SessionCgroupConfig {
      base_dir: root.path().to_path_buf(),
      memory_max_mb: 64,
      swap_max_mb: 32,
      tasks_max: -1,
      enable_cpu_weight: true,
      enable_io_weight: true,
    };
    let path = ensure_session_cgroup(&config, SESSION_ID).unwrap();
    assert_eq!(fs::read_to_string(path.join("pids.max")).unwrap(), "max\n");
  }
}
