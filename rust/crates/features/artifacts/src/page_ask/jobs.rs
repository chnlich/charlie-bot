//! The page questions in flight and their ends, in memory alone: a server that ends forgets them, and the page asks
//! again. The answers that outlive it are in [`super::record`]. A finished question is kept here for [`MAX_AGE`]; past [`MAX_JOBS`] the oldest finished one goes first.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;
use uuid::Uuid;

use super::record::{Lookup, Passage};

const MAX_AGE: Duration = Duration::from_secs(60 * 60);
const MAX_JOBS: usize = 100;
/// Each running question is one agent process.
const MAX_RUNNING: usize = 8;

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

/// What was asked, and where: a second tab or device finds the question by it.
pub(crate) struct Asked {
  pub page: PathBuf,
  pub(super) passage: Passage,
  /// The question, with secrets masked as its record holds it.
  pub question: String,
}

impl Asked {
  fn is_same(&self, other: &Asked) -> bool {
    let (mine, its) = (&self.passage, &other.passage);
    self.page == other.page
      && self.question == other.question
      && mine.quote == its.quote
      && mine.before == its.before
      && mine.occurrence == its.occurrence
  }
}

struct Job {
  asked: Asked,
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

/// One question without an answer, as the list of its page answers it.
#[derive(Debug, Serialize)]
pub(crate) struct Open {
  id: String,
  #[serde(flatten)]
  passage: Passage,
  question: String,
  /// The seconds since the question was asked. `seconds` of a failed one stops at its end.
  asked_ago: u64,
  #[serde(flatten)]
  snapshot: Snapshot,
}

impl Job {
  fn is_held(&self) -> bool {
    self.took.is_none() || self.started.elapsed() < MAX_AGE
  }

  fn snapshot(&self) -> Snapshot {
    let seconds = self.took.unwrap_or_else(|| self.started.elapsed().as_secs());
    Snapshot { seconds, state: self.state.clone() }
  }
}

#[derive(Default)]
pub(crate) struct Jobs(Mutex<HashMap<String, Job>>);

impl Jobs {
  /// A new question's id, or `None` when [`MAX_RUNNING`] are running.
  pub(crate) fn start(&self, asked: Asked) -> Option<String> {
    let mut jobs = self.lock();
    jobs.retain(|_, job| job.is_held());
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
        asked,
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
    self.lock().get(id).filter(|job| job.is_held()).map(Job::snapshot)
  }

  /// The questions of `page` that are held and have no answer, in the order asked. A failed one that was asked again
  /// on its passage is left out.
  pub(crate) fn open(&self, page: &Path) -> Vec<Open> {
    let jobs = self.lock();
    let mut open: Vec<_> = jobs
      .iter()
      .filter(|(_, job)| job.asked.page == page && job.is_held())
      .filter(|(_, job)| match job.state {
        State::Working { .. } => true,
        State::Done { .. } => false,
        State::Failed { .. } => {
          !jobs.values().any(|later| later.started > job.started && later.asked.is_same(&job.asked))
        }
      })
      .collect();
    open.sort_by_key(|(_, job)| job.started);
    open
      .into_iter()
      .map(|(id, job)| Open {
        id: id.clone(),
        passage: job.asked.passage.clone(),
        question: job.asked.question.clone(),
        asked_ago: job.started.elapsed().as_secs(),
        snapshot: job.snapshot(),
      })
      .collect()
  }

  fn lock(&self) -> MutexGuard<'_, HashMap<String, Job>> {
    self.0.lock().expect("the page question table is not poisoned")
  }
}
