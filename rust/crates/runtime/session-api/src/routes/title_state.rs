//! The title states a title phase answered, kept for the full answer that follows it.
//!
//! A title row's marks come from the stored probe snapshot, and a probe can store a new mark between the title phase
//! and the full answer. The title phase names its state here under a token, and the full answer names the token back,
//! so both answers paint the title rows from one state. The table is bounded: a full answer whose token has aged out
//! is refused, and no fresh read stands in for it.

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use lru::LruCache;

use crate::sidebar::DerivedSidebarMap;

/// The response header that names a title phase's state.
pub(crate) const TITLE_STATE_HEADER: &str = "x-search-title-state";

/// The title states kept at once. A full answer follows its title phase at once, so this many newer title phases must
/// run before a state ages out.
const TITLE_STATES_KEPT: usize = 128;

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

static TITLE_STATES: LazyLock<Mutex<LruCache<u64, Arc<DerivedSidebarMap>>>> = LazyLock::new(|| {
  let limit = NonZeroUsize::new(TITLE_STATES_KEPT).expect("the title state limit is nonzero");
  Mutex::new(LruCache::new(limit))
});

/// Keeps `state` and returns the token that names it.
pub(crate) fn remember(state: Arc<DerivedSidebarMap>) -> u64 {
  let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
  TITLE_STATES.lock().expect("the title state table").put(token, state);
  token
}

/// The state a full answer names by `token`, or none when it names none. A token the table does not hold is an error
/// that names it: the full answer is refused rather than read from the stored state.
pub(crate) fn named_by(token: Option<&str>) -> Result<Option<Arc<DerivedSidebarMap>>, String> {
  let Some(token) = token else { return Ok(None) };
  let state = token
    .parse::<u64>()
    .ok()
    .and_then(|token| TITLE_STATES.lock().expect("the title state table").get(&token).cloned());
  state.map(Some).ok_or_else(|| format!("unknown title state {token}"))
}
