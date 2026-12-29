//! The server's fetched values. The server alone runs `op` for its file: at start, when the file changes, and for
//! failed references on a timer. Readers in its process take what is in memory and never wait.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, Builder};
use std::time::{Duration, Instant};

use super::channel::{self, Reply};
use super::document::{Document, read_document};
use super::onepassword;
use crate::config::CREDENTIALS_FILENAME;
use crate::hot_reload::Fingerprint;

/// How often the server looks for a changed file.
const WATCH_INTERVAL: Duration = Duration::from_millis(500);
/// How often the server tries the failed references again.
const RETRY_INTERVAL: Duration = Duration::from_secs(300);

/// The stores of the homes that this process serves. `load_credentials` of such a home reads its store.
static SERVED: Mutex<Vec<(PathBuf, Arc<SecretStore>)>> = Mutex::new(Vec::new());

#[derive(Default)]
struct State {
  /// The file version that `values` answers.
  fetched_for: Option<Fingerprint>,
  values: HashMap<String, Result<String, String>>,
}

pub struct SecretStore {
  home: PathBuf,
  op: PathBuf,
  state: Mutex<State>,
  /// Held across each fetch, so one version of the file is fetched once.
  fetching: Mutex<()>,
  generation: AtomicU64,
}

impl SecretStore {
  pub(crate) fn new(home: &Path, op: &Path) -> SecretStore {
    SecretStore {
      home: home.to_path_buf(),
      op: op.to_path_buf(),
      state: Mutex::new(State::default()),
      fetching: Mutex::new(()),
      generation: AtomicU64::new(0),
    }
  }

  fn state(&self) -> MutexGuard<'_, State> {
    self.state.lock().expect("the credential state lock is never poisoned")
  }

  fn fingerprint(&self) -> Fingerprint {
    Fingerprint::of(&self.home.join(CREDENTIALS_FILENAME))
  }

  /// Moves each time a fetch changes what readers see.
  pub fn generation(&self) -> u64 {
    self.generation.load(Ordering::SeqCst)
  }

  /// The value or reason held for `reference` now.
  pub(crate) fn value(&self, reference: &str) -> Result<String, String> {
    self
      .state()
      .values
      .get(reference)
      .cloned()
      .unwrap_or_else(|| Err("it is still being fetched".to_string()))
  }

  /// Fetch every reference of the file when this version of it has not been fetched, and return once it has.
  pub fn sync(&self) {
    if self.state().fetched_for == Some(self.fingerprint()) {
      return;
    }
    let _fetching = self.fetching.lock().expect("the fetch lock is never poisoned");
    // Taken before the read: a change during the fetch is a new version, fetched by the next call.
    let version = self.fingerprint();
    if self.state().fetched_for == Some(version) {
      return;
    }
    let Ok(document) = read_document(&self.home) else {
      // A file that does not load has no reference to fetch; its readers report it.
      self.state().fetched_for = Some(version);
      return;
    };
    let values = self.fetch(&document, document.references());
    let any = !values.is_empty();
    let mut state = self.state();
    let had = !state.values.is_empty();
    *state = State { fetched_for: Some(version), values };
    drop(state);
    if any || had {
      self.generation.fetch_add(1, Ordering::SeqCst);
    }
  }

  /// Fetch the failed references of the fetched version again.
  pub(crate) fn retry_failed(&self) {
    let _fetching = self.fetching.lock().expect("the fetch lock is never poisoned");
    let version = self.fingerprint();
    let failed: BTreeSet<String> = {
      let state = self.state();
      if state.fetched_for != Some(version) {
        return;
      }
      state
        .values
        .iter()
        .filter(|(_, value)| value.is_err())
        .map(|(reference, _)| reference.clone())
        .collect()
    };
    if failed.is_empty() {
      return;
    }
    let Ok(document) = read_document(&self.home) else { return };
    let values = self.fetch(&document, failed.iter().map(String::as_str).collect());
    self.state().values.extend(values);
    self.generation.fetch_add(1, Ordering::SeqCst);
  }

  fn fetch(
    &self,
    document: &Document,
    references: BTreeSet<&str>,
  ) -> HashMap<String, Result<String, String>> {
    let values = onepassword::read_all(
      &self.op,
      document.token().as_deref(),
      onepassword::OP_TIMEOUT,
      references,
    );
    for (reference, value) in &values {
      if let Err(reason) = value {
        tracing::warn!(reference = %reference, reason = %reason, "credential_fetch_failed");
      }
    }
    values
  }

  fn reply(&self) -> Reply {
    self.sync();
    Reply { values: self.state().values.clone() }
  }
}

/// Serve `home`'s references from this process: listen on its socket, fetch, and keep the values current. Returns
/// after the first fetch, so the caller reports ready with every value or its reason in place. A socket that cannot
/// be opened is logged and leaves the process's own readers served; a command then fails on each reference.
pub fn serve(home: &Path) -> io::Result<Arc<SecretStore>> {
  serve_with(home, Path::new("op"), RETRY_INTERVAL)
}

/// [`serve`] with the `op` program and the retry interval a test sets.
pub fn serve_with(home: &Path, op: &Path, retry: Duration) -> io::Result<Arc<SecretStore>> {
  let store = Arc::new(SecretStore::new(home, op));
  match channel::bind(home, |_| {}) {
    Ok(listener) => answer(listener, Arc::clone(&store))?,
    Err(error) => tracing::error!(error = %error, "credential_socket_failed"),
  }
  store.sync();
  SERVED
    .lock()
    .expect("the served homes lock is never poisoned")
    .push((key(home), Arc::clone(&store)));
  let watched = Arc::downgrade(&store);
  Builder::new().name("credential-watch".to_string()).spawn(move || {
    let mut retried = Instant::now();
    while let Some(store) = watched.upgrade() {
      thread::sleep(WATCH_INTERVAL.min(retry));
      store.sync();
      if retried.elapsed() >= retry {
        retried = Instant::now();
        store.retry_failed();
      }
    }
  })?;
  Ok(store)
}

/// Answer each connection of `listener` with `store`'s values, on a thread of its own.
fn answer(listener: UnixListener, store: Arc<SecretStore>) -> io::Result<()> {
  Builder::new().name("credential-socket".to_string()).spawn(move || {
    for stream in listener.incoming() {
      let stream = match stream {
        Ok(stream) => stream,
        Err(error) => {
          tracing::warn!(error = %error, "credential_socket_accept_failed");
          thread::sleep(WATCH_INTERVAL);
          continue;
        }
      };
      let store = Arc::clone(&store);
      thread::spawn(move || {
        if let Err(error) = channel::reply(stream, || store.reply()) {
          tracing::warn!(error = %error, "credential_socket_reply_failed");
        }
      });
    }
  })?;
  Ok(())
}

fn key(home: &Path) -> PathBuf {
  std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf())
}

/// The store of `home` when this process serves it.
pub(crate) fn served(home: &Path) -> Option<Arc<SecretStore>> {
  let served = SERVED.lock().expect("the served homes lock is never poisoned");
  if served.is_empty() {
    return None;
  }
  let home = key(home);
  served.iter().rev().find(|(served, _)| *served == home).map(|(_, store)| Arc::clone(store))
}

/// The fetch generation of `home`'s store, `0` for a home this process does not serve.
pub fn generation(home: &Path) -> u64 {
  served(home).map_or(0, |store| store.generation())
}
