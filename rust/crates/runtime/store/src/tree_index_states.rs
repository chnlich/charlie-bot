//! Read each session's state once for both the structural revision and inherited archive status.

use std::collections::HashMap;
use std::sync::Mutex;

use charliebot_core::parallel_walk;
use charliebot_core::thread_usage::ThreadUsage;

use crate::metadata::SessionMetadata;
use crate::state_seed::SeedRows;
use crate::task_tree_state::TaskState;
use crate::{Store, StoreResult};

/// The states, and what each reading thread spent on them.
pub(crate) type ReadStates<'a> = (HashMap<&'a str, TaskState>, Vec<ThreadUsage>);

pub(crate) fn read_until<'a>(
  store: &Store,
  metas: Vec<&'a SessionMetadata>,
  seed: Option<&SeedRows>,
  should_stop: &mut (impl FnMut() -> bool + Send),
) -> StoreResult<Option<ReadStates<'a>>> {
  let gate = Mutex::new(should_stop);
  let stop = || gate.lock().expect("tree index stop mutex is not poisoned")();
  let threads = Mutex::new(Vec::new());
  let measured = |work: &mut dyn FnMut()| {
    let usage = ThreadUsage::of(work);
    threads.lock().expect("tree index usage mutex is not poisoned").push(usage);
  };
  let Some(states) = parallel_walk::map_until_around(&metas, &stop, &measured, |meta| match seed {
    Some(seed) => store.task_state_for_first_index(meta, seed),
    None => store.task_state_for_tree_index(&meta.id),
  }) else {
    return Ok(None);
  };
  let states = metas
    .into_iter()
    .zip(states)
    .map(|(meta, state)| state.map(|value| (meta.id.as_str(), value)))
    .collect::<StoreResult<HashMap<_, _>>>()?;
  Ok(Some((states, threads.into_inner().expect("tree index usage mutex is not poisoned"))))
}
