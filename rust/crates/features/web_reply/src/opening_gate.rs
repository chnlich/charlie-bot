//! The opening check of `charliebot web status set`: the opening content of each linked page that a new or changed
//! Waiting on you item links is checked, and a term that it leaves unexplained refuses the set before anything is
//! stored. A plan page is exempt, because its section 1 was checked at its lineage's first registration.

use charliebot_agents::cli_host::CliHost;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::files;
use charliebot_compat::file_urls;
use charliebot_core::paths;
use charliebot_tasks::cold_read_opening;
use serde_json::Value;

/// Refuses the set when a linked page's opening leaves a term unexplained. The refusal prints one line per term
/// and exits 3. Pages that are not served from this host, and plan pages, pass without a probe.
pub fn gate(host: &CliHost, session_id: &str, unread: &[Value]) -> Result<(), CliExit> {
  let session_dir = paths::realpath(&host.cfg.sessions_dir().join(session_id));
  let mut lines = Vec::new();
  let mut notes = Vec::new();
  for item in unread {
    let link = item.get("link").and_then(Value::as_str);
    let Some(path) = file_urls::host_file(link).map_err(CliExit::error)? else {
      continue;
    };
    let file_name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    if cold_read_opening::is_plan_page(&file_name) {
      continue;
    }
    let page = files::read_text_mode(&path)?;
    let section = cold_read_opening::page_opening(&page, &file_name).map_err(anyhow_exit)?;
    let verdict = cold_read_opening::check_opening(host, section, &session_dir).map_err(anyhow_exit)?;
    let label = path.display().to_string();
    notes.extend(cold_read_opening::report_lines(&label, &verdict.reported));
    lines.extend(cold_read_opening::refusal_lines(&label, &verdict.failed));
  }
  for line in &notes {
    eprintln!("{line}");
  }
  if lines.is_empty() {
    return Ok(());
  }
  for line in &lines {
    println!("{line}");
  }
  println!("Nothing was stored.");
  std::process::exit(3);
}

fn anyhow_exit(error: anyhow::Error) -> CliExit {
  CliExit::error(format!("{error:#}"))
}
