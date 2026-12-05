use super::*;

#[tokio::test]
async fn a_worker_records_its_login_on_initial_placement_and_hot_relay() {
  let root = tempfile::tempdir().unwrap();
  let (fixture, current_dir) = current_and_fresh(root.path());
  let lifecycle = bound(&fixture);
  let state = Arc::clone(&fixture.state);
  claude_accounts::observe_rate_limit(
    &state,
    "fresh",
    &json!({"unifiedWindows": {"five_hour": {"utilization": 0.20}}}),
    None,
  );
  let mut ctx = context(Arc::clone(&fixture.cfg), LaunchKind::Task, None, None, None);
  let recorded = Arc::new(Mutex::new(Vec::new()));
  let recorded_in_callback = Arc::clone(&recorded);
  ctx.record_account = Arc::new(move |label| {
    let recorded = Arc::clone(&recorded_in_callback);
    Box::pin(async move {
      recorded.lock().unwrap().push(label);
      Ok(())
    })
  });
  let launch = lifecycle.place(&ctx).await.unwrap();
  assert_eq!(launch.account_label.as_deref(), Some("current"));
  assert_eq!(claude_metadata::account_of(&ctx.session_meta.lock().unwrap()).as_deref(), Some("current"));

  let session_id = "worker-session";
  let source = current_dir.join("projects/cwd").join(format!("{session_id}.jsonl"));
  fs::create_dir_all(source.parent().unwrap()).unwrap();
  fs::write(&source, "worker transcript\n").unwrap();
  let mut watch = lifecycle.watch(&ctx, &launch).expect("a pooled launch carries a watch");
  assert!(!watch.observe(&rate_limit("allowed_warning", 0.97)));
  assert!(watch.observe(&tool_result()));
  assert!(watch.wants_next(1, ""));

  let relayed = lifecycle.next_launch(&ctx, &launch, Some(session_id)).await.unwrap();
  assert_eq!(relayed.account_label.as_deref(), Some("fresh"));
  assert_eq!(claude_metadata::account_of(&ctx.session_meta.lock().unwrap()).as_deref(), Some("fresh"));
  assert_eq!(*recorded.lock().unwrap(), ["current", "fresh"]);
}
