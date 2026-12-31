//! The `/host-auth` row vocabulary that `features/host_auth` owns and the other features read through the registry: a
//! row's state, the finding of its latest check, the probe verdict an ssh host answers with, the cached login
//! catalog, and what a catalog row says about renewing its login.
//!
//! `host_auth` derives a row's state from a finding and runs every row check through one function. `features/web_reply`
//! checks a login item through the same reader before it stores the item, and `features/cron` names the login row that
//! a host's derived Waiting on you item targets. Those features reach the vocabulary here, not through `host_auth`. The
//! readers that combine this vocabulary with the runtime's context belong to `registry`, so this module stays a leaf.

use time::OffsetDateTime;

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

/// What a catalog row says about renewing its login while the row reads `ok`: the one verdict the page's `expiry_soon`
/// mark, the watch registration, the wait, the ask and the message share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginRenewal {
  /// The login still works and the user can renew it now; `ends_at` is its approval end.
  Due { ends_at: OffsetDateTime },
  /// The approval end passed while a cached `ok` from before it still stands.
  Overdue { ends_at: OffsetDateTime },
  /// A login bound to an ssh host inside the renew limit: while the host accepts connections a login gives no new
  /// link, so the login cannot be renewed early.
  Held,
}

impl LoginRenewal {
  /// `Ends <the end's local stamp>, in <the whole hours left> h.` for a login due for renewal, `None` for any other
  /// verdict. A zone that does not resolve gives `None`, and the caller's text falls back to the plain readback.
  pub fn ends_text(&self, now: OffsetDateTime) -> Option<String> {
    let LoginRenewal::Due { ends_at } = *self else {
      return None;
    };
    let hours = (ends_at - now).whole_hours().max(1);
    let stamp = charliebot_core::instance_zone::stamp_text(ends_at.unix_timestamp()).ok()?;
    Some(format!("Ends {stamp}, in {hours} h."))
  }
}

/// One configured `/host-auth` login row as the cached state gives it, with no live probe: its name, the text the page shows for
/// it, the ssh host it is bound to, its cached state and detail, the time its login was last approved, and what the
/// row says about renewing the login.
#[derive(Clone, Debug, PartialEq)]
pub struct HostLoginRow {
  pub name: String,
  pub label: String,
  pub alias: Option<String>,
  pub state: RowState,
  pub detail: String,
  pub approved_at: Option<String>,
  /// The row's renewal verdict; `None` when the login is not due for renewal, cannot be renewed early, or does not
  /// read `ok`.
  pub renewal: Option<LoginRenewal>,
}

impl HostLoginRow {
  /// Whether the row asks the user for its login: it reads `needs_user`, or its login is due for renewal or has
  /// passed its end while the cached `ok` stands. An `ok` row that is not due, and one held because it cannot be
  /// renewed early, asks nothing.
  pub fn asks(&self) -> bool {
    self.state == RowState::NeedsUser
      || matches!(self.renewal, Some(LoginRenewal::Due { .. } | LoginRenewal::Overdue { .. }))
  }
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
