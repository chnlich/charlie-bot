//! The prewarm of a release switch. The switch runs it with the target release's binary while the old server still
//! serves, so the new server's boot finds each session's checkpoint at the current version and finds what it reads
//! before its first session list in the page cache.
//!
//! `prewarm-checkpoints HOME` opens HOME's store and builds the missing checkpoints
//! ([`Store::prewarm_fact_checkpoints`]), which is all it writes. It then reads, one group after another, what the
//! first task-tree index build, the first session list, the recovery before the port and the `thread_archive_policy`
//! boot step read, through the code the server runs them with. The session-metadata group comes last: the recovery
//! walk is the prewarm's longest read, and the memory pressure while the groups before it run can push the files
//! they read out of the page cache, so the boot step's metadata is read again as close to the stop as the bound
//! allows. It prints one line: the checkpoint counts, then each group's files read, bytes read
//! from the disk, the volume's disk reads meanwhile and seconds. It exits [`CUT_EXIT`] when a group was cut, which the
//! switch answers by running it again, else 1 when a checkpoint failed; a failed read of a group is only a warn line. Warn lines come on the same output, which the switch logs. A home with no sessions
//! prints zeros.
//!
//! In a back run (`CHARLIEBOT_SWITCH_BACK_RUN=1`, which `scripts/switch/back-run.sh` exports) it builds the missing
//! checkpoints and reads no group, and the line says so: the page may already be down, and the reads would keep it away
//! for up to [`RECOVERY_END`] longer.
//!
//! The groups together take at most [`RECOVERY_END`], so that they add a bounded time to the switch. The index
//! build and the list have the earlier ends [`INDEX_END`] and [`LIST_END`], which leave the recovery walk and the
//! session-metadata read the rest. A group still reading at its end is left there, and the line names it as cut.
//!
//! The old server shares the volume and its limit of 3,000 reads a second, so the prewarm holds the volume to
//! [`READS_PER_S`] ([`charliebot_core::read_pace`]). Its at most [`charliebot_core::parallel_walk::WORKERS`] threads
//! wait at a counted read or stat after a read from the disk, while the volume is over that rate and the prewarm's own
//! reads are over a quarter of it.

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use charliebot_cli_common::exit::CliExit;
use charliebot_core::proc_identity::read_self_storage_reads;
use charliebot_core::{logging, read_pace, read_tally};
use charliebot_services::RuntimeHooks;
use charliebot_store::Store;
use serde_json::json;

use super::common::exact;

/// The exit code of a prewarm that left a group cut. `scripts/switch/parallel.sh` matches it.
const CUT_EXIT: i32 = 3;
/// The disk reads a second that the volume may reach while the prewarm runs, the old server's reads included.
const READS_PER_S: u32 = 2_000;
/// The end of each group, counted from the start of the first one.
const INDEX_END: Duration = Duration::from_secs(40);
const LIST_END: Duration = Duration::from_secs(55);
const RECOVERY_END: Duration = Duration::from_secs(90);

/// `prewarm-checkpoints HOME`: the prewarm. See the module comment for its output and exit code.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  // This process has no other subscriber, so the store's warn lines reach the output through the line layer. Its info
  // lines, one or more per session, would bury the output in the switch log.
  logging::init_warnings();
  let [home] = exact::<1>(args)?;
  let registry = charliebot_wiring::hooks().map_err(CliExit::error_chain)?;
  let config = registry.load_config(Path::new(&home)).map_err(CliExit::error_chain)?;
  let registry = Arc::new(registry);
  let open = || -> Result<Arc<Store>, CliExit> {
    let store = Store::new(config.clone(), registry.metadata_slots(), registry.store_hooks())
      .map_err(CliExit::error_chain)?;
    Ok(Arc::new(store))
  };
  if let Err(error) = read_pace::start(Path::new(&home), READS_PER_S) {
    eprintln!("prewarm_unpaced: {error}");
  }
  read_tally::start();
  let store = open()?;
  let counts = store.prewarm_fact_checkpoints(|| false).map_err(CliExit::error_chain)?;
  store.stop_checkpoint_writes();
  let back_run = std::env::var_os("CHARLIEBOT_SWITCH_BACK_RUN").is_some_and(|value| value == "1");
  let (groups, cut) = if back_run {
    ("read groups skipped in a back run".to_string(), false)
  } else {
    read_groups(store, &registry, &open)?
  };
  println!(
    "built {} already built {} skipped {} failed {}; {groups}",
    counts.built, counts.already_built, counts.skipped, counts.failed
  );
  if cut {
    let error = json!({ "error": "a read group was cut at its time bound" });
    return Err(CliExit::contract(error, CUT_EXIT));
  }
  if counts.failed > 0 {
    return Err(CliExit::error(format!(
      "{} session(s) failed to prewarm; the warn lines above name each cause",
      counts.failed
    )));
  }
  Ok(())
}

/// Read the groups, one after another, and describe each. `store` is the one the checkpoints were built with.
fn read_groups(
  store: Arc<Store>,
  registry: &Arc<RuntimeHooks>,
  open: &dyn Fn() -> Result<Arc<Store>, CliExit>,
) -> Result<(String, bool), CliExit> {
  // The files the checkpoint builds read belong to no group.
  read_tally::take();
  let started = Instant::now();
  let index_store = Arc::clone(&store);
  let (index, index_cut) =
    read_group("tree index", started + INDEX_END, move || Ok(index_store.prewarm_tree_index()?));
  // A cut group keeps what it holds, its store's locks among it, so the next group opens its own.
  let list_store = if index_cut {
    let store = open()?;
    store.stop_checkpoint_writes();
    store
  } else {
    store
  };
  let list_registry = Arc::clone(registry);
  let (list, list_cut) =
    read_group("first list", started + LIST_END, move || first_list(&list_store, &list_registry));
  // The list's store is gone by now, with what it holds, unless its group was cut: the server's recovery starts with an
  // empty one.
  let store = open()?;
  store.stop_checkpoint_writes();
  let (recovery, recovery_cut) = read_group("recovery", started + RECOVERY_END, move || {
    charliebot_tasks::recovery::prewarm::read_recovery_files(&store)
  });
  // The boot's `thread_archive_policy` step reads every session's metadata.json through `load_session_metas`, so the
  // last group reads them from the files again. It gets a store of its own: the stores the earlier groups read
  // through hold the metadata in memory, and an in-memory copy does not answer for the files.
  let metas_store = open()?;
  metas_store.stop_checkpoint_writes();
  let (metas, metas_cut) =
    read_group("session metas", started + RECOVERY_END, move || session_metas(&metas_store));
  Ok((
    format!("{index}; {list}; {recovery}; {metas}"),
    index_cut || list_cut || recovery_cut || metas_cut,
  ))
}

fn first_list(store: &Arc<Store>, registry: &Arc<RuntimeHooks>) -> anyhow::Result<()> {
  Ok(charliebot_session_api::listing::prewarm::read_first_list(store, registry)?)
}

/// What the boot's `thread_archive_policy` step reads: every session's metadata, through the store call the step
/// makes.
fn session_metas(store: &Arc<Store>) -> anyhow::Result<()> {
  store.load_session_metas(None)?;
  Ok(())
}

/// Run one group of reads until `deadline` and describe what it read, with whether it was cut there. A failure costs
/// the boot only time, so it is a warn line.
fn read_group(
  name: &str,
  deadline: Instant,
  read: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
) -> (String, bool) {
  let started = Instant::now();
  let before = read_self_storage_reads();
  let reads_before = read_pace::reads();
  let outcome = read_pace::run_until(deadline, read);
  if let Some(Err(error)) = &outcome {
    eprintln!("prewarm_read_failed group={name}: {error:#}");
  }
  let bytes = match (before, read_self_storage_reads()) {
    (Some((before, _)), Some((after, _))) => format!("{} bytes", after - before),
    _ => "unknown bytes".to_string(),
  };
  let reads = match (reads_before, read_pace::reads()) {
    (Some(before), Some(after)) => (after - before).to_string(),
    _ => "unknown".to_string(),
  };
  let cut = outcome.is_none();
  let end = if cut { ", cut at its time bound" } else { "" };
  let figures = format!(
    "{name}: {} files, {bytes} from disk, {reads} disk reads on the volume, {:.1} s{end}",
    read_tally::take(),
    started.elapsed().as_secs_f64()
  );
  (figures, cut)
}

#[cfg(test)]
mod tests {
  use std::time::{Duration, Instant};

  use charliebot_core::read_pace;

  use super::read_group;

  #[test]
  fn a_group_past_its_end_is_named_as_cut_and_the_next_one_still_reads() {
    let (figures, cut) = read_group("slow", Instant::now() + Duration::from_millis(20), || {
      loop {
        std::thread::sleep(Duration::from_millis(5));
        read_pace::wait();
      }
    });
    assert!(cut);
    assert!(
      figures.starts_with("slow: ") && figures.ends_with("cut at its time bound"),
      "{figures}"
    );

    let (figures, cut) = read_group("next", Instant::now() + Duration::from_secs(5), || Ok(()));
    assert!(!cut);
    assert!(figures.starts_with("next: ") && figures.ends_with(" s"), "{figures}");
  }
}
