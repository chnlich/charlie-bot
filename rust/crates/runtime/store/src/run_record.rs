//! The persisted run record's types. The store's run-record state holds them, so they sit in a module of their own.
//! The run's category is `charliebot_core::run_kind::RunKind`, which the backends read too.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use charliebot_core::run_kind::RunKind;

use crate::metadata::UtcDateTime;

/// The sequence that owns a scheduled run.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SequenceRef {
  pub kind: String,
  pub owner_ref: String,
  pub position: i64,
}

/// One run's persisted identity and evidence, in model field order.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RunRecord {
  pub id: String,
  pub session_id: String,
  #[serde(default)]
  pub kind: RunKind,
  #[serde(default)]
  pub input_event_ids: Vec<String>,
  /// The moment the run last bound input ids to this record, written in the same record write as the ids. A run that
  /// never launches has no `started_at`, so the order rule reads this time for its inputs. Left out until a run binds
  /// an input, so records written before the field existed keep their form.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub claimed_at: Option<UtcDateTime>,
  /// The moment a queued run was first held for disk headroom, which starts the run's wait for its parent's report. Left
  /// out of runs the check never held, so records written before the field existed keep their form.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub held_since: Option<UtcDateTime>,
  #[serde(default)]
  pub task_spec_hash: Option<String>,
  #[serde(default)]
  pub task_spec_ref: Option<String>,
  #[serde(default)]
  pub prompt_snapshot_ref: Option<String>,
  #[serde(default)]
  pub retry_of_run_id: Option<String>,
  #[serde(default)]
  pub review_of_run_id: Option<String>,
  #[serde(default)]
  pub backend: Option<String>,
  #[serde(default)]
  pub model: Option<String>,
  #[serde(default)]
  pub native_session_id: Option<String>,
  #[serde(default)]
  pub pid: Option<u32>,
  #[serde(default)]
  pub pid_start: Option<String>,
  #[serde(default)]
  pub started_at: Option<UtcDateTime>,
  #[serde(default)]
  pub ended_at: Option<UtcDateTime>,
  #[serde(default)]
  pub exit_code: Option<i32>,
  /// The error text that ended a failed run: the error that raised it, or the failure its events and stderr name. A
  /// login failure's text names the account and `reason=auth_failed`. Left out of runs that ended cleanly, so records
  /// written before the field existed keep their form.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub error: Option<String>,
  #[serde(default)]
  pub repo_path: Option<String>,
  #[serde(default)]
  pub base_branch: Option<String>,
  #[serde(default)]
  pub branch_name: Option<String>,
  #[serde(default)]
  pub worktree_path: Option<String>,
  /// The commits the task branch adds over its base, counted when a review run of a repo task starts. Only review
  /// runs of repo tasks carry it: the review prompt and `charliebot land` read it, so the key is left out elsewhere.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub work_commits: Option<u64>,
  /// The full sha of the task branch's head when the work run's first review started, kept by every later attempt of
  /// that review. `charliebot land` compares the branch head against it and refuses a head that moved after the
  /// review started. Only review runs of repo tasks carry it; a record written before the field existed holds `None`,
  /// which the landing refuses.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub review_start_sha: Option<String>,
  /// The full sha that the granted remote branch of the task's force-push grant held when this work run started, or
  /// the all-zero sha when that branch was absent. The push guard admits the grant's force push only while the remote
  /// branch still holds this sha. Only work runs of a task with a grant carry it, and each new work run records its
  /// own.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub force_push_start_sha: Option<String>,
  #[serde(default)]
  pub sequence_ref: Option<SequenceRef>,
  #[serde(default)]
  pub raw_log_ref: Option<String>,
  #[serde(default)]
  pub events_ref: Option<String>,
  #[serde(default)]
  pub result_ref: Option<String>,
  /// The keys that the registered reader of run output (`Store::record_output_keys`) found in this run's raw
  /// output. Left out of runs whose output named none.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub output_keys: Vec<String>,
  /// The home path of the server that created the run, the path its processes name in `CHARLIEBOT_HOME`. A copied
  /// session store keeps it, so the server of another home leaves the run alone at boot (`launched_under_other_home`).
  /// Left out of records written before the field existed; those belong to the home that reads them.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub charliebot_home: Option<String>,
  /// The fields of the record file that this release does not know, kept with their values so a read-and-write by an
  /// older release never drops what a newer one stored. They serialize after the declared fields, as
  /// `SessionMetadata::extra` does. A run built from another run starts with an empty map: an unknown field belongs
  /// to the run that carries it.
  #[serde(flatten)]
  pub extra: Map<String, Value>,
}

/// The canonical run order, `(started_at, id)`. A run without a start time sorts as the earliest.
pub fn run_sort_key(run: &RunRecord) -> (UtcDateTime, String) {
  let started_at = run.started_at.unwrap_or_else(|| {
    UtcDateTime::parse("0001-01-01T00:00:00Z").expect("the minimum datetime is valid")
  });
  (started_at, run.id.clone())
}
