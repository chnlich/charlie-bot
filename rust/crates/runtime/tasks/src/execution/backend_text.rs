//! The backend wording and membership the quota fallback's notices and the owner alert share: whether a backend id is
//! the session's own backend or a member of it, the label a backend shows, and a moment in UTC.

use charliebot_agents::slot_selector::format_minutes;
use charliebot_core::config::{CharlieBotConfig, LabelStyle};
use charliebot_store::metadata::UtcDateTime;

/// Whether `backend_id` is the session's own backend or a member of it.
pub(super) fn is_own(cfg: &CharlieBotConfig, own: &str, backend_id: &str) -> bool {
  backend_id == own
    || cfg
      .backends
      .pool(own)
      .is_some_and(|pool| pool.members.iter().any(|member| member.backend == backend_id))
}

/// The label of a backend as the page shows it: a pool's label, or one option's.
pub(super) fn label(cfg: &CharlieBotConfig, backend_id: &str) -> String {
  cfg.backends.session_model_label(backend_id, "", LabelStyle::Full)
}

/// The moment as the messages state it: minutes, in UTC.
pub(super) fn time_text(at: UtcDateTime) -> String {
  format!("{} UTC", format_minutes(at).replace('T', " ").trim_end_matches("+00:00"))
}
