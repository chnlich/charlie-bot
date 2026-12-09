use super::*;

#[tokio::test]
async fn a_worker_records_its_login_on_initial_placement() {
  let root = tempfile::tempdir().unwrap();
  let (fixture, _current_dir) = current_and_fresh(root.path());
  let lifecycle = bound(&fixture);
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
  assert_eq!(*recorded.lock().unwrap(), ["current"]);
}
