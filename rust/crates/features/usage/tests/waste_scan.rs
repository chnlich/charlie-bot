use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use charliebot_core::config::sessions_dir_in;
use charliebot_core::list_price::{self, TokenCounts};
use charliebot_core::run_kind::RunKind;
use charliebot_services::usage::{RecordKind, UsageRecord};
use charliebot_store::layout;
use charliebot_store::run_logs::{self, RAW_LOG_NAME};
use charliebot_store::run_records::RUN_METADATA_NAME;
use charliebot_usage_page::UsageLedger;
use charliebot_usage_page::waste_scan::{ScanOptions, ScanOutput, scan_window};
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

/// The input, cache-write and cache-read tokens of one call. Every call writes 100 output tokens.
type Tokens = [u32; 3];
/// A tool use and its result: tool name, input key, input, result text, and whether the result is an error.
type Tool<'a> = (&'a str, &'a str, &'a str, String, bool);
/// A call of the log and the ledger: its run, the suffix of its log part, its id, its minute, its tokens and its tools.
type Call<'a> = (&'a Path, &'a str, &'a str, i64, Tokens, Vec<Tool<'a>>);

/// A home with one manager run that wakes on a scheduled trigger, its worker's failed run, and a review of that run.
struct Fixture {
  _directory: TempDir,
  home: PathBuf,
  /// Noon two days ago, when the manager run starts.
  base: Timestamp,
  _caller: MutexGuard<'static, ()>,
}

#[test]
fn a_scan_finds_every_pattern_attributes_each_call_and_compares_a_baseline() -> Result<()> {
  let fixture = fixture()?;
  let (snapshot, markdown) = scan(&fixture.home, None)?;
  assert_eq!(snapshot["schema_version"], 1);
  assert_eq!(snapshot["totals"]["calls"], 6);
  assert_eq!(snapshot["totals"]["runs"], 3);
  let counts = [
    ("C", 1),
    ("D", 1),
    ("D_worker", 1),
    ("D1", 1),
    ("E", 1),
    ("F", 1),
    ("G", 1),
    ("H", 1),
    // The worker session's work run and its review run each poll once.
    ("H_worker", 2),
    ("K", 2),
    ("L", 1),
    ("M", 2),
    ("P", 3),
    ("Q", 1),
  ];
  for (pattern, count) in counts {
    assert_eq!(snapshot["patterns"][pattern]["count"], count, "{pattern}");
  }
  assert_eq!(snapshot["guardrails"]["review_rounds_per_impl"], 1.0);
  assert_eq!(snapshot["guardrails"]["compactions"], 1);
  // Only the detached capture has no run. The worker's one call is the cost of K and L.
  let small_call = usd([1_000, 0, 0], 1);
  assert_usd(&snapshot["totals"]["unattributed_usd"], small_call);
  assert_usd(&snapshot["patterns"]["K"]["list_usd"], small_call);
  assert_usd(&snapshot["patterns"]["L"]["list_usd"], small_call);
  assert_usd(&snapshot["patterns"]["F"]["list_usd"], quiet_usd());
  // Each rate divides by its own group's ledger calls: four of the manager, one of the worker.
  for (rate, value) in [("D", 25.0), ("D_worker", 100.0), ("H", 25.0), ("H_worker", 200.0)] {
    assert_eq!(snapshot["rates"][rate]["value"], value, "{rate}");
  }
  assert!(markdown.contains("- D_worker: 1 events"), "{markdown}");
  let roles = snapshot["totals"]["top_roles"].to_string();
  assert!(roles.contains("\"manager_turn\"") && roles.contains("\"work:implement\""), "{roles}");
  assert!(!markdown.contains("Calling session and descendants:"));

  let mut baseline = snapshot.clone();
  baseline.as_object_mut().context("the snapshot is an object")?.remove("scheduled");
  baseline["guardrails"]["error_runs"] = json!(1);
  baseline["rates"]["F"]["value"] = json!(0.5);
  baseline["rates"]["F"]["daily"] = json!([{"value": 0.25}, {"value": 0.75}, {"value": null}]);
  let path = fixture.home.join("baseline.json");
  fs::write(&path, serde_json::to_vec(&baseline)?)?;
  let diff = &scan(&fixture.home, Some(path.clone()))?.0["baseline_diff"];
  let expected = json!({
    "baseline_value": 0.5, "current_value": 1.0, "delta": 0.5, "delta_pct": 100.0,
    "baseline_daily_min": 0.25, "baseline_daily_max": 0.75,
    "current_daily_min": 1.0, "current_daily_max": 1.0,
    "spread_threshold": 0.25, "beyond_spread": true,
  });
  assert_eq!(diff["rates"]["F"], expected);
  assert_eq!(diff["rates"]["H"]["beyond_spread"], false);
  assert_eq!(diff["guardrails"]["error_runs"]["regression"], true);
  assert_eq!(diff["guardrails"]["retry_runs"]["regression"], false);

  // A baseline can include worker rates while still using all calls for managers.
  baseline["rates"]["D"]["metric"] = json!(">=10K tool outputs per 100 calls");
  baseline["rates"]["H"]["metric"] = json!("polling calls per 100 calls");
  fs::write(&path, serde_json::to_vec(&baseline)?)?;
  let mixed = scan(&fixture.home, Some(path.clone()))?.0;
  for rate in ["D", "H"] {
    let diff = &mixed["baseline_diff"]["rates"][rate];
    assert_eq!(diff["comparable"], false);
    assert!(diff.get("delta").is_none());
  }

  // The old form has no worker figures, and its D and H rates divided by all calls.
  let rates = baseline["rates"].as_object_mut().context("the rates are an object")?;
  rates.remove("D_worker");
  rates.remove("H_worker");
  fs::write(&path, serde_json::to_vec(&baseline)?)?;
  let (old_form, markdown) = scan(&fixture.home, Some(path))?;
  for rate in ["D", "D_worker", "H", "H_worker"] {
    let diff = &old_form["baseline_diff"]["rates"][rate];
    assert_eq!(diff["comparable"], false, "{rate}");
    assert!(diff.get("delta").is_none(), "{diff}");
    assert!(
      markdown.contains(&format!(
        "- {rate}: {:.4}; no comparable baseline.",
        old_form["rates"][rate]["value"].as_f64().context("the rate has a value")?
      )),
      "{markdown}"
    );
  }
  Ok(())
}

#[test]
fn another_workers_compaction_does_not_end_a_carried_output() -> Result<()> {
  let fixture = fixture()?;
  let home = &fixture.home;
  for run in [CHILD_RUN, REVIEW_RUN] {
    let path = layout::run_dir(&session_dir(home, CHILD_SESSION), run).join(RUN_METADATA_NAME);
    update(&path, "native_session_id", json!("shared"))?;
  }
  let other = "a0000000-0000-4000-8000-000000000003";
  let at = after(fixture.base, 90)?;
  let run = write_run(
    home,
    other,
    "b0000000-0000-4000-8000-000000000004",
    RunKind::Work,
    at,
    1,
    json!({"native_session_id": "shared"}),
  )?;
  fs::write(
    layout::metadata_path(&session_dir(home, other)),
    serde_json::to_vec(&json!({"id": other, "profile": "worker"}))?,
  )?;
  let boundary =
    json!({"type": "system", "subtype": "compact_boundary", "written_at": at.to_string()});
  append(&run, "", &[boundary])?;
  let snapshot = scan(home, None)?.0;
  assert_eq!(snapshot["guardrails"]["compactions"], 2);
  assert_eq!(snapshot["patterns"]["D_worker"]["count"], 1);
  Ok(())
}

#[test]
fn scheduled_turns_charge_workers_at_creation_and_use_pattern_f_costs() -> Result<()> {
  let fixture = fixture()?;
  let (home, base) = (&fixture.home, fixture.base);
  let root = layout::metadata_path(&session_dir(home, ROOT_SESSION));
  let child = layout::metadata_path(&session_dir(home, CHILD_SESSION));
  update(&root, "task_schedule_slots", json!({"queue": {}}))?;
  let watch = "[Scheduled trigger] [Scheduled trigger fired] check";
  for (hours, id, inputs, prompt) in [
    (4, "user", 1, "[User message] hi".to_string()),
    (3, "watch", 1, watch.to_string()),
    (2, "message", 2, format!("{watch}\n[Agent message] work")),
    (1, "both", 2, format!("{watch}\n[Scheduled trigger] queue")),
  ] {
    let start = base.checked_sub(Span::new().hours(hours))?;
    let extra = json!({"input_event_ids": vec!["event"; inputs]});
    let dir = write_run(home, ROOT_SESSION, id, RunKind::ManagerTurn, start, 30, extra)?;
    fs::write(dir.join("launch_prompt.md"), prompt)?;
  }
  update(&child, "created_at", json!(after(base, 10)?.to_string()))?;
  let first = scan(home, None)?.0;
  let [job, watch] = &first["scheduled"].as_array().context("the scan has rows")?[..] else {
    bail!("one job row and one watch row, not {}", first["scheduled"]);
  };
  for (row, kind, turns) in [(job, "job", 2), (watch, "watch", 1)] {
    assert_eq!(
      (&row["session"], &row["kind"], &row["turns"], &row["quiet_turns"]),
      (&json!(ROOT_SESSION), &json!(kind), &json!(turns), &json!(turns))
    );
  }
  assert_eq!(first["patterns"]["F"]["count"], 4);
  assert_eq!(job["job_name"], "queue");
  assert!(watch.get("job_name").is_none());
  assert_usd(&job["quiet_usd"], quiet_usd());
  assert_usd(&job["turn_usd"], root_usd());
  assert_usd(&job["worker_usd"], usd([1_000, 0, 0], 1));
  assert_eq!(watch["worker_usd"], 0.0);

  // A worker that was created while no turn ran is charged to none.
  update(&child, "created_at", json!(after(base, -110)?.to_string()))?;
  let second = scan(home, None)?.0;
  assert_eq!(second["scheduled"][0]["worker_usd"], 0.0);
  assert_eq!(second["scheduled"][1]["worker_usd"], 0.0);
  assert_eq!(first["patterns"]["F"], second["patterns"]["F"]);
  assert_eq!(first["totals"], second["totals"]);
  update(&root, "task_schedule_slots", json!({"sweep": {}, "queue": {}}))?;
  assert_eq!(scan(home, None)?.0["scheduled"][0]["job_name"], "queue, sweep");
  update(&root, "task_schedule_slots", Value::Null)?;
  update(&root, "scheduled_task", json!("queue"))?;
  assert_eq!(scan(home, None)?.0["scheduled"][0]["job_name"], "queue");
  Ok(())
}

#[test]
fn caller_cost_is_optional_and_includes_descendant_sessions() -> Result<()> {
  let fixture = fixture()?;
  let family = format!("USD {:.4}.", root_usd() + usd([1_000, 0, 0], 1));
  for (caller, cost) in [(ROOT_SESSION, family.as_str()), (UNKNOWN_SESSION, "USD 0.0000.")] {
    // The fixture holds the lock that every reader of the variable in this file takes.
    unsafe { std::env::set_var("CHARLIEBOT_SESSION_ID", caller) };
    let options = ScanOptions { days: 7, out: None, baseline: None, gemini_daily_alert_usd: None };
    let ScanOutput::Markdown(markdown) = scan_window(&fixture.home, &options)? else {
      bail!("a scan without --out returns Markdown");
    };
    assert!(markdown.contains(&format!("- Calling session and descendants: {cost}")), "{markdown}");
  }
  Ok(())
}

/// The snapshot and the Markdown of a scan with `--out`, read from the paths that it returns.
fn scan(home: &Path, baseline: Option<PathBuf>) -> Result<(Value, String)> {
  let out = Some(home.join("out"));
  let options = ScanOptions { days: 7, out, baseline, gemini_daily_alert_usd: None };
  let ScanOutput::Pointer(pointer) = scan_window(home, &options)? else {
    bail!("a scan with --out returns a pointer");
  };
  let read = |key: &str| -> Result<String> {
    Ok(fs::read_to_string(pointer[key].as_str().context("the pointer names both files")?)?)
  };
  Ok((serde_json::from_str(&read("json")?)?, read("markdown")?))
}

fn update(path: &Path, key: &str, value: Value) -> Result<()> {
  let mut record: Value = serde_json::from_slice(&fs::read(path)?)?;
  record[key] = value;
  Ok(fs::write(path, serde_json::to_vec(&record)?)?)
}

fn after(base: Timestamp, minutes: i64) -> Result<Timestamp> {
  Ok(base.checked_add(Span::new().minutes(minutes))?)
}

fn model() -> &'static str {
  list_price::price_models().next().expect("the price table has a row")
}

fn usd([input, cache_write, cache_read]: Tokens, calls: u32) -> f64 {
  let counts = TokenCounts {
    input: f64::from(input),
    cache_write: f64::from(cache_write),
    cache_read: f64::from(cache_read),
    cache_write_1h: 0.0,
    output: f64::from(100 * calls),
  };
  list_price::usd_of(model(), counts).expect("the model has every rate")
}

fn root_usd() -> f64 {
  usd([1_000, 110_000, 100_000], 4)
}

/// The manager run without the rewrite that E charges its second call: the 51,000-token prompt of the first call.
fn quiet_usd() -> f64 {
  root_usd() - (usd([0, 51_000, 0], 0) - usd([0, 0, 51_000], 0))
}

fn assert_usd(actual: &Value, expected: f64) {
  let actual = actual.as_f64().expect("a USD field is a number");
  assert!((actual - expected).abs() < 1e-9, "{actual} is not {expected}");
}

fn session_dir(home: &Path, id: &str) -> PathBuf {
  sessions_dir_in(home).join(id)
}

fn fixture() -> Result<Fixture> {
  let caller = CALLER_ENV_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  unsafe { std::env::remove_var("CHARLIEBOT_SESSION_ID") };
  let directory = tempfile::tempdir()?;
  let home = directory.path().join("home");
  let zone = TimeZone::get("America/Los_Angeles")?;
  let today = Timestamp::now().to_zoned(zone.clone()).date();
  let base = today.checked_sub(Span::new().days(2))?.at(12, 0, 0, 0).to_zoned(zone)?.timestamp();
  let manager = json!({"id": ROOT_SESSION, "profile": "manager"});
  let worker = json!({"id": CHILD_SESSION, "profile": "worker", "task_parent_id": ROOT_SESSION,
    "task": {"task_type": "implement"}});
  for session in [manager, worker] {
    let directory = session_dir(&home, session["id"].as_str().expect("the session has an id"));
    fs::create_dir_all(&directory)?;
    fs::write(layout::metadata_path(&directory), serde_json::to_vec(&session)?)?;
  }
  let extra = json!({"input_event_ids": ["event"]});
  let root = write_run(&home, ROOT_SESSION, ROOT_RUN, RunKind::ManagerTurn, base, 180, extra)?;
  let extra = json!({"retry_of_run_id": "run-prior", "exit_code": 1});
  let child =
    write_run(&home, CHILD_SESSION, CHILD_RUN, RunKind::Work, after(base, 60)?, 1, extra)?;
  let extra = json!({"review_of_run_id": CHILD_RUN});
  let review =
    write_run(&home, CHILD_SESSION, REVIEW_RUN, RunKind::Review, after(base, 120)?, 1, extra)?;
  fs::write(root.join("launch_prompt.md"), "[Scheduled trigger] check queue")?;
  fs::write(root.join("prompt_snapshot.json"), br#"{"char_count":20000}"#)?;

  let read = |file: &'static str| ("Read", "file_path", file, "duplicate".repeat(300), false);
  let bash = |command: &'static str, result: &str, failed: bool| {
    ("Bash", "command", command, result.to_string(), failed)
  };
  let status = "charliebot web status set --text queued";
  let first_tools = vec![
    ("Read", "file_path", "memo.md", "m".repeat(51_001), false),
    read("first.txt"),
    read("second.txt"),
    bash("sleep 30 && charliebot session trigger --max-wait 60", "completed", false),
  ];
  let held = vec![bash(status, "Nothing was stored (exit=3)", false), read("third.txt")];
  let retried = vec![bash(status, "updated_at", false), read("fourth.txt")];
  let failed = vec![bash("sleep 60; run task", "failed", true)];
  let mut worker_tools = failed.clone();
  worker_tools.push(("Bash", "command", "cat build.log", "x".repeat(10_000), true));
  let calls: [Call; 5] = [
    (&root, ".1", "call-1", 0, [1_000, 50_000, 0], first_tools),
    (&root, ".3", "call-2", 120, [0, 60_000, 0], held),
    (&root, "", "call-3", 123, [0, 0, 50_000], retried),
    (&root, "", "call-4", 126, [0, 0, 50_000], vec![read("fifth.txt")]),
    (&child, "", "call-worker", 60, [1_000, 0, 0], worker_tools),
  ];
  fs::create_dir_all(home.join("usage"))?;
  let mut ledger = UsageLedger::open(home.join("usage").join("ledger.sqlite3"))?;
  let mut record = |origin: &str, id: &str, minutes: i64, tokens: Tokens| -> Result<()> {
    let row = usage_record(id, after(base, minutes)?, tokens);
    ledger.record_file_at(std::env::consts::OS, origin, id, &[row], &base.to_string())?;
    Ok(())
  };
  for (run, part, id, minutes, tokens, tools) in &calls {
    let run_id = run.file_name().context("the run has a name")?.to_string_lossy();
    record(&run.to_string_lossy(), &format!("{run_id}/{id}"), *minutes, *tokens)?;
    let (uses, results) = call_events(id, after(base, *minutes)?, *tokens, tools);
    append(run, part, &uses)?;
    // Each rotation fell between a call and its results.
    append(run, if *part == ".1" { ".3" } else { "" }, &[results])?;
  }
  record("detached-capture", "call-detached", -1_440, [1_000, 0, 0])?;
  ledger.model_rows()?;
  ledger.close()?;
  let compacted = after(base, 122)?.to_string();
  let compaction =
    json!({"type": "system", "subtype": "compact_boundary", "written_at": compacted});
  append(&root, ".3", &[compaction])?;
  // This call is in no ledger row, and its run ends in an error although it exits with 0.
  let (uses, results) = call_events("call-review", after(base, 120)?, [0, 0, 10_000], &failed);
  append(&review, "", &uses)?;
  append(&review, "", &[results, json!({"type": "result", "is_error": true})])?;
  for (run, part) in [(&root, ".1"), (&child, "")] {
    let plain = run.join(format!("{RAW_LOG_NAME}{part}"));
    let compressed = zstd::stream::encode_all(fs::read(&plain)?.as_slice(), 0)?;
    fs::write(run_logs::compressed_path(&plain), compressed)?;
    fs::remove_file(plain)?;
  }
  // A long-running session leaves its metadata files unwritten for weeks.
  let old = SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60);
  for file in [
    layout::metadata_path(&session_dir(&home, ROOT_SESSION)),
    layout::metadata_path(&session_dir(&home, CHILD_SESSION)),
    root.join(RUN_METADATA_NAME),
    child.join(RUN_METADATA_NAME),
  ] {
    File::options().write(true).open(file)?.set_modified(old)?;
  }
  Ok(Fixture { _directory: directory, home, base, _caller: caller })
}

/// Writes the record of a run of `minutes` that exits with 0, with `extra` over it, and returns the run's directory.
fn write_run(
  home: &Path,
  session: &str,
  id: &str,
  kind: RunKind,
  start: Timestamp,
  minutes: i64,
  extra: Value,
) -> Result<PathBuf> {
  let directory = layout::run_dir(&session_dir(home, session), id);
  fs::create_dir_all(&directory)?;
  let mut run = json!({"id": id, "session_id": session, "kind": kind.as_str(), "exit_code": 0,
    "started_at": start.to_string(), "ended_at": after(start, minutes)?.to_string()});
  for (key, value) in extra.as_object().context("the extra fields are an object")? {
    run[key] = value.clone();
  }
  fs::write(directory.join(RUN_METADATA_NAME), serde_json::to_vec(&run)?)?;
  Ok(directory)
}

fn append(run: &Path, part: &str, events: &[Value]) -> Result<()> {
  let path = run.join(format!("{RAW_LOG_NAME}{part}"));
  let mut file = File::options().create(true).append(true).open(path)?;
  for event in events {
    writeln!(file, "{event}")?;
  }
  Ok(())
}

/// The assistant lines of a call, one for each tool use, and the user line with the results. The log leaves out the
/// uncached input, which only the ledger row holds.
fn call_events(id: &str, at: Timestamp, tokens: Tokens, tools: &[Tool]) -> (Vec<Value>, Value) {
  let (mut uses, mut results) = (Vec::new(), Vec::new());
  let usage = json!({"cache_creation_input_tokens": tokens[1], "cache_read_input_tokens": tokens[2],
    "output_tokens": 100});
  for (index, (name, key, input, result, is_error)) in tools.iter().enumerate() {
    let tool = format!("{id}-{index}");
    let block = json!({"type": "tool_use", "id": tool, "name": name, "input": {*key: input}});
    let message = json!({"id": id, "model": model(), "usage": usage, "content": [block]});
    uses.push(json!({"type": "assistant", "timestamp": at.to_string(), "message": message}));
    results.push(json!({"type": "tool_result", "tool_use_id": tool, "content": result,
      "is_error": is_error}));
  }
  (uses, json!({"type": "user", "message": {"content": results}}))
}

/// A usage row whose record id names its run and message, as `call:<run>/<message>` rows do.
fn usage_record(id: &str, at: Timestamp, [input, cache_write, cache_read]: Tokens) -> UsageRecord {
  UsageRecord {
    record_id: format!("call:{id}"),
    kind: RecordKind::Native,
    source: "fixture-source".to_string(),
    model: model().to_string(),
    account: "fixture-account".to_string(),
    ts: at.to_string(),
    in_fresh: input.into(),
    cache_write: cache_write.into(),
    cache_write_1h: Some(0),
    cache_read: cache_read.into(),
    output: 100,
    in_unsplit: 0,
    sessions: Vec::new(),
  }
}
