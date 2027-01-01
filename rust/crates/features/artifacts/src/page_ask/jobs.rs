//! The page questions in flight and their ends, in memory alone: a server that ends forgets them, and the page asks
//! again. The answers that outlive it are in [`super::record`]. A finished question is kept here for [`MAX_AGE`]; past [`MAX_JOBS`] the oldest finished one goes first.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_AGE: Duration = Duration::from_secs(60 * 60);
const MAX_JOBS: usize = 100;
/// Each running question is one agent process.
const MAX_RUNNING: usize = 8;

/// One lookup that a run made, as the note under its answer shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Lookup {
  pub text: String,
  /// The file-server link of a file that was read.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub href: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum State {
  Working {
    step: Option<String>,
    /// The newest text that the run's agent has written, as the box may show it.
    #[serde(skip_serializing_if = "Option::is_none")]
    so_far: Option<String>,
  },
  Done {
    answer: String,
    lookups: Vec<Lookup>,
    /// The time of the kept record; none when the record could not be written.
    #[serde(skip_serializing_if = "Option::is_none")]
    answered_at: Option<String>,
  },
  Failed {
    error: String,
  },
}

struct Job {
  started: Instant,
  /// The seconds the run took, once it ended.
  took: Option<u64>,
  state: State,
}

/// What a read of one question answers.
#[derive(Debug, Serialize)]
pub(crate) struct Snapshot {
  seconds: u64,
  #[serde(flatten)]
  state: State,
}

#[derive(Default)]
pub(crate) struct Jobs(Mutex<HashMap<String, Job>>);

impl Jobs {
  /// A new question's id, or `None` when [`MAX_RUNNING`] are running.
  pub(crate) fn start(&self) -> Option<String> {
    let mut jobs = self.lock();
    jobs.retain(|_, job| job.took.is_none() || job.started.elapsed() < MAX_AGE);
    if jobs.values().filter(|job| job.took.is_none()).count() >= MAX_RUNNING {
      return None;
    }
    while jobs.len() >= MAX_JOBS {
      let oldest = jobs
        .iter()
        .filter(|(_, job)| job.took.is_some())
        .min_by_key(|(_, job)| job.started)
        .map(|(id, _)| id.clone())?;
      jobs.remove(&oldest);
    }
    let id = Uuid::new_v4().to_string();
    jobs.insert(
      id.clone(),
      Job {
        started: Instant::now(),
        took: None,
        state: State::Working { step: None, so_far: None },
      },
    );
    Some(id)
  }

  pub(crate) fn step(&self, id: &str, step: String) {
    if let Some(Job { state: State::Working { step: present, .. }, .. }) = self.lock().get_mut(id) {
      *present = Some(step);
    }
  }

  /// Replaces the running question's text so far; `None` takes it away.
  pub(crate) fn so_far(&self, id: &str, text: Option<String>) {
    if let Some(Job { state: State::Working { so_far, .. }, .. }) = self.lock().get_mut(id) {
      *so_far = text;
    }
  }

  /// The seconds the running question `id` has taken.
  pub(crate) fn seconds(&self, id: &str) -> u64 {
    self.lock().get(id).map_or(0, |job| job.started.elapsed().as_secs())
  }

  pub(crate) fn end(&self, id: &str, took: u64, state: State) {
    if let Some(job) = self.lock().get_mut(id) {
      job.took = Some(took);
      job.state = state;
    }
  }

  pub(crate) fn read(&self, id: &str) -> Option<Snapshot> {
    let jobs = self.lock();
    let job = jobs.get(id).filter(|job| job.took.is_none() || job.started.elapsed() < MAX_AGE)?;
    let seconds = job.took.unwrap_or_else(|| job.started.elapsed().as_secs());
    Some(Snapshot { seconds, state: job.state.clone() })
  }

  fn lock(&self) -> MutexGuard<'_, HashMap<String, Job>> {
    self.0.lock().expect("the page question table is not poisoned")
  }
}
