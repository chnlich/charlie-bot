use std::collections::BTreeMap;

use charliebot_core::run_kind::RunKind;
use charliebot_core::turn_labels;
use charliebot_store::metadata::TaskProfile;
use serde::Serialize;

use super::types::{ExtractedData, RunMeta, Window};

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
  Job,
  Watch,
}

impl Kind {
  pub(super) fn from_launch(launch: &str) -> Self {
    if launch
      .lines()
      .filter_map(|line| line.strip_prefix(turn_labels::SCHEDULED_TRIGGER))
      .any(|body| !body.starts_with(turn_labels::TRIGGER_FIRED))
    {
      Self::Job
    } else {
      Self::Watch
    }
  }
}

#[derive(Serialize)]
pub(super) struct Row {
  session: String,
  kind: Kind,
  #[serde(skip_serializing_if = "Option::is_none")]
  job_name: Option<String>,
  turns: usize,
  quiet_turns: usize,
  turn_usd: f64,
  worker_usd: f64,
  quiet_usd: f64,
}

#[derive(Default)]
pub(super) struct Table<'a> {
  rows: BTreeMap<(&'a str, Kind), Row>,
  owners: BTreeMap<&'a str, Kind>,
}

impl<'a> Table<'a> {
  pub(super) fn add(&mut self, run: &'a RunMeta, kind: Kind, usd: f64, quiet: Option<f64>) {
    self.owners.insert(&run.id, kind);
    let row = self.rows.entry((&run.session_id, kind)).or_insert_with(|| Row {
      session: run.session_id.clone(),
      kind,
      job_name: None,
      turns: 0,
      quiet_turns: 0,
      turn_usd: 0.0,
      worker_usd: 0.0,
      quiet_usd: 0.0,
    });
    row.turns += 1;
    row.turn_usd += usd;
    if let Some(cost) = quiet {
      row.quiet_turns += 1;
      row.quiet_usd += cost;
    }
  }

  /// A worker belongs to the unique manager turn in its task parent whose execution interval
  /// contains the worker's creation time. Queue delays can move the first work run into another
  /// turn. Missing or ambiguous links leave the worker's window cost unassigned.
  pub(super) fn rows(mut self, data: &'a ExtractedData, window: &Window) -> Vec<Row> {
    let mut parents = BTreeMap::<&str, Vec<&RunMeta>>::new();
    for run in data.runs.values().filter(|run| run.kind == RunKind::ManagerTurn) {
      parents.entry(&run.session_id).or_default().push(run);
    }
    let mut costs = BTreeMap::<&str, f64>::new();
    for call in data.calls.iter().filter(|call| call.is_in_window(window)) {
      if let Some(id) = call.session_id.as_deref() {
        *costs.entry(id).or_default() += call.usd();
      }
    }
    for (id, cost) in costs {
      let Some(worker) = data.sessions.get(id) else { continue };
      if worker.profile != TaskProfile::Worker.as_str() {
        continue;
      }
      let (Some(parent), Some(created)) = (worker.parent_id.as_deref(), worker.created_at) else {
        continue;
      };
      let Some(turns) = parents.get(parent) else { continue };
      let mut active = turns.iter().filter(|run| {
        run.started_at.is_some_and(|start| start <= created)
          && run.ended_at.is_none_or(|end| created < end)
      });
      let (Some(run), None) = (active.next(), active.next()) else { continue };
      if let Some(kind) = self.owners.get(run.id.as_str()) {
        self.rows.get_mut(&(parent, *kind)).expect("scheduled turn has a row").worker_usd += cost;
      }
    }
    let mut rows: Vec<_> = self.rows.into_values().collect();
    for row in &mut rows {
      if row.kind == Kind::Job {
        row.job_name = data.sessions.get(&row.session).and_then(|s| s.job_name.clone());
      }
    }
    rows.sort_by(|a, b| b.quiet_usd.total_cmp(&a.quiet_usd));
    rows
  }
}
