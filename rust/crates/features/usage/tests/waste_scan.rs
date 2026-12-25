use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use charliebot_core::config::sessions_dir_in;
use charliebot_core::list_price::{self, TokenCounts};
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

const ROOT_SESSION: &str = "a0000000-0000-4000-8000-000000000001";
const CHILD_SESSION: &str = "a0000000-0000-4000-8000-000000000002";
const UNKNOWN_SESSION: &str = "a0000000-0000-4000-8000-0000000000ff";
const ROOT_RUN: &str = "b0000000-0000-4000-8000-000000000001";
const CHILD_RUN: &str = "b0000000-0000-4000-8000-000000000002";
const REVIEW_RUN: &str = "b0000000-0000-4000-8000-000000000003";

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
  /// The cost of one 1,000-input, 100-output call: the worker's call and the detached capture's.
  small_call_usd: f64,
  /// The root manager run's list cost less the cache rewrite that E charges its second call.
  no_action_usd: f64,
}

#[test]
fn scan_reads_sqlite_and_plain_and_compressed_logs_and_writes_outputs() -> Result<()> {
  let _caller = CallerEnvGuard::clear();
  let fixture = fixture()?;
  let out = fixture.home.join("output");
  let output = scan_window(
    &fixture.home,
    &ScanOptions { days: 7, out: Some(out.clone()), baseline: None, gemini_daily_alert_usd: None },
  )?;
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
  baseline.as_object_mut().unwrap().remove("scheduled");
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
    &ScanOptions {
      days: 7,
      out: Some(baseline_out),
      baseline: Some(baseline_path),
      gemini_daily_alert_usd: None,
    },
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

  let markdown_output = scan_window(
    &fixture.home,
    &ScanOptions { days: 7, out: None, baseline: None, gemini_daily_alert_usd: None },
  )?;
  let ScanOutput::Markdown(markdown) = markdown_output else {
    anyhow::bail!("omitting --out should return Markdown");
  };
  assert!(markdown.starts_with("# Usage scan:"));
  assert!(markdown.lines().count() <= 110);
  Ok(())
}

#[test]
fn scheduled_turns_charge_workers_at_creation_and_use_pattern_f_costs() -> Result<()> {
  let _caller = CallerEnvGuard::clear();
  let f = fixture()?;
  let root = session_dir(&f.home, ROOT_SESSION);
  let metadata = charliebot_core::metadata_slot::METADATA_FILE_NAME;
  let update = |path: PathBuf, key: &str, value: Value| -> Result<()> {
    let mut record: Value = serde_json::from_slice(&fs::read(&path)?)?;
    record[key] = value;
    Ok(fs::write(path, serde_json::to_vec(&record)?)?)
  };
  update(root.join(metadata), "scheduled_task", Value::Null)?;
  update(root.join(metadata), "task_schedule_slots", json!({ "queue": {} }))?;
  let run: Value =
    serde_json::from_slice(&fs::read(run_dir(&root, ROOT_RUN).join(RUN_METADATA_NAME))?)?;
  let base: Timestamp = run["started_at"].as_str().unwrap().parse()?;
  let watch = "[Scheduled trigger] [Scheduled trigger fired] check";
  for (hours, id, prompt) in [
    (3, "watch", watch.to_string()),
    (2, "message", format!("{watch}\n[Agent message] work")),
    (1, "both", format!("{watch}\n[Scheduled trigger] queue")),
  ] {
    let dir = run_dir(&root, id);
    let start = base.checked_sub(Span::new().hours(hours))?;
    write_run(
      &dir,
      id,
      ROOT_SESSION,
      RunKind::ManagerTurn,
      start,
      start.checked_add(Span::new().minutes(30))?,
      None,
      None,
      id,
      Some(0),
    )?;
    if hours != 3 {
      update(dir.join(RUN_METADATA_NAME), "input_event_ids", json!(["a", "b"]))?;
    }
    fs::write(dir.join("launch_prompt.md"), prompt)?;
  }
  let child = session_dir(&f.home, CHILD_SESSION).join(metadata);
  update(
    child.clone(),
    "created_at",
    json!(base.checked_add(Span::new().minutes(10))?.to_string()),
  )?;
  let first = scan_snapshot(&f.home, "job")?;
  let rows = first["scheduled"].as_array().unwrap();
  assert_eq!(rows.len(), 2);
  let job = &rows[0];
  assert_eq!(job["kind"], "job");
  assert_eq!(job["session"], ROOT_SESSION);
  assert_eq!(job["job_name"], "queue");
  assert_eq!(job["turns"], 2);
  assert_eq!(job["quiet_turns"], 2);
  assert!(approx(usd_field(&job["quiet_usd"]), f.no_action_usd));
  assert!(approx(usd_field(&job["turn_usd"]), f.expected_total - f.small_call_usd));
  assert!(approx(usd_field(&job["worker_usd"]), f.small_call_usd));
  assert_eq!(rows[1]["kind"], "watch");
  assert_eq!(rows[1]["turns"], 1);
  assert!(rows[1].get("job_name").is_none());
  assert_eq!(rows[1]["worker_usd"], 0.0);
  update(child, "created_at", json!(base.checked_sub(Span::new().minutes(110))?.to_string()))?;
  let second = scan_snapshot(&f.home, "message")?;
  assert_eq!(second["scheduled"][0]["worker_usd"], 0.0);
  assert_eq!(second["scheduled"][1]["worker_usd"], 0.0);
  assert_eq!(first["patterns"]["F"], second["patterns"]["F"]);
  assert_eq!(first["totals"], second["totals"]);
  update(root.join(metadata), "task_schedule_slots", json!({ "sweep": {}, "queue": {} }))?;
  assert_eq!(scan_snapshot(&f.home, "two-slots")?["scheduled"][0]["job_name"], "queue, sweep");
  update(root.join(metadata), "task_schedule_slots", Value::Null)?;
  update(root.join(metadata), "scheduled_task", json!("queue"))?;
  assert_eq!(scan_snapshot(&f.home, "string")?["scheduled"][0]["job_name"], "queue");
  Ok(())
}

#[test]
fn caller_cost_is_optional_and_includes_descendant_sessions() -> Result<()> {
  let fixture = fixture()?;
  let caller = CallerEnvGuard::clear();
  let omitted = scan_window(
    &fixture.home,
    &ScanOptions { days: 7, out: None, baseline: None, gemini_daily_alert_usd: None },
  )?;
  let ScanOutput::Markdown(omitted) = omitted else {
    anyhow::bail!("scan without --out should return Markdown");
  };
  assert!(!omitted.contains("Calling session and descendants:"));

  caller.set(&fixture.root_session);
  let included = scan_window(
    &fixture.home,
    &ScanOptions { days: 7, out: None, baseline: None, gemini_daily_alert_usd: None },
  )?;
  let ScanOutput::Markdown(included) = included else {
    anyhow::bail!("scan without --out should return Markdown");
  };
  assert!(included.contains("Calling session and descendants:"));
  assert!(included.contains(&format!("USD {:.4}", fixture.expected_total)));

  caller.set(UNKNOWN_SESSION);
  let unknown = scan_window(
    &fixture.home,
    &ScanOptions { days: 7, out: None, baseline: None, gemini_daily_alert_usd: None },
  )?;
  let ScanOutput::Markdown(unknown) = unknown else {
    anyhow::bail!("scan without --out should return Markdown");
  };
  assert!(unknown.contains("- Calling session and descendants: USD 0.0000."));
  assert!(!unknown.contains("-0.0000"));

  Ok(())
}

#[test]
fn old_metadata_mtimes_keep_every_in_window_call_attributed() -> Result<()> {
  let _caller = CallerEnvGuard::clear();
  let fixture = fixture()?;
  age_metadata(&fixture.home)?;
  let snapshot = scan_snapshot(&fixture.home, "aged-output")?;
  let totals = &snapshot["totals"];
  let list_usd = usd_field(&totals["list_usd"]);
  assert_eq!(totals["calls"], 6);
  assert_eq!(totals["runs"], 3);
  // Only the detached capture has no run or session. The sessions with old metadata keep their
  // calls.
  let unattributed = usd_field(&totals["unattributed_usd"]);
  assert!(approx(unattributed, fixture.small_call_usd), "unattributed was {unattributed}");
  assert!(unattributed < 0.05 * list_usd);

  let role_names = totals["top_roles"]
    .as_array()
    .context("totals have no top_roles")?
    .iter()
    .filter_map(|role| role["name"].as_str())
    .collect::<Vec<_>>();
  assert!(role_names.contains(&"manager_turn"));
  assert!(role_names.contains(&"work:implement"));

  for pattern in ["K", "L"] {
    let usd = usd_field(&snapshot["patterns"][pattern]["list_usd"]);
    assert!(approx(usd, fixture.small_call_usd), "{pattern} was {usd}");
  }
  // F counts the root manager run alone: its list cost less the E rewrite on its second call.
  let f_usd = usd_field(&snapshot["patterns"]["F"]["list_usd"]);
  assert!(approx(f_usd, fixture.no_action_usd), "F was {f_usd}");
  for pattern in ["D", "D1"] {
    let usd = usd_field(&snapshot["patterns"][pattern]["list_usd"]);
    assert!(usd > 0.0, "{pattern} was {usd}");
  }
  Ok(())
}

fn scan_snapshot(home: &Path, out: &str) -> Result<Value> {
  let output = scan_window(
    home,
    &ScanOptions {
      days: 7,
      out: Some(home.join(out)),
      baseline: None,
      gemini_daily_alert_usd: None,
    },
  )?;
  let ScanOutput::Pointer(pointer) = output else {
    anyhow::bail!("--out should return a JSON pointer");
  };
  let json_path = PathBuf::from(pointer["json"].as_str().context("pointer has no JSON path")?);
  Ok(serde_json::from_slice(&fs::read(json_path)?)?)
}

/// Sets every session and run metadata file to 30 days old, as a long-running session leaves them.
fn age_metadata(home: &Path) -> Result<()> {
  let old = SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60);
  for entry in fs::read_dir(sessions_dir_in(home))? {
    let session = entry?.path();
    let mut files = vec![session.join(charliebot_core::metadata_slot::METADATA_FILE_NAME)];
    for run in fs::read_dir(session.join("data").join("runs"))? {
      files.push(run?.path().join(RUN_METADATA_NAME));
    }
    for file in files {
      File::options().write(true).open(&file)?.set_modified(old)?;
    }
  }
  Ok(())
}

fn usd_field(value: &Value) -> f64 {
  value.as_f64().expect("USD field is a number")
}

fn approx(actual: f64, expected: f64) -> bool {
  (actual - expected).abs() < 1e-9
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
  let root_session = ROOT_SESSION.to_string();
  let child_session = CHILD_SESSION.to_string();
  let root_run = ROOT_RUN.to_string();
  let child_run = CHILD_RUN.to_string();
  let review_run = REVIEW_RUN.to_string();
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
  fs::write(root_run_dir.join("launch_prompt.md"), "[Scheduled trigger] check queue")?;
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
    (
      "tool-sleep",
      "Bash",
      json!({"command": "sleep 30 && charliebot session trigger --max-wait 60"}),
    ),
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
  let root_call = |message: &str| format!("{root_run}/{message}");
  let child_call = |message: &str| format!("{child_run}/{message}");
  let root_records = [
    usage_record(&root_call("call-manager-1"), &model, first_at, 1_000, 50_000, 0, vec![]),
    usage_record(&root_call("call-manager-2"), &model, rewrite_at, 0, 60_000, 0, vec![]),
    usage_record(&root_call("call-manager-3"), &model, retry_at, 0, 0, 50_000, vec![]),
    usage_record(&root_call("call-manager-4"), &model, final_at, 0, 0, 50_000, vec![]),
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
    &child_call("call-worker"),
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
    TokenCounts {
      input: 2_000.0,
      cache_write: 110_000.0,
      cache_read: 100_000.0,
      output: 500.0,
      ..Default::default()
    },
  )?;
  let small_call_usd = list_price::usd_of(
    &model,
    TokenCounts { input: 1_000.0, output: 100.0, ..Default::default() },
  )?;
  let root_usd = list_price::usd_of(
    &model,
    TokenCounts {
      input: 1_000.0,
      cache_write: 110_000.0,
      cache_read: 100_000.0,
      output: 400.0,
      ..Default::default()
    },
  )?;
  // E charges the second root call for rewriting the 51,000-token prompt the first call cached.
  let rewritten = TokenCounts { cache_write: 51_000.0, ..Default::default() };
  let reread = TokenCounts { cache_read: 51_000.0, ..Default::default() };
  let rewrite_usd = list_price::usd_of(&model, rewritten)? - list_price::usd_of(&model, reread)?;
  let no_action_usd = root_usd - rewrite_usd;
  Ok(Fixture {
    _directory: directory,
    home,
    root_session,
    expected_total,
    small_call_usd,
    no_action_usd,
  })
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
    "input_event_ids": ["event-1"],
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
    let mut file = File::create(path)?;
    file.write_all(&bytes)?;
  }
  Ok(())
}

/// A usage row whose record id names its run and message, as `call:<run>/<message>` rows do.
fn usage_record(
  record_path: &str,
  model: &str,
  timestamp: Timestamp,
  input: i64,
  cache_write: i64,
  cache_read: i64,
  sessions: Vec<String>,
) -> UsageRecord {
  UsageRecord {
    record_id: format!("call:{record_path}"),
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
