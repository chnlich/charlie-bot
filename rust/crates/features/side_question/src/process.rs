//! The fork's process: the question on stdin, its output read to the end, and its process group ended when the call
//! is given up.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::kill::kill_process_group;
use charliebot_agents::transport::spawn::{
  ChildStdin, SpawnSetup, SpawnSpec, SpawnedChild, spawn_with_setup,
};
use charliebot_services::backend::SideCommand;
use nix::sys::signal::Signal;

/// The longest one side question runs.
pub const TIMEOUT: Duration = Duration::from_secs(600);

/// Ends the fork's process group when the call that owns it is dropped before the process ended: the page closed the
/// request, or the call timed out.
struct GroupGuard(Option<u32>);

impl Drop for GroupGuard {
  fn drop(&mut self) {
    if let Some(pid) = self.0 {
      kill_process_group(pid, Signal::SIGKILL);
    }
  }
}

/// Runs the fork to its end and returns its stdout.
pub async fn run(
  command: SideCommand,
  cwd: PathBuf,
  question: String,
  cgroup: SessionCgroupConfig,
  timeout: Duration,
) -> anyhow::Result<String> {
  let (program, args) = command.argv.split_first().context("the fork has no program")?;
  let spec = SpawnSpec::new(
    program,
    args.iter().map(OsString::from).collect(),
    Some(cwd),
    command
      .env
      .iter()
      .map(|(name, value)| (OsString::from(name), OsString::from(value)))
      .collect::<HashMap<_, _>>(),
    // No session cgroup: a memory limit that the fork reached there would kill the session's running turn too.
    None,
    cgroup,
  );
  // The spawn runs in a task of its own, so a call dropped before the spawn returns still ends the fork: the task
  // then drops its result, and the guard with it.
  let (SpawnedChild { child, prompt, .. }, mut guard) = tokio::spawn(async move {
    let spawned = spawn_with_setup(
      &spec,
      None,
      ChildStdin::Prompt(question.into_bytes()),
      SpawnSetup::ChildSideTurnTree,
    )
    .await?;
    let guard = GroupGuard(Some(spawned.child.id().context("the fork exposed no process id")?));
    anyhow::Ok((spawned, guard))
  })
  .await
  .context("the fork's spawn task failed")??;
  let prompt = prompt.context("the fork's spawn did not start its prompt write")?;
  let output = tokio::time::timeout(timeout, child.wait_with_output())
    .await
    .context("the side question ran past its time limit")??;
  guard.0 = None;
  let (_, written) = prompt.finish().await;
  if !output.status.success() {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    // A result event carries the CLI's own reason, so the caller reads it from the output.
    if stdout.contains("\"type\":\"result\"") || stdout.contains("\"type\":\"turn.failed\"") {
      return Ok(stdout.into_owned());
    }
    bail!("the fork exited with {}: {}", output.status, stderr.trim());
  }
  written.context("writing the question to the fork failed")?;
  Ok(String::from_utf8(output.stdout)?)
}
