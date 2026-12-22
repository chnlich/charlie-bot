//! The title states a title phase answered, kept for the full answer that follows it.
//!
//! A title row's marks come from the stored probe snapshot, and a probe can store a new mark between the title phase
//! and the full answer. The title phase names its state here under a token, and the full answer names the token back,
//! so both answers paint the title rows from one state. The table is bounded: a full answer whose token has aged out
//! is refused, and no fresh read stands in for it.
//!
//! A token is `<boot id>-<counter>`. The counter restarts at 1 in each process, so the boot id is what keeps a token from
//! before a restart from naming a state this process holds for another search: such a token is refused.

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use lru::LruCache;
use uuid::Uuid;

use crate::sidebar::DerivedSidebarMap;

/// The response header that names a title phase's state.
pub(crate) const TITLE_STATE_HEADER: &str = "x-search-title-state";

/// The title states kept at once. A full answer follows its title phase at once, so this many newer title phases must
/// run before a state ages out.
const TITLE_STATES_KEPT: usize = 128;

static NEXT_COUNTER: AtomicU64 = AtomicU64::new(1);

/// This process's boot id: a random value per process, without a hyphen, so the first hyphen in a token ends it.
static BOOT_ID: LazyLock<String> = LazyLock::new(|| Uuid::new_v4().simple().to_string());

static TITLE_STATES: LazyLock<Mutex<LruCache<u64, Arc<DerivedSidebarMap>>>> = LazyLock::new(|| {
  let limit = NonZeroUsize::new(TITLE_STATES_KEPT).expect("the title state limit is nonzero");
  Mutex::new(LruCache::new(limit))
});

/// Keeps `state` and returns the token that names it.
pub(crate) fn remember(state: Arc<DerivedSidebarMap>) -> String {
  let counter = NEXT_COUNTER.fetch_add(1, Ordering::Relaxed);
  TITLE_STATES.lock().expect("the title state table").put(counter, state);
  format!("{}-{counter}", *BOOT_ID)
}

/// The state a full answer names by `token`, or none when it names none. A token this process did not issue, or one
/// the table no longer holds, is an error that names it: the full answer is refused rather than read from another state.
pub(crate) fn named_by(token: Option<&str>) -> Result<Option<Arc<DerivedSidebarMap>>, String> {
  let Some(token) = token else { return Ok(None) };
  let state = token
    .split_once('-')
    .filter(|(boot, _)| *boot == BOOT_ID.as_str())
    .and_then(|(_, counter)| counter.parse::<u64>().ok())
    .and_then(|counter| TITLE_STATES.lock().expect("the title state table").get(&counter).cloned());
  state.map(Some).ok_or_else(|| format!("unknown title state {token}"))
}
