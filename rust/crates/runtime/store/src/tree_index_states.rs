//! Read each session's state once for both the structural revision and inherited archive status.

use std::collections::HashMap;
use std::sync::Mutex;

use charliebot_core::parallel_walk;

use crate::task_tree_state::TaskState;
use crate::{Store, StoreResult};

pub(crate) fn read_until<'a>(
  store: &Store,
  ids: Vec<&'a str>,
  should_stop: &mut (impl FnMut() -> bool + Send),
) -> StoreResult<Option<HashMap<&'a str, TaskState>>> {
  let gate = Mutex::new(should_stop);
  let stop = || gate.lock().expect("tree index stop mutex is not poisoned")();
  let Some(states) =
    parallel_walk::map_until(&ids, &stop, |id| store.task_state_for_tree_index(id))
  else {
    return Ok(None);
  };
  let states = ids
    .into_iter()
    .zip(states)
    .map(|(id, state)| state.map(|value| (id, value)))
    .collect::<StoreResult<HashMap<_, _>>>()?;
  Ok(Some(states))
}
