//! Which `config.star` a long-running process uses. A process that holds a home hands every read of that home's
//! `config.star` the last document it accepted, never the file's content, so a version that its checks have not passed
//! reaches no reader. A process that holds no home reads the files.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde_yaml::Value;

#[derive(Default)]
struct Held {
  /// The accepted document, or `None` while the home's configuration is `config.yaml`.
  accepted: Option<Arc<Value>>,
  /// Counts each change of `accepted`; the reload key of the home's `config.star`.
  generation: u64,
}

static HELD: RwLock<BTreeMap<PathBuf, Held>> = RwLock::new(BTreeMap::new());

/// Hold the `config.star` of `home` from now on. It stays out of reach until [`accept`].
pub fn hold(home: &Path) {
  HELD
    .write()
    .expect("the config gate lock is not poisoned")
    .entry(home.to_path_buf())
    .or_default();
}

/// Make `document` the `config.star` of the held home `home`.
pub fn accept(home: &Path, document: Value) {
  set(home, Some(Arc::new(document)));
}

/// Drop the accepted document: the configuration of `home` is `config.yaml` again.
pub fn release(home: &Path) {
  set(home, None);
}

fn set(home: &Path, accepted: Option<Arc<Value>>) {
  let mut held = HELD.write().expect("the config gate lock is not poisoned");
  let entry = held.entry(home.to_path_buf()).or_default();
  entry.accepted = accepted;
  entry.generation += 1;
}

/// What this process holds of one home.
pub(crate) struct View {
  pub accepted: Option<Arc<Value>>,
  pub generation: u64,
}

/// The held state of `home`, or `None` when this process does not hold it.
pub(crate) fn view(home: &Path) -> Option<View> {
  let held = HELD.read().expect("the config gate lock is not poisoned");
  held
    .get(home)
    .map(|entry| View { accepted: entry.accepted.clone(), generation: entry.generation })
}
