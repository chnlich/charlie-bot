use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result};
use charliebot_core::config::sessions_dir_in;
use charliebot_core::list_price;
use charliebot_core::run_kind::RunKind;
use charliebot_services::usage::{RecordKind, UsageRecord};
use charliebot_store::run_records::RUN_METADATA_NAME;
use charliebot_usage_page::UsageLedger;
use charliebot_usage_page::waste_scan::{ScanOptions, ScanOutput, scan_window};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};
use serde_json::{Value, json};
use tempfile::TempDir;

static CALLER_ENV_LOCK: Mutex<()> = Mutex::new(());

struct CallerEnvGuard {
  _lock: MutexGuard<'static, ()>,
  previous: Option<OsString>,
}

impl CallerEnvGuard {
  fn clear() -> Self {
    let lock = CALLER_ENV_LOCK.lock().expect("environment lock is available");
    let previous = std::env::var_os("CHARLIEBOT_SESSION_ID");
    unsafe { std::env::remove_var("CHARLIEBOT_SESSION_ID") };
    Self { _lock: lock, previous }
  }

  fn set(&self, value: &str) {
    unsafe { std::env::set_var("CHARLIEBOT_SESSION_ID", value) };
  }
}

impl Drop for CallerEnvGuard {
  fn drop(&mut self) {
    match self.previous.take() {
      Some(value) => unsafe { std::env::set_var("CHARLIEBOT_SESSION_ID", value) },
      None => unsafe { std::env::remove_var("CHARLIEBOT_SESSION_ID") },
    }
  }
}

struct Fixture {
  _directory: TempDir,
  home: PathBuf,
  root_session: String,
  expected_total: f64,
}

#[test]
fn scan_reads_sqlite_and_plain_and_compressed_logs_and_writes_outputs() -> Result<()> {
  let _caller = CallerEnvGuard::clear();
  let fixture = fixture()?;
  let out = fixture.home.join("output");
  let output =
    scan_window(&fixture.home, &ScanOptions { days: 7, out: Some(out.clone()), baseline: None })?;
  let ScanOutput::Pointer(pointer) = output else {
    anyhow::bail!("--out should return a JSON pointer");
  };
  let json_path = PathBuf::from(pointer["json"].as_str().context("pointer has no JSON path")?);
  let markdown_path =
    PathBuf::from(pointer["markdown"].as_str().context("pointer has no Markdown path")?);
  let snapshot: Value = serde_json::from_slice(&fs::read(&json_path)?)?;
  let markdown = fs::read_to_string(&markdown_path)?;
  assert_eq!(snapshot["schema_version"], 1);
  assert!(markdown.lines().count() <= 110);
  assert_eq!(snapshot["totals"]["calls"], 6);
  assert_eq!(snapshot["totals"]["runs"], 3);
  assert!(snapshot["totals"]["list_usd"].as_f64().unwrap_or_default() > 0.0);
  assert!(snapshot["patterns"]["E"]["count"].as_u64().unwrap_or_default() >= 1);
  assert!(snapshot["patterns"]["D"]["count"].as_u64().unwrap_or_default() >= 1);
  assert!(snapshot["patterns"]["D1"]["count"].as_u64().unwrap_or_default() >= 1);
  assert!(snapshot["patterns"]["H"]["count"].as_u64().unwrap_or_default() >= 1);
  assert!(snapshot["patterns"]["G"]["count"].as_u64().unwrap_or_default() >= 1);
  assert!(snapshot["patterns"]["F"]["count"].as_u64().unwrap_or_default() >= 1);
  assert!(snapshot["patterns"]["P"]["count"].as_u64().unwrap_or_default() >= 1);
  assert!(snapshot["patterns"]["Q"]["count"].as_u64().unwrap_or_default() >= 1);
  assert!(snapshot["patterns"]["C"]["count"].as_u64().unwrap_or_default() >= 1);
  assert_eq!(snapshot["patterns"]["K"]["count"], 1);
  assert_eq!(snapshot["patterns"]["L"]["count"], 1);
  assert!(snapshot["patterns"]["M"]["count"].as_u64().unwrap_or_default() >= 1);
  assert_eq!(snapshot["guardrails"]["review_rounds_per_impl"], 1.0);
  assert_eq!(snapshot["guardrails"]["compactions"], 1);
  assert!(!markdown.contains("Calling session and descendants:"));
  assert!(!markdown.contains("Calling-session cost:"));

  let mut baseline = snapshot.clone();
  baseline["rates"]["F"]["value"] = json!(0.5);
  for day in baseline["rates"]["F"]["daily"].as_array_mut().context("F has no daily series")? {
    day["value"] = json!(0.5);
    day["numerator"] = json!(0.5);
    day["denominator"] = json!(1.0);
  }
  let baseline_path = fixture.home.join("baseline.json");
  fs::write(&baseline_path, serde_json::to_vec_pretty(&baseline)?)?;
  let baseline_out = fixture.home.join("baseline-output");
  let baseline_result = scan_window(
    &fixture.home,
    &ScanOptions { days: 7, out: Some(baseline_out), baseline: Some(baseline_path) },
  )?;
  let ScanOutput::Pointer(baseline_pointer) = baseline_result else {
    anyhow::bail!("baseline scan with --out should return a pointer");
  };
  let compared: Value = serde_json::from_slice(&fs::read(PathBuf::from(
    baseline_pointer["json"].as_str().context("no JSON path")?,
  ))?)?;
  assert_eq!(compared["baseline_diff"]["rates"]["F"]["current_value"], 1.0);
  assert_eq!(compared["baseline_diff"]["rates"]["F"]["delta"], 0.5);
  assert_eq!(compared["baseline_diff"]["rates"]["F"]["delta_pct"], 100.0);
  assert_eq!(compared["baseline_diff"]["rates"]["F"]["beyond_spread"], true);

  let markdown_output =
    scan_window(&fixture.home, &ScanOptions { days: 7, out: None, baseline: None })?;
  let ScanOutput::Markdown(markdown) = markdown_output else {
    anyhow::bail!("omitting --out should return Markdown");
  };
  assert!(markdown.starts_with("# Usage scan:"));
  assert!(markdown.lines().count() <= 110);
  Ok(())
}

#[test]
fn caller_cost_is_optional_and_includes_descendant_sessions() -> Result<()> {
  let fixture = fixture()?;
  let caller = CallerEnvGuard::clear();
  let omitted = scan_window(&fixture.home, &ScanOptions { days: 7, out: None, baseline: None })?;
  let ScanOutput::Markdown(omitted) = omitted else {
    anyhow::bail!("scan without --out should return Markdown");
  };
  assert!(!omitted.contains("Calling session and descendants:"));

  caller.set(&fixture.root_session);
  let included = scan_window(&fixture.home, &ScanOptions { days: 7, out: None, baseline: None })?;
  let ScanOutput::Markdown(included) = included else {
    anyhow::bail!("scan without --out should return Markdown");
  };
  assert!(included.contains("Calling session and descendants:"));
  assert!(included.contains(&format!("USD {:.4}", fixture.expected_total)));

  Ok(())
}

fn fixture() -> Result<Fixture> {
  let directory = tempfile::tempdir()?;
  let home = directory.path().join("home");
  fs::create_dir_all(&home)?;
  let zone = TimeZone::get("America/Los_Angeles")?;
  let today = Timestamp::now().to_zoned(zone.clone()).date();
  let base_date: Date = today.checked_sub(Span::new().days(2))?;
  let base = base_date.at(12, 0, 0, 0).to_zoned(zone)?.timestamp();
  let model = list_price::price_models().next().context("price table is empty")?.to_string();
  let root_session = "session-root".to_string();
  let child_session = "session-child".to_string();
  let root_run = "run-manager".to_string();
  let child_run = "run-worker".to_string();
  let review_run = "run-review".to_string();
  let root_dir = session_dir(&home, &root_session);
  let child_dir = session_dir(&home, &child_session);
  write_session(&root_dir, &root_session, None, None)?;
  write_session(&child_dir, &child_session, Some(&root_session), Some("implement"))?;
  let root_run_dir = run_dir(&root_dir, &root_run);
  let child_run_dir = run_dir(&child_dir, &child_run);
  let review_run_dir = run_dir(&child_dir, &review_run);
  write_run(
    &root_run_dir,
    &root_run,
    &root_session,
    RunKind::ManagerTurn,
    base,
    base.checked_add(Span::new().hours(3))?,
    None,
    None,
    "native-manager",
    Some(0),
  )?;
  write_run(
    &child_run_dir,
    &child_run,
    &child_session,
    RunKind::Work,
    base.checked_add(Span::new().hours(1))?,
    base.checked_add(Span::new().hours(1).minutes(1))?,
    Some("run-prior"),
    None,
    "native-worker",
    Some(1),
  )?;
  write_run(
    &review_run_dir,
    &review_run,
    &child_session,
    RunKind::Review,
    base.checked_add(Span::new().hours(2))?,
    base.checked_add(Span::new().hours(2).minutes(1))?,
    None,
    Some(&child_run),
    "native-review",
    Some(0),
  )?;
  fs::write(root_run_dir.join("launch_prompt.md"), "new manager turn")?;
  fs::write(root_run_dir.join("prompt_snapshot.json"), br#"{"char_count":20000}"#)?;

  let first_at = base;
  let rewrite_at = base.checked_add(Span::new().hours(2))?;
  let retry_at = rewrite_at.checked_add(Span::new().minutes(3))?;
  let final_at = retry_at.checked_add(Span::new().minutes(3))?;
  let mut root_events = Vec::new();
  let first_tools = [
    ("tool-memo", "Read", json!({"file_path": "memo.md"})),
    ("tool-read-a", "Read", json!({"file_path": "first.txt"})),
    ("tool-read-b", "Read", json!({"file_path": "second.txt"})),
    ("tool-sleep", "Bash", json!({"command": "sleep 30"})),
  ];
  root_events.push(assistant_event("call-manager-1", first_at, &model, 0, 50_000, 0, &first_tools));
  root_events.push(tool_results_event(&[
    ("tool-memo", "m".repeat(51_001), false),
    ("tool-read-a", "duplicate".repeat(300), false),
    ("tool-read-b", "duplicate".repeat(300), false),
    ("tool-sleep", "completed".to_string(), false),
  ]));
  let retry_tools = [
    ("tool-status-held", "Bash", json!({"command": "charliebot web status set --text queued"})),
    ("tool-read-c", "Read", json!({"file_path": "third.txt"})),
  ];
  root_events.push(assistant_event(
    "call-manager-2",
    rewrite_at,
    &model,
    0,
    60_000,
    0,
    &retry_tools,
  ));
  root_events.push(tool_results_event(&[
    ("tool-status-held", "Nothing was stored (exit=3)".to_string(), false),
    ("tool-read-c", "duplicate".repeat(300), false),
  ]));
  let compact_at = rewrite_at.checked_add(Span::new().minutes(2))?;
  root_events.push(
    json!({"type": "system", "subtype": "compact_boundary", "written_at": compact_at.to_string()}),
  );
  let retry_again =
    [("tool-status-retry", "Bash", json!({"command": "charliebot web status set --text queued"}))];
  root_events.push(assistant_event("call-manager-3", retry_at, &model, 0, 0, 50_000, &retry_again));
  root_events.push(tool_results_event(&[("tool-status-retry", "updated_at".to_string(), false)]));
  let after_compaction = [("tool-read-after", "Read", json!({"file_path": "fourth.txt"}))];
  root_events.push(assistant_event(
    "call-manager-4",
    final_at,
    &model,
    0,
    0,
    50_000,
    &after_compaction,
  ));
  root_events.push(tool_results_event(&[("tool-read-after", "duplicate".repeat(300), false)]));
  write_log(&root_run_dir.join("agent.raw.ndjson"), &root_events, false)?;

  let child_tools = [("tool-child-error", "Bash", json!({"command": "run task"}))];
  let child_events = vec![
    assistant_event(
      "call-worker",
      base.checked_add(Span::new().hours(1))?,
      &model,
      1_000,
      0,
      0,
      &child_tools,
    ),
    tool_results_event(&[("tool-child-error", "failed".to_string(), true)]),
    json!({"type": "result", "is_error": true}),
  ];
  write_log(&child_run_dir.join("agent.raw.ndjson"), &child_events, true)?;

  let usage_dir = home.join("usage");
  fs::create_dir_all(&usage_dir)?;
  let ledger_path = usage_dir.join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(&ledger_path)?;
  let origin_root = root_run_dir.join("agent.raw.ndjson").to_string_lossy().into_owned();
  let root_records = [
    usage_record("call-manager-1", &model, first_at, 1_000, 50_000, 0, vec![]),
    usage_record("call-manager-2", &model, rewrite_at, 0, 60_000, 0, vec![]),
    usage_record("call-manager-3", &model, retry_at, 0, 0, 50_000, vec![]),
    usage_record("call-manager-4", &model, final_at, 0, 0, 50_000, vec![]),
  ];
  ledger.record_file_at(
    std::env::consts::OS,
    &origin_root,
    "root",
    &root_records,
    &base.to_string(),
  )?;
  let origin_child = child_run_dir.join("agent.raw.ndjson").to_string_lossy().into_owned();
  let child_record = [usage_record(
    "call-worker",
    &model,
    base.checked_add(Span::new().hours(1))?,
    1_000,
    0,
    0,
    vec![],
  )];
  ledger.record_file_at(
    std::env::consts::OS,
    &origin_child,
    "child",
    &child_record,
    &base.to_string(),
  )?;
  let detached = [usage_record(
    "call-detached",
    &model,
    base.checked_add(Span::new().hours(1))?,
    1_000,
    0,
    0,
    vec![],
  )];
  ledger.record_file_at(
    std::env::consts::OS,
    "detached-capture",
    "detached",
    &detached,
    &base.to_string(),
  )?;
  ledger.model_rows()?;
  ledger.close()?;

  let expected_total = list_price::usd_of(
    &model,
    charliebot_core::list_price::TokenCounts {
      input: 2_000.0,
      cache_write: 110_000.0,
      cache_read: 100_000.0,
      output: 500.0,
      ..Default::default()
    },
  )?;
  Ok(Fixture { _directory: directory, home, root_session, expected_total })
}

fn session_dir(home: &Path, id: &str) -> PathBuf {
  sessions_dir_in(home).join(id)
}

fn run_dir(session: &Path, id: &str) -> PathBuf {
  let directory = session.join("data").join("runs").join(id);
  fs::create_dir_all(&directory).expect("run directory is created");
  directory
}

fn write_session(
  directory: &Path,
  id: &str,
  parent: Option<&str>,
  task_type: Option<&str>,
) -> Result<()> {
  fs::create_dir_all(directory)?;
  let mut metadata =
    json!({"id": id, "profile": if parent.is_some() { "worker" } else { "manager" }});
  if let Some(parent) = parent {
    metadata["task_parent_id"] = json!(parent);
  }
  if let Some(task_type) = task_type {
    metadata["task"] = json!({"task_type": task_type});
  }
  fs::write(
    directory.join(charliebot_core::metadata_slot::METADATA_FILE_NAME),
    serde_json::to_vec(&metadata)?,
  )?;
  Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_run(
  directory: &Path,
  id: &str,
  session_id: &str,
  kind: RunKind,
  started_at: Timestamp,
  ended_at: Timestamp,
  retry_of: Option<&str>,
  review_of: Option<&str>,
  native_session_id: &str,
  exit_code: Option<i32>,
) -> Result<()> {
  let mut run = json!({
    "id": id,
    "session_id": session_id,
    "kind": kind.as_str(),
    "started_at": started_at.to_string(),
    "ended_at": ended_at.to_string(),
    "native_session_id": native_session_id,
    "exit_code": exit_code,
  });
  if let Some(retry_of) = retry_of {
    run["retry_of_run_id"] = json!(retry_of);
  }
  if let Some(review_of) = review_of {
    run["review_of_run_id"] = json!(review_of);
  }
  fs::write(directory.join(RUN_METADATA_NAME), serde_json::to_vec(&run)?)?;
  Ok(())
}

fn assistant_event(
  id: &str,
  timestamp: Timestamp,
  model: &str,
  input_tokens: u64,
  cache_write_tokens: u64,
  cache_read_tokens: u64,
  tools: &[(&str, &str, Value)],
) -> Value {
  let content = tools
    .iter()
    .map(|(tool_id, name, input)| json!({"type": "tool_use", "id": tool_id, "name": name, "input": input}))
    .collect::<Vec<_>>();
  json!({
    "type": "assistant",
    "timestamp": timestamp.to_string(),
    "message": {
      "id": id,
      "model": model,
      "usage": {
        "input_tokens": input_tokens,
        "cache_creation_input_tokens": cache_write_tokens,
        "cache_read_input_tokens": cache_read_tokens,
        "output_tokens": 100,
        "cache_creation": {"ephemeral_1h_input_tokens": 0}
      },
      "content": content
    }
  })
}

fn tool_results_event(results: &[(&str, String, bool)]) -> Value {
  let content = results
    .iter()
    .map(|(tool_id, text, is_error)| {
      json!({"type": "tool_result", "tool_use_id": tool_id, "content": text, "is_error": is_error})
    })
    .collect::<Vec<_>>();
  json!({"type": "user", "message": {"content": content}})
}

fn write_log(path: &Path, events: &[Value], compressed: bool) -> Result<()> {
  let mut bytes = Vec::new();
  for event in events {
    serde_json::to_writer(&mut bytes, event)?;
    bytes.push(b'\n');
  }
  if compressed {
    let compressed = zstd::stream::encode_all(bytes.as_slice(), 0)?;
    fs::write(path.with_extension("ndjson.zst"), compressed)?;
  } else {
    let mut file = fs::File::create(path)?;
    file.write_all(&bytes)?;
  }
  Ok(())
}

fn usage_record(
  call_id: &str,
  model: &str,
  timestamp: Timestamp,
  input: i64,
  cache_write: i64,
  cache_read: i64,
  sessions: Vec<String>,
) -> UsageRecord {
  UsageRecord {
    record_id: format!("call:{call_id}"),
    kind: RecordKind::Native,
    source: "fixture-source".to_string(),
    model: model.to_string(),
    account: "fixture-account".to_string(),
    ts: timestamp.to_string(),
    in_fresh: input,
    cache_write,
    cache_write_1h: Some(0),
    cache_read,
    output: 100,
    in_unsplit: 0,
    sessions,
  }
}
