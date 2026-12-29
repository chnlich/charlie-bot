use super::*;

/// A check splits the sessions it has to read across threads. The list is the one a sequential check gives: an
/// unreadable file gives no row, and a session written or deleted during the reads stays as the write left it.
#[test]
#[ignore = "integration"]
fn a_check_of_many_sessions_keeps_the_writes_made_during_its_reads() {
  let home = tempfile::tempdir().unwrap();
  let store = Arc::new(test_store(home.path()));
  let id = |index: usize| format!("s{index:04}");
  for index in 0..2000 {
    let status = if index % 5 == 0 { SessionStatus::Archived } else { SessionStatus::Active };
    write_metadata(&store, &id(index), status, "2025-02-01T00:00:00Z", None);
    if index % 97 == 1 {
      std::fs::write(store.metadata_path(&id(index)), "{").unwrap();
    }
  }
  let mut expected: Vec<String> = (0..2000).filter(|index| index % 97 != 1).map(id).collect();
  let listed = |store: &Store| {
    let mut listed = ids(store);
    listed.sort();
    listed
  };
  assert_eq!(listed(&store), expected);

  // Age every entry, so the next check looks at each active session's file again.
  for entry in store.metadata_cache.lock().unwrap().values_mut() {
    entry.at =
      Instant::now() - crate::listing_corpus_state::METADATA_CACHE_TTL - Duration::from_secs(1);
  }
  let (written, deleted) = (id(1002), id(1003));
  let (written_path, deleted_path) = (store.metadata_path(&written), store.metadata_path(&deleted));
  let hooked = Arc::downgrade(&store);
  *store.metadata_stat_hook.lock().unwrap() = Some(Arc::new(move |path| {
    let store = hooked.upgrade().unwrap();
    if path == written_path.as_path() {
      let mut meta = SessionMetadata::new(&written, "written", TaskProfile::Manager);
      store.save_metadata_locked(&mut meta, false).unwrap();
    } else if path == deleted_path.as_path() {
      let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
      assert!(runtime.block_on(store.delete_session_permanently(&deleted)).unwrap());
    }
  }));
  store.listing_corpus.make_check_due();
  expected.retain(|session_id| *session_id != id(1003));
  assert_eq!(listed(&store), expected);
  assert!(names(&store).contains(&(id(1002), "written".to_string())));

  // With nothing changed, and no unreadable file left to retry, the next check looks at no file.
  *store.metadata_stat_hook.lock().unwrap() = None;
  for index in (1..2000).step_by(97) {
    std::fs::remove_dir_all(store.session_dir(&id(index))).unwrap();
  }
  store.listing_corpus.make_check_due();
  listed(&store);
  store.listing_corpus.make_check_due();
  let (_, probe) = crate::request_probe::collect(|| listed(&store));
  assert_eq!((probe.metas_stat, probe.metas_read), (None, None));
}
