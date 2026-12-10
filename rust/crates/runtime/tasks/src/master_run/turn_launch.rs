//! The `master_cc_starting` line that a lead turn's first process logs as it starts. It names the login the launch runs
//! on, with that login's latest utilization reading and the other sessions whose running turns run on it.

use std::path::Path;

use charliebot_core::config::BackendOption;
use charliebot_registry::backend::Launch;

/// Logs `master_cc_starting` for a lead turn's first process. `utilization` is the login's latest reading, `None` when no
/// reading is held. `holders` lists the other sessions whose running turns run on the login, empty when none.
pub(super) fn log_turn_start(
  session_id: &str,
  option: &BackendOption,
  prompt_chars: usize,
  resume_session: bool,
  cwd: &Path,
  launch: &Launch,
) {
  let record = launch.login_record.as_ref();
  tracing::info!(
    target: "charliebot_tasks",
    session = %session_id,
    backend = %option.backend_type,
    model = %option.model,
    prompt_chars,
    resume_session,
    cwd = %cwd.display(),
    account = launch.account_label.as_deref(),
    utilization = ?record.and_then(|record| record.utilization),
    holders = ?record.map_or(&[][..], |record| record.holders.as_slice()),
    "master_cc_starting"
  );
}
