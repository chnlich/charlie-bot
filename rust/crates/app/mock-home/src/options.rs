//! The options of `generate`: the data version of the home, the kind of home that it writes and the language of its
//! prose.

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// The data version of a home: the bytes it holds, which its manifest names. Version 14 holds no voice recordings;
/// version 15 seeds them into the serve shape; version 16 adds the usage ledger (`usage_ledger`); version 17 adds the
/// priced calls of the seeded week to that ledger; version 18 adds one synthetic serve session with the
/// artifact-comment bubble and an open sudo request (`bubble_and_pending`). Version 19 copies version 18 and changes
/// the files it declares: the ledger leaves out the calls of the model with no list price, the home holds a synthetic
/// Claude credential (`claude_credential`), the fixture session holds the artifact page its bubble names, and the
/// manifest declares those files with their total byte count (`declared_files`). Version 19 also names
/// `UNHOSTED_HOME_ROOT` as the home's final path in its artifact links and run records, where earlier versions name the
/// output path (`names_output_path`). The session files that held that path therefore differ from version 18's, and no
/// file of a version 19 home carries the path of the host that generated it. Version 20 adds one serve session whose
/// chat links a sitrep page and an understanding page (`card_target`); its chat log is the one file of the home that
/// carries the output path. Version 21 adds chat thread messages with mention markers to some manager sessions
/// (`thread_replies`). Version 22 is version 17, without the additions of versions 18 to 21, with the serve fixture's
/// Waiting on you item moved from its row's worker child to its row's manager child (`task_tree::ServeFixture`): a
/// worker takes no item on a live server, and /home offers no place to answer one.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, ValueEnum)]
pub enum DataVersion {
  #[value(name = "14")]
  V14,
  #[value(name = "15")]
  V15,
  #[value(name = "16")]
  V16,
  #[value(name = "17")]
  V17,
  #[value(name = "18")]
  V18,
  #[value(name = "19")]
  V19,
  #[value(name = "20")]
  V20,
  #[value(name = "21")]
  V21,
  #[value(name = "22")]
  V22,
}

impl DataVersion {
  /// The version as the manifest writes it.
  pub const fn as_str(self) -> &'static str {
    match self {
      DataVersion::V14 => "14",
      DataVersion::V15 => "15",
      DataVersion::V16 => "16",
      DataVersion::V17 => "17",
      DataVersion::V18 => "18",
      DataVersion::V19 => "19",
      DataVersion::V20 => "20",
      DataVersion::V21 => "21",
      DataVersion::V22 => "22",
    }
  }

  /// The version whose additions the home holds. Versions 14 to 21 each add to the one before; version 22 takes
  /// version 17's set, so that the default home leaves out the opt-in additions of versions 18 to 21.
  fn additions(self) -> DataVersion {
    if self == DataVersion::V22 { DataVersion::V17 } else { self }
  }

  /// Whether the serve fixture's Waiting on you item sits on its row's manager child. Earlier versions put it on the
  /// worker child.
  pub(crate) fn puts_fixture_waiting_on_manager(self) -> bool {
    self == DataVersion::V22
  }

  /// Whether the home holds the voice recordings of the serve shape (`voice_recordings`).
  pub(crate) fn seeds_voice_recordings(self) -> bool {
    self.additions() >= DataVersion::V15
  }

  /// Whether the home holds the usage ledger (`usage_ledger`).
  pub(crate) fn seeds_usage_ledger(self) -> bool {
    self.additions() >= DataVersion::V16
  }

  /// Whether the usage ledger holds the priced calls of the seeded week (`usage_ledger::calls`).
  pub(crate) fn seeds_priced_rows(self) -> bool {
    self.additions() >= DataVersion::V17
  }

  /// Whether the serve home holds the artifact-comment bubble and the open sudo request (`bubble_and_pending`).
  pub(crate) fn seeds_bubble_and_pending(self) -> bool {
    self.additions() >= DataVersion::V18
  }

  /// Whether the usage ledger holds the calls of the model with no list price (`usage_ledger::UNPRICED_MODEL`). Version
  /// 19 leaves them out. The usage page answers a last week with such a model either way.
  pub(crate) fn keeps_unpriced_calls(self) -> bool {
    self.additions() < DataVersion::V19
  }

  /// Whether the home holds the synthetic Claude credential at its root (`claude_credential`).
  pub(crate) fn seeds_claude_credential(self) -> bool {
    self.additions() >= DataVersion::V19
  }

  /// Whether the fixture session holds the artifact page that its bubble names (`bubble_and_pending`).
  pub(crate) fn seeds_fixture_artifact_page(self) -> bool {
    self.additions() >= DataVersion::V19
  }

  /// Whether the serve home holds the session whose links draw as artifact cards (`card_target`).
  pub(crate) fn seeds_card_target(self) -> bool {
    self.additions() >= DataVersion::V20
  }

  /// Whether some manager sessions hold chat thread messages whose replies carry mention markers (`thread_replies`).
  pub(crate) fn seeds_thread_replies(self) -> bool {
    self.additions() >= DataVersion::V21
  }

  /// Whether the artifact links and run records name the output path, as versions before 19 do. A version 19 home names
  /// `UNHOSTED_HOME_ROOT` instead (`generate`).
  pub(crate) fn names_output_path(self) -> bool {
    self.additions() < DataVersion::V19
  }

  /// Whether the manifest declares the files beside the sessions and their total byte count (`declared_files`).
  pub(crate) fn declares_files(self) -> bool {
    self.additions() >= DataVersion::V19
  }
}

/// The kind of home that `generate` writes.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Shape {
  /// Sessions with metadata and an event log, and no task-tree node. The newest rows, `NEWEST_WEB_STATUS_ROWS` of them,
  /// carry a `web_status` goal. Four of its manager sessions, in the middle of the listing, carry the cron fixture's
  /// tasks. A start of this home logs a node failure for each session, since no boot marker skips them.
  #[default]
  Default,
  /// Sessions of the default size curve, written as the task nodes of a production startup (`task_tree`), with the
  /// boot marker and the cron fixture. Each open task's last run is live, and `live-runs.txt` lists it, so a release start of
  /// the startup lab reattaches a process to it. It needs at least 12 sessions, the first count with a parent slot; some seeds can still
  /// lack an eligible parent.
  TaskTree,
  /// The task-tree shape with no live run. A serve trial starts no process to reattach, so a live run would drain at its
  /// start and log a node failure. Each run keeps the end its record states. The improve rounds' shared home is this
  /// shape, named by `DATA_VERSION`. It also writes the fixture row that a ux round captures: one sidebar row that
  /// carries six row indicators (the child count, the unread dot, the pending-trigger bell, both waiting boxes and the
  /// loader) with a long display name and a backend whose label is long (`task_tree::ServeFixture`). It needs at least
  /// 43 sessions, the first count whose keep plan includes two open tasks; a particular seed can still lack the roots
  /// and children the fixture needs. From version 15 on, it also seeds the voice recordings of three manager sessions
  /// (`voice_recordings`), so it needs three manager sessions with a run and a span of two hours.
  ServeTaskTree,
  /// Sessions of the default size curve, each with a synthetic task spec sized so that its session row matches a live
  /// view's rows. The default shape writes no task spec.
  View,
  /// The view shape, plus the match sets of the sidebar search view: archived sessions whose names carry each query the
  /// view searches for, so each answer's body matches a live home's answer (`SEARCH_MATCH_SETS` in `generate.rs`).
  Search,
}

impl Shape {
  pub(crate) fn is_default(&self) -> bool {
    *self == Shape::Default
  }

  /// Whether the shape writes the task tree (`task_tree`), with or without its live runs.
  pub fn is_task_tree(self) -> bool {
    matches!(self, Shape::TaskTree | Shape::ServeTaskTree)
  }
}

/// The language of the seeded prose, titles and table labels that `generate` writes.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Language {
  /// Each sentence and topic takes Chinese or English with equal odds: the home of the hourly improve rounds, whose
  /// bytes stay those of the data version.
  #[default]
  Mixed,
  /// Every sentence, title and label is English. The README screenshots use it, because a public README shows one
  /// language.
  English,
}

impl Language {
  pub(crate) fn is_mixed(&self) -> bool {
    *self == Language::Mixed
  }
}
