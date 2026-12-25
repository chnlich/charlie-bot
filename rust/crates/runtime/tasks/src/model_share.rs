//! The line a worker's report to its lead carries when another model than the configured one answered part of a run:
//! which model, why, and what share of the calls.
//!
//! A run's log tells all three. A `model_fallback_notice` with a `configured_model` and no `content` names a substitute
//! (a quota notice is prose in a chat log and has a `content`). A call is one model response: its `assistant` events
//! share a message id. The total counts the calls of the configured model and of the substitutes, so a subagent started
//! on another model does not enter it.
//!
//! The line is advice to the lead, so nothing here fails a report: a log that cannot be read is logged, and the line
//! says the share is unknown, or is left out when no notice was read.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use charliebot_core::event_types;
use charliebot_core::model_id::model_key;
use charliebot_store::run_records::{RUN_EVENTS_NAME, RunKind, RunRecord};
use charliebot_store::{Store, run_logs};
use memchr::memmem::Finder;
use serde_json::Value;

use crate::completion_evidence::{CompletionEvidence, REVIEW_REF_PREFIX, RUN_REF_PREFIX};

/// First lines that a reader or a parser of a report relies on, so the model line follows them.
const LEADING_MARKS: [&str; 3] = ["CONDITIONS:", "BLOCKED:", "RESULT:"];

/// The summary of a close: `evidence`'s own, with its model lines when the close `reports` them.
pub(crate) async fn close_summary(
  store: &Store,
  session_id: &str,
  evidence: &CompletionEvidence,
  reports: bool,
) -> String {
  if !reports {
    return evidence.summary.clone();
  }
  with_model_lines(store, session_id, &evidence.summary, &evidence.result_refs, None).await
}

/// `summary` with one model line for each run that `result_refs` or `deciding_run` names and whose log holds a
/// substitute. A report whose runs have none comes back byte for byte.
///
/// This reads whole run logs: call it once per report and outside the control lock.
pub(crate) async fn with_model_lines(
  store: &Store,
  session_id: &str,
  summary: &str,
  result_refs: &[String],
  deciding_run: Option<&RunRecord>,
) -> String {
  let mut run_ids: Vec<&str> = result_refs
    .iter()
    .filter_map(|reference| {
      reference.strip_prefix(RUN_REF_PREFIX).or_else(|| reference.strip_prefix(REVIEW_REF_PREFIX))
    })
    .collect();
  run_ids.extend(deciding_run.map(|run| run.id.as_str()));
  let mut seen = HashSet::new();
  let mut logs = Vec::new();
  for run_id in run_ids.into_iter().filter(|run_id| seen.insert(*run_id)) {
    let kind = match store.read_run_sync(session_id, run_id) {
      Ok(Some(run)) => run.kind,
      Ok(None) => continue,
      Err(error) => {
        tracing::warn!(target: "charliebot_tasks", session_id, run_id, error = %error, "model_share_run_unread");
        continue;
      }
    };
    let label = match kind {
      RunKind::Work => "work run",
      RunKind::Review => "review run",
      RunKind::ConditionsCheck => "conditions check run",
      // Reports of improve loops, scheduled handlers and manager turns carry no model line.
      _ => continue,
    };
    let log = store.run_dir(session_id, run_id).join(RUN_EVENTS_NAME);
    if run_logs::resolve(&log).is_some() {
      logs.push((label, log));
    }
  }
  // With no log to read this returns without yielding, so a report without one is delivered as promptly as before.
  if logs.is_empty() {
    return summary.to_string();
  }
  match tokio::task::spawn_blocking(move || model_lines(&logs)).await {
    Ok(lines) => place(summary, &lines),
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", session_id, error = %error, "model_share_read_failed");
      summary.to_string()
    }
  }
}

fn model_lines(logs: &[(&str, PathBuf)]) -> Vec<String> {
  logs.iter().filter_map(|(label, path)| model_line(label, path)).collect()
}

/// `lines` at the top of `summary`, after its first line when that line is one of [`LEADING_MARKS`].
fn place(summary: &str, lines: &[String]) -> String {
  if lines.is_empty() {
    return summary.to_string();
  }
  let block = lines.join("\n");
  let (first, rest) =
    summary.split_once('\n').map_or((summary, None), |(first, rest)| (first, Some(rest)));
  if LEADING_MARKS.iter().any(|mark| first.trim_start().starts_with(mark)) {
    match rest {
      Some(rest) => format!("{first}\n{block}\n{rest}"),
      None => format!("{first}\n{block}"),
    }
  } else {
    format!("{block}\n\n{summary}")
  }
}

/// What one run log says about substitutes.
#[derive(Default)]
struct LogFacts {
  /// The configured model, from the first notice.
  configured: Option<String>,
  substitutes: Vec<String>,
  reason: Option<String>,
  /// The model of each call, by message id.
  calls: HashMap<String, String>,
  /// Whether part of the log could not be read, which makes the counts unreliable.
  incomplete: bool,
}

impl LogFacts {
  fn record_notice(&mut self, event: &Value) {
    if event.get("content").is_some() {
      return;
    }
    let Some(configured) = event[event_types::CONFIGURED_MODEL].as_str().and_then(model_key) else {
      return;
    };
    let served = event[event_types::SERVED_MODELS].as_array().into_iter().flatten();
    for served in served.filter_map(Value::as_str).filter_map(model_key) {
      if served == configured {
        continue;
      }
      self.configured.get_or_insert_with(|| configured.to_string());
      if !self.substitutes.iter().any(|known| known == served) {
        self.substitutes.push(served.to_string());
      }
      if self.reason.is_none() {
        self.reason = event[event_types::FALLBACK_NOTICE_REASON].as_str().map(str::to_string);
      }
    }
  }

  fn record_call(&mut self, event: &Value) {
    let message = &event["message"];
    let Some(model) = message["model"].as_str().and_then(model_key) else { return };
    match message["id"].as_str() {
      Some(id) => {
        self.calls.entry(id.to_string()).or_insert_with(|| model.to_string());
      }
      None => self.incomplete = true,
    }
  }

  fn read(&mut self, path: &Path) -> io::Result<()> {
    let Some(reader) = run_logs::open(path)? else { return Ok(()) };
    let mut reader = BufReader::new(reader);
    let notice_needle = Finder::new(event_types::MODEL_FALLBACK_NOTICE);
    let assistant_needle = Finder::new(br#""type":"assistant""#);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? > 0 {
      let cut_off = line.last() != Some(&b'\n');
      if cut_off || notice_needle.find(&line).is_some() || assistant_needle.find(&line).is_some() {
        match serde_json::from_slice::<Value>(&line) {
          Ok(event) => match event["type"].as_str() {
            Some(event_types::MODEL_FALLBACK_NOTICE) => self.record_notice(&event),
            Some(event_types::ASSISTANT) => self.record_call(&event),
            _ => {}
          },
          Err(_) => self.incomplete = true,
        }
      }
      line.clear();
    }
    Ok(())
  }
}

/// The line for the run log at `path`, or `None` when it names no substitute.
fn model_line(label: &str, path: &Path) -> Option<String> {
  let mut facts = LogFacts::default();
  if let Err(error) = facts.read(path) {
    tracing::warn!(target: "charliebot_tasks", path = %path.display(), error = %error, "model_share_log_unread");
    facts.incomplete = true;
  }
  let configured = facts.configured?;
  let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
  for model in facts.calls.values() {
    *counts.entry(model.as_str()).or_default() += 1;
  }
  let count_of = |model: &str| counts.get(model).copied().unwrap_or(0);
  let substituted: usize = facts.substitutes.iter().map(|model| count_of(model)).sum();
  let total = substituted + count_of(&configured);
  let answered = if facts.incomplete || total == 0 {
    format!(
      "{} answered in place of {configured} in the {label}, share unknown",
      facts.substitutes.join(" and ")
    )
  } else {
    let who = match facts.substitutes.as_slice() {
      [only] => only.clone(),
      several => several
        .iter()
        .map(|model| format!("{model} ({} calls)", count_of(model)))
        .collect::<Vec<_>>()
        .join(" and "),
    };
    // Rounded to the nearest percent.
    let percent = (substituted * 100 + total / 2) / total;
    format!(
      "{who} answered {substituted} of {total} calls ({percent}%) in place of {configured} in the {label}"
    )
  };
  let reason = facts.reason.map(|reason| format!(" Reason: {reason}.")).unwrap_or_default();
  Some(format!("Model: {answered}.{reason}"))
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  fn log(lines: &[Value]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(RUN_EVENTS_NAME);
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(&path, text).unwrap();
    (dir, path)
  }

  fn call(model: &str, id: &str) -> Value {
    json!({"type": "assistant", "message": {"model": model, "id": id}})
  }

  fn notice(served: &str, reason: Option<&str>) -> Value {
    let mut notice = json!({
      "type": "model_fallback_notice",
      "backend": "opt",
      "configured_model": "claude-opus-5-6",
      "served_models": [served],
    });
    if let Some(reason) = reason {
      notice["reason"] = json!(reason);
    }
    notice
  }

  #[test]
  fn a_refusal_fallback_counts_each_response_once_and_skips_other_families() {
    let mut haiku = call("claude-haiku-5-5", "m5");
    haiku["parent_tool_use_id"] = json!("toolu_1");
    let reason = "safeguard refusal (frontier_llm)";
    let (_dir, path) = log(&[
      call("claude-opus-5-6", "m1"),
      notice("claude-opus-5-5", Some(reason)),
      call("claude-opus-5-5", "m2"),
      call("claude-opus-5-5", "m2"),
      call("claude-opus-5-5", "m3"),
      call("claude-opus-5-5", "m4"),
      haiku,
      // A re-attached run announces the same switch again.
      notice("claude-opus-5-5", None),
    ]);

    assert_eq!(
      model_line("work run", &path).unwrap(),
      format!(
        "Model: claude-opus-5-5 answered 3 of 4 calls (75%) in place of claude-opus-5-6 in the work run. \
         Reason: {reason}."
      )
    );
  }

  #[test]
  fn a_log_without_a_model_notice_gives_no_line() {
    let quota = json!({
      "type": "model_fallback_notice",
      "content": "A is out. B answers.",
      "configured_model": "A",
      "served_models": ["B"],
    });
    let (_dir, path) = log(&[call("claude-opus-5-6", "m1"), quota]);
    assert_eq!(model_line("work run", &path), None);
    assert_eq!(model_line("work run", Path::new("/nonexistent/events.jsonl")), None);
  }

  #[test]
  fn an_unreadable_count_says_the_share_is_unknown() {
    let (_dir, path) = log(&[notice("claude-opus-5-5", None)]);
    let unknown =
      "Model: claude-opus-5-5 answered in place of claude-opus-5-6 in the work run, share unknown.";
    assert_eq!(model_line("work run", &path).unwrap(), unknown);

    let text = format!(
      "{}\n{}\n{{\"type\":\"assist",
      notice("claude-opus-5-5", None),
      call("claude-opus-5-5", "m1")
    );
    std::fs::write(&path, text).unwrap();
    assert_eq!(model_line("work run", &path).unwrap(), unknown);
  }

  #[test]
  fn the_line_leads_the_report_unless_a_first_line_is_read() {
    let lines = ["Model: x.".to_string()];
    assert_eq!(place("done", &lines), "Model: x.\n\ndone");
    assert_eq!(place("CONDITIONS: mismatch\nrow", &lines), "CONDITIONS: mismatch\nModel: x.\nrow");
    assert_eq!(place("BLOCKED: approve", &lines), "BLOCKED: approve\nModel: x.");
    assert_eq!(place("done", &[]), "done");
  }
}
