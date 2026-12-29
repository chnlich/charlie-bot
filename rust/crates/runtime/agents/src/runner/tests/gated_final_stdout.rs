use super::*;
use tokio::sync::oneshot;

#[tokio::test]
#[ignore = "integration"]
async fn gated_final_stdout_child_waits_until_spawn_callback_finishes() {
  let root = tempfile::tempdir().unwrap();
  let marker = root.path().join("final-stdout-started");
  let runner = AgentRunner::new(
    "shell",
    Box::new(FinalStdoutShell::new("touch \"$MARKER\"; printf 'answer'", None, None)),
    LaunchArgs {
      log_dir: Some(root.path().join("logs")),
      extra_flags: Vec::new(),
      buffer_limit: None,
      instructions_content: None,
      instructions_file: None,
      resume_session_id: None,
      cgroup_session_id: None,
      remote_launch: None,
      backend_kwargs: serde_json::Map::new(),
      manager_turn: false,
    },
  );
  let mut request = test_request(
    "prompt".to_string(),
    root.path().to_path_buf(),
    Env::from([
      ("PATH".to_string(), "/bin".to_string()),
      ("MARKER".to_string(), marker.to_string_lossy().into_owned()),
    ]),
    root.path().join("cgroups"),
  );
  request.gate_child_until_on_spawn();
  let login = Arc::new(tokio::sync::RwLock::new(()));
  request.spawn_lock = Some(Arc::clone(&login));
  let (callback_entered, callback_entered_rx) = oneshot::channel();
  let (callback_release, callback_release_rx) = oneshot::channel();
  let callback_entered = Arc::new(Mutex::new(Some(callback_entered)));
  let callback_release_rx = Arc::new(Mutex::new(Some(callback_release_rx)));
  request.on_spawn = Some(Arc::new({
    let callback_entered = Arc::clone(&callback_entered);
    let callback_release_rx = Arc::clone(&callback_release_rx);
    move |_| {
      let callback_entered = callback_entered
        .lock()
        .expect("spawn callback channel state is not poisoned")
        .take()
        .expect("spawn callback runs once");
      let callback_release_rx = callback_release_rx
        .lock()
        .expect("spawn callback channel state is not poisoned")
        .take()
        .expect("spawn callback runs once");
      Box::pin(async move {
        callback_entered.send(()).expect("test waits for spawn callback");
        callback_release_rx.await.expect("test releases spawn callback");
        Ok(())
      })
    }
  }));
  drop(callback_entered);
  drop(callback_release_rx);

  let mut run = tokio::spawn(async move { runner.run(request).await });
  let callback_started = tokio::time::timeout(Duration::from_secs(5), callback_entered_rx).await;
  if !matches!(callback_started, Ok(Ok(()))) {
    run.abort();
    panic!("spawn callback did not start: {callback_started:?}");
  }
  assert!(!marker.exists());
  assert!(login.try_write().is_err(), "renewal must wait until the gate opens");
  callback_release.send(()).expect("spawn callback is waiting");
  let outcome = match tokio::time::timeout(Duration::from_secs(30), &mut run).await {
    Ok(Ok(Ok(outcome))) => outcome,
    Ok(Ok(Err(error))) => panic!("runner failed: {error:#}"),
    Ok(Err(error)) => panic!("runner task failed: {error}"),
    Err(error) => {
      run.abort();
      panic!("runner did not exit after callback release: {error}");
    }
  };

  assert!(marker.exists());
  assert!(login.try_write().is_ok());
  assert_eq!(outcome.exit_code, Some(0));
}
