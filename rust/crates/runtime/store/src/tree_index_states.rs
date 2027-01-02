//! Read each session's state once for both the structural revision and inherited archive status.

use std::collections::HashMap;
use std::sync::Mutex;

use charliebot_core::parallel_walk;
use charliebot_core::thread_usage::ThreadUsage;

use crate::task_tree_state::TaskState;
use crate::{Store, StoreResult};

/// The states, and what each reading thread spent on them.
pub(crate) type ReadStates<'a> = (HashMap<&'a str, TaskState>, Vec<ThreadUsage>);

pub(crate) fn read_until<'a>(
  store: &Store,
  ids: Vec<&'a str>,
  should_stop: &mut (impl FnMut() -> bool + Send),
) -> StoreResult<Option<ReadStates<'a>>> {
  let gate = Mutex::new(should_stop);
  let stop = || gate.lock().expect("tree index stop mutex is not poisoned")();
  let threads = Mutex::new(Vec::new());
  let measured = |work: &mut dyn FnMut()| {
    let usage = ThreadUsage::of(work);
    threads.lock().expect("tree index usage mutex is not poisoned").push(usage);
  };
  let Some(states) = parallel_walk::map_until_around(&ids, &stop, &measured, |id| {
    store.task_state_for_tree_index(id)
  }) else {
    return Ok(None);
  };
  let states = ids
    .into_iter()
    .zip(states)
    .map(|(id, state)| state.map(|value| (id, value)))
    .collect::<StoreResult<HashMap<_, _>>>()?;
  Ok(Some((states, threads.into_inner().expect("tree index usage mutex is not poisoned"))))
}
