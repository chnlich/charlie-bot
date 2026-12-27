//! The opening check of `charliebot web status set`: the opening content of each linked page that a new or changed
//! Waiting on you item links is checked, and a term that it leaves unexplained refuses the set before anything is
//! stored. Each check records under `opening`, and once `HOLD_LIMIT` held reads of a page's link precede the
//! submission the set stores and lists the findings instead. A plan page is exempt, because its section 1 was checked
//! at its lineage's first registration.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use charliebot_agents::cli_host::CliHost;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::{CliExit, HELD_EXIT_CODE};
use charliebot_cli_common::files;
use charliebot_compat::file_urls;
use charliebot_core::paths;
use charliebot_tasks::cold_read;
use charliebot_tasks::cold_read_opening::{self, OpeningVerdict};
use serde_json::Value;

use crate::cli_requests::ColdReadCheck;
use crate::route_paths::COLD_READ_CHECK_PATH;

/// The held opening reads of a page's link that must precede a submission before the set stores on it and lists its
/// findings.
const HOLD_LIMIT: u64 = 2;

/// What one opening check returns: the verdict, the backend that answered, and the judge's replies.
type ProbeAnswer = anyhow::Result<(OpeningVerdict, String, Vec<String>)>;

/// One checked page's record payload: the item the check ran for, the backend and judge answers that gave the
/// verdict, and the terms the page failed.
struct Checked<'a> {
  item: &'a Value,
  backend: String,
  verdict: OpeningVerdict,
  replies: Vec<String>,
}

/// What one gate pass decided: the reads to record, the lines to print, and whether the set is refused.
struct GatePlan<'a> {
  reads: Vec<Checked<'a>>,
  lines: Vec<String>,
  refuses: bool,
}

/// Refuses the set when a linked page's opening leaves a term unexplained and fewer than `HOLD_LIMIT` held reads of
/// its link precede the submission; at the limit the findings print as listed reminders and the set proceeds. The
/// refusal prints one line per term and exits 3. Pages that are not served from this host, and plan pages, pass
/// without a probe. `held_reads` is the unread result's `opening_held_reads`: each linked page's held count.
pub fn gate(
  host: &CliHost,
  session_id: &str,
  unread: &[Value],
  held_reads: Option<&Value>,
) -> Result<(), CliExit> {
  let session_dir = paths::realpath(&host.cfg.sessions_dir().join(session_id));
  let plan = collect(&session_dir, unread, held_reads, &|opening: &str, dir: &Path| {
    cold_read_opening::check_opening_record(host, opening, dir)
  })?;
  for read in &plan.reads {
    record_opening(session_id, read.item, &read.backend, &read.verdict, &read.replies)?;
  }
  for line in &plan.lines {
    println!("{line}");
  }
  if !plan.refuses {
    return Ok(());
  }
  println!("Nothing was stored.");
  std::process::exit(HELD_EXIT_CODE);
}

/// Checks the opening of each linked page once and decides each page's lines: its refusals while its held reads are
/// below `HOLD_LIMIT`, else its listed reminders. `check` is the opening probe, injected so the decision is testable.
fn collect<'a, F>(
  session_dir: &Path,
  unread: &'a [Value],
  held_reads: Option<&Value>,
  check: &F,
) -> Result<GatePlan<'a>, CliExit>
where
  F: Fn(&str, &Path) -> ProbeAnswer,
{
  let mut checked: HashSet<PathBuf> = HashSet::new();
  let mut reads = Vec::new();
  let mut lines = Vec::new();
  let mut refuses = false;
  for item in unread {
    let link = item.get("link").and_then(Value::as_str);
    let Some(path) = file_urls::host_file(link).map_err(CliExit::error)? else {
      continue;
    };
    if !checked.insert(path.clone()) {
      continue;
    }
    let file_name =
      path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    if cold_read_opening::is_plan_page(&file_name) {
      continue;
    }
    let page = files::read_text_mode(&path)?;
    let section = cold_read_opening::page_opening(&page, &file_name).map_err(anyhow_exit)?;
    let (verdict, backend, replies) = check(section, session_dir).map_err(anyhow_exit)?;
    let label = path.display().to_string();
    let held = held_of(held_reads, link);
    if held >= HOLD_LIMIT {
      lines.extend(cold_read_opening::listed_lines(&label, &verdict));
    } else {
      let refusals = cold_read_opening::refusal_lines(&label, &verdict);
      refuses |= !refusals.is_empty();
      lines.extend(refusals);
    }
    reads.push(Checked { item, backend, verdict, replies });
  }
  Ok(GatePlan { reads, lines, refuses })
}

/// The held opening reads the unread result reports for the item's `link`; zero when it reports none.
fn held_of(held_reads: Option<&Value>, link: Option<&str>) -> u64 {
  link
    .and_then(|link| held_reads.and_then(|reads| reads.get(link)))
    .and_then(Value::as_u64)
    .unwrap_or(0)
}

/// Records one page's opening read under the check `opening`, with the terms it failed and the judge's answers when
/// a judge call ran.
fn record_opening(
  session_id: &str,
  item: &Value,
  backend: &str,
  verdict: &OpeningVerdict,
  replies: &[String],
) -> Result<(), CliExit> {
  let answer = (!replies.is_empty()).then(|| replies.join("\n"));
  let check = ColdReadCheck {
    session_id,
    name: cold_read::OPENING,
    text: None,
    item: Some(item),
    backend,
    findings: Some(verdict.failed.as_slice()),
    answer: answer.as_deref(),
  };
  client::post_typed::<_, Value>(COLD_READ_CHECK_PATH, &check, None, &[])?;
  Ok(())
}

fn anyhow_exit(error: anyhow::Error) -> CliExit {
  CliExit::error(format!("{error:#}"))
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  /// The held count the unread result reports for `link`.
  fn held_map(entries: &[(&str, u64)]) -> Value {
    Value::Object(entries.iter().map(|(link, count)| (link.to_string(), json!(*count))).collect())
  }

  /// A verdict that fails `term` as an ordinary unexplained term.
  fn failing(term: &str) -> OpeningVerdict {
    OpeningVerdict { failed: vec![term.to_string()], agent_work: Vec::new(), coined: Vec::new() }
  }

  /// The check stub: every page fails `term` with no judge call.
  fn check_failing(term: &'static str) -> impl Fn(&str, &Path) -> ProbeAnswer {
    move |_, _| Ok((failing(term), "stub-backend".to_string(), Vec::new()))
  }

  /// A page with an opening section, linked by its absolute path.
  fn linked_page(dir: &Path) -> Value {
    let path = dir.join("note_page.html");
    std::fs::write(&path, "<html><body><section><p>Opening.</p></section></body></html>")
      .expect("the page writes");
    json!({"text": "Pick", "link": path.display().to_string()})
  }

  #[test]
  fn a_failing_opening_refuses_below_the_limit_and_lists_at_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let unread = vec![linked_page(dir.path())];
    let link = unread[0]["link"].as_str().unwrap().to_string();

    for held in 0..HOLD_LIMIT {
      let held_reads = held_map(&[(link.as_str(), held)]);
      let plan = collect(dir.path(), &unread, Some(&held_reads), &check_failing("FROBNICATOR"))
        .expect("the gate collects");
      assert!(plan.refuses, "held reads {held} still refuse");
      assert_eq!(plan.reads.len(), 1, "each submission records its read");
      assert!(
        plan.lines.iter().all(|line| line.starts_with("FAIL opening")),
        "held reads {held}: {:?}",
        plan.lines
      );
    }
    let held_reads = held_map(&[(link.as_str(), HOLD_LIMIT)]);
    let plan = collect(dir.path(), &unread, Some(&held_reads), &check_failing("FROBNICATOR"))
      .expect("the gate collects");
    assert!(!plan.refuses, "the third submission lists its findings");
    assert!(plan.lines.iter().all(|line| line.starts_with("Listed opening")), "{:?}", plan.lines);
  }

  #[test]
  fn a_passing_opening_records_without_lines_or_refusal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let unread = vec![linked_page(dir.path())];
    let pass = |_: &str, _: &Path| {
      Ok((
        OpeningVerdict { failed: Vec::new(), agent_work: Vec::new(), coined: Vec::new() },
        "stub-backend".to_string(),
        Vec::new(),
      ))
    };

    let plan = collect(dir.path(), &unread, None, &pass).expect("the gate collects");

    assert!(!plan.refuses && plan.lines.is_empty());
    assert_eq!(plan.reads.len(), 1, "the passing read records too");
  }

  #[test]
  fn two_items_on_one_page_check_and_record_it_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let first = linked_page(dir.path());
    let mut second = first.clone();
    second["text"] = json!("Other words");
    let unread = vec![first, second];

    let plan =
      collect(dir.path(), &unread, None, &check_failing("FROBNICATOR")).expect("the gate collects");

    assert_eq!(plan.reads.len(), 1, "the page is checked once");
    assert_eq!(plan.lines.len(), 1, "one set of lines, not one per item");
  }
}
