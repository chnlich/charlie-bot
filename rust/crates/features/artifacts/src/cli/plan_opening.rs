//! The opening check of `charliebot plan present`: a new lineage's first version is checked before it registers, and a
//! term that its section 1 leaves unexplained refuses the registration. `plan amend` does not run it. Section 1 stays
//! frozen at the words this check passed.

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::files;
use charliebot_core::posix_path;
use charliebot_tasks::cold_read_opening;

use crate::plan_paths;

/// Refuses the registration of `file` when its first section leaves a term unexplained. The refusal prints one line per
/// term and exits 3, and nothing registers. A file outside the session directory is refused before it is read.
pub fn gate(lazy_host: &LazyHost, session_id: &str, file: &str) -> Result<(), CliExit> {
  let host = lazy_host.get().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let session_dir = host.cfg.sessions_dir().join(session_id);
  let (candidate, relative) =
    plan_paths::resolve_plan_file(&session_dir, &posix_path::normpath(file));
  if relative.is_none() {
    return Err(CliExit::error(format!("file {file} resolves outside the session directory")));
  }
  let page = files::read_text_mode(&candidate)?;
  let section = cold_read_opening::first_section(&page).map_err(anyhow_exit)?;
  let verdict =
    cold_read_opening::check_opening(host, section, &session_dir).map_err(anyhow_exit)?;
  for line in cold_read_opening::report_lines(file, &verdict.reported) {
    eprintln!("{line}");
  }
  let lines = cold_read_opening::refusal_lines(file, &verdict);
  if lines.is_empty() {
    return Ok(());
  }
  for line in &lines {
    println!("{line}");
  }
  println!("Nothing was registered.");
  std::process::exit(3);
}

fn anyhow_exit(error: anyhow::Error) -> CliExit {
  CliExit::error(format!("{error:#}"))
}
