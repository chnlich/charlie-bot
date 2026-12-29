//! One status row before it is rendered, and the next step its state asks of the user.
//!
//! The status table builds rows, and the debug message reads them. Both depend on this module, so the table and the
//! message do not depend on each other.

use charliebot_core::config::HOST_AUTH_BROWSER_LOGINS_PATH;
use time::OffsetDateTime;

use crate::attention::RowState;
use crate::browser_login::LiveAttempt;
use crate::config::BrowserLoginConfig;
use crate::login_state::LoginState;

/// One row before it is rendered. The debug message reads the facts a row shows.
pub(crate) struct Row<'a> {
  pub(crate) id: String,
  pub(crate) name: String,
  pub(crate) alias: Option<String>,
  pub(crate) hostname: Option<String>,
  pub(crate) login: Option<&'a BrowserLoginConfig>,
  pub(crate) state: RowState,
  pub(crate) detail: String,
  pub(crate) checked_at: Option<String>,
  pub(crate) approved_at: Option<String>,
  pub(crate) expires_at: Option<OffsetDateTime>,
  pub(crate) record: LoginState,
  pub(crate) live: Option<LiveAttempt>,
  /// Whether the row is unchecked because its host's stored `ok` is too old to stand.
  pub(crate) stale: bool,
  /// Whether the row's login is bound to an ssh alias that the ssh config does not hold.
  pub(crate) alias_missing: bool,
  /// The approval end of a Tailscale check-mode login that is marked for renewal, as the row shows it. Its login cannot
  /// be renewed before then.
  pub(crate) renewable_after: Option<String>,
}

impl Row<'_> {
  /// The text that names the row: its login's label, or a host row's alias.
  pub(crate) fn label(&self) -> &str {
    self.login.map_or(&self.name, |login| &login.label)
  }

  /// Whether the row's login is one that only a session's need asks for.
  pub(crate) fn on_demand(&self) -> bool {
    self.login.is_some_and(|login| login.on_demand)
  }

  /// Whether the row asks the user, by [`asks_user`].
  pub(crate) fn asks_user(&self) -> bool {
    asks_user(self.state.id(), self.on_demand())
  }
}

/// Whether a row asks the user for an approval on its own: its state needs the user, and its login is not on demand.
/// The status summary, the home page and the approval DM all take this answer.
pub(crate) fn asks_user(state_id: &str, on_demand: bool) -> bool {
  state_id == RowState::NeedsUser.id() && !on_demand
}

/// The terminal command that a host row's next step asks for, or an empty string when the step asks for none.
pub(crate) fn host_command(row: &Row) -> String {
  let asks = row.state == RowState::NeedsUser || (row.state == RowState::Unchecked && row.stale);
  if row.login.is_none() && asks { format!("ssh {} true", row.name) } else { String::new() }
}

/// The next step a row's state asks of the user. A host row has no login to start, so it names the terminal command.
pub(crate) fn next_step(row: &Row) -> String {
  match (row.state, row.login) {
    (RowState::Ok, _) => row.renewable_after.as_ref().map_or_else(String::new, |end| {
      format!(
        "Nothing to do before {end}: Tailscale gives a new approval link only after this approval ends."
      )
    }),
    (RowState::NeedsUser, Some(login)) if login.on_demand => String::new(),
    (RowState::NeedsUser, Some(_)) => {
      "Start login, approve it in the new tab, and this row follows.".to_string()
    }
    (RowState::NeedsUser, None) => {
      format!(
        "No browser login renews this host. Run {} in a terminal and approve its prompt.",
        host_command(row)
      )
    }
    (RowState::Broken, Some(_)) if row.alias_missing => {
      format!("Add this alias to the ssh config, or fix this entry in {HOST_AUTH_BROWSER_LOGINS_PATH}.")
    }
    (RowState::Broken, Some(login)) if login.claude_config_dir.is_some() => {
      "Start login again. If this persists, check the Claude config directory and .credentials.json."
        .to_string()
    }
    (RowState::Broken, Some(_)) => {
      format!("Start login again. If it fails the same way, fix this entry in {HOST_AUTH_BROWSER_LOGINS_PATH}.")
    }
    (RowState::Broken, None) => {
      unreachable!("a host row takes its state from its probe, which never reads broken")
    }
    (RowState::Unreachable, _) => {
      "The host gave no usable answer. Check the network, then check this row.".to_string()
    }
    (RowState::Unchecked, Some(_)) if row.stale => {
      "Start login to check it, or to renew it when it has expired.".to_string()
    }
    (RowState::Unchecked, None) if row.stale => {
      format!(
        "Run {} in a terminal to check it, or to renew it when it has expired.",
        host_command(row)
      )
    }
    (RowState::Unchecked, _) => "Not checked yet.".to_string(),
  }
}
