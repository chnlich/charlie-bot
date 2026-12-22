//! The Claude Code usage source checked against its recorded reference output: the transcript
//! read and the usage-panel transform. The Rust side runs on synthetic inputs under its own
//! temporary root, and its results must equal the recorded ones.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

use charliebot_backends::drivers::claude_code::ClaudeHost;
use charliebot_backends::drivers::claude_code::claude_accounts::ClaudeAccountState;
use charliebot_backends::drivers::claude_code::token_renewal::CliRenewal;
use charliebot_backends::drivers::claude_code::usage_logs::ClaudeLogs;
use charliebot_backends::drivers::claude_code::usage_quota::{self, QuotaHttp, QuotaState};
use charliebot_compat::http_client::{self, Settings};
use charliebot_services::usage::UsageSourceImpl;
use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "support/usage_record.rs"]
mod usage_record;
use usage_record::record_json;

const GOLDEN_FIXTURE: &str = include_str!("fixtures/claude_usage_golden.json");

const ACCOUNT: &str = "work (default)";

const ASSISTANT_A: &str = r#"{"type":"assistant","uuid":"u1","timestamp":"2026-10-01T00:00:01Z","message":{"id":"msg_a","model":"claude-fable-5-1","usage":{"input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":100,"output_tokens":7}}}"#;
const ASSISTANT_F: &str = r#"{"uuid":"u9","timestamp":"2026-10-01T00:00:09Z","message":{"id":"msg_f","model":"claude-fable-5-1","usage":{"input_tokens":6,"output_tokens":2}}}"#;
const USER_LINE: &str =
  r#"{"type":"user","uuid":"u2","message":{"role":"user","content":"usage of the tool"}}"#;
const SYNTHETIC: &str = r#"{"uuid":"u3","timestamp":"2026-10-01T00:00:02Z","message":{"id":"msg_b","model":"<synthetic>","usage":{"input_tokens":1}}}"#;
const NO_MODEL: &str = r#"{"uuid":"u4","message":{"id":"msg_c","usage":{"input_tokens":3}}}"#;
const NOT_JSON: &str = "not json, usage here";
const REQUEST_ONLY: &str = r#"{"requestId":"req_d","uuid":"u5","timestamp":"2026-10-01T00:00:03Z","message":{"model":"claude-fable-5-1","usage":{"input_tokens":2,"output_tokens":1}}}"#;
const UUID_ONLY: &str =
  r#"{"uuid":"u6","message":{"model":"claude-fable-5-1","usage":{"output_tokens":4}}}"#;
const NO_KEY: &str = r#"{"message":{"model":"claude-fable-5-1","usage":{"output_tokens":9}}}"#;
const NON_OBJECT_MESSAGE: &str = r#"{"uuid":"u7","message":"usage"}"#;
const NON_OBJECT_USAGE: &str =
  r#"{"uuid":"u8","message":{"id":"msg_g","model":"claude-fable-5-1","usage":"usage"}}"#;
/// A line cut off before its newline: the scan skips it in both implementations.
const TRAILING_FRAGMENT: &str =
  r#"{"uuid":"u10","message":{"id":"msg_h","model":"claude-fable-5-1","usage":{"output_tokens":2}"#;

fn golden_reference(mode: &str, data: &Value) -> Value {
  let fixture: Value = serde_json::from_str(GOLDEN_FIXTURE).unwrap();
  assert_eq!(fixture["base_commit"], "a572e7ca71858d9ba52f0abc2726fa44213210ac");
  let mut expected = fixture["expected_by_mode"][mode].clone();
  if mode == "read" {
    let indexed_cases = data["cases"].as_array().unwrap().iter().enumerate();
    for (index, case) in indexed_cases {
      let path = Path::new(case["path"].as_str().unwrap());
      let metadata = fs::metadata(path).unwrap();
      let modified_ns =
        i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec());
      expected["cases"][index]["signature"] = json!(format!("{modified_ns}:{}", metadata.len()));
    }
  }
  if mode == "transform" {
    for case in expected["cases"].as_array_mut().unwrap() {
      case["fetched_at"] = json!("2026-01-01T00:00:00+00:00");
    }
  }
  expected
}

fn quota_http() -> QuotaHttp {
  let client = http_client::client(&Settings::default()).unwrap();
  QuotaHttp::new(client, usage_quota::USAGE_URL, CliRenewal::default())
}

fn transcript_text(lines: &[&str]) -> String {
  lines.iter().map(|line| format!("{line}\n")).collect()
}

#[test]
fn read_matches_the_usage_log_on_synthetic_transcripts() {
  let root = TempDir::new().unwrap();
  let projects = root.path().join("claude/projects/-synthetic-project");
  fs::create_dir_all(&projects).unwrap();

  let plain = projects.join("plain.jsonl");
  let mut plain_text = transcript_text(&[
    ASSISTANT_A,
    USER_LINE,
    SYNTHETIC,
    NO_MODEL,
    NOT_JSON,
    REQUEST_ONLY,
    UUID_ONLY,
    NO_KEY,
    ASSISTANT_A,
    NON_OBJECT_MESSAGE,
    NON_OBJECT_USAGE,
  ]);
  plain_text.push_str(TRAILING_FRAGMENT);
  fs::write(&plain, plain_text).unwrap();

  let empty = projects.join("empty.jsonl");
  fs::write(&empty, "").unwrap();

  // A resumed transcript: the first read's signature is the stored one, and the append after it moves the signature.
  let resumed = projects.join("resumed.jsonl");
  fs::write(&resumed, transcript_text(&[ASSISTANT_A, REQUEST_ONLY])).unwrap();
  let source = ClaudeLogs::new(
    ClaudeHost { home: root.path().to_path_buf(), claude_config_dir: root.path().join("claude") },
    Arc::new(ClaudeAccountState::default()),
    Arc::new(quota_http()),
  );
  let (stored, _) = source.read(&resumed, ACCOUNT, None).unwrap();
  fs::write(&resumed, transcript_text(&[ASSISTANT_A, REQUEST_ONLY, ASSISTANT_A, ASSISTANT_F]))
    .unwrap();

  let cases = [(&plain, None), (&empty, None), (&resumed, Some(stored.clone()))];
  let mut rust_cases = Vec::new();
  for (path, previous) in &cases {
    let (signature, records) = source.read(path, ACCOUNT, previous.as_deref()).unwrap();
    rust_cases.push(json!({"signature": signature, "records": records.iter().map(record_json).collect::<Vec<_>>()}));
  }

  let python = golden_reference(
    "read",
    &json!({
      "root": root.path(),
      "cases": cases
        .iter()
        .map(|(path, previous)| json!({"path": path, "account": ACCOUNT, "previous": previous}))
        .collect::<Vec<_>>(),
    }),
  );

  assert_ne!(
    rust_cases[2]["signature"],
    json!(stored),
    "the resumed append must move the signature"
  );
  assert_eq!(rust_cases.len(), python["cases"].as_array().unwrap().len());
  let indexed_rust_cases = rust_cases.iter().enumerate();
  for (index, rust_case) in indexed_rust_cases {
    assert_eq!(
      rust_case, &python["cases"][index],
      "transcript case {index} differs from the Python read"
    );
  }
  let records: usize =
    rust_cases.iter().map(|case| case["records"].as_array().unwrap().len()).sum();
  eprintln!("claude usage read matrix: {} transcripts, {records} records", cases.len());
}

#[test]
fn transform_matches_the_usage_panel_on_synthetic_responses() {
  let cases = [
    json!({"fiveHour": {"utilization": 12.5, "resetsAt": "2026-10-18T15:00:00Z"},
           "sevenDay": {"utilization": 40, "resetsAt": "2026-10-20T00:00:00Z"}}),
    json!({"five_hour": {"utilization": 3, "resets_at": "2026-10-18T14:00:00Z"}, "seven_day": {"utilization": 0.5}}),
    json!({}),
    json!({"fiveHour": {"utilization": 9, "resetsAt": null}}),
    json!({"fiveHour": {"utilization": 1},
    "limits": [
      {"group": "session", "scope": {"model": {"display_name": "Opus"}}, "percent": 30,
       "resets_at": "2026-10-18T15:00:00Z"},
      {"group": "weekly", "scope": {"model": {"display_name": "Sonnet"}}, "percent": 5,
       "resets_at": "2026-10-20T00:00:00Z"},
      {"group": "session", "scope": null, "percent": 1},
      {"group": "session", "scope": {"model": {"display_name": "Haiku"}}, "percent": null},
      {"group": "monthly", "scope": {"model": {"display_name": "Opus"}}, "percent": 2},
      {"group": "weekly", "scope": {"model": {}}, "percent": 4},
      "not-an-object",
      {"kind": "x", "group": "session", "scope": {"model": {"display_name": "Opus"}}, "percent": 7}
    ]}),
    json!({"limits": "session"}),
    json!({"limits": null, "fiveHour": {"utilization": 1}}),
    json!({"fiveHour": {"utilization": 1}, "monthly": {"utilization": 50, "resetsAt": "2026-10-18T15:00:00Z"}}),
  ];

  let quota = QuotaState::default();
  let rust_cases: Vec<Value> = cases
    .iter()
    .map(|raw| {
      let mut panel = usage_quota::transform_response(raw, ACCOUNT, &quota).unwrap();
      assert!(
        panel.remove("fetched_at").is_some_and(|stamp| stamp.is_string()),
        "the panel carries fetched_at"
      );
      Value::Object(panel)
    })
    .collect();

  let python_root = TempDir::new().unwrap();
  let python = golden_reference(
    "transform",
    &json!({
      "root": python_root.path(),
      "cases": cases.iter().map(|raw| json!({"raw": raw, "account": ACCOUNT})).collect::<Vec<_>>(),
    }),
  );
  let python_cases: Vec<Value> = python["cases"]
    .as_array()
    .unwrap()
    .iter()
    .map(|panel| {
      let mut panel = panel.clone();
      assert!(
        panel.as_object_mut().unwrap().remove("fetched_at").is_some_and(|stamp| stamp.is_string())
      );
      panel
    })
    .collect();

  assert_eq!(rust_cases.len(), python_cases.len());
  let indexed_rust_cases = rust_cases.iter().enumerate();
  for (index, rust_case) in indexed_rust_cases {
    assert_eq!(
      rust_case, &python_cases[index],
      "panel case {index} differs from the Python transform"
    );
  }
  eprintln!("claude usage transform matrix: {} responses", cases.len());
}
