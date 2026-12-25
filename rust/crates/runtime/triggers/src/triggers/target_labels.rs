//! The labels a wake gives its watch targets, and the note it carries for a probe error.

use charliebot_compat::host_auth_page::login_row_id;
use charliebot_store::trigger_files::WatchTarget;

/// The log part of a target label, or nothing for a target without a log.
pub(super) fn log_suffix(log: Option<&str>) -> String {
  log.map_or_else(String::new, |log| format!(", log {log}"))
}

/// The label of a pid that is still alive, with its log.
pub(super) fn still_alive_label(pid_label: &str, log: Option<&str>) -> String {
  format!("{pid_label}{}", log_suffix(log))
}

/// The label of a Slurm job, with its host when it is remote.
pub(super) fn slurm_label(host: Option<&str>, job_id: i64) -> String {
  host.map_or_else(|| format!("slurm:{job_id}"), |host| format!("{host}:slurm:{job_id}"))
}

/// The label a wake gives one target that is still alive when its wait runs out.
pub(super) fn alive_label(target: &WatchTarget) -> String {
  match target {
    WatchTarget::LocalPid { pid, log, .. } => still_alive_label(&pid.to_string(), log.as_deref()),
    WatchTarget::RemotePid { host, pid, log, .. } => {
      still_alive_label(&format!("{host}:{pid}"), log.as_deref())
    }
    WatchTarget::SlurmJob { host, job_id } => slurm_label(host.as_deref(), *job_id),
    WatchTarget::Login { name } => login_row_id(name),
    WatchTarget::GithubTests { repo, at } => at.label(repo),
  }
}

/// The one-line note a wake carries for a probe error: its first line, cut at 120 characters.
pub(super) fn probe_error_note(error: &str) -> String {
  error.lines().next().unwrap_or_default().chars().take(120).collect()
}
