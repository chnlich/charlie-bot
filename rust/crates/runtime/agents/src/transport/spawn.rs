//! Child setup: session and parent-death setup precede exec, and raw-log nice/cgroup
//! limits are applied parent-side after the exec handshake.
//!
//! Children with a parent-death signal spawn on one dedicated thread that lives for the process lifetime.
//! `PR_SET_PDEATHSIG` follows the thread that created the child, so those spawns avoid Tokio's retiring blocking pool.
//! Raw-log runs, codex and Claude one-shots, and Claude compaction use the blocking pool because they set no signal.
//!
//! Parent-side turn-tree setup sets nice to 10 after exec. Child-side turn-tree setup raises nice by 10 before exec.
//! Child-side cgroup setup moves the child before exec without changing nice.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::collections::HashMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{ExitStatus, Output};
use std::task::Poll;
use std::thread::Builder;
use std::time::Duration;

use charliebot_core::cgroup::{
  PROCS_FILE_NAME, SELF_OOM_SCORE_ADJ_PATH, SESSION_CGROUP_OOM_SCORE_ADJ,
};
use charliebot_core::paths::DEFAULT_PATH;
use nix::errno::Errno;
use nix::sys::signal::Signal;
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;
use serde_json::Value;
use tokio::io::unix::AsyncFd;
use tokio::io::{
  AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, Interest, ReadBuf,
};
use tokio::sync::watch::{Receiver, Sender};
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

use super::cgroup::{self, SessionCgroup, SessionCgroupConfig};
use super::identity::{self, ProcessIdentity};

const TURN_TREE_NICE: i32 = 10;
pub const STDERR_TAIL_BYTES: usize = 64 * 1024;

/// Read the trimmed final 64 KiB of a process's stderr file.
pub fn read_stderr_tail(path: &Path) -> anyhow::Result<String> {
  use anyhow::Context;
  let mut file =
    File::open(path).with_context(|| format!("opening stderr log {}", path.display()))?;
  let length = file.metadata()?.len();
  let start = length.saturating_sub(STDERR_TAIL_BYTES as u64);
  file.seek(SeekFrom::Start(start))?;
  let mut bytes = Vec::with_capacity((length - start) as usize);
  file.read_to_end(&mut bytes)?;
  Ok(String::from_utf8_lossy(&bytes).trim().to_string())
}

/// Required process inputs for each transport spawn.
#[derive(Clone, Debug)]
pub struct SpawnSpec {
  /// Executable path or name resolved by the caller.
  pub program: OsString,
  /// Argument vector without the executable.
  pub args: Vec<OsString>,
  /// Optional working directory.
  pub cwd: Option<PathBuf>,
  /// Complete child environment.
  pub env: HashMap<OsString, OsString>,
  /// Session id used for cgroup placement.
  pub session_id: Option<String>,
  /// The session cgroup placement and caps of this spawn.
  pub cgroup: SessionCgroupConfig,
}

impl SpawnSpec {
  /// Build a spawn request with every environment and cgroup value explicit.
  pub fn new(
    program: impl Into<OsString>,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    env: HashMap<OsString, OsString>,
    session_id: Option<String>,
    cgroup: SessionCgroupConfig,
  ) -> Self {
    Self { program: program.into(), args, cwd, env, session_id, cgroup }
  }

  fn prepare_cgroup(&self) -> io::Result<Option<SessionCgroup>> {
    cgroup::prepare_session_cgroup(&self.cgroup, self.session_id.as_deref())
  }
}

/// Stdin shape for a raw-log child.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RawStdin {
  /// Inherit an input pipe from the backend caller.
  Piped,
  /// Connect `/dev/null` to stdin.
  Null,
  /// Connect the named pipe at this path to stdin. The child opens it read-write, so it reads no end-of-file while the
  /// server holds its write end or has exited. The server opens the write end (`fifo_stdin`).
  Fifo(PathBuf),
}

/// Stdin shape for a process with captured output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildStdin {
  /// Connect `/dev/null` to stdin.
  Null,
  /// Keep stdin piped for a prompt writer.
  Piped,
}

/// Timing and scope of turn-tree setup for one child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnSetup {
  /// Set nice to 10 and move into the session cgroup after exec.
  ParentSideTurnTree,
  /// Raise nice by 10 and move into the session cgroup before exec.
  ChildSideTurnTree,
  /// Move into the session cgroup before exec without changing nice.
  ChildSideCgroup,
  /// Start a new session without turn-tree limits.
  None,
}

/// Child handle and cgroup counters for exit attribution.
pub struct SpawnedChild {
  /// Spawned process handle.
  pub child: AgentChild,
  /// Cgroup state captured before spawn, when enabled.
  pub cgroup: Option<SessionCgroup>,
}

/// The raw log path and identity of each child that `spawn_raw_log` spawned in this crate's tests. A test whose launch
/// is dropped before the spawn returns finds its child here.
#[cfg(test)]
pub(crate) static TEST_RAW_LOG_CHILDREN: std::sync::Mutex<Vec<(PathBuf, ProcessIdentity)>> =
  std::sync::Mutex::new(Vec::new());

/// Spawn a detached raw-log child with inherited append-only stdout and stderr files.
///
/// `claim` runs on the spawning thread right after the spawn, and its value travels with the child. A caller dropped
/// while the spawn is in flight never receives the child, and dropping that value is then the child's only cleanup.
pub async fn spawn_raw_log<C: Send + 'static>(
  spec: &SpawnSpec,
  raw_path: &Path,
  stderr_path: &Path,
  stdin: RawStdin,
  claim: impl FnOnce(&AgentChild) -> C + Send + 'static,
) -> io::Result<(SpawnedChild, C)> {
  if let Some(parent) = raw_path.parent() {
    fs::create_dir_all(parent)?;
  }
  if let Some(parent) = stderr_path.parent() {
    fs::create_dir_all(parent)?;
  }
  let raw = OpenOptions::new().create(true).append(true).mode(0o644).open(raw_path)?;
  let stderr = OpenOptions::new().create(true).append(true).mode(0o644).open(stderr_path)?;
  let mut cgroup = spec.prepare_cgroup()?;
  let (child_stdin, parent_stdin) = match stdin {
    RawStdin::Piped => piped_stdin()?,
    RawStdin::Null => (devnull_fd()?, None),
    RawStdin::Fifo(path) => fifo_stdin(&path)?,
  };
  let child_fds = ChildFds {
    stdin: child_stdin,
    // SAFETY: the descriptor comes from `into_raw_fd` on a file this code owns and does not use again.
    stdout: ensure_fd_above_stdio(unsafe { OwnedFd::from_raw_fd(raw.into_raw_fd()) })?,
    // SAFETY: the descriptor comes from `into_raw_fd` on a file this code owns and does not use again.
    stderr: ensure_fd_above_stdio(unsafe { OwnedFd::from_raw_fd(stderr.into_raw_fd()) })?,
  };
  let parent_io = ParentIo { stdin: parent_stdin, stdout: None, stderr: None };
  let prepared =
    PreparedSpawn::new(spec, None, SpawnSetup::ParentSideTurnTree, cgroup.clone(), child_fds)?;
  #[cfg(test)]
  let test_raw_path = raw_path.to_path_buf();
  let (child, claimed) = tokio::task::spawn_blocking(move || {
    let outcome = clone_vfork_exec(prepared)?;
    let child = AgentChild::new(outcome, parent_io, None)?;
    #[cfg(test)]
    TEST_RAW_LOG_CHILDREN.lock().expect("test raw-log child list is not poisoned").push((
      test_raw_path,
      identity::pin_process_identity(child.id().expect("spawned child has a process id")),
    ));
    let claimed = claim(&child);
    io::Result::Ok((child, claimed))
  })
  .await
  .map_err(io::Error::other)??;
  apply_turn_tree_limits(child.id().expect("spawned child has a process id"), cgroup.as_mut());
  Ok((SpawnedChild { child, cgroup }, claimed))
}

/// Spawn a one-shot child with `/dev/null` stdin, piped output, and optional parent-death signal.
pub async fn spawn_one_shot(
  spec: &SpawnSpec,
  pdeathsig: Option<Signal>,
) -> io::Result<SpawnedChild> {
  spawn_with_setup(spec, pdeathsig, ChildStdin::Null, SpawnSetup::ParentSideTurnTree).await
}

/// Spawn a child with captured output and an explicit session and turn-tree setup policy.
pub async fn spawn_with_setup(
  spec: &SpawnSpec,
  pdeathsig: Option<Signal>,
  stdin: ChildStdin,
  setup: SpawnSetup,
) -> io::Result<SpawnedChild> {
  let cgroup = match setup {
    SpawnSetup::None => None,
    SpawnSetup::ParentSideTurnTree
    | SpawnSetup::ChildSideTurnTree
    | SpawnSetup::ChildSideCgroup => spec.prepare_cgroup()?,
  };
  spawn_in_prepared_cgroup(spec, pdeathsig, stdin, setup, cgroup).await
}

/// Spawn into the cgroup that `prepare_cgroup` returned. A child-side attach happens in the child before exec, so a
/// cgroup that the startup sweep removed after its creation fails the spawn with `ENOENT`. That failure is retried once
/// with the cgroup created again. The parent-side attach recreates the cgroup in `move_process_to_cgroup`.
async fn spawn_in_prepared_cgroup(
  spec: &SpawnSpec,
  pdeathsig: Option<Signal>,
  stdin: ChildStdin,
  setup: SpawnSetup,
  cgroup: Option<SessionCgroup>,
) -> io::Result<SpawnedChild> {
  match spawn_once(spec, pdeathsig, stdin, setup, cgroup.clone()).await {
    Err(error)
      if matches!(setup, SpawnSetup::ChildSideTurnTree | SpawnSetup::ChildSideCgroup)
        && error.kind() == io::ErrorKind::NotFound
        && cgroup.as_ref().is_some_and(|cgroup| !cgroup.path.is_dir()) =>
    {
      let cgroup = spec.prepare_cgroup()?;
      spawn_once(spec, pdeathsig, stdin, setup, cgroup).await
    }
    result => result,
  }
}

/// One spawn into `cgroup`, with the parent-side attach after the spawn when `setup` asks for it.
async fn spawn_once(
  spec: &SpawnSpec,
  pdeathsig: Option<Signal>,
  stdin: ChildStdin,
  setup: SpawnSetup,
  mut cgroup: Option<SessionCgroup>,
) -> io::Result<SpawnedChild> {
  let (child_fds, parent_io) = captured_io(stdin)?;
  let prepared = PreparedSpawn::new(spec, pdeathsig, setup, cgroup.clone(), child_fds)?;
  let (outcome, status) = spawn_prepared(prepared).await?;
  let child = AgentChild::new(outcome, parent_io, status)?;
  if setup == SpawnSetup::ParentSideTurnTree {
    apply_turn_tree_limits(child.id().expect("spawned child has a process id"), cgroup.as_mut());
  }
  Ok(SpawnedChild { child, cgroup })
}

/// Spawn a process in its own session without a parent-death signal and send its output to files.
pub async fn spawn_detached_files(
  spec: &SpawnSpec,
  stdout_path: &Path,
  stderr_path: &Path,
  setup: SpawnSetup,
) -> io::Result<SpawnedChild> {
  if let Some(parent) = stdout_path.parent() {
    fs::create_dir_all(parent)?;
  }
  if let Some(parent) = stderr_path.parent() {
    fs::create_dir_all(parent)?;
  }
  let stdout = OpenOptions::new().create(true).append(true).mode(0o644).open(stdout_path)?;
  let stderr = OpenOptions::new().create(true).append(true).mode(0o644).open(stderr_path)?;
  let mut cgroup = match setup {
    SpawnSetup::None => None,
    SpawnSetup::ParentSideTurnTree
    | SpawnSetup::ChildSideTurnTree
    | SpawnSetup::ChildSideCgroup => spec.prepare_cgroup()?,
  };
  let fds = ChildFds {
    stdin: devnull_fd()?,
    // SAFETY: the descriptor comes from `into_raw_fd` on a file this code owns and does not use again.
    stdout: ensure_fd_above_stdio(unsafe { OwnedFd::from_raw_fd(stdout.into_raw_fd()) })?,
    // SAFETY: the descriptor comes from `into_raw_fd` on a file this code owns and does not use again.
    stderr: ensure_fd_above_stdio(unsafe { OwnedFd::from_raw_fd(stderr.into_raw_fd()) })?,
  };
  let prepared = PreparedSpawn::new(spec, None, setup, cgroup.clone(), fds)?;
  let (outcome, status) = spawn_prepared(prepared).await?;
  let child =
    AgentChild::new(outcome, ParentIo { stdin: None, stdout: None, stderr: None }, status)?;
  if setup == SpawnSetup::ParentSideTurnTree {
    apply_turn_tree_limits(child.id().expect("spawned child has a process id"), cgroup.as_mut());
  }
  Ok(SpawnedChild { child, cgroup })
}

async fn spawn_prepared(
  prepared: PreparedSpawn,
) -> io::Result<(VforkOutcome, Option<Receiver<Option<Result<libc::c_int, libc::c_int>>>>)> {
  if prepared.pdeath_signal.is_some() {
    let (response, result) = oneshot::channel();
    Builder::new().name("charliebot-parent-death-spawn".to_string()).spawn(move || {
      match clone_vfork_exec(prepared) {
        Ok(outcome) => {
          let pid = outcome.pid;
          let (status_sender, status_receiver) = watch::channel(None);
          if let Err(Ok((outcome, _))) = response.send(Ok((outcome, status_receiver))) {
            report_unclaimed_parent_death_spawn(Ok(outcome));
            return;
          }
          reap_process(pid, status_sender);
        }
        Err(error) => {
          if let Err(Err(error)) = response.send(Err(error)) {
            tracing::warn!(target: AGENTS_LOG_TARGET, error = %error, "parent_death_spawn_error_owner_gone");
          }
        }
      }
    })?;
    return result
      .await
      .map_err(io::Error::other)?
      .map(|(outcome, status)| (outcome, Some(status)));
  }
  let outcome = tokio::task::spawn_blocking(move || clone_vfork_exec(prepared))
    .await
    .map_err(io::Error::other)??;
  Ok((outcome, None))
}

fn report_unclaimed_parent_death_spawn(result: io::Result<VforkOutcome>) {
  match result {
    Ok(outcome) => {
      let pid = outcome.pid;
      super::kill::kill_process_group(pid, Signal::SIGKILL);
      // SAFETY: `kill` reads no memory of ours; `pid` names the child this thread spawned.
      if unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) } == -1 {
        let error = io::Error::last_os_error();
        tracing::warn!(target: AGENTS_LOG_TARGET, pid, error = %error, "unclaimed_spawn_kill_failed");
      }
      reap_pid(pid);
      tracing::warn!(target: AGENTS_LOG_TARGET, pid, "parent_death_spawn_owner_gone");
    }
    Err(error) => {
      tracing::warn!(target: AGENTS_LOG_TARGET, error = %error, "parent_death_spawn_error_owner_gone");
    }
  }
}

struct ChildFds {
  stdin: OwnedFd,
  stdout: OwnedFd,
  stderr: OwnedFd,
}

struct ParentIo {
  stdin: Option<AgentPipeWriter>,
  stdout: Option<AgentPipeReader>,
  stderr: Option<AgentPipeReader>,
}

struct PreparedSpawn {
  argv: Vec<CString>,
  envp: Vec<CString>,
  exec_paths: Vec<CString>,
  cwd: Option<CString>,
  cgroup_path: Option<CString>,
  cgroup_oom_score_adj: libc::c_int,
  pdeath_signal: Option<libc::c_int>,
  child_nice: bool,
  fds: ChildFds,
}

impl PreparedSpawn {
  fn new(
    spec: &SpawnSpec,
    pdeathsig: Option<Signal>,
    setup: SpawnSetup,
    cgroup: Option<SessionCgroup>,
    fds: ChildFds,
  ) -> io::Result<Self> {
    let mut argv = Vec::with_capacity(spec.args.len() + 1);
    argv.push(c_string(spec.program.as_os_str().as_bytes())?);
    argv.extend(
      spec
        .args
        .iter()
        .map(|arg| c_string(arg.as_os_str().as_bytes()))
        .collect::<io::Result<Vec<_>>>()?,
    );
    let envp = spec
      .env
      .iter()
      .map(|(key, value)| {
        let mut item = Vec::with_capacity(
          key.as_os_str().as_bytes().len() + value.as_os_str().as_bytes().len() + 1,
        );
        item.extend_from_slice(key.as_os_str().as_bytes());
        item.push(b'=');
        item.extend_from_slice(value.as_os_str().as_bytes());
        c_string(&item)
      })
      .collect::<io::Result<Vec<_>>>()?;
    let program = spec.program.as_os_str().as_bytes();
    // The non-vfork path delegates command lookup to a PATH search. Prepare those candidates here so
    // the CLONE_VM child can stay syscall-only instead of calling execvpe.
    let exec_paths = if program.contains(&b'/') {
      vec![c_string(program)?]
    } else {
      let path = spec
        .env
        .get(OsStr::new("PATH"))
        .map(|value| value.as_os_str().as_bytes())
        .unwrap_or(DEFAULT_PATH.as_bytes());
      path
        .split(|byte| *byte == b':')
        .map(|directory| {
          let mut candidate = Vec::with_capacity(directory.len() + program.len() + 1);
          candidate.extend_from_slice(directory);
          if !directory.is_empty() {
            candidate.push(b'/');
          }
          candidate.extend_from_slice(program);
          c_string(&candidate)
        })
        .collect::<io::Result<Vec<_>>>()?
    };
    let cwd = spec.cwd.as_ref().map(|path| c_string(path.as_os_str().as_bytes())).transpose()?;
    let (child_cgroup, child_oom_score_adj) = match (setup, cgroup.as_ref()) {
      (SpawnSetup::ChildSideTurnTree | SpawnSetup::ChildSideCgroup, Some(state)) => (
        Some(c_string(state.path.join(PROCS_FILE_NAME).as_os_str().as_bytes())?),
        libc::c_int::try_from(SESSION_CGROUP_OOM_SCORE_ADJ).expect("oom_score_adj fits c_int"),
      ),
      (SpawnSetup::ParentSideTurnTree | SpawnSetup::None, _)
      | (SpawnSetup::ChildSideTurnTree | SpawnSetup::ChildSideCgroup, None) => (None, 0),
    };
    Ok(Self {
      argv,
      envp,
      exec_paths,
      cwd,
      cgroup_path: child_cgroup,
      cgroup_oom_score_adj: child_oom_score_adj,
      pdeath_signal: pdeathsig.map(|signal| signal as libc::c_int),
      child_nice: setup == SpawnSetup::ChildSideTurnTree,
      fds,
    })
  }
}

struct VforkOutcome {
  pid: u32,
  #[cfg(test)]
  clone_calls: usize,
  #[cfg(test)]
  clone_flags: libc::c_int,
}

struct ChildSetupArgs {
  argv: *const *const libc::c_char,
  envp: *const *const libc::c_char,
  exec_paths: *const *const libc::c_char,
  exec_path_count: usize,
  cwd: *const libc::c_char,
  cgroup_path: *const libc::c_char,
  cgroup_oom_score_adj: libc::c_int,
  stdin_fd: RawFd,
  stdout_fd: RawFd,
  stderr_fd: RawFd,
  report_fd: RawFd,
  parent_pid: libc::pid_t,
  pdeath_signal: libc::c_int,
  child_nice: bool,
  oldmask: libc::sigset_t,
}

/// A child handle backed by a CLONE_VM | CLONE_VFORK exec handshake. The persistent reaper keeps waitpid off Tokio.
pub struct AgentChild {
  pid: u32,
  status: Receiver<Option<Result<libc::c_int, libc::c_int>>>,
  status_observed: bool,
  pub stdin: Option<AgentPipeWriter>,
  pub stdout: Option<AgentPipeReader>,
  pub stderr: Option<AgentPipeReader>,
  #[cfg(test)]
  clone_calls: usize,
  #[cfg(test)]
  clone_flags: libc::c_int,
}

impl AgentChild {
  fn new(
    outcome: VforkOutcome,
    io: ParentIo,
    status: Option<Receiver<Option<Result<libc::c_int, libc::c_int>>>>,
  ) -> io::Result<Self> {
    let pid = outcome.pid;
    let status = match status {
      Some(status) => status,
      None => {
        let (sender, status) = watch::channel(None);
        if let Err(error) =
          Builder::new().name(format!("agent-reap-{pid}")).spawn(move || reap_process(pid, sender))
        {
          super::kill::kill_process_group(pid, Signal::SIGKILL);
          reap_pid(pid);
          return Err(error);
        }
        status
      }
    };
    Ok(Self {
      pid,
      status,
      status_observed: false,
      stdin: io.stdin,
      stdout: io.stdout,
      stderr: io.stderr,
      #[cfg(test)]
      clone_calls: outcome.clone_calls,
      #[cfg(test)]
      clone_flags: outcome.clone_flags,
    })
  }

  pub fn id(&self) -> Option<u32> {
    (!self.status_observed).then_some(self.pid)
  }

  pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
    match *self.status.borrow() {
      Some(Ok(status)) => {
        self.status_observed = true;
        Ok(Some(ExitStatus::from_raw(status)))
      }
      Some(Err(errno)) => {
        self.status_observed = true;
        Err(io::Error::from_raw_os_error(errno))
      }
      None => Ok(None),
    }
  }

  pub async fn wait(&mut self) -> io::Result<ExitStatus> {
    self.stdin.take();
    loop {
      if let Some(result) = *self.status.borrow() {
        self.status_observed = true;
        return result.map(ExitStatus::from_raw).map_err(io::Error::from_raw_os_error);
      }
      self
        .status
        .changed()
        .await
        .map_err(|_| io::Error::other("agent child reaper stopped before publishing status"))?;
    }
  }

  pub fn start_kill(&mut self) -> io::Result<()> {
    if self.try_wait()?.is_some() {
      return Ok(());
    }
    // SAFETY: `kill` reads no memory of ours; `self.pid` names the child this handle owns.
    if unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGKILL) } == -1 {
      return Err(io::Error::last_os_error());
    }
    Ok(())
  }

  pub async fn kill(&mut self) -> io::Result<()> {
    self.start_kill()?;
    self.wait().await.map(|_| ())
  }

  pub async fn wait_with_output(mut self) -> io::Result<Output> {
    self.stdin.take();
    let stdout = self.stdout.take();
    let stderr = self.stderr.take();
    let (stdout, stderr, status) =
      tokio::join!(read_pipe_to_end(stdout), read_pipe_to_end(stderr), self.wait());
    Ok(Output { status: status?, stdout: stdout?, stderr: stderr? })
  }
}

/// Drop a child handle without signalling it.
pub fn detach(child: AgentChild) {
  drop(child);
}

/// Terminate a child process group and wait for exit before returning.
pub async fn terminate_child(child: &mut AgentChild) -> std::io::Result<()> {
  let Some(pid) = child.id() else {
    return wait_child(child).await;
  };
  let sent = super::kill::kill_process_group(pid, Signal::SIGTERM);
  if !sent {
    return kill_child_and_reap(child).await;
  }
  match tokio::time::timeout(super::kill::KILL_ESCALATION_GRACE, child.wait()).await {
    Ok(Ok(_)) => return Ok(()),
    Ok(Err(error)) if is_already_reaped(&error) => return Ok(()),
    Ok(Err(error)) => return Err(error),
    Err(_) => {
      tracing::warn!(target: AGENTS_LOG_TARGET, pid, "backend_terminate_timeout");
      super::kill::kill_process_group(pid, Signal::SIGKILL);
      kill_child_and_reap(child).await?;
    }
  }
  Ok(())
}

async fn kill_child_and_reap(child: &mut AgentChild) -> std::io::Result<()> {
  match child.try_wait() {
    Ok(Some(_)) => return Ok(()),
    Ok(None) => {}
    Err(error) if is_already_reaped(&error) => return Ok(()),
    Err(error) => return Err(error),
  }
  if let Err(error) = child.start_kill() {
    match child.try_wait() {
      Ok(Some(_)) => return Ok(()),
      Err(wait_error) if is_already_reaped(&wait_error) => return Ok(()),
      Ok(None) => return Err(error),
      Err(wait_error) => return Err(wait_error),
    }
  }
  wait_child(child).await
}

async fn wait_child(child: &mut AgentChild) -> std::io::Result<()> {
  match child.wait().await {
    Ok(_) => Ok(()),
    Err(error) if is_already_reaped(&error) => Ok(()),
    Err(error) => Err(error),
  }
}

fn is_already_reaped(error: &std::io::Error) -> bool {
  error.raw_os_error() == Some(Errno::ECHILD as i32)
}

/// A nonblocking pipe reader registered with Tokio's IO driver.
pub struct AgentPipeReader {
  fd: AsyncFd<OwnedFd>,
}

impl AgentPipeReader {
  fn new(fd: OwnedFd) -> io::Result<Self> {
    // SAFETY: `fd` owns a stable open descriptor for the entire AsyncFd lifetime.
    Ok(Self { fd: unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE)? } })
  }
}

impl AsyncRead for AgentPipeReader {
  fn poll_read(
    self: Pin<&mut Self>,
    context: &mut std::task::Context<'_>,
    buffer: &mut ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    let this = self.get_mut();
    if buffer.remaining() == 0 {
      return Poll::Ready(Ok(()));
    }
    loop {
      let mut ready = std::task::ready!(this.fd.poll_read_ready(context))?;
      let available = buffer.initialize_unfilled();
      match ready.try_io(|fd| {
        // SAFETY: `fd` is the reader's open pipe, and `available` is writable for `available.len()` bytes.
        let count = unsafe {
          libc::read(fd.get_ref().as_raw_fd(), available.as_mut_ptr().cast(), available.len())
        };
        if count < 0 { Err(io::Error::last_os_error()) } else { Ok(count as usize) }
      }) {
        Ok(Ok(count)) => {
          buffer.advance(count);
          return Poll::Ready(Ok(()));
        }
        Ok(Err(error)) if error.kind() == ErrorKind::Interrupted => continue,
        Ok(Err(error)) => return Poll::Ready(Err(error)),
        Err(_) => continue,
      }
    }
  }
}

/// A nonblocking pipe writer registered with Tokio's IO driver.
pub struct AgentPipeWriter {
  fd: Option<AsyncFd<OwnedFd>>,
}

impl AgentPipeWriter {
  fn new(fd: OwnedFd) -> io::Result<Self> {
    // SAFETY: `fd` owns a stable open descriptor for the entire AsyncFd lifetime.
    Ok(Self { fd: Some(unsafe { AsyncFd::register_with_interest(fd, Interest::WRITABLE)? }) })
  }
}

impl AsyncWrite for AgentPipeWriter {
  fn poll_write(
    self: Pin<&mut Self>,
    context: &mut std::task::Context<'_>,
    buffer: &[u8],
  ) -> Poll<io::Result<usize>> {
    let this = self.get_mut();
    if buffer.is_empty() {
      return Poll::Ready(Ok(0));
    }
    loop {
      let Some(fd) = this.fd.as_ref() else {
        return Poll::Ready(Err(io::Error::new(ErrorKind::BrokenPipe, "agent stdin is closed")));
      };
      let mut ready = std::task::ready!(fd.poll_write_ready(context))?;
      match ready.try_io(|fd| {
        // SAFETY: `fd` is the writer's open pipe, and `buffer` is readable for `buffer.len()` bytes.
        let count =
          unsafe { libc::write(fd.get_ref().as_raw_fd(), buffer.as_ptr().cast(), buffer.len()) };
        if count < 0 { Err(io::Error::last_os_error()) } else { Ok(count as usize) }
      }) {
        Ok(Ok(count)) => return Poll::Ready(Ok(count)),
        Ok(Err(error)) if error.kind() == ErrorKind::Interrupted => continue,
        Ok(Err(error)) => return Poll::Ready(Err(error)),
        Err(_) => continue,
      }
    }
  }

  fn poll_flush(
    self: Pin<&mut Self>,
    _context: &mut std::task::Context<'_>,
  ) -> Poll<io::Result<()>> {
    Poll::Ready(Ok(()))
  }

  fn poll_shutdown(
    self: Pin<&mut Self>,
    _context: &mut std::task::Context<'_>,
  ) -> Poll<io::Result<()>> {
    self.get_mut().fd.take();
    Poll::Ready(Ok(()))
  }
}

async fn read_pipe_to_end(mut pipe: Option<AgentPipeReader>) -> io::Result<Vec<u8>> {
  let mut bytes = Vec::new();
  if let Some(pipe) = pipe.as_mut() {
    pipe.read_to_end(&mut bytes).await?;
  }
  Ok(bytes)
}

fn captured_io(stdin: ChildStdin) -> io::Result<(ChildFds, ParentIo)> {
  let (child_stdin, parent_stdin) = match stdin {
    ChildStdin::Null => (devnull_fd()?, None),
    ChildStdin::Piped => piped_stdin()?,
  };
  let (child_stdout, parent_stdout) = piped_reader()?;
  let (child_stderr, parent_stderr) = piped_reader()?;
  Ok((
    ChildFds { stdin: child_stdin, stdout: child_stdout, stderr: child_stderr },
    ParentIo { stdin: parent_stdin, stdout: Some(parent_stdout), stderr: Some(parent_stderr) },
  ))
}

/// The child's read-write end and the server's write end of the named pipe at `path`, which is created when absent.
///
/// The read-write open never blocks, and the write end opens after it, so the write end finds a reader. The child's
/// own read-write end keeps the pipe from ever reporting end-of-file, so the child outlives the server's write end.
fn fifo_stdin(path: &Path) -> io::Result<(OwnedFd, Option<AgentPipeWriter>)> {
  let c_path = CString::new(path.as_os_str().as_bytes())
    .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "the input pipe path holds a NUL byte"))?;
  // SAFETY: `c_path` is a valid NUL-terminated path for the call's duration.
  if unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) } != 0 {
    let error = io::Error::last_os_error();
    if error.kind() != ErrorKind::AlreadyExists {
      return Err(error);
    }
  }
  let child_end = OpenOptions::new().read(true).write(true).open(path)?;
  let writer = open_fifo_writer(path)?;
  Ok((OwnedFd::from(child_end), Some(writer)))
}

/// Opens the write end of an existing named pipe in nonblocking mode, for a child that already holds it open.
pub fn open_fifo_writer(path: &Path) -> io::Result<AgentPipeWriter> {
  let parent_end = OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(path)?;
  set_nonblocking(parent_end.as_raw_fd())?;
  AgentPipeWriter::new(OwnedFd::from(parent_end))
}

fn piped_stdin() -> io::Result<(OwnedFd, Option<AgentPipeWriter>)> {
  let (child_read, parent_write) = pipe_pair()?;
  set_nonblocking(parent_write.as_raw_fd())?;
  Ok((child_read, Some(AgentPipeWriter::new(parent_write)?)))
}

fn piped_reader() -> io::Result<(OwnedFd, AgentPipeReader)> {
  let (parent_read, child_write) = pipe_pair()?;
  set_nonblocking(parent_read.as_raw_fd())?;
  Ok((child_write, AgentPipeReader::new(parent_read)?))
}

fn pipe_pair() -> io::Result<(OwnedFd, OwnedFd)> {
  let mut fds = [-1; 2];
  // SAFETY: `pipe2` fills the array with two new descriptors or returns -1.
  if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == -1 {
    return Err(io::Error::last_os_error());
  }
  // SAFETY: `fds[0]` holds an open descriptor from `pipe2` that no owner manages.
  let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
  // SAFETY: `fds[1]` holds an open descriptor from `pipe2` that no owner manages.
  let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
  Ok((ensure_fd_above_stdio(read)?, ensure_fd_above_stdio(write)?))
}

fn devnull_fd() -> io::Result<OwnedFd> {
  OpenOptions::new()
    .read(true)
    .open("/dev/null")
    // SAFETY: the descriptor comes from `into_raw_fd` on a file this code owns and does not use again.
    .and_then(|file| ensure_fd_above_stdio(unsafe { OwnedFd::from_raw_fd(file.into_raw_fd()) }))
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
  // SAFETY: `fd` is open for the call; `F_GETFL` only reads its status flags.
  let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
  if flags == -1 {
    return Err(io::Error::last_os_error());
  }
  // SAFETY: `fd` is open for the call; `F_SETFL` only sets its status flags.
  if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
    return Err(io::Error::last_os_error());
  }
  Ok(())
}

fn c_string(bytes: &[u8]) -> io::Result<CString> {
  CString::new(bytes).map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))
}

fn ensure_fd_above_stdio(fd: OwnedFd) -> io::Result<OwnedFd> {
  if fd.as_raw_fd() > libc::STDERR_FILENO {
    return Ok(fd);
  }
  duplicate_cloexec(fd.as_raw_fd(), libc::STDERR_FILENO + 1)
}

fn clone_vfork_exec(prepared: PreparedSpawn) -> io::Result<VforkOutcome> {
  let mut argv = prepared.argv.iter().map(|value| value.as_ptr()).collect::<Vec<_>>();
  let mut envp = prepared.envp.iter().map(|value| value.as_ptr()).collect::<Vec<_>>();
  let exec_paths = prepared.exec_paths.iter().map(|value| value.as_ptr()).collect::<Vec<_>>();
  argv.push(std::ptr::null());
  envp.push(std::ptr::null());
  let (report_read, report_base_write) = pipe_pair()?;
  let report_write = duplicate_cloexec(report_base_write.as_raw_fd(), 10)?;
  drop(report_base_write);
  let stack_size = 256 * 1024;
  // SAFETY: a null hint with an anonymous mapping only adds new pages; MAP_FAILED is checked below.
  let stack = unsafe {
    libc::mmap(
      std::ptr::null_mut(),
      stack_size,
      libc::PROT_READ | libc::PROT_WRITE,
      libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK,
      -1,
      0,
    )
  };
  if stack == libc::MAP_FAILED {
    return Err(io::Error::last_os_error());
  }
  // SAFETY: all-zero bits are a valid `sigset_t`; `pthread_sigmask` below writes the old mask into it.
  let mut oldmask: libc::sigset_t = unsafe { std::mem::zeroed() };
  // SAFETY: all-zero bits are a valid `sigset_t`; `sigfillset` fills it below.
  let mut all_signals: libc::sigset_t = unsafe { std::mem::zeroed() };
  // SAFETY: `all_signals` is a live local that `sigfillset` writes in full.
  if unsafe { libc::sigfillset(&mut all_signals) } == -1 {
    // SAFETY: `stack` is the mapping that `mmap` returned, and this path unmaps it once.
    unsafe { libc::munmap(stack, stack_size) };
    return Err(io::Error::last_os_error());
  }
  // SAFETY: both sets are live locals, and `SIG_BLOCK` adds to the mask and saves the old one in `oldmask`.
  let mask_result = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &all_signals, &mut oldmask) };
  if mask_result != 0 {
    // SAFETY: `stack` is still the mapping from `mmap`, since no child has been cloned yet.
    unsafe { libc::munmap(stack, stack_size) };
    return Err(io::Error::from_raw_os_error(mask_result));
  }
  let mut args = ChildSetupArgs {
    argv: argv.as_ptr(),
    envp: envp.as_ptr(),
    exec_paths: exec_paths.as_ptr(),
    exec_path_count: exec_paths.len(),
    cwd: prepared.cwd.as_ref().map_or(std::ptr::null(), |path| path.as_ptr()),
    cgroup_path: prepared.cgroup_path.as_ref().map_or(std::ptr::null(), |path| path.as_ptr()),
    cgroup_oom_score_adj: prepared.cgroup_oom_score_adj,
    stdin_fd: prepared.fds.stdin.as_raw_fd(),
    stdout_fd: prepared.fds.stdout.as_raw_fd(),
    stderr_fd: prepared.fds.stderr.as_raw_fd(),
    report_fd: report_write.as_raw_fd(),
    // SAFETY: `getpid` takes no arguments and cannot fail.
    parent_pid: unsafe { libc::getpid() },
    pdeath_signal: prepared.pdeath_signal.unwrap_or(0),
    child_nice: prepared.child_nice,
    oldmask,
  };
  let flags = libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD;
  #[cfg(test)]
  let clone_calls = 1;
  // SAFETY: the stack top is one past the mapping, which `add` allows. `CLONE_VFORK` suspends this thread until
  // the child execs or exits, so `args` and the stack stay live.
  let pid = unsafe {
    libc::clone(
      child_main,
      (stack as *mut u8).add(stack_size).cast(),
      flags,
      (&mut args as *mut ChildSetupArgs).cast(),
    )
  };
  let clone_error = io::Error::last_os_error();
  // SAFETY: `oldmask` is the mask saved by the `SIG_BLOCK` call, and a null old-set pointer is allowed.
  let restore_result =
    unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &oldmask, std::ptr::null_mut()) };
  // SAFETY: `clone` has returned, so the child has exec'd, exited or never started; none reads the stack now.
  unsafe { libc::munmap(stack, stack_size) };
  drop(report_write);
  if restore_result != 0 {
    if pid > 0 {
      // SAFETY: `pid` is the child this call cloned and has not reaped, so the signal reaches it.
      unsafe { libc::kill(pid, libc::SIGKILL) };
      reap_pid(pid as u32);
    }
    return Err(io::Error::from_raw_os_error(restore_result));
  }
  if pid == -1 {
    return Err(clone_error);
  }
  let error_number = match read_spawn_error(report_read.as_raw_fd()) {
    Ok(error_number) => error_number,
    Err(error) => {
      // SAFETY: `pid` is the child this call cloned and has not reaped, so the signal reaches it.
      unsafe { libc::kill(pid, libc::SIGKILL) };
      reap_pid(pid as u32);
      return Err(error);
    }
  };
  if let Some(error_number) = error_number {
    reap_pid(pid as u32);
    return Err(io::Error::from_raw_os_error(error_number));
  }
  Ok(VforkOutcome {
    pid: pid as u32,
    #[cfg(test)]
    clone_calls,
    #[cfg(test)]
    clone_flags: flags,
  })
}

fn duplicate_cloexec(fd: RawFd, minimum: RawFd) -> io::Result<OwnedFd> {
  // SAFETY: `F_DUPFD_CLOEXEC` takes only integers, and a closed `fd` returns -1, which is checked below.
  let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, minimum) };
  if duplicate == -1 {
    return Err(io::Error::last_os_error());
  }
  // SAFETY: `duplicate` is a new descriptor from `fcntl` that no other owner holds.
  Ok(unsafe { OwnedFd::from_raw_fd(duplicate) })
}

fn read_spawn_error(fd: RawFd) -> io::Result<Option<libc::c_int>> {
  let mut errno_bytes = [0u8; std::mem::size_of::<libc::c_int>()];
  let mut read = 0;
  while read < errno_bytes.len() {
    // SAFETY: the buffer is the unread tail of `errno_bytes`, and the length given is that tail's length.
    let count =
      unsafe { libc::read(fd, errno_bytes[read..].as_mut_ptr().cast(), errno_bytes.len() - read) };
    if count == 0 {
      return if read == 0 {
        Ok(None)
      } else {
        Err(io::Error::new(ErrorKind::UnexpectedEof, "agent spawn error pipe ended mid-errno"))
      };
    }
    if count == -1 {
      let error = io::Error::last_os_error();
      if error.kind() == ErrorKind::Interrupted {
        continue;
      }
      return Err(error);
    }
    read += count as usize;
  }
  Ok(Some(libc::c_int::from_ne_bytes(errno_bytes)))
}

extern "C" fn child_main(argument: *mut libc::c_void) -> libc::c_int {
  // SAFETY: `argument` points to the `args` that `clone_vfork_exec` passed, which stays live until exec or exit.
  let args = unsafe { &*(argument.cast::<ChildSetupArgs>()) };
  // SAFETY: the parent stays suspended until exec, so `args` and every pointer in it stay valid for the calls below.
  unsafe {
    if args.pdeath_signal != 0 {
      if libc::prctl(libc::PR_SET_PDEATHSIG, args.pdeath_signal as libc::c_ulong, 0, 0, 0) == -1 {
        report_spawn_error(args, current_errno());
      }
      if libc::getppid() != args.parent_pid {
        report_spawn_error(args, libc::EPERM);
      }
    }
    if libc::setsid() == -1 {
      report_spawn_error(args, current_errno());
    }
    if args.child_nice {
      *libc::__errno_location() = 0;
      if libc::nice(TURN_TREE_NICE) == -1 && current_errno() != 0 {
        report_spawn_error(args, current_errno());
      }
    }
    if !args.cgroup_path.is_null() {
      move_child_to_cgroup(args, args.cgroup_path);
    }
    if libc::dup2(args.stdin_fd, libc::STDIN_FILENO) == -1
      || libc::dup2(args.stdout_fd, libc::STDOUT_FILENO) == -1
      || libc::dup2(args.stderr_fd, libc::STDERR_FILENO) == -1
    {
      report_spawn_error(args, current_errno());
    }
    libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
    if libc::syscall(libc::SYS_close_range, 3u32, (args.report_fd - 1) as u32, 0u32) == -1
      || libc::syscall(libc::SYS_close_range, (args.report_fd + 1) as u32, u32::MAX, 0u32) == -1
    {
      report_spawn_error(args, current_errno());
    }
    if !args.cwd.is_null() && libc::chdir(args.cwd) == -1 {
      report_spawn_error(args, current_errno());
    }
    if libc::sigprocmask(libc::SIG_SETMASK, &args.oldmask, std::ptr::null_mut()) == -1 {
      report_spawn_error(args, current_errno());
    }
    let mut denied = false;
    let mut index = 0;
    while index < args.exec_path_count {
      libc::execve(*args.exec_paths.add(index), args.argv, args.envp);
      let error = current_errno();
      if error == libc::EACCES {
        denied = true;
      } else if error != libc::ENOENT && error != libc::ENOTDIR {
        report_spawn_error(args, error);
      }
      index += 1;
    }
    report_spawn_error(args, if denied { libc::EACCES } else { libc::ENOENT });
  }
}

/// Report `errno` to the parent over the report pipe, then end the child with status 127.
///
/// # Safety
///
/// Call only in the vfork child before exec, since `_exit` ends the calling process.
/// `args.report_fd` must be the report pipe's open write end.
unsafe fn report_spawn_error(args: &ChildSetupArgs, errno: libc::c_int) -> ! {
  // SAFETY: `errno` is a live local that `write` reads in full, and `_exit` ends the child without unwinding.
  unsafe {
    libc::write(
      args.report_fd,
      (&errno as *const libc::c_int).cast(),
      std::mem::size_of_val(&errno),
    );
    libc::_exit(127);
  }
}

/// Move the calling child into its session cgroup, then set its OOM priority, both before exec.
///
/// # Safety
///
/// Call only in the vfork child before exec, with `path` a NUL-terminated C string valid for the call.
unsafe fn move_child_to_cgroup(args: &ChildSetupArgs, path: *const libc::c_char) {
  // SAFETY: `path` meets this function's NUL-terminated contract, and so does `SELF_OOM_SCORE_ADJ_PATH`, a `CStr`.
  unsafe {
    write_decimal_to_file(args, path, libc::getpid() as u32);
    write_decimal_to_file(args, SELF_OOM_SCORE_ADJ_PATH.as_ptr(), args.cgroup_oom_score_adj as u32);
  }
}

/// Write `value` in decimal to the file at `path`. A failure reports to the parent: pre-exec code allocates nothing.
///
/// # Safety
///
/// Call only in the vfork child before exec, with `path` a NUL-terminated C string valid for the call.
unsafe fn write_decimal_to_file(args: &ChildSetupArgs, path: *const libc::c_char, mut value: u32) {
  // SAFETY: `path` meets this function's contract, `fd` is open past the check, and `write` stays inside `digits`.
  unsafe {
    let fd = libc::open(path, libc::O_WRONLY | libc::O_CLOEXEC);
    if fd == -1 {
      report_spawn_error(args, current_errno());
    }
    let mut digits = [0u8; 10];
    let mut start = digits.len();
    loop {
      start -= 1;
      digits[start] = b'0' + (value % 10) as u8;
      value /= 10;
      if value == 0 {
        break;
      }
    }
    let count = libc::write(fd, digits[start..].as_ptr().cast(), digits.len() - start);
    let write_error = if count < 0 {
      Some(current_errno())
    } else if count as usize != digits.len() - start {
      Some(libc::EIO)
    } else {
      None
    };
    libc::close(fd);
    if let Some(errno) = write_error {
      report_spawn_error(args, errno);
    }
  }
}

/// Read the calling thread's errno.
///
/// # Safety
///
/// Call on the thread whose libc call failed, before another call on that thread changes errno.
unsafe fn current_errno() -> libc::c_int {
  // SAFETY: `__errno_location` returns the calling thread's errno, which is valid to read.
  unsafe { *libc::__errno_location() }
}

fn reap_process(pid: u32, sender: Sender<Option<Result<libc::c_int, libc::c_int>>>) {
  let mut status = 0;
  loop {
    // SAFETY: `status` is a live local that `waitpid` writes, and a pid that names no child fails with ECHILD.
    let result = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
    if result == pid as libc::pid_t {
      sender.send_replace(Some(Ok(status)));
      return;
    }
    let error = io::Error::last_os_error();
    if error.kind() == ErrorKind::Interrupted {
      continue;
    }
    let errno = error.raw_os_error().expect("waitpid errors have an OS errno");
    tracing::error!(target: AGENTS_LOG_TARGET, pid, error = %error, "agent_child_wait_failed");
    sender.send_replace(Some(Err(errno)));
    return;
  }
}

fn reap_pid(pid: u32) {
  let mut status = 0;
  loop {
    // SAFETY: `status` is a live local that `waitpid` writes, and a pid that names no child fails with ECHILD.
    let result = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
    if result == pid as libc::pid_t {
      return;
    }
    let error = io::Error::last_os_error();
    if error.kind() == ErrorKind::Interrupted {
      continue;
    }
    tracing::warn!(target: AGENTS_LOG_TARGET, pid, error = %error, "agent_child_reap_failed");
    return;
  }
}

fn apply_turn_tree_limits(pid: u32, cgroup: Option<&mut SessionCgroup>) {
  if let Some(cgroup) = cgroup {
    cgroup::move_process_to_cgroup(pid, cgroup);
  }
  // SAFETY: `setpriority` takes no pointer, so no argument can make the call unsound; errno is read below.
  let result = unsafe { libc::setpriority(libc::PRIO_PROCESS, pid, TURN_TREE_NICE) };
  if result == -1 {
    let error = io::Error::last_os_error();
    tracing::warn!(target: AGENTS_LOG_TARGET, pid, error = %error, "turn_tree_nice_failed");
  }
}

/// Pin `pid_start`, then await the owner callback. A callback error terminates and reaps the child.
pub async fn pin_identity_and_on_spawn<E, F, Fut>(
  mut spawned: SpawnedChild,
  on_spawn: F,
) -> Result<(SpawnedChild, ProcessIdentity), E>
where
  F: FnOnce(ProcessIdentity) -> Fut,
  Fut: Future<Output = Result<(), E>>,
{
  let pid = spawned.child.id().expect("spawned child has a process id");
  let identity = identity::pin_process_identity(pid);
  if let Err(error) = on_spawn(identity.clone()).await {
    if let Err(terminate_error) = terminate_child(&mut spawned.child).await {
      tracing::warn!(target: AGENTS_LOG_TARGET, pid, error = %terminate_error, "backend_terminate_timeout");
    }
    return Err(error);
  }
  Ok((spawned, identity))
}

pub(crate) async fn wait_until_stopped(child: &mut AgentChild) -> io::Result<()> {
  let pid = child.id().expect("spawned child has a process id");
  let process = Pid::from_raw(i32::try_from(pid).expect("process id fits pid_t"));
  let deadline = Instant::now() + Duration::from_secs(30);
  loop {
    match waitpid(process, Some(WaitPidFlag::WUNTRACED | WaitPidFlag::WNOHANG)) {
      Ok(WaitStatus::Stopped(_, _)) => return Ok(()),
      Ok(WaitStatus::StillAlive | WaitStatus::Continued(_)) => {}
      Ok(status) => {
        return Err(io::Error::other(format!(
          "spawn gate child ended before stopping: {status:?}"
        )));
      }
      Err(Errno::EINTR) => continue,
      Err(error) => return Err(io::Error::from_raw_os_error(error as i32)),
    }
    if Instant::now() >= deadline {
      return Err(io::Error::new(ErrorKind::TimedOut, "spawn gate child did not stop within 30 s"));
    }
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
}

pub(crate) fn continue_stopped_child(pid: u32) -> io::Result<()> {
  let process = Pid::from_raw(i32::try_from(pid).expect("process id fits pid_t"));
  nix::sys::signal::kill(process, Signal::SIGCONT)
    .map_err(|error| io::Error::from_raw_os_error(error as i32))
}

/// Read and parse each complete NDJSON stream line, awaiting the caller for every valid event.
pub async fn iter_ndjson_events<R, F, Fut>(reader: &mut R, mut on_event: F) -> io::Result<()>
where
  R: AsyncBufRead + Unpin,
  F: FnMut(Value) -> Fut,
  Fut: Future<Output = io::Result<()>>,
{
  let mut line = Vec::new();
  loop {
    line.clear();
    if reader.read_until(b'\n', &mut line).await? == 0 {
      return Ok(());
    }
    if let Some(event) = parse_backend_line(&line) {
      on_event(event).await?;
    }
  }
}

/// Parse one line of the backend's NDJSON stream. An empty or ASCII-whitespace line and a line that is not JSON read
/// as `None`. A line that is not JSON is logged under `backend_line_not_json`. A line of invalid UTF-8 is parsed
/// lossily first, and the repaired event is returned when the repair parses.
pub fn parse_backend_line(line: &[u8]) -> Option<Value> {
  parse_ndjson_line(line, LineStream::Backend)
}

/// Parse one line of a recorded raw log. Its contract is `parse_backend_line`'s, under `raw_line_not_json`.
pub fn parse_raw_line(line: &[u8]) -> Option<Value> {
  parse_ndjson_line(line, LineStream::RawLog)
}

/// The stream a line came from, which selects the log event that reports a line that is not JSON.
#[derive(Clone, Copy)]
enum LineStream {
  /// The backend's live stdout.
  Backend,
  /// The raw log a producer wrote.
  RawLog,
}

fn parse_ndjson_line(line: &[u8], stream: LineStream) -> Option<Value> {
  match charliebot_core::ndjson::parse_line(line)? {
    Ok(event) => Some(event),
    Err(error) => {
      log_not_json(stream, &error);
      None
    }
  }
}

fn log_not_json(stream: LineStream, error: &serde_json::Error) {
  match stream {
    LineStream::Backend => {
      tracing::debug!(target: AGENTS_LOG_TARGET, error = %error, "backend_line_not_json")
    }
    LineStream::RawLog => {
      tracing::debug!(target: AGENTS_LOG_TARGET, error = %error, "raw_line_not_json")
    }
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::time::Duration;

  use super::*;

  struct ProcessGroupGuard {
    process_group: i32,
    armed: bool,
  }

  impl ProcessGroupGuard {
    fn new(pid: u32) -> Self {
      Self { process_group: i32::try_from(pid).unwrap(), armed: true }
    }

    fn disarm(&mut self) {
      self.armed = false;
    }
  }

  impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
      // SAFETY: `kill` takes a negated process-group id and a signal, and no pointer, so it reads no memory.
      if self.armed && unsafe { libc::kill(-self.process_group, libc::SIGKILL) } == -1 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
          eprintln!("could not kill test process group {}: {error}", self.process_group);
        }
      }
    }
  }

  fn temp_cgroup(root: &Path) -> (PathBuf, PathBuf) {
    let base = root.join("user@1001.service");
    let slice = charliebot_core::cgroup::agents_slice_dir(&base);
    fs::create_dir_all(&slice).unwrap();
    fs::write(slice.join("cgroup.subtree_control"), "").unwrap();
    let path = slice.join("charliebot-sess-test1234");
    fs::create_dir(&path).unwrap();
    // The control files the kernel publishes for a cgroup, which the fake tree must carry.
    for name in [
      "cgroup.procs",
      "cgroup.threads",
      "cgroup.subtree_control",
      "memory.max",
      "memory.swap.max",
      "pids.max",
    ] {
      fs::write(path.join(name), "").unwrap();
    }
    let procs = path.join("cgroup.procs");
    (base, procs)
  }

  async fn stop_child(child: &mut AgentChild, guard: &mut ProcessGroupGuard) {
    // SAFETY: `kill` takes a negated process-group id and a signal, and no pointer, so it reads no memory.
    assert_ne!(unsafe { libc::kill(-guard.process_group, libc::SIGKILL) }, -1);
    child.wait().await.unwrap();
    guard.disarm();
  }

  fn spec(program: &str, args: &[&str], base: &Path) -> SpawnSpec {
    SpawnSpec::new(
      program,
      args.iter().map(OsString::from).collect(),
      None,
      HashMap::new(),
      None,
      SessionCgroupConfig {
        base_dir: base.to_path_buf(),
        memory_max_mb: 0,
        swap_max_mb: 0,
        tasks_max: 0,
        enable_cpu_weight: false,
        enable_io_weight: false,
      },
    )
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn raw_log_spawn_inherits_append_files_and_session() {
    let root = tempfile::tempdir().unwrap();
    let raw = root.path().join("agent.raw.ndjson");
    let stderr = root.path().join("agent.stderr.log");
    fs::write(&raw, b"old\n").unwrap();
    let mut spawned = spawn_raw_log(
      &spec(
        "/bin/sh",
        &["-c", "printf '%s ' \"$$\"; ps -o sid= -p $$; printf 'err\\n' >&2"],
        root.path(),
      ),
      &raw,
      &stderr,
      RawStdin::Null,
      |_| (),
    )
    .await
    .unwrap()
    .0;
    let pid = spawned.child.id().unwrap();
    assert_eq!(spawned.child.wait().await.unwrap().code(), Some(0));
    let raw_text = fs::read_to_string(&raw).unwrap();
    assert!(raw_text.starts_with("old\n"));
    let ids = raw_text
      .lines()
      .nth(1)
      .unwrap()
      .split_whitespace()
      .map(|value| value.parse::<u32>().unwrap())
      .collect::<Vec<_>>();
    assert_eq!(ids, [pid, pid]);
    assert_eq!(fs::read(&stderr).unwrap(), b"err\n");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn piped_spawn_returns_both_streams() {
    let root = tempfile::tempdir().unwrap();
    let mut spawned = spawn_one_shot(
      &spec("/bin/sh", &["-c", "printf 'out\\n'; printf 'err\\n' >&2"], root.path()),
      Some(Signal::SIGKILL),
    )
    .await
    .unwrap();
    let mut stdout = spawned.child.stdout.take().unwrap();
    let mut stderr = spawned.child.stderr.take().unwrap();
    let mut out_bytes = Vec::new();
    let mut err_bytes = Vec::new();
    stdout.read_to_end(&mut out_bytes).await.unwrap();
    stderr.read_to_end(&mut err_bytes).await.unwrap();
    assert_eq!(spawned.child.wait().await.unwrap().code(), Some(0));
    assert_eq!(out_bytes, b"out\n");
    assert_eq!(err_bytes, b"err\n");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn parent_death_spawn_uses_one_shared_vm_vfork_clone() {
    let root = tempfile::tempdir().unwrap();
    let mut command =
      spec("/bin/sh", &["-c", "while [ ! -e release ]; do /bin/sleep 0.01; done"], root.path());
    command.env.insert("PATH".into(), "/bin:/usr/bin".into());
    command.cwd = Some(root.path().to_path_buf());
    let mut spawned = spawn_one_shot(&command, Some(Signal::SIGKILL)).await.unwrap();
    let pid = spawned.child.id().unwrap();

    assert_eq!(spawned.child.clone_calls, 1);
    assert_eq!(
      spawned.child.clone_flags & (libc::CLONE_VM | libc::CLONE_VFORK),
      libc::CLONE_VM | libc::CLONE_VFORK
    );
    // SAFETY: `getsid` takes a pid and no pointer, so it reads no memory.
    assert_eq!(unsafe { libc::getsid(pid as libc::pid_t) }, pid as libc::pid_t);
    fs::write(root.path().join("release"), "").unwrap();
    assert_eq!(spawned.child.wait().await.unwrap().code(), Some(0));
  }

  #[tokio::test]
  async fn child_side_spawn_creates_the_session_cgroup_again_when_the_sweep_removed_it() {
    let base = tempfile::tempdir().unwrap();
    let slice = charliebot_core::cgroup::agents_slice_dir(base.path());
    fs::create_dir_all(&slice).unwrap();
    fs::write(slice.join("cgroup.subtree_control"), "").unwrap();
    let config = SessionCgroupConfig {
      base_dir: base.path().to_path_buf(),
      memory_max_mb: 64,
      swap_max_mb: 32,
      tasks_max: 0,
      enable_cpu_weight: false,
      enable_io_weight: false,
    };
    let spec = SpawnSpec::new(
      "/bin/sleep",
      ["30"].into_iter().map(OsString::from).collect(),
      None,
      HashMap::new(),
      Some("abcd1234-session".into()),
      config,
    );
    let cgroup = spec.prepare_cgroup().unwrap();
    let path = cgroup.as_ref().unwrap().path.clone();
    // The startup sweep removes the empty cgroup between its creation and the child's attach.
    fs::remove_dir_all(&path).unwrap();

    let mut spawned =
      spawn_in_prepared_cgroup(&spec, None, ChildStdin::Null, SpawnSetup::ChildSideCgroup, cgroup)
        .await
        .unwrap();

    assert!(path.is_dir());
    assert!(spawned.cgroup.is_some());
    spawned.child.kill().await.unwrap();
    spawned.child.wait().await.unwrap();
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn spawn_applies_nice_and_moves_into_the_session_cgroup_parent_side() {
    let root = tempfile::tempdir().unwrap();
    let (base, procs) = temp_cgroup(root.path());
    let spec = SpawnSpec::new(
      "/bin/sleep",
      ["30"].into_iter().map(OsString::from).collect(),
      None,
      HashMap::new(),
      Some("test1234-session".into()),
      SessionCgroupConfig {
        base_dir: base,
        memory_max_mb: 64,
        swap_max_mb: 32,
        tasks_max: 0,
        enable_cpu_weight: false,
        enable_io_weight: false,
      },
    );
    let mut spawned = spawn_one_shot(&spec, Some(Signal::SIGKILL)).await.unwrap();
    let pid = spawned.child.id().unwrap();
    assert_eq!(fs::read_to_string(procs).unwrap(), format!("{pid}\n"));
    assert!(spawned.cgroup.is_some());
    // SAFETY: `getpriority` takes a pid and no pointer, so it reads no memory.
    let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid) };
    spawned.child.kill().await.unwrap();
    spawned.child.wait().await.unwrap();
    assert_eq!(nice, 10);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn shared_opencode_server_keeps_the_test_nice_and_stays_outside_the_session_cgroup() {
    let root = tempfile::tempdir().unwrap();
    let (base, procs) = temp_cgroup(root.path());
    let spec = SpawnSpec::new(
      "/bin/sleep",
      ["30"].into_iter().map(OsString::from).collect(),
      None,
      HashMap::new(),
      None,
      SessionCgroupConfig {
        base_dir: base,
        memory_max_mb: 0,
        swap_max_mb: 0,
        tasks_max: 0,
        enable_cpu_weight: false,
        enable_io_weight: false,
      },
    );
    let mut spawned =
      spawn_with_setup(&spec, Some(Signal::SIGKILL), ChildStdin::Null, SpawnSetup::None)
        .await
        .unwrap();
    let pid = spawned.child.id().unwrap();
    let mut guard = ProcessGroupGuard::new(pid);
    // SAFETY: `getpriority` takes a pid, where 0 means this process, and no pointer, so it reads no memory.
    let own_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
    // SAFETY: `getpriority` takes a pid and no pointer, so it reads no memory.
    let child_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid) };
    // SAFETY: `getsid` takes a pid and no pointer, so it reads no memory.
    let child_session = unsafe { libc::getsid(pid as i32) };
    let cgroup_procs = fs::read_to_string(procs).unwrap();
    assert_eq!(child_nice, own_nice);
    assert_eq!(child_session, pid as i32);
    assert_eq!(cgroup_procs, "");
    stop_child(&mut spawned.child, &mut guard).await;
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn opencode_one_shot_uses_its_session_cgroup() {
    let root = tempfile::tempdir().unwrap();
    let (base, procs) = temp_cgroup(root.path());
    let spec = SpawnSpec::new(
      "/bin/sleep",
      ["30"].into_iter().map(OsString::from).collect(),
      None,
      HashMap::new(),
      Some("test1234-session".into()),
      SessionCgroupConfig {
        base_dir: base,
        memory_max_mb: 64,
        swap_max_mb: 0,
        tasks_max: 16,
        enable_cpu_weight: false,
        enable_io_weight: false,
      },
    );
    let mut spawned = spawn_one_shot(&spec, Some(Signal::SIGKILL)).await.unwrap();
    let pid = spawned.child.id().unwrap();
    let mut guard = ProcessGroupGuard::new(pid);
    // SAFETY: `getpriority` takes a pid and no pointer, so it reads no memory.
    let child_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid) };
    // SAFETY: `getsid` takes a pid and no pointer, so it reads no memory.
    let child_session = unsafe { libc::getsid(pid as i32) };
    let cgroup_procs = fs::read_to_string(procs).unwrap();
    assert_eq!(cgroup_procs, format!("{pid}\n"));
    assert_eq!(child_nice, 10);
    assert_eq!(child_session, pid as i32);
    stop_child(&mut spawned.child, &mut guard).await;
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn codex_one_shot_uses_its_session_cgroup() {
    let root = tempfile::tempdir().unwrap();
    let (base, procs) = temp_cgroup(root.path());
    let spec = SpawnSpec::new(
      "/bin/sleep",
      ["30"].into_iter().map(OsString::from).collect(),
      None,
      HashMap::new(),
      Some("test1234-session".into()),
      SessionCgroupConfig {
        base_dir: base,
        memory_max_mb: 64,
        swap_max_mb: 0,
        tasks_max: 16,
        enable_cpu_weight: false,
        enable_io_weight: false,
      },
    );
    let mut spawned = spawn_one_shot(&spec, None).await.unwrap();
    let pid = spawned.child.id().unwrap();
    let mut guard = ProcessGroupGuard::new(pid);
    // SAFETY: `getpriority` takes a pid and no pointer, so it reads no memory.
    let child_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid) };
    // SAFETY: `getsid` takes a pid and no pointer, so it reads no memory.
    let child_session = unsafe { libc::getsid(pid as i32) };
    let cgroup_procs = fs::read_to_string(procs).unwrap();
    assert_eq!(cgroup_procs, format!("{pid}\n"));
    assert_eq!(child_nice, 10);
    assert_eq!(child_session, pid as i32);
    stop_child(&mut spawned.child, &mut guard).await;
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn claude_one_shot_applies_nice_and_session_cgroup_before_exec() {
    let root = tempfile::tempdir().unwrap();
    let (base, procs) = temp_cgroup(root.path());
    // SAFETY: `getpriority` takes a pid, where 0 means this process, and no pointer, so it reads no memory.
    let own_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
    let expected_nice = (own_nice + TURN_TREE_NICE).min(19);
    let script =
      r#"printf '%s\n' "$(ps -o ni= -p $$ | tr -d ' ')" "$(cat "$CGROUP_PROCS")"; read -r line"#;
    let env = HashMap::from([
      (OsString::from("CGROUP_PROCS"), procs.as_os_str().to_os_string()),
      (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
    ]);
    let spec = SpawnSpec::new(
      "/bin/sh",
      ["-c", script].into_iter().map(OsString::from).collect(),
      None,
      env,
      Some("test1234-session".into()),
      SessionCgroupConfig {
        base_dir: base,
        memory_max_mb: 64,
        swap_max_mb: 0,
        tasks_max: 16,
        enable_cpu_weight: false,
        enable_io_weight: false,
      },
    );
    let mut child = spawn_with_setup(&spec, None, ChildStdin::Piped, SpawnSetup::ChildSideTurnTree)
      .await
      .unwrap()
      .child;
    let pid = child.id().unwrap();
    let mut guard = ProcessGroupGuard::new(pid);
    let mut stdout = tokio::io::BufReader::new(child.stdout.take().unwrap());
    let mut recorded_nice = String::new();
    let mut recorded_cgroup = String::new();
    stdout.read_line(&mut recorded_nice).await.unwrap();
    stdout.read_line(&mut recorded_cgroup).await.unwrap();
    // SAFETY: `getpriority` takes a pid and no pointer, so it reads no memory.
    let child_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid) };
    // SAFETY: `getsid` takes a pid and no pointer, so it reads no memory.
    let child_session = unsafe { libc::getsid(pid as i32) };
    let cgroup_procs = fs::read_to_string(procs).unwrap();
    assert_eq!(recorded_nice.trim().parse::<i32>().unwrap(), expected_nice);
    assert_eq!(recorded_cgroup.trim(), pid.to_string());
    assert_eq!(child_nice, expected_nice);
    assert_eq!(child_session, pid as i32);
    // The child side writes its own pid, without the newline a control-file write carries.
    assert_eq!(cgroup_procs, pid.to_string());
    stop_child(&mut child, &mut guard).await;
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn claude_compaction_keeps_its_nice_and_enters_the_session_cgroup_before_exec() {
    let root = tempfile::tempdir().unwrap();
    let (base, procs) = temp_cgroup(root.path());
    // SAFETY: `getpriority` takes a pid, where 0 means this process, and no pointer, so it reads no memory.
    let own_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
    assert!(own_nice < 19, "test process nice must be below 19, got {own_nice}");
    let script =
      r#"printf '%s\n' "$(ps -o ni= -p $$ | tr -d ' ')" "$(cat "$CGROUP_PROCS")"; read -r line"#;
    let env = HashMap::from([
      (OsString::from("CGROUP_PROCS"), procs.as_os_str().to_os_string()),
      (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
    ]);
    let spec = SpawnSpec::new(
      "/bin/sh",
      ["-c", script].into_iter().map(OsString::from).collect(),
      None,
      env,
      Some("test1234-session".into()),
      SessionCgroupConfig {
        base_dir: base,
        memory_max_mb: 64,
        swap_max_mb: 0,
        tasks_max: 16,
        enable_cpu_weight: false,
        enable_io_weight: false,
      },
    );
    let mut child = spawn_with_setup(&spec, None, ChildStdin::Piped, SpawnSetup::ChildSideCgroup)
      .await
      .unwrap()
      .child;
    let pid = child.id().unwrap();
    let mut guard = ProcessGroupGuard::new(pid);
    let mut stdout = tokio::io::BufReader::new(child.stdout.take().unwrap());
    let mut recorded_nice = String::new();
    let mut recorded_cgroup = String::new();
    stdout.read_line(&mut recorded_nice).await.unwrap();
    stdout.read_line(&mut recorded_cgroup).await.unwrap();
    // SAFETY: `getpriority` takes a pid and no pointer, so it reads no memory.
    let child_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid) };
    // SAFETY: `getsid` takes a pid and no pointer, so it reads no memory.
    let child_session = unsafe { libc::getsid(pid as i32) };
    let cgroup_procs = fs::read_to_string(procs).unwrap();
    assert_eq!(recorded_nice.trim().parse::<i32>().unwrap(), own_nice);
    assert_eq!(recorded_cgroup.trim(), pid.to_string());
    assert_eq!(child_nice, own_nice);
    assert_eq!(child_session, pid as i32);
    // The child side writes its own pid, without the newline a control-file write carries.
    assert_eq!(cgroup_procs, pid.to_string());
    stop_child(&mut child, &mut guard).await;
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn one_shot_uses_null_stdin_and_piped_output() {
    let root = tempfile::tempdir().unwrap();
    let mut spawned = spawn_one_shot(
      &spec(
        "/bin/sh",
        &[
          "-c",
          "if read line; then printf 'input\\n'; else printf 'eof\\n'; fi; printf 'err\\n' >&2",
        ],
        root.path(),
      ),
      None,
    )
    .await
    .unwrap();
    let mut stdout = spawned.child.stdout.take().unwrap();
    let mut stderr = spawned.child.stderr.take().unwrap();
    let mut out_bytes = Vec::new();
    let mut err_bytes = Vec::new();
    stdout.read_to_end(&mut out_bytes).await.unwrap();
    stderr.read_to_end(&mut err_bytes).await.unwrap();
    assert_eq!(spawned.child.wait().await.unwrap().code(), Some(0));
    assert_eq!(out_bytes, b"eof\n");
    assert_eq!(err_bytes, b"err\n");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn pins_identity_before_awaiting_on_spawn_callback() {
    let root = tempfile::tempdir().unwrap();
    let spawned = spawn_one_shot(&spec("/bin/sleep", &["30"], root.path()), Some(Signal::SIGKILL))
      .await
      .unwrap();
    let pid = spawned.child.id().unwrap();
    let (mut spawned, pinned) = pin_identity_and_on_spawn(spawned, |identity| async move {
      let stat = identity::read_pid_stat(identity.pid).unwrap();
      assert_eq!(identity.pid, pid);
      assert_eq!(identity.pid_start.as_deref(), Some(stat.pid_start.as_str()));
      Ok::<(), io::Error>(())
    })
    .await
    .unwrap();
    assert_eq!(pinned.pid, pid);
    terminate_child(&mut spawned.child).await.unwrap();
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn callback_failure_terminates_the_child() {
    let root = tempfile::tempdir().unwrap();
    let spawned = spawn_one_shot(&spec("/bin/sleep", &["30"], root.path()), Some(Signal::SIGKILL))
      .await
      .unwrap();
    let pid = spawned.child.id().unwrap();
    let result = pin_identity_and_on_spawn(spawned, |_| async { Err("callback failed") }).await;
    assert!(matches!(result, Err("callback failed")));
    assert!(identity::read_pid_stat(pid).is_none());
  }

  #[tokio::test]
  async fn stdout_reader_skips_blank_and_malformed_lines() {
    let data = b"{\"type\":\"result\"}\n\nnot json\n{\"usage\":NaN}\n";
    let mut reader = tokio::io::BufReader::new(&data[..]);
    let mut events = Vec::new();
    iter_ndjson_events(&mut reader, |event| {
      events.push(event);
      async { Ok(()) }
    })
    .await
    .unwrap();
    assert_eq!(events, [serde_json::json!({"type":"result"})]);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn wait_timeout_kills_the_process_group() {
    let root = tempfile::tempdir().unwrap();
    let mut child =
      spawn_one_shot(&spec("/bin/sleep", &["30"], root.path()), Some(Signal::SIGKILL))
        .await
        .unwrap()
        .child;
    let pid = child.id().unwrap();
    let stderr_task = tokio::spawn(async { tokio::time::sleep(Duration::from_secs(60)).await });
    let result = super::super::kill::wait_or_kill_group(
      child.wait(),
      Some(Duration::from_millis(10)),
      pid,
      stderr_task,
    )
    .await;
    assert!(result.is_err());
    let code = charliebot_core::proc_status::code_of(child.wait().await.unwrap())
      .expect("an exit status has a code or signal");
    assert_eq!(code, -libc::SIGKILL);
  }

  async fn shell(args: &[&str]) -> AgentChild {
    let spec = SpawnSpec::new(
      "/bin/sh",
      args.iter().map(OsString::from).collect(),
      None,
      HashMap::new(),
      None,
      SessionCgroupConfig::disabled(),
    );
    spawn_with_setup(&spec, None, ChildStdin::Null, SpawnSetup::None).await.unwrap().child
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn terminate_stops_the_spawned_process_group() {
    let mut child = shell(&["-c", "exec /bin/sleep 30"]).await;
    terminate_child(&mut child).await.unwrap();
    assert!(child.try_wait().unwrap().is_some());
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn terminate_reaps_a_child_that_exited_before_its_group_signal() {
    let mut child = shell(&["-c", "exit 0"]).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    terminate_child(&mut child).await.unwrap();
    match child.try_wait() {
      Ok(Some(_)) => {}
      Err(error) if is_already_reaped(&error) => {}
      status => panic!("the exited child was not reaped: {status:?}"),
    }
  }
}
