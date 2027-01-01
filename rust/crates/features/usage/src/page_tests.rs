//! The usage page's tests: the rows, tiles and stamps of a seeded ledger, and of
//! synthetic rows with no ledger behind them. The page never captures, so no test reads a real home or log.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use charliebot_core::list_price::{self, TokenCounts};
use charliebot_services::usage::{
  NativeCacheRead, NativeInput, NativeScope, RecordKind, UsageRecord, UsageSource,
};
use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use http::request::Parts;
use http::{Method, Request, StatusCode};
use jiff::Timestamp;
use rusqlite::params;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tower::ServiceExt;

use super::{
  LedgerRead, read_in_ledger, read_ledger, read_ledger_at, render, render_html, routes,
  token_usage_context,
};
use crate::calendar::{self, Week};
use crate::capture::{capture_usage, host_name};
use crate::count::Count;
use crate::ledger::{LedgerAccount, LedgerRow, UsageLedger, default_ledger_path};
use crate::list_usd::{UsdMap, WindowUsd};
use crate::page_rows::compact;
use crate::page_snapshot::SnapshotSource;
use crate::run_split::mark_keep_whole;
use crate::test_support::{feature_context_at, registry};

const CC: &str = "Claude Code";
const CODEX: &str = "Codex";
const OC: &str = "opencode";
const AGY: &str = "Antigravity";
const CLC: &str = "CLC";
const CB: &str = "charlie-bot";
const CC_TS: &str = "2026-01-10T08:00:00+00:00";
const CODEX_TS: &str = "2026-01-11T09:00:00+00:00";
const OC_TS: &str = "2026-01-12T10:00:00+00:00";
const CB_TS: &str = "2026-01-13T11:00:00+00:00";

fn repo_root() -> &'static Path {
  Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("the crate lies under the repo")
}

/// The features of a page test: `registry`'s sources, the repo's templates, and a home at `home`.
fn page_features(home: &Path, mut registry: RuntimeHooks) -> Arc<FeatureContext> {
  registry.add_page_package("features.usage").expect("the usage page package lists once");
  feature_context_at(home, repo_root(), registry)
}

fn parts(path: &str) -> Parts {
  Request::builder()
    .method(Method::GET)
    .uri(path)
    .body(())
    .expect("the request builds")
    .into_parts()
    .0
}

/// A native record of `account`, with the default in-fresh and cache-read tokens.
fn record(
  record_id: &str,
  source: &str,
  model: &str,
  ts: &str,
  output: i64,
  account: &str,
) -> UsageRecord {
  UsageRecord {
    record_id: record_id.to_string(),
    kind: RecordKind::Native,
    source: source.to_string(),
    model: model.to_string(),
    account: account.to_string(),
    ts: ts.to_string(),
    in_fresh: 10,
    cache_write: 0,
    cache_read: 5,
    output,
    in_unsplit: 0,
    cache_write_1h: None,
    sessions: Vec::new(),
  }
}

/// A native whole-run record of a tiered OpenAI model: its `run:` id keeps it out of the per-call pricing, so the
/// page lists it under OpenAI whole-run rows.
fn whole_run(id: &str, ts: &str, in_fresh: i64, cache_read: i64, output: i64) -> UsageRecord {
  UsageRecord {
    record_id: id.to_string(),
    kind: RecordKind::Native,
    source: CODEX.to_string(),
    model: "gpt-6-luna".to_string(),
    account: "acct-a".to_string(),
    ts: ts.to_string(),
    in_fresh,
    cache_write: 0,
    cache_write_1h: None,
    cache_read,
    in_unsplit: 0,
    output,
    sessions: Vec::new(),
  }
}

/// A counted-fallback record of the sessions its CLI log names.
fn fallback(
  record_id: &str,
  source: &str,
  model: &str,
  ts: &str,
  output: i64,
  sessions: &[&str],
) -> UsageRecord {
  UsageRecord {
    kind: RecordKind::Fallback,
    cache_write_1h: None,
    sessions: sessions.iter().map(|session| session.to_string()).collect(),
    ..record(record_id, source, model, ts, output, "acct-a")
  }
}

/// The records written into the ledger under `home`, one file signature per call.
fn add_records(home: &Path, path: &str, signature: &str, records: &[UsageRecord]) {
  let mut ledger = UsageLedger::open(default_ledger_path(home)).expect("the ledger opens");
  ledger
    .record_file(&host_name().expect("the host has a name"), path, signature, records)
    .expect("the records write");
  ledger.close().expect("the ledger closes");
}

/// Seeds one native record per source plus one counted-fallback Codex record.
fn seed_ledger(home: &Path) {
  add_records(
    home,
    "/logs/cc.jsonl",
    "sig-cc",
    &[record("cc-1", CC, "claude-sonnet-4", CC_TS, 100, "acct-a")],
  );
  add_records(
    home,
    "/logs/codex.jsonl",
    "sig-codex",
    &[
      record("cx-1", CODEX, "gpt-5", CODEX_TS, 200, "acct-a"),
      // No native record ever carries sess-pruned, so this fallback is counted.
      fallback("cx-fb", CODEX, "gpt-5", "2026-01-14T09:00:00+00:00", 7000, &["sess-pruned"]),
    ],
  );
  add_records(home, "/logs/oc.jsonl", "sig-oc", &[record("oc-1", OC, "o3", OC_TS, 300, "acct-a")]);
  add_records(
    home,
    "/logs/cb.jsonl",
    "sig-cb",
    &[record("cb-1", CB, "claude-haiku-4", CB_TS, 400, "charlie-code-x")],
  );
}

/// The page's read of the ledger under the features' home.
fn read_page_ledger(features: &FeatureContext) -> LedgerRead {
  read_ledger(features).expect("the ledger reads")
}

async fn page_body(features: &FeatureContext, read: &LedgerRead) -> String {
  let response = render(features, read, &parts("/token-usage"))
    .unwrap_or_else(|failure| panic!("{}: {}", failure.kind, failure.detail));
  assert_eq!(response.status(), StatusCode::OK);
  let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  String::from_utf8(bytes.to_vec()).expect("the page is UTF-8")
}

/// The byte index where the value of the page script's `const <name>` statement starts.
///
/// The served script travels without the spaces around its `=`, so the marker names the statement and the value
/// starts after the assignment sign.
fn const_value_start(body: &str, name: &str) -> usize {
  let marker = format!("const {name}");
  let after_name =
    body.find(&marker).unwrap_or_else(|| panic!("the page carries a {name} payload"))
      + marker.len();
  after_name + body[after_name..].find('=').expect("the payload names its value") + 1
}

/// The rows the page's script feeds its charts and table from.
fn data_rows(body: &str) -> Vec<Value> {
  let start = const_value_start(body, "DATA");
  let end = value_end(body, start);
  let payload: Value = serde_json::from_str(&body[start..end]).expect("the payload is JSON");
  payload["rows"].as_array().expect("the payload holds rows").clone()
}

/// The byte index after the JSON value that starts at `start`.
///
/// The statement terminator after the value does not name the value's end. The served script keeps a `;` beside the
/// token before it and drops the line terminator. So the value's own matching bracket is what ends it. A bracket
/// inside a string is part of the string.
fn value_end(body: &str, start: usize) -> usize {
  let mut depth = 0usize;
  let mut in_string = false;
  let mut escaped = false;
  let indexed_bytes = body.as_bytes()[start..].iter().enumerate();
  for (offset, &byte) in indexed_bytes {
    if in_string {
      match byte {
        _ if escaped => escaped = false,
        b'\\' => escaped = true,
        b'"' => in_string = false,
        _ => {}
      }
    } else {
      match byte {
        b'"' => in_string = true,
        b'{' | b'[' => depth += 1,
        b'}' | b']' => {
          depth -= 1;
          if depth == 0 {
            return start + offset + 1;
          }
        }
        _ => {}
      }
    }
  }
  panic!("the payload ends its value");
}

fn by_model(rows: &[Value]) -> BTreeMap<String, Value> {
  rows
    .iter()
    .map(|row| (row["model"].as_str().expect("a row names its model").to_string(), row.clone()))
    .collect()
}

fn read_of(
  features: &FeatureContext,
  rows: Vec<LedgerRow>,
  native_starts: &[(&str, &str)],
  last_capture: Option<OffsetDateTime>,
) -> LedgerRead {
  let now = Timestamp::now();
  let usd = WindowUsd { all: one_request_each(&rows), ..WindowUsd::default() };
  LedgerRead {
    now,
    week: Week::last_before(now).expect("the week resolves"),
    rows,
    usd,
    curves: None,
    week_rows: Vec::new(),
    previous_week_rows: Vec::new(),
    to_date: Week::containing(now).expect("the week resolves").to_date(None),
    to_date_rows: Vec::new(),
    earlier_outputs: vec![Count::Int(0); 5],
    same_span_output: Count::Int(0),
    native_starts: native_starts
      .iter()
      .map(|(source, start)| (source.to_string(), start.to_string()))
      .collect(),
    last_capture,
    elapsed: Duration::ZERO,
    config: features.config.get().expect("the config loads"),
  }
}

/// The page context of synthetic rows, with no ledger behind them.
fn context_of(features: &FeatureContext, rows: Vec<LedgerRow>) -> Value {
  token_usage_context(&read_of(features, rows, &[], None), &features.hooks)
    .expect("the context builds")
}

/// The serialized rows the page's script would feed its charts and table from.
fn payload_rows(context: &Value) -> Vec<Value> {
  let payload: Value =
    serde_json::from_str(context["payload"].as_str().expect("the payload is text")).expect("JSON");
  payload["rows"].as_array().expect("the payload holds rows").clone()
}

/// A synthetic page row: its token fields in `[in_fresh, cache_write, cache_read, in_unsplit, output]` order, its total
/// as the ledger keeps it, and the default dates.
fn row(source: &str, model: &str, tokens: [i64; 5], accounts: Vec<LedgerAccount>) -> LedgerRow {
  let [in_fresh, cache_write, cache_read, in_unsplit, output] = tokens;
  let count = |number: i64| Count::Int(number);
  let total: i64 = tokens.iter().sum();
  // A row with no accounts is one account that holds all its tokens, so its requests price as the row's.
  let accounts = if accounts.is_empty() {
    vec![LedgerAccount {
      unknown_runs: 0,
      name: "main".to_string(),
      calls: 1,
      in_fresh: count(in_fresh),
      cache_write: count(cache_write),
      cache_read: count(cache_read),
      in_unsplit: count(in_unsplit),
      output: count(output),
      total: count(total),
    }]
  } else {
    accounts
  };
  LedgerRow {
    source: source.to_string(),
    model: model.to_string(),
    in_fresh: count(in_fresh),
    cache_write: count(cache_write),
    cache_read: count(cache_read),
    in_unsplit: count(in_unsplit),
    output: count(output),
    calls: 1,
    total: count(total),
    first: "2026-02-01".to_string(),
    last: "2026-02-02".to_string(),
    fallback_calls: 0,
    fallback_output: Count::Int(0),
    accounts,
  }
}

fn with_fallback(mut row: LedgerRow, output: i64) -> LedgerRow {
  row.fallback_calls = 1;
  row.fallback_output = Count::Int(output);
  row
}

fn account(name: &str, calls: i64, output: i64, total: i64) -> LedgerAccount {
  LedgerAccount {
    unknown_runs: 0,
    name: name.to_string(),
    calls,
    in_fresh: Count::Int(total - output),
    cache_write: Count::Int(0),
    cache_read: Count::Int(0),
    in_unsplit: Count::Int(0),
    output: Count::Int(output),
    total: Count::Int(total),
  }
}

fn names(row: &Value) -> Vec<&str> {
  row["accounts"]
    .as_array()
    .expect("a row lists its accounts")
    .iter()
    .map(|account| account["name"].as_str().unwrap())
    .collect()
}

fn slots_and_totals(row: &Value) -> Vec<(i64, i64)> {
  row["segments"]
    .as_array()
    .expect("a row lists its segments")
    .iter()
    .map(|segment| (segment["slot"].as_i64().unwrap(), segment["total"].as_i64().unwrap()))
    .collect()
}

/// Sources registered in an order other than the server's: CLC, opencode, Claude Code and Codex.
fn register_reordered(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.usage_source(UsageSource {
    name: CLC,
    id_prefixes: &["charlie-code-", "clc-"],
    ids_by_config: false,
    run_logs_only: true,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: None,
  })?;
  registry.attribute_backend_type("charlie-code", CLC)?;
  registry.usage_source(UsageSource {
    name: OC,
    id_prefixes: &["opencode-", "oc-"],
    ids_by_config: false,
    run_logs_only: false,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: None,
  })?;
  registry.attribute_backend_type("opencode", OC)?;
  registry.usage_source(UsageSource {
    name: CC,
    id_prefixes: &["claude-"],
    ids_by_config: false,
    run_logs_only: false,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: None,
  })?;
  registry.attribute_backend_type("cc-claude", CC)?;
  registry.usage_source(UsageSource {
    name: CODEX,
    id_prefixes: &["codex-"],
    ids_by_config: false,
    run_logs_only: false,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: None,
  })?;
  registry.attribute_backend_type("codex", CODEX)?;
  Ok(())
}

#[tokio::test]
#[ignore = "integration"]
async fn page_lists_seeded_models_with_output_totals() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  seed_ledger(home.path());
  let body = page_body(&features, &read_page_ledger(&features)).await;
  let outputs: BTreeSet<(String, i64)> = data_rows(&body)
    .iter()
    .map(|row| (row["model"].as_str().unwrap().to_string(), row["output"].as_i64().unwrap()))
    .collect();
  let pairs: [(&str, i64); 4] =
    [("claude-sonnet-4", 100), ("gpt-5", 7200), ("o3", 300), ("claude-haiku-4", 400)];
  let expected: BTreeSet<(String, i64)> =
    pairs.into_iter().map(|(model, output)| (model.to_string(), output)).collect();
  assert_eq!(outputs, expected);
}

#[tokio::test]
#[ignore = "integration"]
async fn an_empty_ledger_renders_an_empty_state_without_the_charts() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let body = page_body(&features, &read_page_ledger(&features)).await;
  assert!(body.contains("id=\"usage-empty\""), "the page marks its empty state");
  assert!(!body.contains("id=\"c_week\""), "no chart renders");
  assert!(
    body.contains("id=\"tbl_week\"") && body.contains("id=\"tbl_all\""),
    "the tables keep their skeletons"
  );
  assert!(!body.contains("Scale by platform:"), "the platform sentence needs a source with tokens");
  assert!(
    !body.contains("% of tokens were cache reads"),
    "the summary states no share of zero tokens"
  );
  assert!(data_rows(&body).is_empty(), "the payload carries no rows");
}

#[tokio::test]
#[ignore = "integration"]
async fn counted_fallback_row_carries_a_lower_bound_and_native_rows_do_not() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  seed_ledger(home.path());
  let body = page_body(&features, &read_page_ledger(&features)).await;
  let rows = by_model(&data_rows(&body));
  assert_eq!(rows["gpt-5"]["fallback_output"], json!(7000));
  for model in ["claude-sonnet-4", "o3", "claude-haiku-4"] {
    assert_eq!(rows[model]["fallback_output"], json!(0), "{model}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn each_source_native_start_appears() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  seed_ledger(home.path());
  let body = page_body(&features, &read_page_ledger(&features)).await;
  let (_, retention) =
    body.split_once("<li><b>Retention:</b>").expect("the page names its retention");
  let (retention, _) = retention.split_once("</li>").expect("the retention item closes");
  for (source, date) in
    [(CC, &CC_TS[..10]), (CODEX, &CODEX_TS[..10]), (OC, &OC_TS[..10]), (CLC, &CB_TS[..10])]
  {
    assert!(retention.contains(source), "{source} in {retention}");
    assert!(retention.contains(date), "{date} in {retention}");
  }
}

#[test]
#[ignore = "integration"]
fn spellings_of_one_model_merge_into_one_row() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let rows = vec![
    row(OC, "zai-org/GLM-5.3-Flash", [20, 0, 0, 0, 10], vec![account("a", 3, 10, 30)]),
    row(CB, "GLM-5.3-Flash", [0, 0, 0, 0, 10], vec![account("charlie-code-b", 1, 10, 10)]),
  ];
  let context = context_of(&features, rows);
  let payload = payload_rows(&context);
  let [glm] = payload.as_slice() else { panic!("two spellings make one row: {payload:?}") };
  assert_eq!(glm["model"], json!("GLM-5.3-Flash"));
  assert_eq!(glm["total"], json!(40));
  assert_eq!(names(glm), ["opencode · a", "CLC · charlie-code-b"]);
  let totals: Vec<i64> = slots_and_totals(glm).iter().map(|(_, total)| *total).collect();
  assert_eq!(totals, [30, 10]);
  let slots: Vec<i64> = slots_and_totals(glm).iter().map(|(slot, _)| *slot).collect();
  assert_eq!(slots, [3, 5]);
  assert_eq!(totals.iter().sum::<i64>(), glm["total"].as_i64().unwrap());
}

#[test]
#[ignore = "integration"]
fn canonical_name_merges_spellings_but_keeps_versions_apart() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let rows = vec![
    row(OC, "moonshotai/Kimi-K3", [0, 0, 0, 0, 5], vec![]),
    row(OC, "Kimi-K3 (lab-demo-01)", [0, 0, 0, 0, 7], vec![]),
    row(CODEX, "GLM-5.3-flash", [0, 0, 0, 0, 3], vec![]),
    row(OC, "zai-org/GLM-5.3-Flash", [0, 0, 0, 0, 4], vec![]),
    row(CC, "claude-fable-5", [0, 0, 0, 0, 9], vec![]),
    row(CC, "claude-fable-5-1", [0, 0, 0, 0, 11], vec![]),
  ];
  let mut got: Vec<(String, i64)> = payload_rows(&context_of(&features, rows))
    .iter()
    .map(|row| (row["model"].as_str().unwrap().to_string(), row["output"].as_i64().unwrap()))
    .collect();
  got.sort();
  let pairs: [(&str, i64); 4] =
    [("GLM-5.3-Flash", 7), ("Kimi-K3", 12), ("claude-fable-5", 9), ("claude-fable-5-1", 11)];
  let expected = pairs.map(|(model, output)| (model.to_string(), output));
  assert_eq!(got, expected);
}

#[test]
#[ignore = "integration"]
fn per_source_tiles_count_attributed_accounts() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let rows = vec![
    row(OC, "moonshotai/Kimi-K3", [5, 0, 0, 0, 0], vec![account("a", 1, 0, 5)]),
    row(OC, "Kimi-K3 (lab-demo-01)", [0, 0, 0, 0, 7], vec![account("a", 1, 7, 7)]),
    row(OC, "zai-org/GLM-5.3-Flash", [0, 0, 0, 0, 4], vec![account("a", 1, 4, 4)]),
    row(
      CB,
      "GLM-5.3-Flash",
      [0, 0, 0, 0, 3],
      vec![account("charlie-code-x", 1, 2, 2), account("codex-y", 1, 1, 1)],
    ),
  ];
  let context = context_of(&features, rows);
  let ctx = &context["ctx"];
  assert_eq!(ctx["per_src"][OC]["models"], json!(2));
  assert_eq!(ctx["per_src"][OC]["total"], json!(16));
  assert_eq!(ctx["per_src"][CLC]["t_comp"], json!(compact(Count::Int(2))));
  assert_eq!(ctx["per_src"][CLC]["models"], json!(1));
  assert_eq!(ctx["per_src"][CODEX]["total"], json!(1));
  assert_eq!(ctx["per_src"][CC]["total"], json!(0));
}

#[test]
#[ignore = "integration"]
fn in_unsplit_carries_into_the_payload_row() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let rows = vec![row(CC, "claude-sonnet-4", [7, 3, 11, 5, 4], vec![])];
  let context = context_of(&features, rows);
  let payload = payload_rows(&context);
  assert_eq!(payload[0]["in_unsplit"], json!(5));
  assert_eq!(payload[0]["total"], json!(30));
}

#[tokio::test]
#[ignore = "integration"]
async fn the_footnote_names_the_configuration_file_in_use() {
  charliebot_core::config::source::set_config_star_evaluator(charliebot_config_star::evaluate);
  for (file, text) in [("config.yaml", ""), ("config.star", "{}\n")] {
    let home = tempfile::tempdir().expect("a temporary home");
    std::fs::write(home.path().join(file), text).expect("write the config");
    let features = page_features(home.path(), registry());
    let body = page_body(&features, &read_of(&features, Vec::new(), &[], None)).await;
    assert!(body.contains(&format!("<code>{file}</code>")), "the footnote names {file}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn rendered_page_has_one_row_per_canonical_model() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let rows = vec![
    row(OC, "zai-org/GLM-5.3-Flash", [20, 0, 0, 0, 10], vec![account("a", 3, 10, 30)]),
    row(CB, "GLM-5.3-Flash", [0, 0, 0, 0, 10], vec![account("charlie-code-b", 1, 10, 10)]),
    row(CC, "claude-sonnet-4", [0, 0, 0, 0, 100], vec![]),
  ];
  let body = page_body(&features, &read_of(&features, rows, &[], None)).await;
  let data = data_rows(&body);
  let totals: Vec<(String, i64)> = data
    .iter()
    .map(|row| (row["model"].as_str().unwrap().to_string(), row["total"].as_i64().unwrap()))
    .collect();
  assert_eq!(totals, [("claude-sonnet-4".to_string(), 100), ("GLM-5.3-Flash".to_string(), 40)]);
  let glm = &data[1];
  assert_eq!(names(glm), ["opencode · a", "CLC · charlie-code-b"]);
  let segment_totals: Vec<i64> = slots_and_totals(glm).iter().map(|(_, total)| *total).collect();
  assert_eq!(segment_totals, [30, 10]);
}

#[test]
#[ignore = "integration"]
fn charlie_bot_native_accounts_read_as_clc() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let rows =
    vec![row(CB, "glm-z", [0, 0, 0, 100, 40], vec![account("charlie-code-x", 2, 40, 140)])];
  let context =
    token_usage_context(&read_of(&features, rows, &[(CB, "2026-01-01")], None), &features.hooks)
      .expect("the context builds");
  let payload = payload_rows(&context);
  assert_eq!(slots_and_totals(&payload[0]), [(5, 140)]);
  assert_eq!(names(&payload[0]), ["CLC · charlie-code-x"]);
  assert_eq!(context["ctx"]["per_src"][CLC]["t_comp"], json!(compact(Count::Int(140))));
  assert_eq!(context["ctx"]["per_src"][CLC]["native_start"], json!("2026-01-01"));
}

#[test]
#[ignore = "integration"]
fn charlie_bot_antigravity_accounts_read_as_antigravity() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let rows =
    vec![row(CB, "gem-2-5", [0, 0, 0, 0, 40], vec![account("agy-antigravity", 2, 40, 140)])];
  let context =
    token_usage_context(&read_of(&features, rows, &[(CB, "2026-01-01")], None), &features.hooks)
      .expect("the context builds");
  let payload = payload_rows(&context);
  assert_eq!(slots_and_totals(&payload[0]), [(4, 140)]);
  assert_eq!(names(&payload[0]), ["Antigravity · agy-antigravity"]);
  assert_eq!(context["ctx"]["per_src"][AGY]["t_comp"], json!(compact(Count::Int(140))));
  assert_eq!(context["ctx"]["per_src"][AGY]["native_start"], json!("2026-01-01"));
}

#[tokio::test]
#[ignore = "integration"]
async fn page_builds_with_a_ledger_row_attributed_to_antigravity() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  seed_ledger(home.path());
  add_records(
    home.path(),
    "/logs/agy.jsonl",
    "sig-agy",
    &[record("agy-1", CB, "gem-2-5", CB_TS, 50, "agy-antigravity")],
  );
  let body = page_body(&features, &read_page_ledger(&features)).await;
  let rows = by_model(&data_rows(&body));
  assert_eq!(rows["gem-2-5"]["output"], json!(50));
  assert_eq!(
    slots_and_totals(&rows["gem-2-5"]).iter().map(|(slot, _)| *slot).collect::<Vec<_>>(),
    [4]
  );
  assert_eq!(names(&rows["gem-2-5"]), ["Antigravity · agy-antigravity"]);
}

#[test]
#[ignore = "integration"]
fn charlie_bot_fallback_accounts_join_their_cli_s_source() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let rows = vec![
    row(CODEX, "gpt-z", [0, 0, 0, 0, 30], vec![account("work", 3, 30, 30)]),
    with_fallback(row(CB, "gpt-z", [0, 0, 0, 0, 10], vec![account("codex-y", 1, 10, 10)]), 10),
  ];
  let context = context_of(&features, rows);
  let payload = payload_rows(&context);
  assert_eq!(payload.len(), 1);
  assert_eq!(payload[0]["total"], json!(40));
  assert_eq!(slots_and_totals(&payload[0]), [(2, 40)]);
  assert_eq!(names(&payload[0]), ["Codex · work", "Codex · codex-y (fallback)"]);
  let accounts = payload[0]["accounts"].as_array().unwrap();
  assert_eq!(accounts[0]["total"], json!(30));
  assert_eq!(accounts[1]["total"], json!(10));
  assert_eq!(context["ctx"]["per_src"][CODEX]["total"], json!(40));
  assert_eq!(context["ctx"]["per_src"][CLC]["total"], json!(0));
}

#[test]
#[ignore = "integration"]
fn every_tile_total_sums_to_the_page_total() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let rows = vec![
    row(CC, "claude-sonnet-4", [7, 0, 0, 0, 4], vec![account("acct-a", 1, 4, 11)]),
    row(CODEX, "gpt-z", [0, 0, 0, 0, 30], vec![account("work", 3, 30, 30)]),
    row(CB, "gpt-z", [0, 0, 0, 0, 10], vec![account("codex-y", 1, 10, 10)]),
    row(CB, "glm-z", [0, 0, 0, 100, 40], vec![account("charlie-code-x", 2, 40, 140)]),
    row(OC, "o3", [0, 0, 0, 0, 300], vec![account("acct-a", 3, 300, 300)]),
  ];
  let page_total =
    rows.iter().fold(Count::Int(0), |sum, row| sum.add(row.total, "test page total").unwrap());
  let context = context_of(&features, rows);
  let per_src = &context["ctx"]["per_src"];
  let tiles: f64 =
    [CC, CODEX, OC, AGY, CLC].iter().map(|source| per_src[source]["total"].as_f64().unwrap()).sum();
  assert_eq!(Count::Real(tiles).compare(page_total), Ordering::Equal);
  assert_eq!(per_src[AGY]["total"], json!(0));
}

#[tokio::test]
#[ignore = "integration"]
async fn page_legend_names_the_cli_sources_without_charlie_bot() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  seed_ledger(home.path());
  let body = page_body(&features, &read_page_ledger(&features)).await;
  let start = const_value_start(&body, "LE");
  let end = start + body[start..].find(']').expect("the legend list closes") + 1;
  let legend: Value = serde_json::from_str(&body[start..end]).expect("the legend is JSON");
  assert_eq!(legend, json!([CC, CODEX, OC, AGY, CLC, "Devin"]));
  // Every legend entry takes a series colour. A source past the palette would draw no swatch.
  let colours = body.matches("'var(--series-").count();
  assert_eq!(
    colours,
    legend.as_array().expect("the legend is a list").len(),
    "the page has one colour per source"
  );
  assert!(!body.contains("charlie-bot"), "the page names no charlie-bot source");
}

#[tokio::test]
#[ignore = "integration"]
async fn cards_follow_registration_order_with_run_log_sources_last() {
  let home = tempfile::tempdir().expect("a temporary home");
  let mut reordered = RuntimeHooks::new();
  reordered
    .install_package("test.usage_sources", register_reordered)
    .expect("the sources register");
  let features = page_features(home.path(), reordered);
  seed_ledger(home.path());
  let body = page_body(&features, &read_page_ledger(&features)).await;
  let start = const_value_start(&body, "LE");
  let end = start + body[start..].find(']').expect("the legend list closes") + 1;
  let legend: Value = serde_json::from_str(&body[start..end]).expect("the legend is JSON");
  assert_eq!(legend, json!([OC, CC, CODEX, CLC]));
  let rows = by_model(&data_rows(&body));
  assert_eq!(
    slots_and_totals(&rows["claude-sonnet-4"]).iter().map(|(slot, _)| *slot).collect::<Vec<_>>(),
    [2]
  );
  assert_eq!(slots_and_totals(&rows["o3"]).iter().map(|(slot, _)| *slot).collect::<Vec<_>>(), [1]);
}

#[tokio::test]
#[ignore = "integration"]
async fn page_says_when_the_ledger_was_last_captured() {
  let captured_home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(captured_home.path(), registry());
  seed_ledger(captured_home.path());
  let body = page_body(&features, &read_page_ledger(&features)).await;
  let today = &calendar::stamp(Timestamp::now()).expect("the stamp formats")[..10];
  assert!(body.contains(&format!("as of {today}")), "the page names its capture date");
  assert!(!body.contains("no capture yet"));

  let fresh_home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(fresh_home.path(), registry());
  let body = page_body(&features, &read_page_ledger(&features)).await;
  assert!(body.contains("no capture yet"));
  assert!(!body.contains("as of 20"));
}

fn at(text: &str) -> Timestamp {
  text.parse().expect("the instant parses")
}

#[test]
#[ignore = "integration"]
fn stamps_read_in_the_instance_zone_whatever_the_server_zone() {
  charliebot_core::instance_zone::install("America/Los_Angeles");
  assert_eq!(
    calendar::stamp(at("2026-10-26T07:00:00Z")).expect("the stamp formats"),
    "2026-10-26 00:00 PDT"
  );
  assert_eq!(
    calendar::stamp(at("2027-01-15T08:00:00Z")).expect("the stamp formats"),
    "2027-01-15 00:00 PST"
  );
}

#[test]
#[ignore = "integration"]
fn ledger_stamps_name_their_zone_day_and_the_week_holds_them() {
  charliebot_core::instance_zone::install("America/Los_Angeles");
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  // 06:30Z on 10-26 is still Sunday 10-25 in Los Angeles, the last day of last week.
  add_records(
    home.path(),
    "/logs/cc.jsonl",
    "sig-cc",
    &[record("cc-edge", CC, "claude-sonnet-4", "2026-10-26T06:30:00.123Z", 100, "acct-a")],
  );
  let read = read_ledger_at(&features, at("2026-10-30T20:00:00Z")).expect("the ledger reads");
  assert_eq!(
    (read.rows[0].first.as_str(), read.rows[0].last.as_str()),
    ("2026-10-25", "2026-10-25")
  );
  assert_eq!(read.native_starts[CC], "2026-10-25");
  assert_eq!(read.week_rows.len(), 1);
  assert_eq!(read.week_rows[0].output, Count::Int(100));
}

#[test]
#[ignore = "integration"]
fn last_week_reads_the_same_rows_on_the_table_and_the_aggregate() {
  charliebot_core::instance_zone::install("America/Los_Angeles");
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  add_records(
    home.path(),
    "/logs/cc.jsonl",
    "sig-cc",
    &[
      record("before", CC, "claude-sonnet-4", "2026-10-19T06:59:59Z", 20, "acct-a"),
      record("start", CC, "claude-sonnet-4", "2026-10-19T07:00:00Z", 10, "acct-a"),
      record("end", CC, "claude-sonnet-4", "2026-10-26T07:00:00Z", 40, "acct-a"),
    ],
  );
  let now = at("2026-10-30T20:00:00Z");
  // The first read backfills the aggregate, so it takes the table pass. The second takes the aggregate.
  let table = read_ledger_at(&features, now).expect("the ledger reads");
  let aggregate = read_ledger_at(&features, now).expect("the ledger reads");
  assert_eq!(table.week_rows[0].output, Count::Int(10), "the window starts at its first instant");
  assert_eq!(
    table.previous_week_rows[0].output,
    Count::Int(20),
    "the instant before it is the week before"
  );
  assert_eq!(
    table.rows[0].output,
    Count::Int(70),
    "the all-time rows keep the instant after the window"
  );
  assert_eq!(table.week_rows, aggregate.week_rows);
  assert_eq!(table.previous_week_rows, aggregate.previous_week_rows);
  assert_eq!(table.rows, aggregate.rows);
}

/// Stamps this host's newest captured row at `moment`, so a test fixes where this week to date ends.
fn stamp_capture(home: &Path, moment: &str) {
  let ledger = UsageLedger::open(default_ledger_path(home)).expect("the ledger opens");
  ledger
    .connection()
    .execute(
      "UPDATE usage SET captured_at = ?2 WHERE host = ?1",
      params![host_name().expect("the host has a name"), moment],
    )
    .expect("the capture stamps");
  ledger.close().expect("the ledger closes");
}

/// The output of `model`'s row, or none when no row names it.
fn output_of(rows: &[LedgerRow], model: &str) -> Option<Count> {
  rows.iter().find(|row| row.model == model).map(|row| row.output)
}

/// This week to date runs from Monday 00:00 to the last capture. The instants sit on both edges, across the
/// spring clock change, and a model that only this week uses gets a row here and none in last week's.
#[test]
#[ignore = "integration"]
fn this_week_to_date_runs_from_monday_midnight_to_the_capture() {
  charliebot_core::instance_zone::install("America/Los_Angeles");
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  add_records(
    home.path(),
    "/logs/cc.jsonl",
    "sig-cc",
    &[
      // 23:59:59 PST on Sunday 2026-03-08: the last instant of last week.
      record("last-end", CC, "claude-sonnet-4", "2026-03-09T06:59:59Z", 1000, "acct-a"),
      // 00:00 PDT on Monday 2026-03-09: the first instant of this week.
      record("this-start", CC, "claude-sonnet-4", "2026-03-09T07:00:00Z", 10, "acct-a"),
      record("this-only", CC, "claude-opus-5", "2026-03-10T10:00:00Z", 30, "acct-a"),
      // After the capture: the all-time rows count it, this week to date does not.
      record("after-capture", CC, "claude-sonnet-4", "2026-03-10T18:30:00Z", 500, "acct-a"),
    ],
  );
  stamp_capture(home.path(), "2026-03-10T18:00:00Z");
  let now = at("2026-03-10T20:00:00Z");
  // The first read backfills the aggregate, so it takes the table pass. The second takes the aggregate.
  let table = read_ledger_at(&features, now).expect("the ledger reads");
  let aggregate = read_ledger_at(&features, now).expect("the ledger reads");
  assert_eq!(table.to_date.start, at("2026-03-09T07:00:00Z"));
  assert_eq!(table.to_date.end, at("2026-03-10T18:00:00Z"));
  assert_eq!(output_of(&table.to_date_rows, "claude-sonnet-4"), Some(Count::Int(10)));
  assert_eq!(output_of(&table.to_date_rows, "claude-opus-5"), Some(Count::Int(30)));
  assert_eq!(output_of(&table.week_rows, "claude-sonnet-4"), Some(Count::Int(1000)));
  assert_eq!(
    output_of(&table.week_rows, "claude-opus-5"),
    None,
    "a model with no usage last week has no last-week row"
  );
  assert_eq!(output_of(&table.rows, "claude-sonnet-4"), Some(Count::Int(1510)));
  assert_eq!(table.to_date_rows, aggregate.to_date_rows);
}

/// A last capture that predates this Monday leaves the to-date window empty, and its label names no end before the
/// window's start.
#[test]
#[ignore = "integration"]
fn the_to_date_window_names_no_end_before_its_start() {
  charliebot_core::instance_zone::install("America/Los_Angeles");
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  add_records(
    home.path(),
    "/logs/cc.jsonl",
    "sig-cc",
    &[record("sunday", CC, "claude-haiku-5-5", "2026-03-08T20:00:00Z", 10, "acct-a")],
  );
  stamp_capture(home.path(), "2026-03-08T20:00:00Z");
  let read = read_ledger_at(&features, at("2026-03-10T20:00:00Z")).expect("the ledger reads");
  let context = token_usage_context(&read, &features.hooks).expect("the context builds");
  assert_eq!(context["ctx"]["to_date"]["start"], "2026-03-09 00:00 PDT");
  assert_eq!(context["ctx"]["to_date"]["end"], "no records this week yet");
}

/// The section 1 heading carries the `this-week` anchor, and its window breaks only between the start stamp and the
/// end stamp: each stamp sits in its own `ts` span, so no phone width splits a timestamp. A heading whose whole range
/// is one unbreakable span fails this test.
#[tokio::test]
#[ignore = "integration"]
async fn this_week_heading_anchors_and_breaks_only_between_its_stamps() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  add_records(
    home.path(),
    "/logs/cc.jsonl",
    "sig-cc",
    &[record("tuesday", CC, "claude-sonnet-4", "2026-03-10T10:00:00Z", 10, "acct-a")],
  );
  stamp_capture(home.path(), "2026-03-10T18:00:00Z");
  let read = read_ledger_at(&features, at("2026-03-10T20:00:00Z")).expect("the ledger reads");
  let context = token_usage_context(&read, &features.hooks).expect("the context builds");
  let start = context["ctx"]["to_date"]["start"].as_str().expect("the start stamp is text");
  let end = context["ctx"]["to_date"]["end"].as_str().expect("the end stamp is text");
  let body = page_body(&features, &read).await;
  assert!(
    body.contains("<h2 id=\"this-week\">"),
    "the section 1 heading carries the this-week anchor"
  );
  let window = format!("<span class=\"ts\">{start} &rarr;</span> <span class=\"ts\">{end}</span>");
  assert!(
    body.contains(&window),
    "the window renders as one stamp span, a space, and the end stamp span"
  );
}

#[test]
#[ignore = "integration"]
fn rows_rank_by_output_then_model_not_by_total() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let rows = vec![
    row(CC, "claude-big-total", [1_000, 0, 0, 0, 1], vec![]),
    row(OC, "o-output", [0, 0, 0, 0, 50], vec![]),
    row(CODEX, "c-tie", [0, 0, 0, 0, 50], vec![]),
  ];
  let context = context_of(&features, rows);
  let payload = payload_rows(&context);
  let models: Vec<&str> = payload.iter().map(|row| row["model"].as_str().unwrap()).collect();
  assert_eq!(models, ["c-tie", "o-output", "claude-big-total"]);
}

#[test]
#[ignore = "integration"]
fn an_account_no_source_attributes_fails_the_context() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let rows = vec![row(CB, "glm-z", [0, 0, 0, 0, 40], vec![account("mystery-7", 1, 40, 40)])];
  let error = token_usage_context(&read_of(&features, rows, &[], None), &features.hooks)
    .expect_err("no source attributes the account");
  assert!(error.to_string().contains("mystery-7"), "{error}");
}

#[test]
#[ignore = "integration"]
fn the_window_spans_the_first_and_last_stamps() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let mut early = row(CC, "claude-sonnet-4", [0, 0, 0, 0, 4], vec![]);
  early.first = "2026-01-05".to_string();
  early.last = "2026-01-20".to_string();
  let mut late = row(OC, "o3", [0, 0, 0, 0, 9], vec![]);
  late.first = "2026-02-01".to_string();
  late.last = "2026-02-09".to_string();
  let context = context_of(&features, vec![early, late]);
  assert_eq!(context["ctx"]["rows"][0]["window"], json!("2026-02-01 → 2026-02-09"));
  assert_eq!(context["window"], json!(["2026-01-05", "2026-02-09"]));
}

#[tokio::test]
#[ignore = "integration"]
async fn the_route_answers_get_and_refuses_other_methods() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  seed_ledger(home.path());
  for (method, status) in [
    (Method::GET, StatusCode::OK),
    (Method::HEAD, StatusCode::METHOD_NOT_ALLOWED),
    (Method::POST, StatusCode::METHOD_NOT_ALLOWED),
  ] {
    let response = routes(&features)
      .oneshot(
        Request::builder().method(method.clone()).uri("/token-usage").body(Body::empty()).unwrap(),
      )
      .await
      .unwrap();
    assert_eq!(response.status(), status, "{method}");
  }
}

/// The page's body as the route serves it, uncompressed: these requests name no `Accept-Encoding`.
async fn served_body(features: &Arc<FeatureContext>) -> String {
  let response = routes(features)
    .oneshot(
      Request::builder()
        .method(Method::GET)
        .uri("/token-usage")
        .body(Body::empty())
        .expect("the request builds"),
    )
    .await
    .expect("the route answers");
  assert_eq!(response.status(), StatusCode::OK);
  let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  String::from_utf8(bytes.to_vec()).expect("the page is UTF-8")
}

/// The route serves the body the memo holds, and a capture that commits after a view reaches the next one.
#[tokio::test]
#[ignore = "integration"]
async fn a_capture_after_a_view_reaches_the_next_one() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  seed_ledger(home.path());

  let first = served_body(&features).await;
  let repeat = served_body(&features).await;
  assert_eq!(
    data_rows(&first),
    data_rows(&repeat),
    "a repeat view serves the rows of the version it holds"
  );

  add_records(
    home.path(),
    "/logs/opus.jsonl",
    "sig-opus",
    &[record("op-1", CC, "claude-opus-4", CC_TS, 900, "acct-a")],
  );
  let captured = served_body(&features).await;
  assert_ne!(data_rows(&captured), data_rows(&repeat), "a capture's commit reaches the next view");
  assert!(captured.contains("claude-opus-4"), "the captured row reaches the page");
}

/// The page's `now` for the priced weeks: Thursday 2026-12-10, so the last calendar week is 2026-11-30 to 12-06 and the
/// week before it is 2026-11-23 to 11-29.
const PRICED_NOW: &str = "2026-12-10T12:00:00Z";
const LAST_WEEK_TS: &str = "2026-12-01T12:00:00+00:00";
const PREVIOUS_WEEK_TS: &str = "2026-11-24T12:00:00+00:00";

/// One native record per row, dated `ts`. Each record's 1-hour part is known and zero, so its cache writes price at the
/// five-minute rate.
fn week_records(rows: Vec<LedgerRow>, ts: &str, tag: &str) -> Vec<UsageRecord> {
  rows
    .into_iter()
    .enumerate()
    .map(|(index, row)| UsageRecord {
      record_id: format!("{tag}-{index}"),
      kind: RecordKind::Native,
      source: row.source,
      model: row.model,
      account: "acct-a".to_string(),
      ts: ts.to_string(),
      in_fresh: row.in_fresh.int(),
      cache_write: row.cache_write.int(),
      cache_write_1h: Some(0),
      cache_read: row.cache_read.int(),
      in_unsplit: row.in_unsplit.int(),
      output: row.output.int(),
      sessions: Vec::new(),
    })
    .collect()
}

/// The week's context and its rows' payload. The rows go through the ledger, so the page reads the rows and the
/// per-call windows from one snapshot, as it does in production.
fn priced_week(last: Vec<LedgerRow>, previous: Vec<LedgerRow>) -> Value {
  priced_week_result(last, previous).expect("the context builds")
}

fn priced_week_result(last: Vec<LedgerRow>, previous: Vec<LedgerRow>) -> anyhow::Result<Value> {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  add_records(
    home.path(),
    "/logs/last.jsonl",
    "sig-last",
    &week_records(last, LAST_WEEK_TS, "last"),
  );
  add_records(
    home.path(),
    "/logs/previous.jsonl",
    "sig-previous",
    &week_records(previous, PREVIOUS_WEEK_TS, "prev"),
  );
  let read = read_ledger_at(&features, at(PRICED_NOW)).expect("the ledger reads");
  token_usage_context(&read, &features.hooks)
}

fn week_payload(context: &Value) -> BTreeMap<String, Value> {
  let payload: Value =
    serde_json::from_str(context["payload"].as_str().expect("the payload is text")).expect("JSON");
  by_model(payload["week"].as_array().expect("the payload holds the week's rows"))
}

fn assert_usd(actual: f64, expected: f64, label: &str) {
  assert!((actual - expected).abs() < 1e-9, "{label}: {actual} != {expected}");
}

/// The dollar amount a card prints, such as `$1,234.56` or `+$5.90`, read back to a number.
fn printed_dollars(text: &Value) -> f64 {
  let text = text.as_str().expect("the card prints a dollar text");
  let (sign, amount) = match text.strip_prefix('-') {
    Some(rest) => (-1.0, rest),
    None => (1.0, text.trim_start_matches('+')),
  };
  sign
    * amount
      .trim_start_matches('$')
      .replace(',', "")
      .parse::<f64>()
      .expect("the printed amount parses")
}

#[test]
fn list_price_equivalent_prices_the_week_from_its_requests() {
  let opus = list_price::lookup("claude-opus-5-5").expect("the table prices claude-opus-5-5");
  let last = vec![row(CC, "claude-opus-5-5", [1_000_000, 500_000, 2_000_000, 0, 100_000], vec![])];
  let previous = vec![row(CC, "claude-opus-5-5", [500_000, 0, 0, 0, 50_000], vec![])];
  let context = priced_week(last, previous);
  let week = &context["ctx"]["week"];

  // Hand-computed from the table's rates in USD per million tokens. The counts below are in millions of tokens.
  let cache_write = opus.cache_write.expect("the table prices claude-opus-5-5 cache writes");
  let week_usd = 1.0 * opus.input + 0.5 * cache_write + 2.0 * opus.cache_read + 0.1 * opus.output;
  let previous_usd = 0.5 * opus.input + 0.05 * opus.output;
  let change = week_usd - previous_usd;

  // The card prints cents, so each printed figure matches its hand-computed value to half a cent.
  let cent = 0.005 + 1e-9;
  assert!((printed_dollars(&week["usd"]) - week_usd).abs() <= cent, "the week's total");
  assert!(
    (printed_dollars(&week["usd_previous"]) - previous_usd).abs() <= cent,
    "the week before's total"
  );
  assert!((printed_dollars(&week["usd_change"]) - change).abs() <= cent, "the change");
  assert_usd(
    week["usd_change_pct"].as_f64().expect("the change is a percent"),
    change / previous_usd * 100.0,
    "change",
  );
  assert_eq!(week["usd_left_out"], "0", "no row of the week has an unsplit input");

  let models = week_payload(&context);
  assert_usd(
    models["claude-opus-5-5"]["usd"].as_f64().expect("the priced model has a USD"),
    week_usd,
    "opus",
  );
}

#[test]
fn a_model_with_no_list_price_is_not_counted_and_adds_nothing_to_the_week_total() {
  let opus = row(CC, "claude-opus-5-5", [1_000_000, 0, 0, 0, 100_000], vec![]);
  let unpriced = row(CC, "unlisted-model", [300_000, 0, 0, 0, 477_000], vec![]);
  let priced_only = priced_week(vec![opus.clone()], vec![]);
  let context = priced_week_result(vec![opus, unpriced], vec![])
    .expect("the page answers a model with no list price");
  let week = &context["ctx"]["week"];

  assert_eq!(
    week["usd"], priced_only["ctx"]["week"]["usd"],
    "the total is the priced model's USD alone"
  );
  assert_eq!(
    week["usd_left_out"], "777,000",
    "unpriced tokens count among the tokens left out of USD"
  );
  assert_eq!(week["usd_unlisted"]["no_price"], json!([{"model": "unlisted-model", "rows": "1"}]));
  assert_eq!(week["usd_unlisted"]["rows"], "1", "the not-counted line counts the unpriced row");
  assert_eq!(
    week["usd_unlisted"]["usd"], "$0.00",
    "the unpriced row adds no USD to the not-counted line"
  );

  let models = week_payload(&context);
  assert!(
    models["unlisted-model"]["usd"].is_null(),
    "the unpriced row's USD cell is empty, not zero"
  );
  assert_eq!(models["unlisted-model"]["usd_reason"], "no_published_price");
}

#[test]
fn a_week_before_with_no_priced_total_reads_its_change_as_n_a() {
  let last = vec![row(CC, "claude-opus-5-5", [1_000_000, 0, 0, 0, 100_000], vec![])];
  // The week before holds only an unsplit input, which is left out, so it has no priced total.
  let previous = vec![row(CC, "claude-opus-5-5", [0, 0, 0, 300_000, 50_000], vec![])];
  let context = priced_week(last, previous);
  let week = &context["ctx"]["week"];

  assert_eq!(week["usd_previous"], "$0.00");
  assert!(week["usd_change"].is_null(), "no priced total the week before, so no change");
  assert!(week["usd_change_pct"].is_null(), "no priced total the week before, so no percent");
}

#[test]
fn a_week_before_whose_calls_are_all_listed_reads_its_change_as_n_a() {
  // The week before holds one Claude call with cache writes and no 1-hour split. Its tokens are listed under not-counted,
  // so the week's total is zero, and a change from zero has no percent.
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let last = week_records(
    vec![row(CC, "claude-opus-5-5", [1_000_000, 0, 0, 0, 100_000], vec![])],
    LAST_WEEK_TS,
    "last",
  );
  let previous = UsageRecord {
    cache_write: 5_000,
    ..record("prev-0", CC, "claude-opus-5-5", PREVIOUS_WEEK_TS, 10_000, "acct-a")
  };
  add_records(home.path(), "/logs/last.jsonl", "sig-last", &last);
  add_records(home.path(), "/logs/previous.jsonl", "sig-previous", &[previous]);
  let read = read_ledger_at(&features, at(PRICED_NOW)).expect("the ledger reads");
  let context = token_usage_context(&read, &features.hooks).expect("the context builds");
  let week = &context["ctx"]["week"];

  assert_eq!(week["usd_previous"], "$0.00");
  assert!(week["usd_change"].is_null(), "no priced total the week before, so no change");
  assert!(week["usd_change_pct"].is_null(), "no priced total the week before, so no percent");
}

/// The price card's not-counted notes stay one short line per week — the count and USD alone, since a longer
/// sentence wraps and stretches the card row — and the full sentence with the split by kind moves to the Details
/// fold. Last week holds ten whole-run rows of a tiered OpenAI model beside one priced call, and the week before
/// holds twenty-four; this week holds one priced call, so its to-date line keeps the split it always showed.
#[test]
fn the_price_card_keeps_one_short_not_counted_note_per_week_and_the_details_fold_holds_the_split() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let mut last = week_records(
    vec![row(CC, "claude-opus-5-5", [1_000_000, 0, 0, 0, 100_000], vec![])],
    LAST_WEEK_TS,
    "last",
  );
  last.extend((0..10).map(|index| {
    whole_run(&format!("run:last-{index}"), LAST_WEEK_TS, 300_000, 65_000_000, 300_000)
  }));
  let mut previous = week_records(
    vec![row(CC, "claude-opus-5-5", [500_000, 0, 0, 0, 50_000], vec![])],
    PREVIOUS_WEEK_TS,
    "prev",
  );
  previous.extend((0..24).map(|index| {
    whole_run(&format!("run:prev-{index}"), PREVIOUS_WEEK_TS, 105_000, 37_000_000, 90_000)
  }));
  let this_week = week_records(
    vec![row(CC, "claude-opus-5-5", [100_000, 0, 0, 0, 10_000], vec![])],
    "2026-12-08T12:00:00+00:00",
    "now",
  );
  // A fixed capture stamp keeps this week's window inside the fixture's days whatever the clock reads.
  let mut ledger = UsageLedger::open(default_ledger_path(home.path())).expect("the ledger opens");
  ledger
    .record_file_at(
      &host_name().expect("the host has a name"),
      "/logs/week.jsonl",
      "sig-week",
      &[last, previous, this_week].concat(),
      "2026-12-10T11:00:00+00:00",
    )
    .expect("the records write");
  ledger.close().expect("the ledger closes");
  let read = read_ledger_at(&features, at(PRICED_NOW)).expect("the ledger reads");
  let html = render_html(&features, &read, &parts("/token-usage"), "test")
    .unwrap_or_else(|failure| panic!("{}: {}", failure.kind, failure.detail));

  // The hero row ends where the value-fit script starts; the price card is its last card.
  let hero_start = html.find("<div class=\"hero\">").expect("the hero row");
  let hero_end = html[hero_start..]
    .find("<script>")
    .map(|index| hero_start + index)
    .expect("a script follows the hero");
  let hero = &html[hero_start..hero_end];
  let last_note = hero.find("10 rows, $8.30 not counted").expect("last week's note");
  let week_before_line = hero.find("Week before $").expect("the week-before line");
  let previous_note = hero.find("24 rows, $10.21 not counted").expect("the week before's note");
  assert!(
    last_note < week_before_line && week_before_line < previous_note,
    "each note sits under its own week's figures: {hero}"
  );
  assert_eq!(
    hero.matches("class=\"foot unlisted\"").count(),
    2,
    "the card holds one not-counted note per week: {hero}"
  );
  assert!(
    !hero.contains("Not counted in the total")
      && !hero.contains("OpenAI whole-run rows")
      && !hero.contains("Split unknown"),
    "the card keeps the sentence and the split out of its rows: {hero}"
  );

  // The fold's body ends where the meta row's div closes; it holds no other div.
  let details_start = html.find("id=\"usage-details\"").expect("the details fold");
  let details_end = html[details_start..]
    .find("</div>")
    .map(|index| details_start + index)
    .expect("the meta row closes");
  let details = &html[details_start..details_end];
  assert!(
    details.contains("Not counted in the total, last week: 10 rows, $8.30.")
      && details.contains("OpenAI whole-run rows: 10 rows, $8.30"),
    "the fold holds last week's split: {details}"
  );
  assert!(
    details.contains("Not counted in the total, week before: 24 rows, $10.21.")
      && details.contains("OpenAI whole-run rows: 24 rows, $10.21"),
    "the fold holds the week before's split: {details}"
  );

  // The to-date line under its own table keeps the whole sentence, split included.
  let to_date_start = html.find("id=\"unlisted_to_date\"").expect("the to-date line");
  let to_date_end =
    html[to_date_start..].find("</p>").map(|index| to_date_start + index).expect("the line closes");
  let to_date = &html[to_date_start..to_date_end];
  assert!(
    to_date.contains("Split unknown, transcript gone") && to_date.contains("OpenAI whole-run rows"),
    "the to-date line keeps its split: {to_date}"
  );
}

#[test]
fn list_price_equivalent_stops_the_week_at_a_cache_write_the_row_cannot_price() {
  let last = vec![row(CC, "gemini-3.8-flash", [300_000, 200_000, 0, 0, 100_000], vec![])];
  let error =
    priced_week_result(last, vec![]).expect_err("the week names a cache write with no rate");
  assert!(error.to_string().contains("gemini-3.8-flash"), "{error}");
  assert!(error.to_string().contains("cache write"), "{error}");
}

#[test]
fn list_price_equivalent_names_unsplit_input_as_the_reason() {
  let last = vec![row(CC, "claude-opus-5-5", [0, 0, 0, 300_000, 100_000], vec![])];
  let context = priced_week(last, vec![]);
  let models = week_payload(&context);

  assert!(models["claude-opus-5-5"]["usd"].is_null());
  assert_eq!(models["claude-opus-5-5"]["usd_reason"], "unsplit_input");
}

#[test]
fn list_price_equivalent_includes_ledger_aliases() {
  let last = vec![
    row(CC, "deepseek-v4-1-flash-1017-max", [1_000_000, 0, 1_000_000, 0, 1_000_000], vec![]),
    row(CC, "gemini-4-argon-high", [1_000_000, 0, 0, 0, 1_000_000], vec![]),
    row(CC, "swe-2-max", [1_000_000, 0, 0, 0, 1_000_000], vec![]),
    row(CC, "swe-2-1-max", [1_000_000, 0, 0, 0, 1_000_000], vec![]),
    row(CC, "gemini-4-neon-high", [1_000_000, 0, 0, 0, 1_000_000], vec![]),
  ];
  let context = priced_week(last, vec![]);
  assert_eq!(context["ctx"]["week"]["usd_left_out"], "0");
  assert_usd(printed_dollars(&context["ctx"]["week"]["usd"]), 73.51, "week total rounded to cents");
  let models = week_payload(&context);
  assert_usd(
    models["deepseek-v4-1-flash-1017-max"]["usd"].as_f64().unwrap(),
    1.506,
    "DeepSeek alias",
  );
  assert_usd(models["gemini-4-argon-high"]["usd"].as_f64().unwrap(), 24.0, "Gemini alias");
  assert_usd(models["swe-2-max"]["usd"].as_f64().unwrap(), 18.0, "SWE effort spelling");
  assert_usd(models["swe-2-1-max"]["usd"].as_f64().unwrap(), 12.0, "SWE 2.1 effort spelling");
  assert_usd(models["gemini-4-neon-high"]["usd"].as_f64().unwrap(), 18.0, "Neon high alias");
}

#[test]
fn list_price_equivalent_prices_claude_opus_5_and_gemini_4_neon() {
  let last = vec![
    row(CC, "claude-opus-5", [1_000_000, 1_000_000, 1_000_000, 0, 1_000_000], vec![]),
    row(CC, "claude-opus-5-5", [1_000_000, 0, 0, 0, 0], vec![]),
    row(CC, "gemini-4-neon", [1_000_000, 0, 1_000_000, 0, 1_000_000], vec![]),
  ];
  let context = priced_week(last, vec![]);
  assert_eq!(context["ctx"]["week"]["usd_left_out"], "0");
  let models = week_payload(&context);
  assert_usd(
    models["claude-opus-5-5"]["usd"].as_f64().unwrap(),
    4.0,
    "Opus 5.5 keeps its own rate",
  );
  // Opus 5 at $5 input, $6.25 cache write, $0.50 cache read and $25 output per million tokens.
  assert_usd(models["claude-opus-5"]["usd"].as_f64().unwrap(), 36.75, "Claude Opus 5");
  // Neon at $3 input, $0.15 cache read and $15 output per million tokens.
  assert_usd(models["gemini-4-neon"]["usd"].as_f64().unwrap(), 18.15, "Gemini 4 Neon");
}

/// The figures of `rows` with each account's counts priced as one request. Tests build rows by hand and have no ledger
/// to read the requests from.
#[cfg(test)]
fn one_request_each(rows: &[LedgerRow]) -> UsdMap {
  let mut map = UsdMap::default();
  for row in rows {
    for account in &row.accounts {
      let request = if account.in_unsplit.as_f64() > 0.0 {
        Ok(0.0)
      } else {
        list_price::usd_of(
          &row.model,
          TokenCounts {
            input: account.in_fresh.as_f64(),
            cache_read: account.cache_read.as_f64(),
            cache_write: account.cache_write.as_f64(),
            cache_write_1h: 0.0,
            output: account.output.as_f64(),
          },
        )
      };
      UsdMap::add(map.slot(&row.source, &row.model, &account.name), &request);
    }
  }
  map
}

/// After a capture, a page build reads the stored snapshot, and its page equals the one a fresh computation gives. The
/// next write of a row drops the stored snapshot.
#[test]
#[ignore = "integration"]
fn the_stored_snapshot_renders_the_page_a_computation_renders() {
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let now = Timestamp::now();
  let this_week = Week::containing(now).expect("the week resolves");
  let in_week =
    |week: Week| format!("{}+00:00", Week::utc_text(week.start + Duration::from_secs(3600)));
  let last = in_week(this_week.previous().expect("the week resolves"));
  let current = in_week(this_week);
  let priced = |record_id: &str, model: &str, ts: &str| UsageRecord {
    cache_write: 4_000,
    cache_write_1h: Some(1_000),
    ..record(record_id, CC, model, ts, 500, "acct-a")
  };
  add_records(
    home.path(),
    "/logs/cc.jsonl",
    "sig-cc",
    &[
      priced("claude:native", "claude-sonnet-5", &last),
      UsageRecord { in_fresh: 200_000, ..priced("claude:long", "claude-haiku-5-5", &current) },
      UsageRecord { cache_write_1h: None, ..priced("claude:unknown", "claude-opus-5", &last) },
      priced("run:whole", "claude-sonnet-5", &last),
      priced("run:kept", "claude-sonnet-5", &current),
      UsageRecord { in_unsplit: 9, ..priced("claude:unsplit", "claude-sonnet-5", &last) },
      priced("claude:unpriced", "no-such-model", &last),
      fallback("thread:fb", CODEX, "gpt-6-luna", &last, 70, &["sess-pruned"]),
    ],
  );
  let host = host_name().expect("the host has a name");
  let ledger_path = default_ledger_path(home.path());
  let ledger = UsageLedger::open(&ledger_path).expect("the ledger opens");
  mark_keep_whole(&ledger, &["kept".to_string()]).expect("the mark writes");

  let config = features.config.get().expect("the config loads");
  let build = || {
    let mut ledger = UsageLedger::open(&ledger_path).expect("the ledger opens");
    let (read, source) =
      read_in_ledger(&mut ledger, now, this_week, &config).expect("the ledger reads");
    let mut context = token_usage_context(&read, &features.hooks).expect("the context builds");
    context["ctx"].as_object_mut().expect("the context is an object").remove("elapsed_s");
    (context, source)
  };
  let (computed, source) = build();
  assert_eq!(source, SnapshotSource::Computed);

  let mut ledger = UsageLedger::open(&ledger_path).expect("the ledger opens");
  capture_usage(&mut ledger, &host, &config.sessions_dir(), &config, &features.hooks)
    .expect("the capture runs");
  let (stored, source) = build();
  assert_eq!(source, SnapshotSource::Stored);
  assert_eq!(stored, computed);

  let before = ledger.read_page(this_week, &host).unwrap();
  ledger.connection().execute("UPDATE usage SET calls=9 WHERE record_id='run:whole'", []).unwrap();
  let (changed, source) = build();
  assert_eq!(source, SnapshotSource::Computed);
  assert_ne!(changed["ctx"]["week"]["calls"], stored["ctx"]["week"]["calls"]);
  let after = ledger.read_page(this_week, &host).unwrap();
  assert_eq!(before.usd, after.usd);
  assert_eq!(before.curves, after.curves);
  assert_eq!(before.to_date_rows, after.to_date_rows);
  let calls = |rows: &[LedgerRow]| rows.iter().map(|row| row.calls).sum::<i64>();
  assert_eq!(calls(&after.rows) - calls(&before.rows), 8);
  assert_eq!(calls(&after.week_rows) - calls(&before.week_rows), 8);
  capture_usage(&mut ledger, &host, &config.sessions_dir(), &config, &features.hooks).unwrap();
  assert_eq!(build(), (changed, SnapshotSource::Stored));

  add_records(home.path(), "/logs/new.jsonl", "sig-new", &[priced("claude:new", "o3", &current)]);
  assert_eq!(build().1, SnapshotSource::Computed, "a new row drops the stored snapshot");
}

/// The buckets of each chart sum to what a direct query of the rows gives, across the fall clock change and the zone's
/// midnights. A model with no list price counts in the tokens and not in the cost, and a ledger that starts inside a
/// range leaves the time before it blank.
#[test]
#[ignore = "integration"]
fn the_curves_sum_to_the_rows_of_their_range() {
  charliebot_core::instance_zone::install("America/Los_Angeles");
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let priced = "claude-sonnet-5";
  let call =
    |id: &str, model: &str, ts: &str| record(&format!("claude:{id}"), CC, model, ts, 100, "acct-a");
  // A cache write whose duration the ledger does not hold: the page lists the row apart.
  let mut listed = call("listed", priced, "2026-10-20T12:00:00Z");
  listed.cache_write = 1000;
  listed.cache_write_1h = None;
  add_records(
    home.path(),
    "/logs/cc.jsonl",
    "sig-cc",
    &[
      listed,
      // The weekly and monthly charts reach back to records of the spring and summer.
      call("march", priced, "2026-03-20T12:00:00Z"),
      call("june-end", priced, "2026-07-01T06:59:59Z"),
      call("july-start", priced, "2026-07-01T07:00:00Z"),
      // The daily chart starts at midnight PDT and the rolling day at 10:30 PST.
      call("before-month", priced, "2026-10-06T06:59:59Z"),
      call("month-start", priced, "2026-10-06T07:00:00Z"),
      call("day-start", priced, "2026-11-03T18:30:00Z"),
      // 01:30 PDT and, an hour later, 01:30 PST on the day of the fall change.
      call("pdt", priced, "2026-11-01T08:30:00Z"),
      call("pst", priced, "2026-11-01T09:30:00Z"),
      // Both sides of the midnight that opens Monday 11-02.
      call("sunday", priced, "2026-11-02T07:59:59Z"),
      call("monday", priced, "2026-11-02T08:00:00Z"),
      call("unpriced", "no-such-model", "2026-11-04T10:00:00Z"),
      call("after-capture", priced, "2026-11-04T19:00:00Z"),
    ],
  );
  stamp_capture(home.path(), "2026-11-04T18:30:00Z");
  let read = read_ledger_at(&features, at("2026-11-04T20:00:00Z")).expect("the ledger reads");
  let curves = read.curves.clone().expect("a captured ledger has curves");

  let ledger = UsageLedger::open(default_ledger_path(home.path())).expect("the ledger opens");
  let rate = list_price::lookup(priced).expect("the model has a price");
  // The price of one call of the records above.
  let one = rate.base_usd(TokenCounts {
    input: 10.0,
    cache_write: 0.0,
    cache_write_1h: 0.0,
    cache_read: 5.0,
    output: 100.0,
  });
  for (range, curve) in curves.ranges.iter().enumerate() {
    let bound = |second: i64| Week::utc_text(Timestamp::from_second(second).expect("an instant"));
    for (pair, point) in curve.edges.windows(2).zip(&curve.points) {
      let (tokens, rows, priced_rows, listed_rows): (i64, i64, i64, i64) = ledger
        .connection()
        .query_row(
          "SELECT COALESCE(SUM(in_fresh + cache_write + cache_read + in_unsplit + output), 0), \
           COUNT(*), COALESCE(SUM(model = ?3 AND (cache_write = 0 OR cache_write_1h IS NOT NULL)), 0), \
           COALESCE(SUM(model = ?3 AND cache_write > 0 AND cache_write_1h IS NULL), 0) \
           FROM usage WHERE ts >= ?1 AND ts < ?2",
          params![bound(pair[0]), bound(pair[1]), priced],
          |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("the rows sum");
      let Some(point) = point else {
        assert_eq!(rows, 0, "range {range}: a period before the first record holds no row");
        continue;
      };
      assert_eq!(point.tokens, tokens, "range {range} from {}", bound(pair[0]));
      assert_usd(
        point.usd,
        one.clone().expect("the call prices") * priced_rows as f64,
        "the bucket's cost",
      );
      // The listed row at the lowest price that fits: the five-minute rate.
      let lowest = rate.usd(TokenCounts {
        input: 10.0,
        cache_write: 1000.0,
        cache_write_1h: 0.0,
        cache_read: 5.0,
        output: 100.0,
      });
      assert_usd(
        point.floor,
        lowest.expect("the listed call prices") * listed_rows as f64,
        "the bucket's lowest price",
      );
    }
    if range < 2 {
      let hours = [24, 168][range];
      assert_eq!(curve.points.len(), hours);
      assert_eq!(curve.edges[0], at("2026-11-04T18:30:00Z").as_second() - hours as i64 * 3600);
      assert_eq!(curve.no_price.models.get("no-such-model"), Some(&115));
    }
  }
  let [_, week, month, ..] = &curves.ranges[..] else { panic!("five ranges") };
  // Each 01:30 has its own hour.
  let hour_of = |ts: &str| {
    let second = at(ts).as_second();
    week.edges.iter().rposition(|edge| *edge <= second).expect("the week holds the instant")
  };
  let (pdt, pst) = (hour_of("2026-11-01T08:30:00Z"), hour_of("2026-11-01T09:30:00Z"));
  assert_eq!(pst, pdt + 1);
  assert_eq!(week.points[pdt].expect("a known hour").tokens, 115);
  assert_eq!(week.points[pst].expect("a known hour").tokens, 115);
  // The day of the change is 25 hours, and the two sides of a midnight are two days.
  assert_eq!(month.edges[0], at("2026-10-06T07:00:00Z").as_second());
  assert_eq!(month.points.len(), 30);
  assert!(month.edges.windows(2).any(|day| day[1] - day[0] == 25 * 3600));
  assert_eq!(month.points[26].expect("11-01").tokens, 3 * 115);
  assert_eq!(month.points[27].expect("11-02").tokens, 115);
  assert_eq!(month.points[0].expect("10-06").tokens, 115);

  // A ledger whose first record lies inside the ranges: the hours before it are unknown, not zero.
  let late = tempfile::tempdir().expect("a temporary home");
  let late_features = page_features(late.path(), registry());
  add_records(
    late.path(),
    "/logs/cc.jsonl",
    "sig-cc",
    &[call("first", priced, "2026-11-03T10:00:00Z")],
  );
  stamp_capture(late.path(), "2026-11-04T18:30:00Z");
  let read = read_ledger_at(&late_features, at("2026-11-04T20:00:00Z")).expect("the ledger reads");
  let curves = read.curves.expect("a captured ledger has curves");
  let week = &curves.ranges[1];
  assert_eq!(week.points[0], None);
  assert_eq!(week.points.last().copied().flatten().map(|point| point.tokens), Some(0));
  let notes =
    crate::curves_view::context(&curves).expect("the context builds")[1]["token_notes"].clone();
  assert!(!notes.as_array().expect("notes").is_empty(), "the page says what is missing");

  // An empty ledger has no curve.
  let empty = tempfile::tempdir().expect("a temporary home");
  let empty_features = page_features(empty.path(), registry());
  assert!(read_page_ledger(&empty_features).curves.is_none());
}

/// The first screen's context of a ledger holding one record per `(ts, model, output)`, captured at `captured` and
/// read twice: the first read takes the table pass, the second the aggregate, and both must agree.
fn first_screen_of(records: &[(&str, &str, i64)], captured: &str) -> Value {
  charliebot_core::instance_zone::install("America/Los_Angeles");
  let home = tempfile::tempdir().expect("a temporary home");
  let features = page_features(home.path(), registry());
  let records: Vec<UsageRecord> = records
    .iter()
    .enumerate()
    .map(|(index, (ts, model, output))| {
      record(&format!("r-{index}"), CC, model, ts, *output, "acct-a")
    })
    .collect();
  add_records(home.path(), "/logs/cc.jsonl", "sig-cc", &records);
  stamp_capture(home.path(), captured);
  let first = |_| {
    let read = read_ledger_at(&features, at(captured)).expect("the ledger reads");
    token_usage_context(&read, &features.hooks).expect("the context builds")["ctx"]["first"].take()
  };
  let [table, aggregate] = [0, 1].map(first);
  assert_eq!(table, aggregate);
  table
}

/// The clocks fell back on 2026-11-01, so the week of 10-26 runs 169 hours. The capture is Wednesday 10:00 PST, and the
/// same span of the week before ends Wednesday 10:00 PDT, at 17:00Z.
#[test]
#[ignore = "integration"]
fn the_first_screen_compares_the_same_wall_time_span_and_trends_8_calendar_weeks() {
  let first = first_screen_of(
    &[
      ("2026-09-14T06:59:59Z", "claude-sonnet-4", 999),
      ("2026-09-14T07:00:00Z", "claude-sonnet-4", 5),
      ("2026-10-20T12:00:00Z", "claude-sonnet-4", 40),
      ("2026-10-28T16:59:59Z", "claude-sonnet-4", 100),
      ("2026-10-28T17:00:00Z", "claude-sonnet-4", 1000),
      ("2026-11-02T07:59:59Z", "claude-sonnet-4", 7),
      ("2026-11-02T08:00:00Z", "claude-sonnet-4", 150),
    ],
    "2026-11-04T18:00:00Z",
  );
  let trend: Vec<(&str, &str, bool)> = first["trend"]
    .as_array()
    .expect("the trend is a list")
    .iter()
    .map(|week| {
      (
        week["week"].as_str().expect("a week names its Monday"),
        week["output"].as_str().expect("a week states its output"),
        week["partial"].as_bool().expect("a week says whether it is over"),
      )
    })
    .collect();
  assert_eq!(
    trend,
    [
      ("09-14", "5", false),
      ("09-21", "0", false),
      ("09-28", "0", false),
      ("10-05", "0", false),
      ("10-12", "0", false),
      ("10-19", "40", false),
      ("10-26", "1.11K", false),
      ("11-02", "150", true),
    ]
  );
  assert_eq!(first["change"], json!(50.0));
}

#[test]
#[ignore = "integration"]
fn an_earlier_span_with_no_output_gives_no_change() {
  // Last week's only record falls after the span the capture's wall time cuts.
  let first = first_screen_of(
    &[
      ("2026-10-30T12:00:00Z", "claude-sonnet-4", 100),
      ("2026-11-03T12:00:00Z", "claude-sonnet-4", 150),
    ],
    "2026-11-04T18:00:00Z",
  );
  assert_eq!(first["change"], Value::Null);
  assert_eq!(first["captured"], json!(true), "the empty span, not a missing capture, is the cause");
}

#[test]
#[ignore = "integration"]
fn the_first_screen_keeps_5_models_and_merges_the_rest() {
  let ts = "2026-11-03T12:00:00Z";
  let models = ["m-a", "m-b", "m-c", "m-d", "m-e", "m-f", "m-g"];
  let records: Vec<(&str, &str, i64)> =
    models.iter().zip([70, 60, 50, 40, 30, 20, 10]).map(|(model, out)| (ts, *model, out)).collect();
  let first = first_screen_of(&records, "2026-11-04T18:00:00Z");
  let bars: Vec<(&str, &str)> = first["bars"]
    .as_array()
    .expect("the bars are a list")
    .iter()
    .map(|bar| (bar["model"].as_str().unwrap(), bar["output"].as_str().unwrap()))
    .collect();
  assert_eq!(
    bars,
    [
      ("m-a", "70"),
      ("m-b", "60"),
      ("m-c", "50"),
      ("m-d", "40"),
      ("m-e", "30"),
      ("Other (2 models)", "30")
    ]
  );
}
