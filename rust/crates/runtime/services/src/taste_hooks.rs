//! The two read-only callbacks that let one feature reach another without a crate dependency. `features/taste`
//! registers [`TasteHooks`] and `features/artifacts` registers [`PageForksReader`], each once at startup. A caller in
//! another feature reads them through the `RuntimeHooks` accessors in `taste_slots`. A registry that holds no registration
//! fails at that read.
//!
//! The signatures name only paths, strings, the store and [`PageForksSource`], so this module depends on no feature
//! type and no registry type. `registry.rs` stores these traits, and a `&RuntimeHooks` coerces to [`PageForksSource`] at
//! each call, so the module graph has no cycle through the registry.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use charliebot_core::RepoRoot;
use charliebot_store::Store;

/// The taste package's checks of a page's choice precedents, and the gate that a delivery passes through. The checks
/// that read a page's open decisions take the page-forks source and look the reader up only when they need it.
pub trait TasteHooks: Send + Sync {
  /// The `taste-cited` verdict of an HTML page: whether every choice precedent it cites is active, and its detail.
  fn check_citations(&self, html: &str, home: &Path) -> anyhow::Result<(bool, String)>;

  /// The choice-precedent ids that `text` names, each as its digits (`T1886` names `1886`), under the citation scan.
  fn precedent_ids_in(&self, text: &str) -> BTreeSet<String>;

  /// The `shorthand-glossed` findings of the texts a command would deliver, one per unglossed id, empty when each passes.
  /// A caller passes only the texts that the stored state does not hold unchanged: an unchanged text is not judged.
  fn check_shorthand_texts(&self, texts: &[&str], home: &Path) -> anyhow::Result<Vec<String>>;

  /// The `shorthand-glossed` refusal for the HTML page at `page`, or `None` when it passes.
  fn check_shorthand_page(&self, page: &Path, home: &Path) -> anyhow::Result<Option<String>>;

  /// The library ids that `texts` cite, each as `T<id>`, for those the library holds. A model cannot see the library,
  /// so the shorthand rule names these ids for it.
  fn library_ids_in(&self, texts: &[&str], home: &Path) -> anyhow::Result<BTreeSet<String>>;

  /// Starts the taste-match check of `page` in the calling session, or reuses a live or completed one that already
  /// covers the page's open forks. `repo_root` resolves the check's rule file to the served copy the worker reads.
  /// Returns the line that reports which.
  fn spawn_taste_check(
    &self,
    source: &dyn PageForksSource,
    repo_root: &RepoRoot,
    home: &Path,
    session_id: &str,
    page: &Path,
  ) -> anyhow::Result<String>;

  /// The reason a page of the calling session may not be delivered yet, or `None` when it may go out.
  /// `store` is the live store of a server caller; a caller without one reads the session's files.
  fn check_delivery_page(
    &self,
    source: &dyn PageForksSource,
    store: Option<&Store>,
    home: &Path,
    session_id: &str,
    page: &Path,
  ) -> anyhow::Result<Option<String>>;

  /// The cold-read hold of `check_delivery_page` alone: the reason no cold read has cleared the page at `page` for the
  /// session `session_id` to deliver, or `None` when it may go out.
  fn check_unread_page(
    &self,
    store: Option<&Store>,
    home: &Path,
    session_id: Option<&str>,
    page: &Path,
  ) -> anyhow::Result<Option<String>>;

  /// The reason a reply text may not be delivered yet: every local file its links name runs the page gate.
  fn check_delivery_text(
    &self,
    source: &dyn PageForksSource,
    store: Option<&Store>,
    home: &Path,
    session_id: &str,
    text: &str,
  ) -> anyhow::Result<Option<String>>;
}

/// One answer the approver marked on a page: the question of a resolved fork and the text of its answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApproverAnswer {
  /// The fork's question, whitespace collapsed.
  pub question: String,
  /// The text of the fork's `p.resolved` that carries the approver's answer marker, whitespace collapsed.
  pub answer: String,
}

/// The artifacts package's reader of a page's open forks, settled lines and approver answers.
pub trait PageForksReader: Send + Sync {
  /// The normalized question of each open fork of `page`, in page order.
  fn open_fork_questions(&self, page: &Path) -> anyhow::Result<Vec<String>>;
  /// The normalized `span.fn` number of each open fork of `page`, in page order; `None` for an open fork with no
  /// number, which no page pick can name.
  fn open_fork_numbers(&self, page: &Path) -> anyhow::Result<Vec<Option<String>>>;
  /// The normalized text of each line of the page's settled block (`details#settled`), in page order.
  fn settled_lines(&self, page: &Path) -> anyhow::Result<Vec<String>>;
  /// The `span.fn` number and normalized question of each numbered fork of `page`, resolved or open, in page order.
  fn numbered_questions(&self, page: &Path) -> anyhow::Result<Vec<(String, String)>>;
  /// The answers the approver marked on the page's resolved forks, in page order.
  fn approver_answers(&self, page: &Path) -> anyhow::Result<Vec<ApproverAnswer>>;
}

/// The registry's page-forks reader, looked up by a check only when the check reads a page's open forks. `RuntimeHooks`
/// implements it in `taste_slots`.
pub trait PageForksSource {
  /// The registered page-forks reader; fails when no package registers one.
  fn page_forks_reader(&self) -> anyhow::Result<Arc<dyn PageForksReader>>;
}
