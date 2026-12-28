//! The `/host-auth` row vocabulary that `features/host_auth` owns and the other features read through the registry: a
//! row's state, the finding of its latest check, the probe verdict an ssh host answers with, and the cached login
//! catalog.
//!
//! `host_auth` derives a row's state from a finding and runs every row check through one function. `features/web_reply`
//! checks a login item through the same reader before it stores the item, and `features/cron` names the login row that
//! a host's derived Waiting on you item targets. Those features reach the vocabulary here, not through `host_auth`. The
//! readers that combine this vocabulary with the runtime's context belong to `registry`, so this module stays a leaf.

/// The longest a readback runs before its check times out, in seconds. A write-time check waits for no longer.
pub const READBACK_TIMEOUT_SEC: u64 = 30;

/// A host probe's verdict. Its word is what the state file and the status JSON hold, and `as_str` is the one place
/// that maps each verdict to its word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeStatus {
  Ok,
  NeedsOkta,
  NeedsInteractiveAuth,
  RouterRejected,
  Unreachable,
}

impl ProbeStatus {
  const ALL: [ProbeStatus; 5] = [
    ProbeStatus::Ok,
    ProbeStatus::NeedsOkta,
    ProbeStatus::NeedsInteractiveAuth,
    ProbeStatus::RouterRejected,
    ProbeStatus::Unreachable,
  ];

  /// The verdict's word in the state file and the status JSON.
  pub fn as_str(self) -> &'static str {
    match self {
      ProbeStatus::Ok => "ok",
      ProbeStatus::NeedsOkta => "needs-okta",
      ProbeStatus::NeedsInteractiveAuth => "needs-interactive-auth",
      ProbeStatus::RouterRejected => "router-rejected",
      ProbeStatus::Unreachable => "unreachable",
    }
  }

  /// The verdict that a stored word names, or `None` for a word that no probe writes.
  pub fn from_word(word: &str) -> Option<ProbeStatus> {
    ProbeStatus::ALL.into_iter().find(|status| status.as_str() == word)
  }

  /// Whether this verdict waits for the user to approve the host's login.
  pub fn awaits_approval(self) -> bool {
    matches!(
      self,
      ProbeStatus::NeedsOkta | ProbeStatus::NeedsInteractiveAuth | ProbeStatus::RouterRejected
    )
  }
}

/// What a row's latest check or attempt found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finding {
  /// A host probe's verdict.
  Probe(ProbeStatus),
  /// A check that ran with no approval before it. `exit` is `None` when the timeout ended the check.
  Check { exit: Option<i32> },
  /// A check that ran after its login exited 0. `exit` is `None` when the timeout ended the check.
  CheckAfterApproval { exit: Option<i32> },
  /// A command that cannot run: its file is missing, or it could not be started.
  CannotRun,
  /// A start that gave no approval link.
  StartFailed,
  /// A link probe that found no approval link before its timeout, or whose login could not run. A row takes this
  /// finding only while its check says a login is needed.
  LinkNotFound,
  /// A Start attempt ended the check, or is live, so the check records nothing and the row keeps its cached state.
  Superseded,
  /// A check with nothing to read: the row's host is a Tailscale check-mode host, which a row check does not contact,
  /// or its readback borrows the ssh master of such a host while none is open. The check records nothing, and the row
  /// keeps its cached state.
  NothingRead,
}

/// A row's state. `Unchecked` is a row with no current answer: no check has answered it yet, or it is bound to a
/// Tailscale check-mode host whose stored `ok` is older than the probe interval and could not be renewed. The findings
/// that leave a check's answer so are [`Finding::Superseded`] and [`Finding::NothingRead`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
  NeedsUser,
  Broken,
  Unreachable,
  Unchecked,
  Ok,
}

impl RowState {
  /// The state's word in the status JSON.
  pub fn id(self) -> &'static str {
    match self {
      RowState::NeedsUser => "needs_user",
      RowState::Broken => "broken",
      RowState::Unreachable => "unreachable",
      RowState::Unchecked => "unchecked",
      RowState::Ok => "ok",
    }
  }

  /// The state's word on the page.
  pub fn label(self) -> &'static str {
    match self {
      RowState::NeedsUser => "Needs you",
      RowState::Broken => "Broken",
      RowState::Unreachable => "Unreachable",
      RowState::Unchecked => "Not checked yet",
      RowState::Ok => "Available",
    }
  }
}

/// One `/host-auth` row, login or ssh host, that needs the user or is broken: the row's id, which is its fragment on the
/// page, the text the page shows for it, its cached state and detail.
#[derive(Clone, Debug, PartialEq)]
pub struct AttentionRow {
  pub id: String,
  pub label: String,
  pub state: RowState,
  pub detail: String,
}

/// One configured `/host-auth` login row as the cached state gives it, with no live probe: its name, the text the page shows for
/// it, the ssh host it is bound to, its cached state and detail, and the time its login was last approved.
#[derive(Clone, Debug, PartialEq)]
pub struct HostLoginRow {
  pub name: String,
  pub label: String,
  pub alias: Option<String>,
  pub state: RowState,
  pub detail: String,
  pub approved_at: Option<String>,
}

/// One login row that open sessions watch, whatever its state: the row's name, and the session that holds its ask with
/// that session's name and watch message.
#[derive(Clone, Debug, PartialEq)]
pub struct LoginWait {
  pub login: String,
  pub session_id: String,
  pub session_name: String,
  pub message: String,
}
