//! The on-demand context of a manager session. A turn's text, its session's Goal and name, its repositories, and the same
//! fields of its dispatched children name the sources that the turn needs: repository documents, non-resident master
//! memory entries and skills. The matched sources the session has not received yet are rendered into the turn's prompt
//! or into a mid-turn input.
//!
//! The engine keeps no state of its own. The launch prompts of the session's manager runs record every delivery, at the
//! turn start and mid-turn alike, as the marker line of the block that was delivered, and the tool reads come from the
//! session's assistant events. All of these reset at a compaction or reset boundary.

mod catalog;
mod matcher;
mod ownership;
pub mod read_events;
mod render;
mod state;
#[cfg(test)]
mod store_tests;
#[cfg(test)]
mod tests;
mod triggers;
#[cfg(test)]
mod window_read_tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use charliebot_core::event_types::WEB_STATUS;
use charliebot_services::FeatureContext;
use charliebot_store::metadata::{SessionMetadata, SessionStatus, TaskProfile};
use charliebot_store::{ChatEvent, Store};
use serde_json::Value;

use catalog::{Catalog, Item, Roots};
use read_events::ToolRead;
use render::Rendered;
use state::Form;

/// The on-demand block for one turn: the matched sources that the session has not received, rendered in priority order.
/// `turn_text` is the text the turn adds, which is the launch text of a turn start or the joined text of a mid-turn
/// input. `fresh_native` is true when the turn starts a new native session, which has received nothing yet. The result's
/// text is empty when no source is due.
pub fn select_for_turn(
  features: &FeatureContext,
  meta: &SessionMetadata,
  turn_text: &str,
  fresh_native: bool,
) -> anyhow::Result<Rendered> {
  let catalog = scan(features)?;
  let signals = signals_text(features, meta, turn_text)?;
  let recorded =
    if fresh_native { Recorded::default() } else { recorded(features, meta, &catalog)? };
  let due = due_items(&catalog, &signals, &recorded);
  let words = matcher::words_of(&signals);
  render::render(&due, &words)
}

/// Record a mid-turn delivery in the launch prompt of the run that received it. The caller records it only after the
/// runtime accepted the input that carries the block, so a refused input leaves no record.
pub fn record_midturn_delivery(
  store: &Store,
  session_id: &str,
  run_id: &str,
  marker: &str,
) -> anyhow::Result<()> {
  state::append_marker(store, session_id, run_id, marker)
}

/// The matched items that the window neither delivered, in full or as a pointer, nor read with a tool.
fn due_items<'a>(catalog: &'a Catalog, signals: &str, recorded: &Recorded) -> Vec<&'a Item> {
  matcher::matched_indices(catalog, signals)
    .into_iter()
    .filter(|index| {
      !recorded.forms.contains_key(&catalog.items[*index].key) && !recorded.read.contains(index)
    })
    .map(|index| &catalog.items[index])
    .collect()
}

/// Scan the catalog from the configured workspace directories, the server's charlie-bot checkout and the profile home,
/// with the memory reader's entries.
fn scan(features: &FeatureContext) -> anyhow::Result<Catalog> {
  let cfg = features.config.get()?;
  let memory = features.hooks.memory_entries()?.list_entries(&cfg)?;
  let workspace_dirs: Vec<PathBuf> = cfg.paths.workspace_dirs.iter().map(PathBuf::from).collect();
  let roots = Roots {
    workspace_dirs: &workspace_dirs,
    charlie_bot: &features.services.repo_root,
    charliebot_home: &cfg.charliebot_home,
  };
  let mut catalog = catalog::scan(&roots, &memory)?;
  matcher::remove_operator_name(&mut catalog, cfg.ui.user_name.as_deref());
  Ok(catalog)
}

/// The signal text of a turn: the turn's own text, then the session's Goal, name, repository and web Goal, and the same
/// fields of each open worker child that the session dispatched. Archived children and manager children name other work,
/// so they contribute nothing.
fn signals_text(
  features: &FeatureContext,
  meta: &SessionMetadata,
  turn_text: &str,
) -> anyhow::Result<String> {
  let mut signals = vec![turn_text.to_string()];
  if let Some(goal) = features.hooks.status_goal(meta)? {
    signals.push(goal);
  }
  push_session_signals(&mut signals, meta);
  for child in features.store.child_ids(&meta.id)? {
    let child_meta = features
      .store
      .get_session_cached_or_read_sync(&child)?
      .ok_or_else(|| anyhow::anyhow!("child session {child} has no metadata"))?;
    let open_worker = matches!(child_meta.profile, TaskProfile::Worker)
      && child_meta.task.is_some()
      && child_meta.status != SessionStatus::Archived
      && !features.store.archived_of_fresh(&child)?;
    if open_worker {
      push_session_signals(&mut signals, &child_meta);
    }
  }
  Ok(signals.join("\n"))
}

fn push_session_signals(signals: &mut Vec<String>, meta: &SessionMetadata) {
  signals.push(meta.name.clone());
  if let Some(repo) = meta.task.as_ref().and_then(|task| task.repo_path.clone()) {
    signals.push(repo);
  }
  if let Some(goal) =
    meta.extra.get(WEB_STATUS).and_then(|status| status.get("goal")).and_then(Value::as_str)
  {
    signals.push(goal.to_string());
  }
}

/// What a session's window since its last boundary already delivered and read.
#[derive(Default)]
struct Recorded {
  /// The form of each source the window delivered, read from the markers in the launch prompts of the window's runs.
  forms: BTreeMap<String, Form>,
  /// The catalog indices that a tool read in the window opened.
  read: BTreeSet<usize>,
}

fn recorded(
  features: &FeatureContext,
  meta: &SessionMetadata,
  catalog: &Catalog,
) -> anyhow::Result<Recorded> {
  let store = &*features.store;
  let native_started = meta.cc_session_started_at;
  let native_id = meta.cc_session_id.as_deref();
  // A run of the window ended at or after the native start, or records no end. So the runs that ended before it, which
  // a long-lived session has by the thousand, stay unread.
  let runs = match native_started {
    Some(started) => {
      let facts = store.node_state(&meta.id)?;
      store.run_records_written_since(&meta.id, started, |run_id| {
        !facts.runs.has_terminal_fact(run_id)
      })?
    }
    None => store.list_run_records_sync(&meta.id)?,
  };
  let (history, from_window_start) = store.load_window_facts_sync(
    &meta.id,
    &state::WINDOW_TYPES,
    state::first_window_input(native_started, native_id, &runs).as_deref(),
    state::is_boundary,
  )?;
  let history: Vec<&ChatEvent> = history.iter().collect();
  let window = state::window(&history, from_window_start, native_started, native_id, runs)?;
  let mut forms = BTreeMap::new();
  for (key, form) in state::launch_deliveries(store, &meta.id, &window.runs)? {
    record(&mut forms, key, form);
  }
  let read = read_indices(catalog, &state::window_reads(&window));
  Ok(Recorded { forms, read })
}

/// Record one delivery. A full delivery outranks a pointer for the same source, because the model received the body.
fn record(forms: &mut BTreeMap<String, Form>, key: String, form: Form) {
  let entry = forms.entry(key).or_insert(form);
  if form == Form::Full {
    *entry = Form::Full;
  }
}

/// The catalog indices that a tool read opened.
fn read_indices(catalog: &Catalog, reads: &[ToolRead]) -> BTreeSet<usize> {
  catalog
    .items
    .iter()
    .enumerate()
    .filter(|(_, item)| reads.iter().any(|read| opened(item, read)))
    .map(|(index, _)| index)
    .collect()
}

fn opened(item: &Item, read: &ToolRead) -> bool {
  match read {
    ToolRead::File(path) => item.path.as_deref() == Some(path.as_path()),
    ToolRead::Skill(name) => item.skill.as_deref() == Some(name.as_str()),
    // A query names a topic, or one entry as `<topic>/<slug>`.
    ToolRead::MemoryTopic(value) => {
      item.topic.as_deref() == Some(value.as_str())
        || item.key.strip_prefix("memory:") == Some(value.as_str())
    }
  }
}
