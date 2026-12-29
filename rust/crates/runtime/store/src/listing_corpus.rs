//! The session list's in-memory corpus, and the background check that reconciles it with the disk.
//!
//! A request assembles the list from memory: the known directory names and the metadata cache's keys, each with its
//! cached value whatever its age. It reads a file only for a session the cache does not hold. A write through the store
//! is therefore visible to the next request. The disk is checked (directory listing, stats, reads) off the request, one
//! check at a time, once a request finds the last one older than [`CHECK_INTERVAL`]. Only the first build waits for it.
//!
//! An edit another process makes is therefore late by at most the metadata cache's TTL, one [`CHECK_INTERVAL`] and the
//! check's own run, counted from the first request that follows.
//!
//! Lock order: the corpus state, then the metadata cache. The state's lock is never held across disk IO.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::ErrorKind;
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard, PoisonError, Weak};
use std::thread::Builder;
use std::time::{Duration, Instant};

use charliebot_core::io_ledger;
use charliebot_core::logging::STORE_LOG_TARGET;
use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_core::parallel_walk;

use crate::listing_corpus_state::{
  CHECK_INTERVAL, CachedMetadata, CheckFlight, Listed, METADATA_CACHE_TTL, claim,
  settled_signature, stat_signature,
};
use crate::metadata::{SessionMetadata, SessionStatus};
use crate::request_probe::{self, Lap, RequestProbe};
use crate::{Store, StoreError, StoreResult};

/// A check that runs at least this long logs its phases at info level.
const SLOW_CHECK: Duration = Duration::from_secs(1);

/// Whether a check takes the cache entry as it is, with no look at the disk: an archived or a young one.
fn answers(entry: &CachedMetadata) -> bool {
  entry.value.status == SessionStatus::Archived || entry.at.elapsed() < METADATA_CACHE_TTL
}

impl Store {
  /// Apply a write of `session_id` to the metadata cache and the known names as one step, so a running check cannot
  /// undo it. `present` is false for a removed session.
  pub(crate) fn write_listing_entry(
    &self,
    session_id: &str,
    present: bool,
    update: impl FnOnce(&mut HashMap<String, CachedMetadata>),
  ) {
    let mut state = self.listing_corpus.lock();
    update(&mut self.metadata_cache.lock().expect("metadata cache mutex is not poisoned"));
    if state.checking {
      state.touched.insert(session_id.to_string(), present);
    }
    state.unlisted.remove(session_id);
    if let Some(names) = state.names.as_mut() {
      if present {
        if !names.contains(session_id) {
          names.insert(Arc::from(session_id));
        }
      } else {
        names.remove(session_id);
      }
    }
    self.listings_revision.fetch_add(1, Ordering::AcqRel);
  }

  /// Make sure the corpus has been built once, and start a check when the last one is old. Without the store's own
  /// handle the check runs on this thread.
  pub(crate) fn prepare_listing_corpus(&self) -> StoreResult<()> {
    loop {
      let mut state = self.listing_corpus.lock();
      if state.names.is_some() {
        drop(state);
        if !self.check_listing_in_background() {
          self.check_listing_inline();
        }
        return Ok(());
      }
      if !state.checking {
        let _flight = claim(&self.listing_corpus, &mut state);
        drop(state);
        return self.check_listing();
      }
      drop(self.listing_corpus.done.wait(state).unwrap_or_else(PoisonError::into_inner));
    }
  }

  /// Start a due check on its own thread. False only when a check is due and the store has no handle to run it with.
  pub(crate) fn check_listing_in_background(&self) -> bool {
    let mut state = self.listing_corpus.lock();
    if state.checking || state.last_attempt.is_some_and(|at| at.elapsed() < CHECK_INTERVAL) {
      return true;
    }
    let Some(store) = self.self_handle.get().and_then(Weak::upgrade) else {
      return false;
    };
    // The thread takes the flight over and ends it: the guard here borrows this store, which the thread cannot.
    std::mem::forget(claim(&self.listing_corpus, &mut state));
    drop(state);
    let spawned = Builder::new().name("session-list-check".to_string()).spawn(move || {
      let _flight = CheckFlight(&store.listing_corpus);
      let started = Instant::now();
      let (result, probe) = request_probe::collect(|| store.check_listing());
      store.log_listing_check(result, started.elapsed(), &probe);
    });
    if let Err(error) = spawned {
      drop(CheckFlight(&self.listing_corpus));
      tracing::error!(target: STORE_LOG_TARGET, %error, "session_list_check_spawn_failed");
    }
    true
  }

  fn check_listing_inline(&self) {
    let mut state = self.listing_corpus.lock();
    if state.checking || state.last_attempt.is_some_and(|at| at.elapsed() < CHECK_INTERVAL) {
      return;
    }
    let _flight = claim(&self.listing_corpus, &mut state);
    drop(state);
    if let Err(error) = self.check_listing() {
      self.log_listing_check_failure(&error);
    }
  }

  fn log_listing_check(&self, result: StoreResult<()>, took: Duration, probe: &RequestProbe) {
    if let Err(error) = result {
      self.log_listing_check_failure(&error);
      return;
    }
    let millis = |lap: Option<Duration>| lap.unwrap_or_default().as_millis();
    macro_rules! phases {
      ($level:ident) => {
        tracing::$level!(
          target: STORE_LOG_TARGET,
          total_ms = took.as_millis(),
          dir_list_ms = millis(probe.metas_dir_list),
          stat_sum_ms = millis(probe.metas_stat),
          read_sum_ms = millis(probe.metas_read),
          cache_lock_wait_sum_ms = millis(probe.metas_cache_lock_wait),
          "session_list_check"
        )
      };
    }
    if took >= SLOW_CHECK {
      phases!(info);
    } else {
      phases!(debug);
    }
  }

  fn log_listing_check_failure(&self, error: &StoreError) {
    let since = self.listing_corpus.lock().last_success.map(|at| at.elapsed().as_secs());
    tracing::error!(
      target: STORE_LOG_TARGET,
      %error,
      seconds_since_last_success = since,
      "session_list_check_failed"
    );
  }

  /// The metadata cache, with the wait for its lock recorded.
  fn timed_metadata_cache(&self) -> MutexGuard<'_, HashMap<String, CachedMetadata>> {
    let _lap = Lap::start(|probe| &mut probe.metas_cache_lock_wait);
    self.metadata_cache.lock().expect("metadata cache mutex is not poisoned")
  }

  /// Reconcile the corpus with the disk. The caller holds the flight.
  fn check_listing(&self) -> StoreResult<()> {
    io_ledger::measured("session_list_check", || self.check_listing_disk())
  }

  fn check_listing_disk(&self) -> StoreResult<()> {
    #[cfg(test)]
    self.listing_corpus.checks.fetch_add(1, Ordering::Relaxed);
    let listed = self.list_session_dirs()?;
    #[cfg(test)]
    {
      let hook = self.listing_corpus.hook.lock().expect("check hook mutex is not poisoned").clone();
      if let Some(hook) = hook {
        hook();
      }
    }
    let mut changed = self.revalidate_due(&listed);
    let mut names: BTreeSet<Arc<str>> =
      listed.iter().map(|name| Arc::from(name.as_str())).collect();
    let mut state = self.listing_corpus.lock();
    for (session_id, present) in &state.touched {
      if *present {
        names.insert(Arc::from(session_id.as_str()));
      } else {
        names.remove(session_id.as_str());
      }
    }
    {
      let mut cache = self.timed_metadata_cache();
      let cached = cache.len();
      cache.retain(|id, _| names.contains(id.as_str()) || state.touched.contains_key(id));
      changed |= cache.len() != cached;
    }
    state.unlisted.retain(|id| names.contains(id.as_str()));
    changed |= state.names.as_ref() != Some(&names);
    state.names = Some(names);
    state.last_success = Some(Instant::now());
    if changed {
      self.listings_revision.fetch_add(1, Ordering::AcqRel);
    }
    Ok(())
  }

  /// The sessions directory's entry names. The listing is kept while the root's `(mtime_ns, size)` holds: a create or
  /// delete moves a settled one (see [`settled_signature`]). A root that is gone is an empty home before any session was known, and a failure after.
  fn list_session_dirs(&self) -> StoreResult<Arc<Vec<String>>> {
    let _lap = Lap::start(|probe| &mut probe.metas_dir_list);
    let root = self.cfg.sessions_dir();
    // Read before the listing, so a directory created during it moves the signature past the kept one.
    let signature = settled_signature(&root);
    if let Some(signature) = signature
      && let Some(listed) = self.listing_corpus.lock().listed.as_ref()
      && listed.signature == signature
    {
      return Ok(Arc::clone(&listed.names));
    }
    let entries = match fs::read_dir(&root) {
      Ok(entries) => entries,
      Err(error)
        if error.kind() == ErrorKind::NotFound
          && self.listing_corpus.lock().names.as_ref().is_none_or(BTreeSet::is_empty) =>
      {
        return Ok(Arc::default());
      }
      Err(error) => return Err(crate::path_error(&root, error)),
    };
    #[cfg(test)]
    self.directory_scans.fetch_add(1, Ordering::Relaxed);
    let mut names = Vec::new();
    for entry in entries {
      let entry = entry.map_err(|error| crate::path_error(&root, error))?;
      if !entry.file_type().map_err(|error| crate::path_error(&entry.path(), error))?.is_dir() {
        continue;
      }
      names.push(entry.file_name().to_string_lossy().into_owned());
    }
    let names = Arc::new(names);
    if let Some(signature) = signature {
      self.listing_corpus.lock().listed = Some(Listed { signature, names: Arc::clone(&names) });
    }
    Ok(names)
  }

  /// [`Store::revalidate_listed`] for each listed session whose cache entry does not answer by itself, side by side
  /// when enough are due ([`parallel_walk`]), and report whether the list changed. The threads' stat, read and lock
  /// wait times are added to this thread's probe record.
  fn revalidate_due(&self, listed: &[String]) -> bool {
    let due: Vec<&String> = listed
      .iter()
      .filter(|id| !self.timed_metadata_cache().get(id.as_str()).is_some_and(answers))
      .collect();
    let walked = parallel_walk::map(&due, |session_id| {
      request_probe::collect(|| self.revalidate_listed(session_id))
    });
    let mut changed = false;
    for (moved, probe) in walked {
      changed |= moved;
      request_probe::note(|own| own.add_metadata_reads(&probe));
    }
    changed
  }

  /// Bring one listed session's cache entry up to date and report whether the list changed. An entry that answers by
  /// itself ([`answers`]) stays as it is. An entry written while this reads keeps the written value.
  fn revalidate_listed(&self, session_id: &str) -> bool {
    let held = {
      let cache = self.timed_metadata_cache();
      match cache.get(session_id) {
        Some(entry) if answers(entry) => return false,
        entry => entry.map(|entry| (Arc::clone(&entry.identity), entry.signature)),
      }
    };
    if let Some((identity, signature)) = &held {
      let current = {
        let _lap = Lap::start(|probe| &mut probe.metas_stat);
        let path = self.metadata_path(session_id);
        #[cfg(test)]
        self.run_metadata_stat_hook(&path);
        stat_signature(&path)
      };
      if signature.is_some() && current == *signature {
        if let Some(entry) = self.timed_metadata_cache().get_mut(session_id)
          && Arc::ptr_eq(&entry.identity, identity)
        {
          entry.at = Instant::now();
        }
        return false;
      }
    }
    let read = self.read_listed_entry(session_id);
    let mut state = self.listing_corpus.lock();
    if state.touched.contains_key(session_id) {
      return false;
    }
    let mut cache = self.timed_metadata_cache();
    let unmoved = match (&held, cache.get(session_id)) {
      (None, None) => true,
      (Some((identity, _)), Some(entry)) => Arc::ptr_eq(identity, &entry.identity),
      _ => false,
    };
    if !unmoved {
      return false;
    }
    match read {
      Some(entry) => {
        state.unlisted.remove(session_id);
        cache.insert(session_id.to_string(), entry);
        true
      }
      None => {
        state.unlisted.insert(session_id.to_string());
        cache.remove(session_id).is_some()
      }
    }
  }

  /// One session's metadata file as a cache entry, or `None` when it gives no row.
  fn read_listed_entry(&self, session_id: &str) -> Option<CachedMetadata> {
    let _lap = Lap::start(|probe| &mut probe.metas_read);
    let path = self.session_dir(session_id).join(METADATA_FILE_NAME);
    let signature = settled_signature(&path);
    match self.read_metadata_path(&path) {
      Ok(Some(meta)) => Some(CachedMetadata {
        value: Arc::new(meta),
        at: Instant::now(),
        signature,
        identity: Arc::new(()),
      }),
      // A directory without metadata.json drops out silently, as `load_session_metas` skips a missing file.
      Ok(None) if !path.exists() => None,
      Ok(None) => {
        tracing::warn!(path = %path.display(), "session_metadata_empty");
        None
      }
      // A malformed file logs at warning level and drops out of the listing, the way
      // `session_store.load_session_metas` reports `session_load_failed` and skips.
      Err(error) => {
        tracing::warn!(session_id = %session_id, error = %error, "session_load_failed");
        None
      }
    }
  }

  /// The rows of `status` as memory holds them. A session the cache does not hold has its one file read.
  pub(crate) fn assemble_listing(
    &self,
    status: Option<SessionStatus>,
  ) -> Vec<Arc<SessionMetadata>> {
    let _lap = Lap::start(|probe| &mut probe.metas_assembly);
    let revision = self.listings_revision.load(Ordering::Acquire);
    let wanted = |meta: &Arc<SessionMetadata>| status.is_none_or(|status| meta.status == status);
    let mut rows = Vec::new();
    let mut missing = Vec::new();
    {
      let state = self.listing_corpus.lock();
      let cache = self.timed_metadata_cache();
      let names = state.names.as_ref().expect("the corpus is built before it is assembled");
      for name in names {
        match cache.get(&**name) {
          Some(entry) if wanted(&entry.value) => rows.push(Arc::clone(&entry.value)),
          Some(_) => {}
          None if state.unlisted.contains(&**name) => {}
          None => missing.push(Arc::clone(name)),
        }
      }
      // A session read into the cache ahead of the check that will name it.
      for (id, entry) in cache.iter() {
        if wanted(&entry.value) && !names.contains(id.as_str()) {
          rows.push(Arc::clone(&entry.value));
        }
      }
    }
    for session_id in missing {
      let read = self.read_listed_entry(&session_id);
      let row = read.as_ref().map(|entry| Arc::clone(&entry.value));
      let mut state = self.listing_corpus.lock();
      // A write since this build began may have removed or replaced the session: then keep nothing.
      if self.listings_revision.load(Ordering::Acquire) == revision {
        match read {
          Some(entry) => {
            self.timed_metadata_cache().entry(session_id.to_string()).or_insert(entry);
          }
          None => {
            state.unlisted.insert(session_id.to_string());
          }
        }
      }
      drop(state);
      rows.extend(row.filter(|meta| wanted(meta)));
    }
    rows
  }
}
