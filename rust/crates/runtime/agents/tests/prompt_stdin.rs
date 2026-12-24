//! A prompt that a spawn writes to its child's stdin reaches the child when the runtime stalls right after the spawn.

use std::collections::HashMap;
use std::fs;
use std::task::Poll;
use std::time::Duration;

use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::spawn::{
  ChildStdin, SpawnSetup, SpawnSpec, SpawnedChild, spawn_with_setup,
};
use tokio::runtime::Builder;

/// A stub CLI that reads stdin for up to 3 s, then exits 1 when nothing arrived, as the `claude` CLI does.
const STDIN_WAIT_SCRIPT: &str =
  "timeout 3 cat > \"$OUT\"; if [ -s \"$OUT\" ]; then exit 0; else exit 1; fi";

/// Spawns the stub with `payload` as its prompt. The runtime then stalls for 5 s after the spawn's first poll, before
/// anything else polls it, while the clone runs and the child starts reading its stdin. Returns the stub's exit code
/// and the bytes it read from stdin.
fn spawn_past_a_runtime_stall(payload: &[u8]) -> (Option<i32>, Vec<u8>) {
  let root = tempfile::tempdir().unwrap();
  let out = root.path().join("stdin.bin");
  let base = root.path().join("user@1001.service");
  fs::create_dir(&base).unwrap();
  let spec = SpawnSpec::new(
    "/bin/sh",
    vec!["-c".into(), STDIN_WAIT_SCRIPT.into()],
    Some(root.path().to_path_buf()),
    HashMap::from([
      ("PATH".into(), "/usr/bin:/bin".into()),
      ("OUT".into(), out.as_os_str().to_owned()),
    ]),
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
  let runtime = Builder::new_current_thread().enable_all().build().unwrap();
  runtime.block_on(async {
    let mut spawn = Box::pin(spawn_with_setup(
      &spec,
      None,
      ChildStdin::Prompt(payload.to_vec()),
      SpawnSetup::None,
    ));
    // Poll the spawn once. Its clone runs on the blocking pool and can end before this poll reads the handle, so the
    // spawn can already be done; take either outcome and leave it alone until after the stall.
    let first = std::future::poll_fn(|cx| Poll::Ready(spawn.as_mut().poll(cx))).await;
    eprintln!(
      "prompt_stdin: the spawn's first poll answered {}",
      if first.is_pending() { "pending" } else { "ready" }
    );
    // The runtime stalls here while the clone runs and the child starts reading its stdin.
    std::thread::sleep(Duration::from_secs(5));
    let spawned = match first {
      Poll::Ready(result) => result,
      Poll::Pending => spawn.await,
    };
    let SpawnedChild { mut child, prompt, .. } = spawned.unwrap();
    let (_, written) = prompt.expect("a prompt spawn returns its prompt write").finish().await;
    written.unwrap();
    let status = child.wait().await.unwrap();
    (status.code(), fs::read(&out).unwrap())
  })
}

#[test]
#[ignore = "integration"]
fn a_prompt_spawn_delivers_its_prompt_past_a_runtime_stall() {
  let (exit_code, read) = spawn_past_a_runtime_stall(b"review this run\n");
  assert_eq!(exit_code, Some(0));
  assert_eq!(read, b"review this run\n");
}

#[test]
#[ignore = "integration"]
fn a_prompt_larger_than_the_pipe_buffer_arrives_whole_past_a_runtime_stall() {
  let mut payload = vec![b'x'; 300_000];
  payload.push(b'\n');
  let (exit_code, read) = spawn_past_a_runtime_stall(&payload);
  assert_eq!(exit_code, Some(0));
  assert_eq!(read, payload);
}
