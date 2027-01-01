use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, bail};

use super::{capture_charliebot, capture_runs, capture_usage};
use crate::capture_phases::CapturePhases;
use crate::count::Count;
use crate::ledger::{LedgerRow, UsageLedger};
use crate::rebuild::rebuild_run_records;
use crate::run_fields::{backend_verdict, thread_row_model};
use crate::run_split::mark_keep_whole;
use crate::run_stamp::{RunStamp, archived};
use charliebot_core::config::{self, CharlieBotConfig, ConfigSchema};
use charliebot_core::test_support::{RecordedEvents, install_events};
use charliebot_services::log_vanished::LogVanished;
use charliebot_services::usage::{
  NativeCacheRead, RecordKind, UsageOps, UsageRecord, UsageSource, UsageSourceImpl, file_signature,
};
use charliebot_services::usage::{NativeInput, NativeScope};
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::layout;
use charliebot_store::run_records::RAW_LOG_NAME;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};
use std::fs::OpenOptions;
use std::thread::LocalKey;

const HOST: &str = "fixture-host";
const NAME: &str = "claude-model";
static EXTERNAL_READS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
  // The directory whose `.json` stems name the Codex sessions on disk, set by each fixture.
  static CODEX_ROOT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
  // Every file a CLI stand-in read, in order.
  static READS: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
  // The ledger a CLI stand-in reads on each source read, to see what the running capture has committed.
  static PROBE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
  static PROBED: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
  // A file a sweep deletes once: after the stand-in's listing, or just before the stand-in reads
  // that file.
  static SWEPT_AFTER_LISTING: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
  static SWEPT_BEFORE_READ: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// A source whose one log is the plain text file `cli/external.log`, read as a single call.
struct External;

impl UsageSourceImpl for External {
  fn ops(&self) -> UsageOps {
    UsageOps { logs: true, read: true, live_cli_sessions: false, quota_accounts: false }
  }

  fn logs(&self, config: &CharlieBotConfig) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let path = config.charliebot_home.join("cli/external.log");
    Ok(path.exists().then_some((path, "fixture-account".into())).into_iter().collect())
  }

  fn read(
    &self,
    path: &Path,
    _account: &str,
    _previous: Option<&str>,
  ) -> anyhow::Result<(String, Vec<UsageRecord>)> {
    EXTERNAL_READS.fetch_add(1, Ordering::SeqCst);
    let metadata = fs::metadata(path)?;
    let signature = file_signature(&metadata);
    Ok((
      signature,
      vec![UsageRecord {
        record_id: "external-call".into(),
        kind: RecordKind::Native,
        source: "External".into(),
        model: "external-model".into(),
        account: "fixture-account".into(),
        ts: TS_A.into(),
        in_fresh: 4,
        cache_write: 0,
        cache_read: 1,
        in_unsplit: 0,
        output: 3,
        cache_write_1h: None,
        sessions: vec!["external-session".into()],
      }],
    ))
  }

  fn live_cli_sessions(&self, _config: &CharlieBotConfig) -> anyhow::Result<HashSet<String>> {
    bail!("fixture source does not declare live_cli_sessions");
  }
}

/// A stand-in for a CLI reader: `<home>/cli/<dir>/<file>.json` holds the call records that file would yield, and a
/// record with `"fail": true` makes its file fail the capture. The Codex stand-in declares live sessions.
struct CliStub {
  name: &'static str,
  dir: &'static str,
  account: &'static str,
  codex: bool,
}

impl UsageSourceImpl for CliStub {
  fn ops(&self) -> UsageOps {
    UsageOps { logs: true, read: true, live_cli_sessions: self.codex, quota_accounts: false }
  }

  fn logs(&self, config: &CharlieBotConfig) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let directory = config.charliebot_home.join("cli").join(self.dir);
    let entries = match fs::read_dir(&directory) {
      Ok(entries) => entries,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
      Err(error) => return Err(error).with_context(|| format!("listing {}", directory.display())),
    };
    let mut paths =
      entries.map(|entry| entry.map(|entry| entry.path())).collect::<std::io::Result<Vec<_>>>()?;
    paths.sort();
    let listed: Vec<(PathBuf, String)> = paths
      .into_iter()
      .filter(|path| path.extension().is_some_and(|extension| extension == "json"))
      .map(|path| (path, self.account.to_string()))
      .collect();
    if let Some(swept) = SWEPT_AFTER_LISTING.with(|swept| swept.borrow_mut().take()) {
      fs::remove_file(&swept)?;
    }
    Ok(listed)
  }

  fn read(
    &self,
    path: &Path,
    account: &str,
    _previous: Option<&str>,
  ) -> anyhow::Result<(String, Vec<UsageRecord>)> {
    READS.with(|reads| reads.borrow_mut().push(path.to_path_buf()));
    if let Some(ledger_path) = PROBE.with(|probe| probe.borrow().clone()) {
      let reader = Connection::open_with_flags(&ledger_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
      let has_committed_files: bool = reader.query_row(
        "SELECT EXISTS(SELECT 1 FROM captured_files WHERE host = ?)",
        [HOST],
        |row| row.get(0),
      )?;
      PROBED.with(|probed| probed.borrow_mut().push(if has_committed_files { 1 } else { 0 }));
    }
    if SWEPT_BEFORE_READ.with(|swept| swept.borrow().as_deref() == Some(path)) {
      SWEPT_BEFORE_READ.with(|swept| swept.borrow_mut().take());
      fs::remove_file(path)?;
    }
    // As the Claude reader does, a listed file that is gone at its read fails with `LogVanished`.
    let bytes = match fs::read(path) {
      Ok(bytes) => bytes,
      Err(error) if error.kind() == ErrorKind::NotFound => {
        return Err(LogVanished { path: path.to_path_buf() }.into());
      }
      Err(error) => return Err(error.into()),
    };
    let items: Vec<Value> = serde_json::from_slice(&bytes)?;
    if items.iter().any(|item| item["fail"] == true) {
      bail!("{} is a failing fixture", path.display());
    }
    let records = items
      .iter()
      .map(|item| stub_record(item, self.name, account))
      .collect::<anyhow::Result<Vec<_>>>()?;
    let metadata = fs::metadata(path)?;
    Ok((file_signature(&metadata), records))
  }

  fn live_cli_sessions(&self, _config: &CharlieBotConfig) -> anyhow::Result<HashSet<String>> {
    if !self.codex {
      bail!("fixture source does not declare live_cli_sessions");
    }
    let Some(root) = CODEX_ROOT.with(|root| root.borrow().clone()) else {
      bail!("the Codex stand-in has no root for this fixture");
    };
    let entries = match fs::read_dir(&root) {
      Ok(entries) => entries,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(HashSet::new()),
      Err(error) => return Err(error).with_context(|| format!("listing {}", root.display())),
    };
    let mut live = HashSet::new();
    for entry in entries {
      let path = entry?.path();
      if path.extension().is_some_and(|extension| extension == "json")
        && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
      {
        live.insert(stem.to_string());
      }
    }
    Ok(live)
  }
}

fn stub_record(item: &Value, source: &str, account: &str) -> anyhow::Result<UsageRecord> {
  let text = |key: &str| {
    item[key]
      .as_str()
      .map(str::to_string)
      .with_context(|| format!("record field {key} is not a string"))
  };
  let count =
    |key: &str| item[key].as_i64().with_context(|| format!("record field {key} is not an integer"));
  let kind = match item["kind"].as_str() {
    Some("native") => RecordKind::Native,
    Some("fallback") => RecordKind::Fallback,
    _ => bail!("record kind is neither native nor fallback"),
  };
  let sessions = item["sessions"]
    .as_array()
    .context("record field sessions is not an array")?
    .iter()
    .map(|session| session.as_str().map(str::to_string).context("session is not a string"))
    .collect::<anyhow::Result<Vec<_>>>()?;
  Ok(UsageRecord {
    record_id: text("record_id")?,
    kind,
    source: source.to_string(),
    model: text("model")?,
    account: account.to_string(),
    ts: text("ts")?,
    in_fresh: count("in_fresh")?,
    cache_write: count("cache_write")?,
    cache_read: count("cache_read")?,
    in_unsplit: 0,
    cache_write_1h: None,
    output: count("output")?,
    sessions,
  })
}

fn register_sources(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.usage_source(UsageSource {
    name: "CLC",
    id_prefixes: &["charlie-code-", "clc-"],
    ids_by_config: false,
    run_logs_only: true,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: None,
  })?;
  registry.attribute_backend_type("charlie-code", "CLC")?;
  registry.usage_source(UsageSource {
    name: "Devin",
    id_prefixes: &["devin-"],
    ids_by_config: false,
    run_logs_only: true,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CacheReadInputTokens,
    implementation: None,
  })?;
  registry.attribute_backend_type("devin", "Devin")?;
  registry.usage_source(UsageSource {
    name: "Antigravity",
    id_prefixes: &["antigravity-", "agy-"],
    ids_by_config: false,
    run_logs_only: true,
    native_cache_read: NativeCacheRead::CacheReadInputTokens,
    native_input: NativeInput::Exclusive,
    native_scope: NativeScope::Conversation,
    implementation: None,
  })?;
  registry.attribute_backend_type("antigravity", "Antigravity")?;
  registry.usage_source(UsageSource {
    name: "External",
    id_prefixes: &["external-"],
    ids_by_config: false,
    run_logs_only: false,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: Some(Arc::new(External)),
  })?;
  registry.usage_source(UsageSource {
    name: "Codex",
    id_prefixes: &["codex-"],
    ids_by_config: false,
    run_logs_only: false,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: Some(Arc::new(CliStub {
      name: "Codex",
      dir: "codex",
      account: "codex-main",
      codex: true,
    })),
  })?;
  registry.attribute_backend_type("codex", "Codex")?;
  registry.usage_source(UsageSource {
    name: "Claude Code",
    id_prefixes: &["claude-"],
    ids_by_config: false,
    run_logs_only: false,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: Some(Arc::new(CliStub {
      name: "Claude Code",
      dir: "claude",
      account: "claude-main",
      codex: false,
    })),
  })?;
  registry.attribute_backend_type("cc-claude", "Claude Code")?;
  registry.usage_source(UsageSource {
    name: "opencode",
    id_prefixes: &["opencode-", "oc-"],
    ids_by_config: false,
    run_logs_only: false,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: Some(Arc::new(CliStub {
      name: "opencode",
      dir: "opencode",
      account: "opencode-main",
      codex: false,
    })),
  })?;
  registry.attribute_backend_type("opencode", "opencode")?;
  Ok(())
}

fn register_claude_source(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.usage_source(UsageSource {
    name: "Claude Code",
    id_prefixes: &["claude-"],
    ids_by_config: false,
    run_logs_only: false,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: Some(Arc::new(CliStub {
      name: "Claude Code",
      dir: "claude",
      account: "claude-main",
      codex: false,
    })),
  })?;
  registry.attribute_backend_type("cc-claude", "Claude Code")?;
  Ok(())
}

const BASE_OPTIONS: &str = r#"backends:
  options:
    - id: charlie-code-native
      label: Native
      type: charlie-code
      model: vendor/native-model
    - id: codex-main
      label: Codex
      type: codex
      model: vendor/codex-model
    - id: claude-main
      label: Claude
      type: cc-claude
      model: vendor/claude-model
"#;

fn fixture(home: &Path) -> (CharlieBotConfig, RuntimeHooks) {
  fixture_with(home, "")
}

/// The fixture config with `options` appended to its `backends.options` list, each in the file's own shape.
fn fixture_with(home: &Path, options: &str) -> (CharlieBotConfig, RuntimeHooks) {
  fs::create_dir_all(home).unwrap();
  fs::write(home.join("config.yaml"), format!("{BASE_OPTIONS}{options}")).unwrap();
  let schema = ConfigSchema {
    sections: Vec::new(),
    backend_types: vec!["charlie-code", "codex", "cc-claude", "opencode", "devin", "antigravity"],
  };
  let config = config::load_config(home, &schema).unwrap();
  CODEX_ROOT.with(|root| *root.borrow_mut() = Some(home.join("cli/codex")));
  READS.with(|reads| reads.borrow_mut().clear());
  PROBE.with(|probe| *probe.borrow_mut() = None);
  PROBED.with(|probed| probed.borrow_mut().clear());
  let mut registry = RuntimeHooks::new();
  registry.install_package("usage-fixture", register_sources).unwrap();
  (config, registry)
}

fn claude_fixture(home: &Path) -> (CharlieBotConfig, RuntimeHooks) {
  fs::create_dir_all(home).unwrap();
  fs::write(
    home.join("config.yaml"),
    format!("backends:\n  options:\n{}", option("claude-main", "cc-claude", "vendor/claude-model")),
  )
  .unwrap();
  let schema = ConfigSchema { sections: Vec::new(), backend_types: vec!["cc-claude"] };
  let config = config::load_config(home, &schema).unwrap();
  CODEX_ROOT.with(|root| *root.borrow_mut() = Some(home.join("cli/codex")));
  READS.with(|reads| reads.borrow_mut().clear());
  PROBE.with(|probe| *probe.borrow_mut() = None);
  PROBED.with(|probed| probed.borrow_mut().clear());
  let mut registry = RuntimeHooks::new();
  registry.install_package("usage-claude-fixture", register_claude_source).unwrap();
  (config, registry)
}

/// One `backends.options` entry in the config file's shape.
fn option(id: &str, backend_type: &str, model: &str) -> String {
  format!("    - id: {id}\n      label: {id}\n      type: {backend_type}\n      model: {model}\n")
}

/// An option that carries its account's billing, the field a pool's member reads.
fn billed_option(id: &str, backend_type: &str, model: &str, billing: &str) -> String {
  format!("{}      billing: {billing}\n", option(id, backend_type, model))
}

fn write_thread(
  home: &Path,
  session: &str,
  thread: &str,
  metadata: Option<(&str, Option<&str>)>,
  events: &[u8],
) -> PathBuf {
  let metadata = metadata.map(|(backend, model)| {
    let model = model.map_or(String::new(), |model| format!(", \"model\": \"{model}\""));
    format!("{{\"backend\": \"{backend}\"{model}}}")
  });
  write_thread_json(home, session, thread, metadata.as_deref(), events)
}

fn write_thread_json(
  home: &Path,
  session: &str,
  thread: &str,
  metadata: Option<&str>,
  events: &[u8],
) -> PathBuf {
  let directory = home.join("sessions").join(session).join("threads").join(thread);
  fs::create_dir_all(directory.join("data")).unwrap();
  if let Some(metadata) = metadata {
    fs::write(directory.join("metadata.json"), metadata).unwrap();
  }
  let path = directory.join("data/events.jsonl");
  fs::write(&path, events).unwrap();
  path
}

fn write_master(home: &Path, session: &str, started: &str, events: &[u8]) -> PathBuf {
  let path = home
    .join("sessions")
    .join(session)
    .join("data/master_runs")
    .join(started)
    .join("agent.raw.ndjson");
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(&path, events).unwrap();
  path
}

fn write_run(
  home: &Path,
  session: &str,
  id: &str,
  backend: &str,
  model: Option<&str>,
  native_session_id: Option<&str>,
  events: &[u8],
) -> PathBuf {
  let model = model.map_or(String::new(), |model| format!(", \"model\": \"{model}\""));
  let native =
    native_session_id.map_or(String::new(), |id| format!(", \"native_session_id\": \"{id}\""));
  let metadata = format!(
    "{{\"backend\": \"{backend}\", \"started_at\": \"{TS_A}\", \"ended_at\": \"{TS_A}\"{model}{native}}}"
  );
  write_run_json(home, session, id, &metadata, events)
}

fn write_run_json(home: &Path, session: &str, id: &str, metadata: &str, events: &[u8]) -> PathBuf {
  let directory = home.join("sessions").join(session).join("data/runs").join(id);
  fs::create_dir_all(&directory).unwrap();
  fs::write(directory.join("metadata.json"), metadata).unwrap();
  let path = directory.join("agent.raw.ndjson");
  fs::write(&path, events).unwrap();
  path
}

fn result_line(
  timestamp: &str,
  input: i64,
  cache_write: i64,
  cache_read: i64,
  output: i64,
) -> String {
  format!(
    "{{\"type\": \"result\", \"timestamp\": \"{timestamp}\", \"usage\": {{\"input_tokens\": {input}, \"cache_creation_input_tokens\": {cache_write}, \"cache_read_input_tokens\": {cache_read}, \"output_tokens\": {output}}}}}\n"
  )
}

fn session_line(id: &str) -> String {
  format!("{{\"session_id\": \"{id}\"}}\n")
}

/// Newline-terminated event lines, the shape the raw logs carry.
fn events(lines: &[&str]) -> Vec<u8> {
  let mut text = lines.join("\n");
  text.push('\n');
  text.into_bytes()
}

/// One stand-in CLI file: `<home>/cli/<dir>/<name>.json`, holding the records that file would yield.
fn cli_file(home: &Path, dir: &str, name: &str, records: &[Value]) -> PathBuf {
  let directory = home.join("cli").join(dir);
  fs::create_dir_all(&directory).unwrap();
  let path = directory.join(format!("{name}.json"));
  fs::write(&path, serde_json::to_vec(records).unwrap()).unwrap();
  path
}

/// A native call record, with `tokens` as (in_fresh, cache_write, cache_read, output).
fn call(record_id: &str, model: &str, ts: &str, tokens: [i64; 4], sessions: &[&str]) -> Value {
  json!({
    "record_id": record_id,
    "kind": "native",
    "model": model,
    "ts": ts,
    "in_fresh": tokens[0],
    "cache_write": tokens[1],
    "cache_read": tokens[2],
    "output": tokens[3],
    "sessions": sessions,
  })
}

/// The Claude and Codex corpus: an original response, its replay in a second file, an empty session file, a
/// subagent response, and one Codex rollout.
fn claude_codex_corpus(home: &Path) {
  let usage = [100, 20, 40, 30];
  let original = call("m1-id", NAME, "2024-01-01T00:00:00Z", usage, &["sess1"]);
  cli_file(home, "claude", "sess1", std::slice::from_ref(&original));
  cli_file(home, "claude", "replay", &[original]);
  cli_file(home, "claude", "sess2", &[]);
  cli_file(
    home,
    "claude",
    "subagent",
    &[call("sub-id", NAME, "2024-01-02T00:00:00Z", [50, 10, 0, 5], &["sess2"])],
  );
  cli_file(
    home,
    "codex",
    "rolloutroot1",
    &[call("codex-some", "codex-some", "2024-01-03T00:00:00Z", [40, 0, 20, 7], &["rolloutroot1"])],
  );
}

fn capture_round(
  ledger: &mut UsageLedger,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
) -> Vec<(String, usize)> {
  capture_usage(ledger, HOST, &config.sessions_dir(), config, registry).unwrap()
}

fn count_of(counts: &[(String, usize)], source: &str) -> usize {
  counts
    .iter()
    .find(|(name, _)| name == source)
    .map(|(_, count)| *count)
    .unwrap_or_else(|| panic!("no {source} count"))
}

fn page_rows(ledger: &mut UsageLedger) -> Vec<LedgerRow> {
  ledger.model_rows().unwrap()
}

fn row<'a>(rows: &'a [LedgerRow], source: &str, model: &str) -> &'a LedgerRow {
  rows
    .iter()
    .find(|row| row.source == source && row.model == model)
    .unwrap_or_else(|| panic!("no {source} row for {model}"))
}

fn fallback_sessions(ledger: &UsageLedger, record_id: &str) -> Vec<String> {
  let mut statement = ledger
    .connection()
    .prepare("SELECT session FROM fallback_sessions WHERE record_id = ? ORDER BY session")
    .unwrap();
  let sessions = statement.query_map([record_id], |row| row.get::<_, String>(0)).unwrap();
  sessions.collect::<rusqlite::Result<Vec<_>>>().unwrap()
}

fn reads() -> Vec<PathBuf> {
  READS.with(|reads| reads.borrow().clone())
}

#[test]
fn capture_runs_sources_in_order_skips_unchanged_files_and_keeps_recorded_rows() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  let external = home.join("cli/external.log");
  fs::create_dir_all(external.parent().unwrap()).unwrap();
  fs::write(&external, "source log\n").unwrap();
  EXTERNAL_READS.store(0, Ordering::SeqCst);
  let mut ledger = UsageLedger::in_memory().unwrap();
  let first = capture_usage(&mut ledger, HOST, &config.sessions_dir(), &config, &registry).unwrap();
  assert_eq!(
    first,
    [
      ("External".into(), 1),
      ("Codex".into(), 0),
      ("Claude Code".into(), 0),
      ("opencode".into(), 0),
      ("charlie-bot".into(), 0)
    ]
  );
  assert_eq!(EXTERNAL_READS.load(Ordering::SeqCst), 1);
  let second =
    capture_usage(&mut ledger, HOST, &config.sessions_dir(), &config, &registry).unwrap();
  assert_eq!(
    second,
    [
      ("External".into(), 0),
      ("Codex".into(), 0),
      ("Claude Code".into(), 0),
      ("opencode".into(), 0),
      ("charlie-bot".into(), 0)
    ]
  );
  assert_eq!(EXTERNAL_READS.load(Ordering::SeqCst), 1);
  assert!(ledger.last_capture_at(HOST).unwrap().is_some());
}

#[test]
fn capture_charliebot_threads_masters_and_runs_together() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  let thread = result_line(TS_A, 20, 4, 6, 7);
  write_thread(
    &home,
    "thread-session",
    "native",
    Some(("charlie-code-native", Some("vendor/recorded-model"))),
    thread.as_bytes(),
  );

  let master_events = concat!(
    "{\"type\": \"context\", \"model\": \"vendor/native-model\"}\n",
    "{\"type\": \"result\", \"usage\": {\"n_calls\": 8, \"input_tokens\": 20, \"cached_tokens\": 4, \"output_tokens\": 7}}\n",
  );
  write_master(&home, "master-session", "2026-09-01T00:00:00Z", master_events.as_bytes());

  let native_run = "{\"type\": \"result\", \"usage\": {\"n_calls\": 6, \"input_tokens\": 18, \"cached_tokens\": 4, \"output_tokens\": 7}}\n";
  write_run(
    &home,
    "run-session",
    "run-native",
    "charlie-code-native",
    None,
    None,
    native_run.as_bytes(),
  );

  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  let counts = capture_round(&mut ledger, &config, &registry);
  assert_eq!(count_of(&counts, "charlie-bot"), 3);
  let week = crate::calendar::Week::last_before("2026-11-03T20:00:00Z".parse().unwrap()).unwrap();
  let fresh = ledger.read_page(week, HOST).unwrap();
  assert_eq!(fresh.rows.iter().map(|r| r.calls).sum::<i64>(), 15);
  ledger.connection().execute("UPDATE usage SET calls=NULL", []).unwrap();
  super::backfill_calls(&ledger, &config, &registry).unwrap();
  assert_eq!(ledger.read_page(week, HOST).unwrap().rows, fresh.rows);
  let mut statement =
    ledger.connection().prepare("SELECT record_id FROM usage ORDER BY record_id").unwrap();
  let record_ids = statement
    .query_map([], |row| row.get::<_, String>(0))
    .unwrap()
    .collect::<rusqlite::Result<Vec<_>>>()
    .unwrap();
  assert_eq!(
    record_ids,
    vec![
      "master:master-session/2026-09-01T00:00:00Z".to_string(),
      "run:run-native".to_string(),
      "thread:thread-session/native/0".to_string(),
    ]
  );
}

#[test]
fn charliebot_capture_replaces_a_bare_stat_signature_with_the_p2_signature() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  let path = write_thread(
    &home,
    "session-native",
    "thread",
    Some(("charlie-code-native", None)),
    result_line(TS_A, 10, 0, 0, 2).as_bytes(),
  );
  let metadata = fs::metadata(&path).unwrap();
  let bare_signature = file_signature(&metadata);
  let captured = BTreeMap::from([(path.to_string_lossy().into_owned(), bare_signature)]);
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(
    capture_charliebot(&mut ledger, HOST, &config.sessions_dir(), &config, &registry, &captured)
      .unwrap(),
    1
  );
  let stored = ledger.captured_sigs(HOST).unwrap();
  assert!(stored[path.to_str().unwrap()].starts_with("p2:"));
  assert_eq!(
    capture_charliebot(&mut ledger, HOST, &config.sessions_dir(), &config, &registry, &stored)
      .unwrap(),
    0
  );
}

#[test]
fn capture_without_a_registered_source_raises() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  let empty = RuntimeHooks::new();
  let error =
    capture_usage(&mut ledger, HOST, &config.sessions_dir(), &config, &empty).unwrap_err();
  assert_eq!(
    error.to_string(),
    "no usage source is registered: the entry point must call registrations.register_all()"
  );
  assert!(ledger.last_capture_at(HOST).unwrap().is_none());
  drop(registry);
}

// The capture cases, in the recorded order. The Claude, Codex and opencode cases run on the
// CliStub stand-ins, so their values are the records the stand-ins yield. The readers that parse those logs live
// in the backend crates.

#[test]
fn capture_usage_rows_are_absolutely_correct() {
  charliebot_core::instance_zone::install("America/Los_Angeles");
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  claude_codex_corpus(&home);
  let mut ledger = UsageLedger::in_memory().unwrap();
  let counts = capture_round(&mut ledger, &config, &registry);
  // Every parsed file's records, replays included: the replay and the subagent response land too.
  assert_eq!((count_of(&counts, "Claude Code"), count_of(&counts, "Codex")), (3, 1));
  let rows = page_rows(&mut ledger);
  let claude = row(&rows, "Claude Code", NAME);
  assert_eq!(claude.calls, 2); // one original + one subagent. The replay is deduped
  assert_eq!(
    (claude.in_fresh.int(), claude.cache_write.int(), claude.cache_read.int(), claude.output.int()),
    (150, 30, 40, 35)
  );
  assert_eq!(
    claude.total.int(),
    claude.in_fresh.int()
      + claude.cache_write.int()
      + claude.cache_read.int()
      + claude.output.int()
  );
  // Stamps print their calendar day: a UTC midnight on New Year's Day is still December 31 in Los Angeles.
  assert_eq!((claude.first.as_str(), claude.last.as_str()), ("2023-12-31", "2024-01-01"));
  assert_eq!(
    claude.accounts.iter().map(|account| account.total.int()).sum::<i64>(),
    claude.total.int()
  );
  let codex = row(&rows, "Codex", "codex-some");
  assert_eq!((codex.in_fresh.int(), codex.cache_read.int(), codex.output.int()), (40, 20, 7));
  assert_eq!((codex.first.as_str(), codex.last.as_str()), ("2024-01-02", "2024-01-02"));
  assert_eq!(codex.total.int(), 40 + 20 + 7);
}

#[test]
fn appends_are_visible() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  cli_file(
    &home,
    "claude",
    "sess1",
    &[call("m1", NAME, "2024-01-01T00:00:00Z", [10, 0, 0, 5], &["sess1"])],
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  capture_round(&mut ledger, &config, &registry);
  let before = row(&page_rows(&mut ledger), "Claude Code", NAME).clone();

  // A later session file records the same model: its total rises by exactly those tokens.
  cli_file(
    &home,
    "claude",
    "sess2",
    &[call("m2", NAME, "2024-01-02T00:00:00Z", [1000, 0, 0, 2], &["sess2"])],
  );
  capture_round(&mut ledger, &config, &registry);
  let after = row(&page_rows(&mut ledger), "Claude Code", NAME).clone();
  assert_eq!(after.total.int(), before.total.int() + 1002);
  assert_eq!(after.calls, before.calls + 1);
}

#[test]
fn replays_are_not_double_counted() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = claude_fixture(&home);
  cli_file(
    &home,
    "claude",
    "sess1",
    &[call("m1", NAME, "2024-01-01T00:00:00Z", [100, 0, 0, 10], &["sess1"])],
  );
  let mut ledger = UsageLedger::in_memory().unwrap();
  capture_round(&mut ledger, &config, &registry);
  let before = row(&page_rows(&mut ledger), "Claude Code", NAME).clone();

  // Copy the session file verbatim to a new session id (resume/fork behaviour).
  fs::copy(home.join("cli/claude/sess1.json"), home.join("cli/claude/sess2.json")).unwrap();
  capture_round(&mut ledger, &config, &registry);
  let after = row(&page_rows(&mut ledger), "Claude Code", NAME).clone();
  assert_eq!(after.total.int(), before.total.int());
  assert_eq!(after.calls, before.calls);
}

#[test]
fn a_rewritten_file_reads_whole() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  cli_file(
    &home,
    "claude",
    "sess1",
    &[call("m1", NAME, "2024-01-01T00:00:00Z", [10, 0, 0, 5], &["sess1"])],
  );
  let mut ledger = UsageLedger::in_memory().unwrap();
  capture_round(&mut ledger, &config, &registry);

  // Whole-file rewrite: early content replaced, last record preserved.
  cli_file(
    &home,
    "claude",
    "sess1",
    &[
      call("m9", NAME, "2024-01-03T00:00:00Z", [7, 0, 0, 7], &["sess1"]),
      call("m1", NAME, "2024-01-01T00:00:00Z", [10, 0, 0, 5], &["sess1"]),
    ],
  );
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "Claude Code"), 2);
  let row_now = row(&page_rows(&mut ledger), "Claude Code", NAME).clone();
  assert_eq!((row_now.calls, row_now.total.int()), (2, 29));

  cli_file(
    &home,
    "claude",
    "sess1",
    &[call("m2", NAME, "2024-01-02T00:00:00Z", [3, 0, 0, 3], &["sess1"])],
  );
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "Claude Code"), 1);
  let row_now = row(&page_rows(&mut ledger), "Claude Code", NAME).clone();
  assert_eq!((row_now.calls, row_now.total.int()), (3, 35)); // m2 joins the records the ledger keeps
}

#[test]
fn backend_page_source_attributes_by_type_prefix_and_master_account() {
  // The attribution reads a registered id's config type first (the type wins over the id's prefix), an off-config
  // id's type prefix next. The master-run account then attributes as CLC through its clc- prefix. The gemini type has
  // no usage source in this fixture. The agents crate registers the Antigravity and kimi types.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let options = [
    option("charlie-code-glm", "charlie-code", "openai/zai-org/GLM-5.3-Flash"),
    option("codex-gpt", "codex", "openai/gpt-5"),
    option("claude-opus", "cc-claude", "anthropic/claude-opus-5-5"),
    option("claude-mislabeled", "codex", "openai/gpt-5"),
    option("oc-qwen", "opencode", "qwen/qwen3"),
  ]
  .concat();
  let (config, registry) = fixture_with(&home, &options);
  let source_of = |backend: &str| {
    backend_verdict(backend, &config, &registry).unwrap().map(|(_, source)| source.name)
  };
  assert_eq!(source_of("charlie-code-glm"), Some("CLC"));
  assert_eq!(source_of("codex-gpt"), Some("Codex"));
  assert_eq!(source_of("claude-opus"), Some("Claude Code"));
  assert_eq!(source_of("claude-mislabeled"), Some("Codex"));
  assert_eq!(source_of("oc-qwen"), Some("opencode"));
  assert_eq!(source_of("charlie-code-retired"), Some("CLC"));
  assert_eq!(source_of("codex-retired"), Some("Codex"));
  assert_eq!(source_of("claude-retired"), Some("Claude Code"));
  assert_eq!(source_of("opencode-retired"), Some("opencode"));
  assert_eq!(source_of("oc-kimi-k3"), Some("opencode"));
  assert_eq!(source_of("clc-kimi-k3"), Some("CLC"));
  assert_eq!(source_of("clc-master"), Some("CLC"));
  assert_eq!(source_of("mystery-retired"), None);
}

#[test]
fn a_retired_id_names_its_row_by_the_prefix_its_source_registers() {
  let dir = tempfile::tempdir().unwrap();
  let (config, registry) = fixture(&dir.path().join("home"));
  let metadata = Map::new();
  let model_of = |backend: &str| thread_row_model(&metadata, &config, &registry, backend).unwrap();
  assert_eq!(model_of("oc-kimi-k3"), "kimi-k3");
  assert_eq!(model_of("clc-kimi-k3"), "kimi-k3");
  assert_eq!(model_of("opencode-retired"), "retired");
  assert_eq!(model_of("charlie-code-retired"), "retired");
}

#[test]
fn antigravity_options_attribute_to_the_antigravity_source_configured_or_not() {
  // A configured `antigravity` option's id and a removed one's id both name the Antigravity source: the type of the
  // configured one first, the `agy-` prefix of the other.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(
    &home,
    "    - id: agy-claude-opus-second\n      label: Second\n      type: antigravity\n      model: claude-opus-4-5\n",
  );
  let source_of = |backend: &str| {
    backend_verdict(backend, &config, &registry).unwrap().map(|(_, source)| source.name)
  };
  assert_eq!(source_of("agy-claude-opus-second"), Some("Antigravity"));
  assert_eq!(source_of("agy-claude-opus-first"), Some("Antigravity"));
  assert_eq!(source_of("antigravity-retired"), Some("Antigravity"));

  let mut config = config;
  for removed in [false, true] {
    if removed {
      config.backends.options.clear();
    }
    let events = events(&[
      r#"{"type":"session_attached","session_id":"conv-1"}"#,
      r#"{"type":"result","usage":{"input_tokens":100,"cache_read_input_tokens":40,"output_tokens":5}}"#,
    ]);
    write_run(
      &home,
      "s1",
      "run-00",
      "agy-claude-opus-second",
      Some("claude-opus-4-5"),
      Some("conv-1"),
      &events,
    );
    let mut ledger = UsageLedger::in_memory().unwrap();
    capture_round(&mut ledger, &config, &registry);
    let rows = page_rows(&mut ledger);
    let recorded = row(&rows, "charlie-bot", "claude-opus-4-5");
    assert_eq!(recorded.calls, 1);
    let id = &recorded.accounts[0].name;
    assert_eq!(backend_verdict(id, &config, &registry).unwrap().unwrap().1.name, "Antigravity");
    assert_eq!(
      recorded.accounts.iter().map(|account| account.name.as_str()).collect::<Vec<_>>(),
      ["agy-claude-opus-second"]
    );
  }
}

#[test]
fn charliebot_thread_row_takes_the_recorded_model_first() {
  // A thread's row names the model its metadata recorded even when config maps its id to a later version. A thread
  // without a recorded model takes the config model, and a retired id without one takes the id minus its prefix.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(
    &home,
    &option("charlie-code-glm-flash", "charlie-code", "openai/zai-org/GLM-5.4-Flash"),
  );
  write_thread(
    &home,
    "s1",
    "t1",
    Some(("charlie-code-glm-flash", Some("openai/zai-org/GLM-5.3-Flash"))),
    result_line("2026-09-11T20:00:00+00:00", 100, 0, 0, 5).as_bytes(),
  );
  write_thread(
    &home,
    "s1",
    "t2",
    Some(("charlie-code-glm-flash", None)),
    result_line("2026-09-12T20:00:00+00:00", 200, 0, 0, 5).as_bytes(),
  );
  write_thread(
    &home,
    "s1",
    "t3",
    Some(("charlie-code-kimi-k3", None)),
    result_line("2026-09-13T20:00:00+00:00", 300, 0, 0, 5).as_bytes(),
  );
  let mut ledger = UsageLedger::in_memory().unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 3);
  let rows = page_rows(&mut ledger);
  let recorded = row(&rows, "charlie-bot", "GLM-5.3-Flash");
  assert_eq!((recorded.calls, recorded.total.int()), (1, 105));
  assert_eq!(
    recorded.accounts.iter().map(|account| account.name.as_str()).collect::<Vec<_>>(),
    ["charlie-code-glm-flash"]
  );
  assert_eq!(row(&rows, "charlie-bot", "GLM-5.4-Flash").total.int(), 205);
  let retired = row(&rows, "charlie-bot", "kimi-k3");
  assert_eq!(retired.total.int(), 305);
  assert_eq!(
    retired.accounts.iter().map(|account| account.name.as_str()).collect::<Vec<_>>(),
    ["charlie-code-kimi-k3"]
  );
}

#[test]
fn opencode_deleted_source_row_keeps_ledger_record() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("opencode.db");
  let source = Connection::open(&path).unwrap();
  source.pragma_update(None, "journal_mode", "OFF").unwrap();
  source.pragma_update(None, "synchronous", "OFF").unwrap();
  source
    .execute_batch(
      "CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, time_updated INTEGER, data TEXT)",
    )
    .unwrap();
  source
    .execute(
      "INSERT INTO session_message VALUES (?, ?, ?, ?, ?)",
      rusqlite::params![
        "m1",
        "sess-a",
        "assistant",
        100,
        json!({
          "time": {"created": 1792000000000_i64},
          "model": {"id": "model-a", "providerID": "provider-a"},
          "tokens": {"input": 100, "output": 10},
        })
        .to_string(),
      ],
    )
    .unwrap();
  let (signature, records) =
    charliebot_backends::drivers::opencode::usage_logs::read(&path, "fixture", None).unwrap();
  assert_eq!(records.len(), 1);
  let mut ledger = UsageLedger::in_memory().unwrap();
  ledger.record_file(HOST, path.to_str().unwrap(), &signature, &records).unwrap();
  let before = page_rows(&mut ledger);
  assert!(!before.is_empty());

  source.execute("DELETE FROM session_message", []).unwrap();
  let (signature, records) =
    charliebot_backends::drivers::opencode::usage_logs::read(&path, "fixture", Some(&signature))
      .unwrap();
  assert!(records.is_empty());
  ledger.record_file(HOST, path.to_str().unwrap(), &signature, &records).unwrap();
  assert_eq!(page_rows(&mut ledger), before);
}

#[test]
fn captured_rows_survive_deleting_the_source_files() {
  // The ledger contains no delete, so its rows outlive the logs they were parsed from.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  claude_codex_corpus(&home);
  let mut ledger = UsageLedger::in_memory().unwrap();
  capture_round(&mut ledger, &config, &registry);
  let before = page_rows(&mut ledger);
  fs::remove_dir_all(home.join("cli")).unwrap();
  capture_round(&mut ledger, &config, &registry);
  assert_eq!(page_rows(&mut ledger), before);
}

#[test]
fn second_capture_without_changes_writes_nothing() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  claude_codex_corpus(&home);
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  let first = capture_round(&mut ledger, &config, &registry);
  assert_eq!((count_of(&first, "Claude Code"), count_of(&first, "Codex")), (3, 1));
  assert!(capture_round(&mut ledger, &config, &registry).iter().all(|(_, count)| *count == 0));
}

#[test]
fn appended_line_is_captured_and_second_dir_replay_counts_once() {
  charliebot_core::instance_zone::install("America/Los_Angeles");
  // An appended record reaches the ledger on the next capture (the file rewrites whole: its captured records
  // re-upsert beside the new one). A message id replayed into a second file is captured yet still counted once.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = claude_fixture(&home);
  let original = call("m1", NAME, "2024-01-01T00:00:00Z", [10, 0, 0, 5], &["sess1"]);
  cli_file(&home, "claude", "sess1", std::slice::from_ref(&original));
  let mut ledger = UsageLedger::in_memory().unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "Claude Code"), 1);

  cli_file(&home, "claude", "replay", std::slice::from_ref(&original));
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "Claude Code"), 1);

  let appended = call("m2", NAME, "2024-01-02T00:00:00Z", [100, 0, 0, 2], &["sess1"]);
  cli_file(&home, "claude", "sess1", &[original, appended]);
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "Claude Code"), 2);
  let after = row(&page_rows(&mut ledger), "Claude Code", NAME).clone();
  assert_eq!((after.calls, after.output.int()), (2, 7));
  assert_eq!((after.first.as_str(), after.last.as_str()), ("2023-12-31", "2024-01-01"));
}

#[test]
fn codex_p2_signature_rereads_the_unchanged_rollout_once() {
  // A rollout stored under the previous release's p2: signature never matches the bare stat pair, so the unchanged
  // file reads again once and then skips on the bare pair.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  let path = cli_file(
    &home,
    "codex",
    "sigthread1",
    &[call("codex-m1", "codex-m1", "2026-09-10T00:00:00Z", [40, 0, 20, 7], &["sigthread1"])],
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  let metadata = fs::metadata(&path).unwrap();
  ledger
    .record_file(HOST, path.to_str().unwrap(), &format!("p2:{}", file_signature(&metadata)), &[])
    .unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "Codex"), 1);
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "Codex"), 0);
}

#[test]
fn charliebot_capture_rows() {
  // CLC threads plus a CLC master capture give the ledger one row per model. The recorded model names the first
  // thread's row. The config model and the master's context model merge into the second. An unchanged corpus's
  // second capture writes nothing.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(
    &home,
    &option("charlie-code-glm-flash", "charlie-code", "openai/zai-org/GLM-5.4-Flash"),
  );
  write_thread(
    &home,
    "s1",
    "t1",
    Some(("charlie-code-glm-flash", Some("openai/zai-org/GLM-5.3-Flash"))),
    result_line("2026-09-11T20:00:00+00:00", 100, 0, 0, 5).as_bytes(),
  );
  write_thread(
    &home,
    "s1",
    "t2",
    Some(("charlie-code-glm-flash", None)),
    result_line("2026-09-12T20:00:00+00:00", 200, 0, 0, 6).as_bytes(),
  );
  write_master(
    &home,
    "s1",
    "20260913T000000Z",
    &events(&[
      r#"{"type": "context", "model": "openai/zai-org/GLM-5.4-Flash"}"#,
      r#"{"type": "result", "usage": {"input_tokens": 300, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 7}}"#,
    ]),
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 3);
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 0);
  let rows = page_rows(&mut ledger);
  let charlie: Vec<&LedgerRow> = rows.iter().filter(|row| row.source == "charlie-bot").collect();
  assert_eq!(charlie.len(), 2);
  // A CLC thread's usage logs no cache fields: the whole input lands in in_unsplit.
  let recorded = row(&rows, "charlie-bot", "GLM-5.3-Flash");
  assert_eq!(
    (
      recorded.calls,
      recorded.in_fresh.int(),
      recorded.cache_write.int(),
      recorded.cache_read.int(),
      recorded.in_unsplit.int(),
      recorded.output.int()
    ),
    (1, 0, 0, 0, 100, 5)
  );
  // t2's input is unsplit like t1's. The master's carries no cached reads.
  let merged = row(&rows, "charlie-bot", "GLM-5.4-Flash");
  assert_eq!(
    (merged.calls, merged.in_fresh.int(), merged.in_unsplit.int(), merged.output.int()),
    (2, 300, 200, 6 + 7)
  );
}

#[test]
fn charliebot_codex_thread_counts_its_cached_reads_once() {
  // A codex-type thread result's input_tokens already includes its cached reads. So in_fresh keeps only the uncached
  // part, and the reads land in cache_read, counted once rather than once per column.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("codex-gpt", "codex", "openai/gpt-5"));
  let mut thread = result_line("2026-09-11T20:00:00+00:00", 906453, 0, 846080, 4104);
  thread.push_str(&session_line("sid-1"));
  write_thread(&home, "s1", "t1", Some(("codex-gpt", None)), thread.as_bytes());
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 1);
  let rows = page_rows(&mut ledger);
  let row = row(&rows, "charlie-bot", "gpt-5");
  assert_eq!(
    (row.calls, row.in_fresh.int(), row.cache_write.int(), row.cache_read.int(), row.output.int()),
    (1, 60373, 0, 846080, 4104)
  );
  assert_eq!(row.total.int(), 906453 + 4104); // the envelope's input counted once, cached part included
}

#[test]
fn charliebot_clc_thread_lands_whole_in_unsplit() {
  // A CLC thread result's usage logs no cache fields, so the hit/miss split is unknowable. The whole input counts in
  // in_unsplit instead of reading as a fresh miss in in_fresh.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(
    &home,
    &option("charlie-code-glm-flash", "charlie-code", "openai/zai-org/GLM-5.4-Flash"),
  );
  write_thread(
    &home,
    "s1",
    "t1",
    Some(("charlie-code-glm-flash", Some("openai/zai-org/GLM-5.3-Flash"))),
    events(&[r#"{"type": "result", "timestamp": "2026-09-11T20:00:00+00:00", "usage": {"input_tokens": 4677324, "output_tokens": 39171}}"#]).as_slice(),
  );
  let mut ledger = UsageLedger::in_memory().unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 1);
  let rows = page_rows(&mut ledger);
  let row = row(&rows, "charlie-bot", "GLM-5.3-Flash");
  assert_eq!(
    (
      row.calls,
      row.in_fresh.int(),
      row.cache_write.int(),
      row.cache_read.int(),
      row.in_unsplit.int(),
      row.output.int()
    ),
    (1, 0, 0, 0, 4677324, 39171)
  );
  assert_eq!(row.total.int(), 4677324 + 39171);
}

#[test]
fn charliebot_cc_claude_thread_keeps_the_claude_split() {
  // A cc-claude thread result's usage is in the Claude envelope keys, which carry the split themselves: the counts
  // stay the envelope's own, whatever the codex and CLC envelopes needed.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) =
    fixture_with(&home, &option("claude-opus-5", "cc-claude", "anthropic/claude-opus-5-5"));
  let mut thread = result_line("2026-09-11T20:00:00+00:00", 100, 20, 40, 5);
  thread.push_str(&session_line("cl-sess"));
  write_thread(
    &home,
    "s1",
    "t1",
    Some(("claude-opus-5", Some("claude-opus-5-5"))),
    thread.as_bytes(),
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 1);
  let rows = page_rows(&mut ledger);
  let row = row(&rows, "charlie-bot", "claude-opus-5-5");
  assert_eq!(
    (
      row.calls,
      row.in_fresh.int(),
      row.cache_write.int(),
      row.cache_read.int(),
      row.in_unsplit.int(),
      row.output.int()
    ),
    (1, 100, 20, 40, 0, 5)
  );
}

#[test]
fn charliebot_master_counts_its_cached_reads_once() {
  // A master capture's trailing result carries the run's usage with the cached reads inside the one input field.
  // They land in cache_read, not in in_fresh beside them.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(
    &home,
    &option("charlie-code-glm53-flash", "charlie-code", "openai/zai-org/GLM-5.4-Flash"),
  );
  write_master(
    &home,
    "s1",
    "20260913T000000Z",
    &events(&[
      r#"{"type": "context", "model": "openai/zai-org/GLM-5.4-Flash"}"#,
      r#"{"type": "result", "usage": {"input_tokens": 1293011, "cached_tokens": 1283200, "output_tokens": 8712}}"#,
    ]),
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 1);
  let rows = page_rows(&mut ledger);
  let row = row(&rows, "charlie-bot", "GLM-5.4-Flash");
  assert_eq!(
    (
      row.calls,
      row.in_fresh.int(),
      row.cache_write.int(),
      row.cache_read.int(),
      row.in_unsplit.int(),
      row.output.int()
    ),
    (1, 9811, 0, 1283200, 0, 8712)
  );
  assert_eq!(row.total.int(), 1293011 + 8712);
}

#[test]
fn charliebot_gemini_4_master_writes_its_uncached_prompt_as_cache_write_from_the_cutover() {
  // From 2027-01-12 a Gemini 4 master turn whose prompt is at least 4096 tokens writes its uncached input to the
  // cache. The turn before the cutover and the shorter prompt after it keep their input fresh.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) =
    fixture_with(&home, &option("charlie-code-gemini-neon", "charlie-code", "gemini-4-neon"));
  let context = r#"{"type": "context", "model": "gemini-4-neon"}"#;
  let turn = |input: u32| {
    format!(r#"{{"type": "result", "usage": {{"input_tokens": {input}, "output_tokens": 10}}}}"#)
  };
  let (long, short) = (turn(5000), turn(1000));
  write_master(&home, "s1", "20261215T000000Z", &events(&[context, long.as_str()]));
  write_master(&home, "s1", "20270112T000000Z", &events(&[context, long.as_str()]));
  write_master(&home, "s1", "20270112T000100Z", &events(&[context, short.as_str()]));
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 3);
  let rows = page_rows(&mut ledger);
  let row = row(&rows, "charlie-bot", "gemini-4-neon");
  assert_eq!(
    (row.calls, row.in_fresh.int(), row.cache_write.int(), row.cache_read.int(), row.output.int()),
    (3, 5000 + 1000, 5000, 0, 30)
  );
}

#[test]
fn charliebot_codex_thread_is_skipped_while_a_rollout_of_it_exists() {
  // The Codex rule: a codex-type thread any of whose session ids names a rollout still on disk contributes nothing.
  // The rollout's own native rows are the usage, and a partly pruned multi-session thread must not count twice. A
  // thread none of whose ids has a rollout counts as a fallback row. Deleting the rollout afterwards changes no row.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("codex-gpt", "codex", "openai/gpt-5"));
  let sid = "rolloutsid1";
  let rollout = cli_file(
    &home,
    "codex",
    sid,
    &[call(sid, "codex-gpt5", "2026-09-10T00:00:00Z", [40, 0, 20, 7], &[sid])],
  );
  for (thread, ids) in
    [("t1", vec![sid]), ("t2", vec![sid, "pruned-sid"]), ("t3", vec!["orphan-sid"])]
  {
    let mut events_text = result_line("2026-09-11T20:00:00+00:00", 100, 0, 0, 5);
    for id in ids {
      events_text.push_str(&session_line(id));
    }
    write_thread(&home, "s1", thread, Some(("codex-gpt", None)), events_text.as_bytes());
  }
  let mut ledger = UsageLedger::in_memory().unwrap();
  let native = stub_record(
    &call(sid, "codex-gpt5", "2026-09-10T00:00:00Z", [40, 0, 20, 7], &[sid]),
    "Codex",
    "codex-main",
  )
  .unwrap();
  ledger.record_file(HOST, rollout.to_str().unwrap(), "synthetic", &[native]).unwrap();
  let captured = ledger.captured_sigs(HOST).unwrap();
  assert_eq!(
    capture_charliebot(&mut ledger, HOST, &config.sessions_dir(), &config, &registry, &captured)
      .unwrap(),
    1
  );
  let rows = page_rows(&mut ledger);
  assert_eq!(row(&rows, "Codex", "codex-gpt5").calls, 1);
  let fallback = row(&rows, "charlie-bot", "gpt-5");
  assert_eq!((fallback.calls, fallback.fallback_calls), (1, 1));
  assert_eq!(ledger.captured_sigs(HOST).unwrap().len(), 4); // the skipped threads are recorded too: never read again

  fs::remove_dir_all(home.join("cli/codex")).unwrap();
  let captured = ledger.captured_sigs(HOST).unwrap();
  assert_eq!(
    capture_charliebot(&mut ledger, HOST, &config.sessions_dir(), &config, &registry, &captured)
      .unwrap(),
    0
  );
  assert_eq!(page_rows(&mut ledger), rows); // the native rows survive the deletion
}

#[test]
fn charliebot_fallback_rows_count_until_the_cli_log_is_captured() {
  // A codex-type thread with no rollout anywhere and a claude-type thread with no Claude transcript are counted as
  // fallback rows. Capturing the Claude transcript whose session id the thread names retires that row, while the
  // codex thread's row stays.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(
    &home,
    &[
      option("codex-gpt", "codex", "openai/gpt-5"),
      option("claude-sonnet", "cc-claude", "anthropic/claude-sonnet-4"),
    ]
    .concat(),
  );
  let mut codex_thread = result_line("2026-09-11T20:00:00+00:00", 100, 0, 0, 5);
  codex_thread.push_str(&session_line("orphan-sid"));
  write_thread(&home, "s1", "t1", Some(("codex-gpt", None)), codex_thread.as_bytes());
  let mut claude_thread = result_line("2026-09-12T20:00:00+00:00", 200, 0, 0, 6);
  claude_thread.push_str(&session_line("cl-sess"));
  write_thread(&home, "s1", "t2", Some(("claude-sonnet", None)), claude_thread.as_bytes());
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 2);
  let rows = page_rows(&mut ledger);
  let codex_fallback = row(&rows, "charlie-bot", "gpt-5");
  assert_eq!(
    (
      codex_fallback.calls,
      codex_fallback.fallback_calls,
      codex_fallback.in_fresh.int(),
      codex_fallback.output.int()
    ),
    (1, 1, 100, 5)
  );
  let claude_fallback = row(&rows, "charlie-bot", "claude-sonnet-4");
  assert_eq!((claude_fallback.calls, claude_fallback.fallback_calls), (1, 1));

  cli_file(
    &home,
    "claude",
    "cl-sess",
    &[call("m1", NAME, "2026-09-12T20:00:00Z", [200, 0, 0, 6], &["cl-sess"])],
  );
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "Claude Code"), 1);
  let rows = page_rows(&mut ledger);
  assert!(!rows.iter().any(|row| row.source == "charlie-bot" && row.model == "claude-sonnet-4")); // the transcript is captured
  assert_eq!(row(&rows, "charlie-bot", "gpt-5").fallback_calls, 1); // the codex thread stays counted
}

#[test]
fn charliebot_capture_skips_unkeyable_threads() {
  // A codex-type thread with no session ids contributes no records: nothing keys the any-match exclusion. A thread
  // whose backend id neither the registry nor a type prefix can classify also contributes none. Both files are still
  // recorded as captured so they are never re-parsed.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("codex-gpt", "codex", "openai/gpt-5"));
  write_thread(
    &home,
    "s1",
    "t1",
    Some(("codex-gpt", None)),
    result_line("2026-09-11T20:00:00+00:00", 100, 0, 0, 5).as_bytes(),
  );
  let mut mystery = result_line("2026-09-12T20:00:00+00:00", 200, 0, 0, 6);
  mystery.push_str(&session_line("sid-x"));
  write_thread(&home, "s1", "t2", Some(("mystery-backend", None)), mystery.as_bytes());
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 0);
  assert!(page_rows(&mut ledger).is_empty());
  assert_eq!(ledger.captured_sigs(HOST).unwrap().len(), 2);
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 0);
}

#[test]
fn charliebot_capture_reparses_a_file_the_bare_signature_recorded() {
  // A thread file the older parser recorded under the bare stat pair re-parses once and rewrites its rows onto the
  // same record ids. A file whose p2 signature the ledger holds is skipped.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(
    &home,
    &option("charlie-code-glm-flash", "charlie-code", "openai/zai-org/GLM-5.4-Flash"),
  );
  let path = write_thread(
    &home,
    "s1",
    "t1",
    Some(("charlie-code-glm-flash", Some("openai/zai-org/GLM-5.3-Flash"))),
    result_line("2026-09-11T20:00:00+00:00", 100, 0, 0, 5).as_bytes(),
  );
  let metadata = fs::metadata(&path).unwrap();
  let mut ledger = UsageLedger::in_memory().unwrap();
  // What the older parser wrote: the whole input in in_fresh, under the bare stat pair.
  let stale = UsageRecord {
    record_id: "thread:s1/t1/0".into(),
    kind: RecordKind::Native,
    source: "charlie-bot".into(),
    model: "GLM-5.3-Flash".into(),
    account: "charlie-code-glm-flash".into(),
    ts: "2026-09-11T20:00:00+00:00".into(),
    in_fresh: 100,
    cache_write: 0,
    cache_read: 0,
    in_unsplit: 0,
    output: 5,
    cache_write_1h: None,
    sessions: Vec::new(),
  };
  let bare = file_signature(&metadata);
  assert_eq!(ledger.record_file(HOST, path.to_str().unwrap(), &bare, &[stale]).unwrap(), 1);
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 1); // the bare pair is no current signature
  let rows = page_rows(&mut ledger);
  let row = row(&rows, "charlie-bot", "GLM-5.3-Flash");
  // same id, corrected values
  assert_eq!(
    (row.calls, row.in_fresh.int(), row.in_unsplit.int(), row.output.int()),
    (1, 0, 100, 5)
  );
  assert!(ledger.captured_sigs(HOST).unwrap()[path.to_str().unwrap()].starts_with("p2:"));
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 0); // the p2 signature serves
}

#[test]
fn capture_runs_clc_run_is_native_with_the_cached_split() {
  // A CLC run records natively on the model its metadata names, its cached reads split out of the result's one input
  // field. An unchanged run file is never re-parsed: a re-parse would count its record again.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(
    &home,
    &option("charlie-code-glm53-flash", "charlie-code", "openai/zai-org/GLM-5.4-Flash"),
  );
  write_run(
    &home,
    "s1",
    "r1",
    "charlie-code-glm53-flash",
    Some("openai/zai-org/GLM-5.3-Flash"),
    None,
    b"{\"type\": \"result\", \"usage\": {\"input_tokens\": 100, \"cached_tokens\": 40, \"output_tokens\": 5}}\n",
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 1);
  let rows = page_rows(&mut ledger);
  let row = row(&rows, "charlie-bot", "GLM-5.3-Flash");
  assert_eq!(
    (row.calls, row.in_fresh.int(), row.cache_read.int(), row.output.int()),
    (1, 60, 40, 5)
  );
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 0); // the unchanged run file is skipped
}

/// A Devin result whose input count includes its cache hits, which make up most of that input.
const DEVIN_RUN: &[u8] = b"{\"type\": \"result\", \"usage\": {\"input_tokens\": 3971522, \"cache_read_input_tokens\": 3901760, \"cache_creation_input_tokens\": 0, \"output_tokens\": 42556}}\n";

#[test]
fn capture_runs_devin_run_splits_the_cache_reads_its_result_names() {
  // A Devin result's input count includes its cache hits, which the result reports as cache_read_input_tokens.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("devin-swe2", "devin", "vendor/swe-2"));
  write_run(&home, "s1", "r1", "devin-swe2", Some("vendor/swe-2"), None, DEVIN_RUN);
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 1);
  let rows = page_rows(&mut ledger);
  let row = row(&rows, "charlie-bot", "swe-2");
  assert_eq!(
    (row.calls, row.in_fresh.int(), row.cache_read.int(), row.output.int()),
    (1, 69_762, 3_901_760, 42_556)
  );
}

#[test]
fn rebuild_run_records_recomputes_a_row_from_its_raw_run_and_refuses_a_missing_origin() {
  // A row captured before the split was read holds the whole input uncached. The rebuild reads the raw run again.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("devin-swe2", "devin", "vendor/swe-2"));
  let origin = write_run(&home, "s1", "r1", "devin-swe2", Some("vendor/swe-2"), None, DEVIN_RUN);
  let ledger_path = dir.path().join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(ledger_path.clone()).unwrap();
  capture_round(&mut ledger, &config, &registry);
  // The account is an identity column the rebuild leaves as the capture wrote it.
  let stale = Connection::open(&ledger_path).unwrap();
  stale
    .execute(
      "UPDATE usage SET in_fresh = 3971522, cache_read = 0, account = 'captured-account' WHERE record_id = 'run:r1'",
      [],
    )
    .unwrap();
  drop(stale);

  assert_eq!(rebuild_run_records(&mut ledger, HOST, &config, &registry, &[]).unwrap().rewritten, 1);
  let rows = page_rows(&mut ledger);
  let swe = row(&rows, "charlie-bot", "swe-2");
  assert_eq!(
    (swe.in_fresh.int(), swe.cache_read.int(), swe.output.int()),
    (69_762, 3_901_760, 42_556)
  );
  let account: String = Connection::open(&ledger_path)
    .unwrap()
    .query_row("SELECT account FROM usage WHERE record_id = 'run:r1'", [], |row| row.get(0))
    .unwrap();
  assert_eq!(account, "captured-account");
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 0);

  fs::remove_file(&origin).unwrap();
  let stale = Connection::open(&ledger_path).unwrap();
  stale
    .execute("UPDATE usage SET in_fresh = 3971522, cache_read = 0 WHERE record_id = 'run:r1'", [])
    .unwrap();
  drop(stale);
  let error = rebuild_run_records(&mut ledger, HOST, &config, &registry, &[]).unwrap_err();
  assert!(format!("{error:#}").contains("is missing"), "{error:#}");
  let rows = page_rows(&mut ledger);
  assert_eq!(
    row(&rows, "charlie-bot", "swe-2").in_fresh.int(),
    3_971_522,
    "a failed rebuild writes nothing"
  );
}

/// A Claude Code run whose one message holds 30 input tokens while its result says 31.
const CLAUDE_MISMATCH: &str = r#"{"type": "assistant", "message": {"id": "m1", "model": "vendor/claude-model", "usage": {"input_tokens": 30, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 4}}}
{"type": "result", "usage": {"input_tokens": 31, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 4}}
"#;

/// A rebuild that meets a Claude Code run which does not add up writes no row, not even the native row it would
/// rewrite first. The mismatched run is kept whole at capture, so the ledger holds it, then its mark is removed.
#[test]
fn a_rebuild_that_meets_a_run_that_does_not_add_up_writes_no_row() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("devin-swe2", "devin", "vendor/swe-2"));
  write_run(&home, "s1", "r1", "devin-swe2", Some("vendor/swe-2"), None, DEVIN_RUN);
  write_run(
    &home,
    "s1",
    "r2",
    "claude-main",
    Some("vendor/claude-model"),
    Some("native-1"),
    CLAUDE_MISMATCH.as_bytes(),
  );
  let ledger_path = dir.path().join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(ledger_path.clone()).unwrap();
  mark_keep_whole(&ledger, &["r2".to_string()]).unwrap();
  capture_round(&mut ledger, &config, &registry);
  let stale = Connection::open(&ledger_path).unwrap();
  stale
    .execute("UPDATE usage SET in_fresh = 3971522, cache_read = 0 WHERE record_id = 'run:r1'", [])
    .unwrap();
  stale.execute("DELETE FROM ledger_meta WHERE key = 'keep_whole:r2'", []).unwrap();
  drop(stale);

  let error = rebuild_run_records(&mut ledger, HOST, &config, &registry, &[]).unwrap_err();
  assert!(format!("{error:#}").contains("run r2 does not split"), "{error:#}");
  let conn = Connection::open(&ledger_path).unwrap();
  let in_fresh: i64 = conn
    .query_row("SELECT in_fresh FROM usage WHERE record_id = 'run:r1'", [], |row| row.get(0))
    .unwrap();
  assert_eq!(in_fresh, 3_971_522, "the native row is not rewritten when the rebuild fails");
  assert_eq!(record_ids(&ledger_path), ["run:r1", "run:r2"]);
}

// Result snapshots from the same Antigravity conversation, in run order: fresh input, cache read, output.
const CONVERSATION_SNAPSHOTS: [[i64; 3]; 21] = [
  [54025, 301170, 10227],
  [144499, 756455, 25974],
  [170623, 1046199, 29100],
  [540756, 4112053, 72799],
  [1040288, 10480296, 157283],
  [1064028, 10800884, 159516],
  [1102917, 12335936, 165165],
  [1136679, 13635883, 172368],
  [1194635, 14647916, 182113],
  [1216396, 14703416, 182654],
  [1243151, 14911464, 184805],
  [1329863, 15143577, 187470],
  [1435621, 15341113, 188814],
  [1571055, 15837816, 193641],
  [1776812, 17863256, 220248],
  [1814418, 19343289, 232904],
  [1836623, 19806085, 233557],
  [1865431, 20073645, 237965],
  [1904902, 20375822, 243840],
  [2008637, 21215038, 256872],
  [2039802, 21761674, 259855],
];

fn write_conversation_run(home: &Path, index: usize, snapshot: [i64; 3]) -> PathBuf {
  let id = format!("run-{index:02}");
  let metadata = format!(
    r#"{{"backend":"agy-model","model":"gemini","native_session_id":"conversation","started_at":"2026-11-{day:02}T00:00:00Z","ended_at":"2026-11-{day:02}T01:00:00Z"}}"#,
    day = index + 1,
  );
  let events = format!(
    "{{\"type\":\"session_attached\",\"session_id\":\"conversation\"}}\n{{\"type\":\"result\",\"usage\":{{\"input_tokens\":{},\"cache_read_input_tokens\":{},\"output_tokens\":{}}}}}\n",
    snapshot[0], snapshot[1], snapshot[2],
  );
  write_run_json(home, "s1", &id, &metadata, events.as_bytes())
}

#[test]
fn cumulative_conversation_runs_sum_to_the_last_real_snapshot_and_rebuild_identically() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("devin-test", "devin", "other"));
  let indexed_snapshots = CONVERSATION_SNAPSHOTS.iter().enumerate();
  for (index, snapshot) in indexed_snapshots {
    write_conversation_run(&home, index, *snapshot);
  }
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  capture_round(&mut ledger, &config, &registry);
  let reader = Connection::open(dir.path().join("ledger.sqlite3")).unwrap();
  let mut previous = [0, 0, 0];
  let indexed_checks = CONVERSATION_SNAPSHOTS.iter().enumerate();
  for (index, snapshot) in indexed_checks {
    let actual: (i64, i64, i64) = reader
      .query_row(
        "SELECT in_fresh, cache_read, output FROM usage WHERE record_id = ?",
        [format!("run:run-{index:02}")],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
      )
      .unwrap();
    assert_eq!(
      actual,
      (snapshot[0] - previous[0], snapshot[1] - previous[1], snapshot[2] - previous[2])
    );
    previous = *snapshot;
  }
  let rows = page_rows(&mut ledger);
  let totals = row(&rows, "charlie-bot", "gemini");
  assert_eq!(
    (totals.calls, totals.in_fresh.int(), totals.cache_read.int(), totals.output.int()),
    (21, 2039802, 21761674, 259855)
  );
  assert_eq!(
    rebuild_run_records(&mut ledger, HOST, &config, &registry, &[]).unwrap().rewritten,
    21
  );
  let rows = page_rows(&mut ledger);
  let totals = row(&rows, "charlie-bot", "gemini");
  assert_eq!(
    (totals.in_fresh.int(), totals.cache_read.int(), totals.output.int()),
    (2039802, 21761674, 259855)
  );
}

#[test]
fn cumulative_conversation_skips_an_errored_run_without_a_snapshot() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("devin-test", "devin", "other"));
  write_conversation_run(&home, 0, [10, 20, 30]);
  write_run_json(
    &home,
    "s1",
    "run-01",
    r#"{"backend":"agy-model","model":"gemini","native_session_id":"conversation","started_at":"2026-11-02T00:00:00Z","ended_at":"2026-11-02T01:00:00Z"}"#,
    b"{\"type\":\"session_attached\",\"session_id\":\"conversation\"}\n{\"type\":\"error\",\"message\":\"print timeout\"}\n",
  );
  write_conversation_run(&home, 2, [15, 25, 35]);
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();

  capture_round(&mut ledger, &config, &registry);

  let reader = Connection::open(dir.path().join("ledger.sqlite3")).unwrap();
  let actual: (i64, i64, i64) = reader
    .query_row(
      "SELECT in_fresh, cache_read, output FROM usage WHERE record_id = 'run:run-02'",
      [],
      |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap();
  assert_eq!(
    actual,
    (5, 5, 5),
    "the next snapshot subtracts the last snapshot the conversation emitted"
  );
  assert_eq!(
    reader
      .query_row("SELECT COUNT(*) FROM usage WHERE record_id = 'run:run-01'", [], |row| row
        .get::<_, i64>(0))
      .unwrap(),
    0,
    "the errored run holds no usage row"
  );
}

#[test]
fn cumulative_conversation_rejects_decrease_and_missing_predecessor() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("devin-test", "devin", "other"));
  let first = write_conversation_run(&home, 0, [10, 20, 30]);
  write_conversation_run(&home, 1, [9, 21, 31]);
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  let error = capture_runs(
    &mut ledger,
    HOST,
    &config.sessions_dir(),
    &config,
    &registry,
    &BTreeMap::new(),
    &mut CapturePhases::start(),
  )
  .unwrap_err();
  assert!(format!("{error:#}").contains("run-01"), "{error:#}");
  fs::remove_file(first).unwrap();
  let error = capture_runs(
    &mut ledger,
    HOST,
    &config.sessions_dir(),
    &config,
    &registry,
    &BTreeMap::new(),
    &mut CapturePhases::start(),
  )
  .unwrap_err();
  assert!(format!("{error:#}").contains("run-00"), "{error:#}");
}

#[test]
fn capture_runs_attributes_a_pool_sessions_runs_to_the_members_they_ran_on() {
  // A pool-id child keeps the pool id as its session backend, and each run records the member it ran on. The ledger
  // attributes each run to that member, never to the pool id.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  fs::create_dir_all(&home).unwrap();
  fs::write(
    home.join("config.yaml"),
    format!(
      "backends:\n  options:\n{}{}  pools:\n    - {{id: auto, label: Auto, members: [member-a, member-b]}}\n",
      billed_option("member-a", "charlie-code", "openai/zai-org/GLM-5.3-Flash", "subscription"),
      billed_option("member-b", "charlie-code", "openai/zai-org/GLM-5.3-Flash", "subscription"),
    ),
  )
  .unwrap();
  let schema = ConfigSchema { sections: Vec::new(), backend_types: vec!["charlie-code"] };
  let config = config::load_config(&home, &schema).unwrap();
  let mut registry = RuntimeHooks::new();
  registry.install_package("usage-fixture", register_sources).unwrap();
  let result =
    b"{\"type\": \"result\", \"usage\": {\"input_tokens\": 100, \"cached_tokens\": 40, \"output_tokens\": 5}}\n";
  write_run(&home, "s1", "r1", "member-a", Some("openai/zai-org/GLM-5.3-Flash"), None, result);
  write_run(&home, "s1", "r2", "member-b", Some("openai/zai-org/GLM-5.3-Flash"), None, result);

  let mut ledger = UsageLedger::in_memory().unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 2);
  let rows = page_rows(&mut ledger);
  let recorded = row(&rows, "charlie-bot", "GLM-5.3-Flash");
  assert_eq!(recorded.calls, 2);
  assert_eq!(
    recorded.accounts.iter().map(|account| account.name.as_str()).collect::<Vec<_>>(),
    ["member-a", "member-b"],
    "each run belongs to the member it ran on"
  );
}

#[test]
fn capture_runs_cc_claude_fallback_retires_when_the_transcript_is_captured() {
  // A cc-claude run is a fallback row keyed on the session ids its metadata and its raw stream's init line carry.
  // It is counted until the Claude transcript whose session one of those ids names is captured. Either id source
  // retires the run.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) =
    fixture_with(&home, &option("claude-opus-5", "cc-claude", "anthropic/claude-opus-5-5"));
  write_run(
    &home,
    "s1",
    "r1",
    "claude-opus-5",
    Some("claude-opus-5-5"),
    Some("cl-sess-1"),
    events(&[
      r#"{"session_id": "cl-sess-1", "type": "result", "usage": {"input_tokens": 4, "cache_creation_input_tokens": 10, "cache_read_input_tokens": 100, "output_tokens": 7}}"#,
    ])
    .as_slice(),
  );
  write_run(
    &home,
    "s1",
    "r2",
    "claude-opus-5",
    None,
    None,
    events(&[
      r#"{"type": "system", "subtype": "init", "session_id": "cl-sess-2", "model": "claude-opus-5-5"}"#,
      r#"{"session_id": "cl-sess-2", "type": "result", "usage": {"input_tokens": 4, "cache_creation_input_tokens": 10, "cache_read_input_tokens": 100, "output_tokens": 7}}"#,
    ])
    .as_slice(),
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 2); // no transcript yet: both count
  let rows = page_rows(&mut ledger);
  let first = row(&rows, "charlie-bot", "claude-opus-5-5");
  assert_eq!(
    (
      first.calls,
      first.fallback_calls,
      first.in_fresh.int(),
      first.cache_write.int(),
      first.cache_read.int(),
      first.output.int()
    ),
    (2, 2, 8, 20, 200, 14)
  );

  cli_file(
    &home,
    "claude",
    "cl-sess-1",
    &[call("m1", NAME, "2026-09-27T17:50:39Z", [4, 0, 0, 404], &["cl-sess-1"])],
  );
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "Claude Code"), 1);
  let rows = page_rows(&mut ledger);
  let stored = row(&rows, "charlie-bot", "claude-opus-5-5");
  assert_eq!((stored.calls, stored.fallback_calls), (1, 1)); // r1 retired, the stream-id run r2 stays

  cli_file(
    &home,
    "claude",
    "cl-sess-2",
    &[call("m2", NAME, "2026-09-28T12:46:23Z", [4, 0, 0, 404], &["cl-sess-2"])],
  );
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "Claude Code"), 1);
  assert!(
    !page_rows(&mut ledger)
      .iter()
      .any(|row| row.source == "charlie-bot" && row.model == "claude-opus-5-5")
  ); // r2 retired too
}

#[test]
fn capture_runs_codex_sums_turns_and_retires_on_the_captured_rollout() {
  // A codex run sums its turn.completed lines into one fallback row keyed on the codex session id its metadata
  // carries. Capturing the rollout whose session id matches retires it, and a run with no turn.completed line
  // contributes no record at all.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("codex-gpt", "codex", "openai/gpt-5"));
  write_run(
    &home,
    "s1",
    "r1",
    "codex-gpt",
    Some("openai/gpt-5"),
    Some("codex-sid-1"),
    events(&[
      r#"{"type": "thread.started", "thread_id": "th-1"}"#,
      r#"{"type": "turn.completed", "usage": {"input_tokens": 100, "cached_input_tokens": 20, "output_tokens": 5}}"#,
      r#"{"type": "turn.completed", "usage": {"input_tokens": 50, "cached_input_tokens": 10, "output_tokens": 3}}"#,
    ])
    .as_slice(),
  );
  write_run(
    &home,
    "s1",
    "r2",
    "codex-gpt",
    Some("openai/gpt-5"),
    None,
    events(&[r#"{"type": "thread.started", "thread_id": "th-2"}"#]).as_slice(),
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 1); // r2 has no turn.completed line
  let rows = page_rows(&mut ledger);
  let row = row(&rows, "charlie-bot", "gpt-5");
  assert_eq!(
    (row.calls, row.fallback_calls, row.in_fresh.int(), row.cache_read.int(), row.output.int()),
    (1, 1, 120, 30, 8)
  );

  cli_file(
    &home,
    "codex",
    "codex-sid-1",
    &[call("codex-sid-1", "gpt-5", "2026-09-27T18:00:00Z", [120, 0, 30, 8], &["codex-sid-1"])],
  );
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "Codex"), 1);
  assert!(
    !page_rows(&mut ledger).iter().any(|row| row.source == "charlie-bot" && row.model == "gpt-5")
  ); // excluded: its session has a native record
}

#[test]
fn capture_runs_writes_no_record_for_a_resultless_run_and_recaptures_nothing() {
  // A run killed before its result line contributes no record yet still records as captured (so it is never
  // re-parsed), and an unchanged corpus's second capture writes nothing.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(
    &home,
    &option("charlie-code-glm53-flash", "charlie-code", "openai/zai-org/GLM-5.4-Flash"),
  );
  let lost = write_run_json(
    &home,
    "s1",
    "r-lost",
    r#"{"backend": "charlie-code-glm53-flash", "model": "openai/zai-org/GLM-5.3-Flash", "started_at": "2026-09-29T01:18:11.966557Z", "ended_at": "2026-09-29T02:18:11.966557Z"}"#,
    events(&[r#"{"type": "system", "subtype": "init", "session_id": "cl-sess-9"}"#]).as_slice(),
  );
  let done = write_run_json(
    &home,
    "s1",
    "r-done",
    r#"{"backend": "charlie-code-glm53-flash", "model": "openai/zai-org/GLM-5.3-Flash", "started_at": "2026-09-29T01:20:00.000000Z", "ended_at": "2026-09-29T02:20:00.000000Z"}"#,
    events(&[r#"{"type": "result", "usage": {"input_tokens": 30, "cached_tokens": 10, "output_tokens": 2}}"#])
      .as_slice(),
  );
  let mut ledger = UsageLedger::in_memory().unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 1); // only the result-bearing run records
  let rows = page_rows(&mut ledger);
  let row = row(&rows, "charlie-bot", "GLM-5.3-Flash");
  assert_eq!((row.calls, row.in_fresh.int(), row.output.int()), (1, 20, 2));
  let captured = ledger.captured_sigs(HOST).unwrap().into_keys().collect::<BTreeSet<_>>();
  let expected =
    [lost, done].iter().map(|path| path.to_string_lossy().into_owned()).collect::<BTreeSet<_>>();
  assert_eq!(captured, expected); // the resultless file is marked captured too: never re-parsed
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 0);
}

/// A run whose record has no end time is still writing its log, so the capture skips it without an error and
/// marks nothing captured. Once the record carries `ended_at` and the log's last result line lands, the next
/// capture records the run.
#[test]
fn a_run_that_has_not_ended_is_skipped_until_its_record_ends() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = claude_fixture(&home);
  // Turn 1 is complete and turn 2's message is written but its result is not, so the messages do not add up
  // to the results: a read of this log would fail the split.
  let partial: String = CLAUDE_TURNS.lines().take(3).map(|line| format!("{line}\n")).collect();
  let raw = write_run_json(
    &home,
    "s1",
    "r1",
    r#"{"backend": "claude-main", "model": "vendor/claude-model", "started_at": "2026-01-10T08:00:00+00:00", "ended_at": null, "native_session_id": "native-1"}"#,
    partial.as_bytes(),
  );
  let ledger_path = dir.path().join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(ledger_path.clone()).unwrap();

  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 0);
  assert!(record_ids(&ledger_path).is_empty());
  assert!(
    !ledger.captured_sigs(HOST).unwrap().contains_key(raw.to_string_lossy().as_ref()),
    "a run that has not ended is not marked captured"
  );

  // The run ends and its last result line lands: the next capture records it.
  fs::write(
    raw.with_file_name("metadata.json"),
    r#"{"backend": "claude-main", "model": "vendor/claude-model", "started_at": "2026-01-10T08:00:00+00:00", "ended_at": "2026-01-10T09:00:00+00:00", "native_session_id": "native-1"}"#,
  )
  .unwrap();
  fs::write(&raw, CLAUDE_TURNS.as_bytes()).unwrap();
  capture_round(&mut ledger, &config, &registry);
  assert_eq!(record_ids(&ledger_path), ["call:r1/m1", "call:r1/m2"]);
}

#[test]
fn capture_runs_second_capture_skips_by_stat_and_recaptures_an_append() {
  // An unchanged run file's second capture decides on its stat pair alone: a re-parse would count its record again,
  // so a zero count means the file was skipped. An appended result line moves the stat, so the capture re-parses and
  // upserts the run's record on the new usage.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(
    &home,
    &option("charlie-code-glm53-flash", "charlie-code", "openai/zai-org/GLM-5.4-Flash"),
  );
  let log = write_run(
    &home,
    "s1",
    "r1",
    "charlie-code-glm53-flash",
    Some("openai/zai-org/GLM-5.3-Flash"),
    None,
    b"{\"type\": \"result\", \"usage\": {\"input_tokens\": 100, \"cached_tokens\": 40, \"output_tokens\": 5}}\n",
  );
  let mut ledger = UsageLedger::in_memory().unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 1);
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 0); // the stat pair alone decides the skip

  let mut appended = OpenOptions::new().append(true).open(&log).unwrap();
  appended
    .write_all(
      b"{\"type\": \"result\", \"usage\": {\"input_tokens\": 200, \"cached_tokens\": 10, \"output_tokens\": 9}}\n",
    )
    .unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 1); // the append moved the stat: re-parsed
  let rows = page_rows(&mut ledger);
  let row = row(&rows, "charlie-bot", "GLM-5.3-Flash");
  assert_eq!(
    (row.calls, row.in_fresh.int(), row.cache_read.int(), row.output.int()),
    (1, 190, 10, 9)
  );
}

#[test]
fn capture_usage_covers_every_source_and_zeroes_on_the_second_round() {
  // One call over Claude, Codex, opencode and a charlie-bot sessions dir writes each source's records and reports the
  // per-source counts. A second call over the unchanged corpus writes all zeros. CLC has no log of its own, so only
  // the charlie-bot label reports its records.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(
    &home,
    &option("charlie-code-glm-flash", "charlie-code", "openai/zai-org/GLM-5.3-Flash"),
  );
  cli_file(
    &home,
    "claude",
    "sess1",
    &[call("m1-id", NAME, "2024-01-01T00:00:00Z", [100, 0, 0, 30], &["sess1"])],
  );
  cli_file(
    &home,
    "codex",
    "codex-sid-1",
    &[call("codex-solo", "gpt-5", "2024-01-03T00:00:00Z", [40, 0, 20, 8], &["codex-sid-1"])],
  );
  cli_file(
    &home,
    "opencode",
    "m1",
    &[call("oc-m1", NAME, "2024-01-01T00:00:00Z", [50, 0, 0, 5], &["sess-a"])],
  );
  write_thread(
    &home,
    "s1",
    "t1",
    Some(("charlie-code-glm-flash", Some("openai/zai-org/GLM-5.3-Flash"))),
    result_line("2026-09-11T20:00:00+00:00", 200, 0, 0, 6).as_bytes(),
  );
  let mut ledger = UsageLedger::in_memory().unwrap();
  let first = capture_round(&mut ledger, &config, &registry);
  assert_eq!(
    (
      count_of(&first, "Claude Code"),
      count_of(&first, "Codex"),
      count_of(&first, "opencode"),
      count_of(&first, "charlie-bot")
    ),
    (1, 1, 1, 1)
  );
  assert!(capture_round(&mut ledger, &config, &registry).iter().all(|(_, count)| *count == 0));
}

#[test]
fn a_file_at_its_stored_signature_is_never_read() {
  // A file whose stat pair equals the stored signature skips its source's read() altogether, so an unchanged corpus
  // costs one stat per file. A file that moved reads again.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  cli_file(
    &home,
    "claude",
    "sess1",
    &[call("m1-id", NAME, "2024-01-01T00:00:00Z", [100, 20, 40, 30], &["sess1"])],
  );
  cli_file(
    &home,
    "codex",
    "rolloutroot1",
    &[call("codex-some", "codex-some", "2024-01-03T00:00:00Z", [40, 0, 20, 7], &["rolloutroot1"])],
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  capture_round(&mut ledger, &config, &registry);
  READS.with(|reads| reads.borrow_mut().clear());
  assert!(capture_round(&mut ledger, &config, &registry).iter().all(|(_, count)| *count == 0)); // every file skipped before its read
  assert!(reads().is_empty());

  cli_file(
    &home,
    "claude",
    "sess1",
    &[
      call("m1-id", NAME, "2024-01-01T00:00:00Z", [100, 20, 40, 30], &["sess1"]),
      call("m2", NAME, "2024-01-04T00:00:00Z", [1, 0, 0, 1], &["sess1"]),
    ],
  );
  let counts = capture_round(&mut ledger, &config, &registry);
  assert_eq!(count_of(&counts, "Claude Code"), 2); // the moved file reads again. Only it does
  assert_eq!(count_of(&counts, "Codex"), 0);
  assert_eq!(reads(), vec![home.join("cli/claude/sess1.json")]);
}

#[test]
fn a_finished_capture_stamps_last_capture_at_and_a_failed_one_does_not() {
  // last_capture_at is the page's "as of": a capture that returns stamps its host, and a capture that raises leaves
  // the stamp alone.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert!(ledger.last_capture_at(HOST).unwrap().is_none());
  capture_round(&mut ledger, &config, &registry);
  let stamped = ledger.last_capture_at(HOST).unwrap();
  assert!(stamped.is_some());
  assert!(ledger.last_capture_at("host-b").unwrap().is_none());

  // A file that fails the read: sorted after the clean files, so the failure comes after the stamp would have.
  cli_file(&home, "claude", "zz-broken", &[json!({"fail": true})]);
  let error =
    capture_usage(&mut ledger, HOST, &config.sessions_dir(), &config, &registry).unwrap_err();
  assert!(error.to_string().contains("zz-broken"), "{error}");
  assert_eq!(ledger.last_capture_at(HOST).unwrap(), stamped);
}

#[test]
fn capture_runs_opencode_run_is_a_fallback_through_the_claude_envelope_keys() {
  // Every backend whose source is neither run-logs-only nor under the Codex rule reads its run's trailing result
  // through the Claude envelope keys. An opencode-type run is a fallback row that retires once the opencode session
  // its metadata names is captured.
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("oc-qwen", "opencode", "qwen/qwen3"));
  write_run(
    &home,
    "s1",
    "r1",
    "oc-qwen",
    Some("qwen/qwen3"),
    Some("oc-sess-1"),
    events(&[
      r#"{"session_id": "oc-sess-1", "type": "result", "usage": {"input_tokens": 4, "cache_creation_input_tokens": 10, "cache_read_input_tokens": 100, "output_tokens": 7}}"#,
    ])
    .as_slice(),
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 1);
  let rows = page_rows(&mut ledger);
  let row = row(&rows, "charlie-bot", "qwen3");
  assert_eq!(
    (
      row.calls,
      row.fallback_calls,
      row.in_fresh.int(),
      row.cache_write.int(),
      row.cache_read.int(),
      row.output.int()
    ),
    (1, 1, 4, 10, 100, 7)
  );

  cli_file(
    &home,
    "opencode",
    "m1",
    &[call("oc-m1", NAME, "2026-09-27T17:50:39Z", [4, 0, 0, 7], &["oc-sess-1"])],
  );
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "opencode"), 1);
  assert!(
    !page_rows(&mut ledger).iter().any(|row| row.source == "charlie-bot" && row.model == "qwen3")
  ); // the opencode session is captured: retired
}

#[test]
fn a_capture_commits_once_and_a_failed_one_keeps_its_finished_files() {
  // No file of a capture is visible to another connection until the capture ends, and the stamp lands in the same
  // commit. A capture that raises still commits the files it finished (without the stamp).
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  cli_file(
    &home,
    "claude",
    "sess1",
    &[call("m1-id", NAME, "2024-01-01T00:00:00Z", [100, 20, 40, 30], &["sess1"])],
  );
  cli_file(
    &home,
    "codex",
    "rolloutroot1",
    &[call("codex-some", "codex-some", "2024-01-03T00:00:00Z", [40, 0, 20, 7], &["rolloutroot1"])],
  );
  let path = dir.path().join("ledger.sqlite3");
  PROBE.with(|probe| *probe.borrow_mut() = Some(path.clone()));
  let mut ledger = UsageLedger::open(&path).unwrap();
  capture_round(&mut ledger, &config, &registry);
  PROBE.with(|probe| *probe.borrow_mut() = None);
  let seen = PROBED.with(|probed| probed.borrow().clone());
  assert!(seen.len() >= 2 && seen.iter().all(|count| *count == 0), "{seen:?}"); // nothing committed while files were read
  let mut reader = UsageLedger::open(&path).unwrap();
  assert_eq!(reader.captured_sigs(HOST).unwrap().len(), 2); // One Claude file and one Codex rollout
  assert!(reader.last_capture_at(HOST).unwrap().is_some());

  let stamped = reader.last_capture_at(HOST).unwrap();
  cli_file(
    &home,
    "claude",
    "sess1",
    &[
      call("m1-id", NAME, "2024-01-01T00:00:00Z", [100, 20, 40, 30], &["sess1"]),
      call("m3", NAME, "2024-01-05T00:00:00Z", [1, 0, 0, 1], &["sess1"]),
    ],
  );
  cli_file(&home, "claude", "zz-broken", &[json!({"fail": true})]);
  assert!(capture_usage(&mut ledger, HOST, &config.sessions_dir(), &config, &registry).is_err());
  assert_eq!(reader.last_capture_at(HOST).unwrap(), stamped); // the failed capture left the stamp alone
  let rows = page_rows(&mut reader);
  assert_eq!(row(&rows, "Claude Code", NAME).calls, 2); // ... but the Claude file it finished is durable
}

/// A capture of two Claude logs, `a` and `b`, where a sweep deletes `b` at the point `hook` names.
/// The deleted log adds no rows, the other log's rows land, and the capture finishes with its
/// stamp.
fn capture_past_a_swept_log(hook: &'static LocalKey<RefCell<Option<PathBuf>>>) {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = claude_fixture(&home);
  cli_file(
    &home,
    "claude",
    "a",
    &[call("a1", NAME, "2024-01-01T00:00:00Z", [100, 20, 40, 30], &["a"])],
  );
  let swept = cli_file(
    &home,
    "claude",
    "b",
    &[call("b1", NAME, "2024-01-02T00:00:00Z", [1, 0, 0, 1], &["b"])],
  );
  hook.with(|armed| *armed.borrow_mut() = Some(swept));
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  let counts =
    capture_usage(&mut ledger, HOST, &config.sessions_dir(), &config, &registry).unwrap();
  assert_eq!(count_of(&counts, "Claude Code"), 1);
  let rows = page_rows(&mut ledger);
  assert_eq!(row(&rows, "Claude Code", NAME).calls, 1);
  assert!(ledger.last_capture_at(HOST).unwrap().is_some());
}

#[test]
fn a_log_swept_after_its_listing_adds_nothing_and_the_capture_finishes() {
  capture_past_a_swept_log(&SWEPT_AFTER_LISTING);
}

#[test]
fn a_log_swept_between_its_stat_and_its_read_adds_nothing_and_the_capture_finishes() {
  capture_past_a_swept_log(&SWEPT_BEFORE_READ);
}

// The malformed record shapes: each builds the charlie-bot logs that carry them and asserts the rows the ledger
// writes for the same files. The ledger skips a shape it cannot key, and reads the rest through its truth tests.

const SHAPE_RESULT: &str = r#"{"type": "result", "timestamp": "2026-09-11T20:00:00+00:00", "usage": {"input_tokens": 10, "cache_creation_input_tokens": 2, "cache_read_input_tokens": 3, "output_tokens": 4}}"#;
const SHAPE_RUN_RESULT: &str = r#"{"type": "result", "usage": {"input_tokens": 10, "cache_creation_input_tokens": 2, "cache_read_input_tokens": 3, "output_tokens": 4}}"#;

fn charlie_rows(ledger: &mut UsageLedger) -> Vec<LedgerRow> {
  page_rows(ledger).into_iter().filter(|row| row.source == "charlie-bot").collect()
}

#[test]
fn malformed_type_shapes_capture_the_recorded_rows() {
  charliebot_core::instance_zone::install("America/Los_Angeles");
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  write_thread(
    &home,
    "s-type",
    "t1",
    Some(("claude-main", Some("vendor/claude-model"))),
    &events(&[
      SHAPE_RESULT,
      r#"{"type": 7, "timestamp": "2026-09-11T20:00:00+00:00", "usage": {"input_tokens": 10, "cache_creation_input_tokens": 2, "cache_read_input_tokens": 3, "output_tokens": 4}}"#,
      r#"{"type": ["result"], "timestamp": "2026-09-11T20:00:00+00:00", "usage": {"input_tokens": 10, "cache_creation_input_tokens": 2, "cache_read_input_tokens": 3, "output_tokens": 4}}"#,
      r#"{"type": null, "session_id": "null-type-sid"}"#,
      r#"{"session_id": "claude-kept"}"#,
    ]),
  );
  write_master(
    &home,
    "s-type",
    "2026-09-01T00:00:00Z",
    &events(&[
      r#"{"type": "context", "model": "vendor/native-model"}"#,
      r#"{"type": 3, "model": "vendor/other"}"#,
      r#"{"type": "result", "usage": {"input_tokens": 20, "cached_tokens": 4, "output_tokens": 7}}"#,
      r#"{"type": ["result"], "usage": {"input_tokens": 999, "cached_tokens": 0, "output_tokens": 999}}"#,
    ]),
  );
  write_run_json(
    &home,
    "run-session",
    "run-type",
    r#"{"backend": "codex-main", "model": "vendor/gpt-run", "started_at": "2026-09-11T20:00:00+00:00", "ended_at": "2026-09-11T21:00:00+00:00"}"#,
    &events(&[
      r#"{"type": ["turn.completed"], "usage": {"input_tokens": 999, "cached_input_tokens": 0, "output_tokens": 9}}"#,
      r#"{"type": "turn.completed", "usage": {"input_tokens": 60, "cached_input_tokens": 20, "output_tokens": 8}}"#,
      r#"{"type": "thread.started", "thread_id": "run-type-thread"}"#,
      r#"{"type": 5, "thread_id": "not-a-session"}"#,
    ]),
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 3);
  let rows = charlie_rows(&mut ledger);
  assert_eq!(rows.len(), 3);
  let claude = row(&rows, "charlie-bot", "claude-model");
  assert_eq!(
    (
      claude.calls,
      claude.in_fresh.int(),
      claude.cache_write.int(),
      claude.cache_read.int(),
      claude.output.int(),
      claude.total.int()
    ),
    (1, 10, 2, 3, 4, 19)
  );
  assert_eq!(
    (claude.first.as_str(), claude.last.as_str(), claude.fallback_calls),
    ("2026-09-11", "2026-09-11", 1)
  );
  assert_eq!(
    claude.accounts.iter().map(|account| account.name.as_str()).collect::<Vec<_>>(),
    ["claude-main"]
  );
  assert_eq!(fallback_sessions(&ledger, "thread:s-type/t1/0"), ["claude-kept", "null-type-sid"]);
  let native = row(&rows, "charlie-bot", "native-model");
  assert_eq!(
    (
      native.calls,
      native.in_fresh.int(),
      native.cache_read.int(),
      native.output.int(),
      native.total.int()
    ),
    (1, 16, 4, 7, 27)
  );
  assert_eq!((native.first.as_str(), native.last.as_str()), ("2026-08-31", "2026-08-31"));
  let gpt = row(&rows, "charlie-bot", "gpt-run");
  assert_eq!(
    (
      gpt.calls,
      gpt.in_fresh.int(),
      gpt.cache_read.int(),
      gpt.output.int(),
      gpt.total.int(),
      gpt.fallback_calls
    ),
    (1, 40, 20, 8, 68, 1)
  );
  assert_eq!(
    gpt.accounts.iter().map(|account| account.name.as_str()).collect::<Vec<_>>(),
    ["codex-main"]
  );
  assert_eq!(fallback_sessions(&ledger, "run:run-type"), ["run-type-thread"]);
  assert_eq!(ledger.captured_sigs(HOST).unwrap().len(), 3);
}

#[test]
fn malformed_session_shapes_capture_the_recorded_rows() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  write_thread(
    &home,
    "s-sid",
    "t1",
    Some(("claude-main", Some("vendor/claude-model"))),
    &events(&[
      SHAPE_RESULT,
      r#"{"session_id": 42}"#,
      r#"{"session_id": ""}"#,
      r#"{"session_id": null}"#,
      r#"{"session_id": ["x"]}"#,
      r#"{"session_id": "claude-kept"}"#,
    ]),
  );
  write_thread(
    &home,
    "s-only-bad",
    "t1",
    Some(("claude-main", Some("vendor/claude-model"))),
    &events(&[SHAPE_RESULT, r#"{"session_id": 42}"#, r#"{"session_id": ""}"#]),
  );
  write_thread(
    &home,
    "s-codex-bad",
    "t1",
    Some(("codex-main", Some("vendor/gpt-thread"))),
    &events(&[SHAPE_RESULT, r#"{"session_id": 42}"#]),
  );
  write_run_json(
    &home,
    "run-session",
    "run-sid",
    r#"{"backend": "codex-main", "model": "vendor/gpt-run", "started_at": "2026-09-11T20:00:00+00:00", "native_session_id": 7, "ended_at": "2026-09-11T21:00:00+00:00"}"#,
    &events(&[
      r#"{"type": "turn.completed", "usage": {"input_tokens": 60, "cached_input_tokens": 20, "output_tokens": 8}}"#,
      r#"{"type": "thread.started", "thread_id": 5}"#,
      r#"{"type": "thread.started", "thread_id": ""}"#,
      r#"{"type": "thread.started", "thread_id": "run-sid-thread"}"#,
      r#"{"session_id": 3}"#,
    ]),
  );
  write_run_json(
    &home,
    "run-session",
    "run-sid-none",
    r#"{"backend": "claude-main", "model": null, "started_at": "2026-09-11T20:00:00+00:00", "native_session_id": "", "ended_at": "2026-09-11T21:00:00+00:00"}"#,
    &events(&[SHAPE_RUN_RESULT, r#"{"session_id": null}"#]),
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 2);
  let rows = charlie_rows(&mut ledger);
  assert_eq!(rows.len(), 2);
  let claude = row(&rows, "charlie-bot", "claude-model");
  assert_eq!((claude.calls, claude.total.int()), (1, 19));
  assert_eq!(fallback_sessions(&ledger, "thread:s-sid/t1/0"), ["claude-kept"]);
  let gpt = row(&rows, "charlie-bot", "gpt-run");
  assert_eq!((gpt.calls, gpt.total.int()), (1, 68));
  assert_eq!(fallback_sessions(&ledger, "run:run-sid"), ["run-sid-thread"]);
  assert_eq!(ledger.captured_sigs(HOST).unwrap().len(), 5);
}

#[test]
fn malformed_backend_shapes_capture_nothing_and_mark_every_file() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  let metadatas = [
    r#"{"backend": false, "model": "vendor/claude-model"}"#,
    r#"{"backend": "", "model": "vendor/claude-model"}"#,
    r#"{"backend": 0, "model": "vendor/claude-model"}"#,
    r#"{"backend": [], "model": "vendor/claude-model"}"#,
    r#"{"backend": {}, "model": "vendor/claude-model"}"#,
    r#"{"model": "vendor/claude-model"}"#,
  ];
  let usage_events = events(&[SHAPE_RESULT, r#"{"session_id": "claude-kept"}"#]);
  let indexed_metadatas = metadatas.into_iter().enumerate();
  for (index, metadata) in indexed_metadatas {
    write_thread_json(&home, "s-falsy", &format!("t{index}"), Some(metadata), &usage_events);
  }
  write_thread_json(&home, "s-falsy", "t-absent", Some(metadatas[5]), &usage_events);
  let run_usage = events(&[SHAPE_RUN_RESULT]);
  write_run_json(
    &home,
    "run-session",
    "run-false",
    r#"{"backend": false, "started_at": "2026-09-11T20:00:00+00:00", "ended_at": "2026-09-11T21:00:00+00:00"}"#,
    &run_usage,
  );
  write_run_json(
    &home,
    "run-session",
    "run-zero",
    r#"{"backend": 0, "started_at": "2026-09-11T20:00:00+00:00", "ended_at": "2026-09-11T21:00:00+00:00"}"#,
    &run_usage,
  );
  write_run_json(
    &home,
    "run-session",
    "run-null",
    r#"{"backend": null, "started_at": "2026-09-11T20:00:00+00:00", "ended_at": "2026-09-11T21:00:00+00:00"}"#,
    &run_usage,
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 0);
  assert!(page_rows(&mut ledger).is_empty());
  assert_eq!(ledger.captured_sigs(HOST).unwrap().len(), 10);
}

#[test]
fn malformed_falsy_values_capture_the_recorded_rows() {
  charliebot_core::instance_zone::install("America/Los_Angeles");
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  write_thread_json(
    &home,
    "s-values",
    "t1",
    Some(r#"{"backend": "claude-main", "model": false}"#),
    &events(&[
      r#"{"type": "result", "timestamp": false, "usage": false}"#,
      r#"{"session_id": "claude-kept"}"#,
    ]),
  );
  write_thread_json(
    &home,
    "s-values",
    "t2",
    Some(r#"{"backend": "claude-main", "model": ""}"#),
    &events(&[
      r#"{"type": "result", "timestamp": "", "usage": {"input_tokens": false, "output_tokens": ""}}"#,
      r#"{"session_id": "claude-kept"}"#,
    ]),
  );
  write_run_json(
    &home,
    "run-session",
    "run-values",
    r#"{"backend": "claude-main", "model": 0, "started_at": false, "ended_at": "2026-09-11T21:00:00+00:00"}"#,
    &events(&[
      r#"{"type": "result", "usage": {"input_tokens": 13, "cache_read_input_tokens": false, "output_tokens": 6}}"#,
      r#"{"session_id": "claude-run"}"#,
    ]),
  );
  write_master(
    &home,
    "s-values",
    "2026-09-02T00:00:00Z",
    &events(&[
      r#"{"type": "context", "model": "vendor/native-model"}"#,
      r#"{"type": "context", "model": false}"#,
      r#"{"type": "result", "usage": {"input_tokens": 5, "cached_tokens": false, "output_tokens": 2}}"#,
    ]),
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 4);
  let rows = charlie_rows(&mut ledger);
  assert_eq!(rows.len(), 2);
  let claude = row(&rows, "charlie-bot", "claude-model");
  assert_eq!(
    (
      claude.calls,
      claude.in_fresh.int(),
      claude.output.int(),
      claude.total.int(),
      claude.fallback_calls
    ),
    (3, 13, 6, 19, 3)
  );
  assert_eq!((claude.first.as_str(), claude.last.as_str()), ("", ""));
  assert_eq!(
    claude.accounts.iter().map(|account| account.name.as_str()).collect::<Vec<_>>(),
    ["claude-main"]
  );
  let native = row(&rows, "charlie-bot", "native-model");
  assert_eq!(
    (native.calls, native.in_fresh.int(), native.output.int(), native.total.int()),
    (1, 5, 2, 7)
  );
  assert_eq!((native.first.as_str(), native.last.as_str()), ("2026-09-01", "2026-09-01"));
}

/// The five count columns of one stored row, in the order `in_fresh, cache_write, cache_read, in_unsplit, output`, as
/// SQLite holds them.
fn stored_counts(ledger: &UsageLedger, record_id: &str) -> Vec<SqlValue> {
  ledger
    .connection()
    .query_row(
      "SELECT in_fresh, cache_write, cache_read, in_unsplit, output FROM usage WHERE record_id = ?",
      [record_id],
      |row| (0..5).map(|index| row.get(index)).collect(),
    )
    .unwrap()
}

#[test]
fn malformed_count_shapes_capture_the_recorded_rows() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  write_thread(
    &home,
    "s-count",
    "claude",
    Some(("claude-main", Some("vendor/claude-model"))),
    &events(&[
      r#"{"type": "result", "timestamp": "2026-09-11T20:00:00+00:00", "usage": {"input_tokens": 1.5, "cache_creation_input_tokens": true, "cache_read_input_tokens": 3, "output_tokens": 4}}"#,
      r#"{"type": "result", "timestamp": "2026-09-11T20:00:01+00:00", "usage": {"input_tokens": true, "cache_creation_input_tokens": 2.0, "cache_read_input_tokens": 3, "output_tokens": 1.5}}"#,
      r#"{"session_id": "claude-count"}"#,
    ]),
  );
  write_thread(
    &home,
    "s-count",
    "codex",
    Some(("codex-main", Some("vendor/gpt-count"))),
    &events(&[
      r#"{"type": "result", "timestamp": "2026-09-11T20:00:00+00:00", "usage": {"input_tokens": 1.5, "cache_creation_input_tokens": [1], "cache_read_input_tokens": 3, "output_tokens": true}}"#,
      r#"{"session_id": "codex-count"}"#,
    ]),
  );
  write_thread(
    &home,
    "s-count",
    "native",
    Some(("charlie-code-native", Some("vendor/native-count"))),
    &events(&[
      r#"{"type": "result", "timestamp": "2026-09-11T20:00:00+00:00", "usage": {"input_tokens": 1.5, "cache_creation_input_tokens": [1], "cache_read_input_tokens": {"a": 1}, "output_tokens": 4}}"#,
    ]),
  );
  write_run_json(
    &home,
    "run-session",
    "run-claude",
    r#"{"backend": "claude-main", "model": "vendor/claude-run-count", "started_at": "2026-09-11T20:00:00+00:00", "native_session_id": "claude-run-count", "ended_at": "2026-09-11T21:00:00+00:00"}"#,
    &events(&[
      r#"{"type": "result", "usage": {"input_tokens": 1.5, "cache_creation_input_tokens": false, "cache_read_input_tokens": 0.5, "output_tokens": true}}"#,
    ]),
  );
  write_run_json(
    &home,
    "run-session",
    "run-clc",
    r#"{"backend": "charlie-code-native", "model": "vendor/native-run-count", "started_at": "2026-09-11T20:00:00+00:00", "ended_at": "2026-09-11T21:00:00+00:00"}"#,
    &events(&[
      r#"{"type": "result", "usage": {"input_tokens": true, "cached_tokens": 1.5, "output_tokens": 4}}"#,
    ]),
  );
  write_run_json(
    &home,
    "run-session",
    "run-codex",
    r#"{"backend": "codex-main", "model": "vendor/gpt-run-count", "started_at": "2026-09-11T20:00:00+00:00", "ended_at": "2026-09-11T21:00:00+00:00"}"#,
    &events(&[
      r#"{"type": "turn.completed", "usage": {"input_tokens": 1.5, "cached_input_tokens": 0.5, "output_tokens": true}}"#,
      r#"{"type": "thread.started", "thread_id": "codex-count-run"}"#,
    ]),
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 7);
  assert_eq!(
    stored_counts(&ledger, "thread:s-count/claude/0"),
    [
      SqlValue::Real(1.5),
      SqlValue::Integer(1),
      SqlValue::Integer(3),
      SqlValue::Integer(0),
      SqlValue::Integer(4)
    ]
  );
  assert_eq!(
    stored_counts(&ledger, "thread:s-count/claude/1"),
    [
      SqlValue::Integer(1),
      SqlValue::Integer(2),
      SqlValue::Integer(3),
      SqlValue::Integer(0),
      SqlValue::Real(1.5)
    ]
  );
  assert_eq!(
    stored_counts(&ledger, "thread:s-count/codex/0"),
    [
      SqlValue::Real(-1.5),
      SqlValue::Integer(0),
      SqlValue::Integer(3),
      SqlValue::Integer(0),
      SqlValue::Integer(1)
    ]
  );
  assert_eq!(
    stored_counts(&ledger, "thread:s-count/native/0"),
    [
      SqlValue::Integer(0),
      SqlValue::Integer(0),
      SqlValue::Integer(0),
      SqlValue::Real(1.5),
      SqlValue::Integer(4)
    ]
  );
  assert_eq!(
    stored_counts(&ledger, "run:run-claude"),
    [
      SqlValue::Real(1.5),
      SqlValue::Integer(0),
      SqlValue::Real(0.5),
      SqlValue::Integer(0),
      SqlValue::Integer(1)
    ]
  );
  assert_eq!(
    stored_counts(&ledger, "run:run-clc"),
    [
      SqlValue::Real(-0.5),
      SqlValue::Integer(0),
      SqlValue::Real(1.5),
      SqlValue::Integer(0),
      SqlValue::Integer(4)
    ]
  );
  assert_eq!(
    stored_counts(&ledger, "run:run-codex"),
    [
      SqlValue::Integer(1),
      SqlValue::Integer(0),
      SqlValue::Real(0.5),
      SqlValue::Integer(0),
      SqlValue::Integer(1)
    ]
  );
  let rows = charlie_rows(&mut ledger);
  let claude = row(&rows, "charlie-bot", "claude-model");
  assert_eq!(
    (
      claude.calls,
      claude.in_fresh,
      claude.cache_write,
      claude.cache_read,
      claude.output,
      claude.total
    ),
    (2, Count::Real(2.5), Count::Int(3), Count::Int(6), Count::Real(5.5), Count::Real(17.0))
  );
}

#[test]
fn an_array_output_count_refuses_capture() {
  assert_thread_capture_fails(
    r#"{"type": "result", "usage": {"input_tokens": 1, "output_tokens": [1]}}"#,
  );
}

#[test]
fn an_object_input_count_refuses_capture() {
  assert_thread_capture_fails(r#"{"type": "result", "usage": {"input_tokens": {"a": 1}}}"#);
}

/// The stored timestamp of one row, as the TEXT column holds it.
fn stored_ts(ledger: &UsageLedger, record_id: &str) -> SqlValue {
  ledger
    .connection()
    .query_row("SELECT ts FROM usage WHERE record_id = ?", [record_id], |row| row.get(0))
    .unwrap()
}

#[test]
fn malformed_timestamp_scalars_capture_the_recorded_rows() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  write_thread(
    &home,
    "s-ts",
    "stamps",
    Some(("claude-main", Some("vendor/claude-model"))),
    &events(&[
      r#"{"type": "result", "timestamp": 7, "usage": {"input_tokens": 10, "output_tokens": 4}}"#,
      r#"{"type": "result", "timestamp": 1.5, "usage": {"input_tokens": 10, "output_tokens": 4}}"#,
      r#"{"type": "result", "timestamp": true, "usage": {"input_tokens": 10, "output_tokens": 4}}"#,
      r#"{"type": "result", "timestamp": 2.0, "usage": {"input_tokens": 10, "output_tokens": 4}}"#,
      r#"{"type": "result", "timestamp": 0, "usage": {"input_tokens": 10, "output_tokens": 4}}"#,
      r#"{"type": "result", "timestamp": false, "usage": {"input_tokens": 10, "output_tokens": 4}}"#,
      r#"{"session_id": "ts-kept"}"#,
    ]),
  );
  let run_usage = events(&[
    r#"{"session_id": "claude-run-ts"}"#,
    r#"{"type": "result", "usage": {"input_tokens": 13, "output_tokens": 6}}"#,
  ]);
  let clc_usage = events(&[
    r#"{"type": "result", "usage": {"input_tokens": 18, "cached_tokens": 4, "output_tokens": 7}}"#,
  ]);
  write_run_json(
    &home,
    "run-session",
    "run-int",
    r#"{"backend": "claude-main", "model": "vendor/claude-run-ts", "started_at": 7, "ended_at": "2026-09-11T21:00:00+00:00"}"#,
    &run_usage,
  );
  write_run_json(
    &home,
    "run-session",
    "run-float",
    r#"{"backend": "claude-main", "model": "vendor/claude-run-ts", "started_at": 1.5, "ended_at": "2026-09-11T21:00:00+00:00"}"#,
    &run_usage,
  );
  write_run_json(
    &home,
    "run-session",
    "run-bool",
    r#"{"backend": "charlie-code-native", "model": "vendor/native-run-ts", "started_at": true, "ended_at": "2026-09-11T21:00:00+00:00"}"#,
    &clc_usage,
  );
  write_run_json(
    &home,
    "run-session",
    "run-zero",
    r#"{"backend": "charlie-code-native", "model": "vendor/native-run-ts", "started_at": 0, "ended_at": "2026-09-11T21:00:00+00:00"}"#,
    &clc_usage,
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 10);
  assert_eq!(stored_ts(&ledger, "thread:s-ts/stamps/0"), SqlValue::Text("7".to_string()));
  assert_eq!(stored_ts(&ledger, "thread:s-ts/stamps/1"), SqlValue::Text("1.5".to_string()));
  assert_eq!(stored_ts(&ledger, "thread:s-ts/stamps/2"), SqlValue::Text("1".to_string()));
  assert_eq!(stored_ts(&ledger, "thread:s-ts/stamps/3"), SqlValue::Text("2.0".to_string()));
  assert_eq!(stored_ts(&ledger, "thread:s-ts/stamps/4"), SqlValue::Text(String::new()));
  assert_eq!(stored_ts(&ledger, "thread:s-ts/stamps/5"), SqlValue::Text(String::new()));
  assert_eq!(stored_ts(&ledger, "run:run-int"), SqlValue::Text("7".to_string()));
  assert_eq!(stored_ts(&ledger, "run:run-float"), SqlValue::Text("1.5".to_string()));
  assert_eq!(stored_ts(&ledger, "run:run-bool"), SqlValue::Text("1".to_string()));
  assert_eq!(stored_ts(&ledger, "run:run-zero"), SqlValue::Text(String::new()));
}

fn assert_thread_capture_fails(line: &str) {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  let session = r#"{"session_id": "raise-kept"}"#;
  write_thread(
    &home,
    "s-raise",
    "t",
    Some(("claude-main", Some("vendor/claude-model"))),
    &events(&[line, session]),
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert!(capture_usage(&mut ledger, HOST, &config.sessions_dir(), &config, &registry).is_err());
}

fn assert_run_started_at_fails(metadata: &str) {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  let run_usage = events(&[
    r#"{"session_id": "claude-run-ts"}"#,
    r#"{"type": "result", "usage": {"input_tokens": 13, "output_tokens": 6}}"#,
  ]);
  write_run_json(&home, "run-session", "run-bad-ts", metadata, &run_usage);
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  assert!(capture_usage(&mut ledger, HOST, &config.sessions_dir(), &config, &registry).is_err());
}

#[test]
fn a_thread_array_timestamp_fails_capture() {
  assert_thread_capture_fails(
    r#"{"type": "result", "timestamp": [1], "usage": {"input_tokens": 1}}"#,
  );
}

#[test]
fn a_thread_map_timestamp_fails_capture() {
  assert_thread_capture_fails(
    r#"{"type": "result", "timestamp": {"a": 1}, "usage": {"input_tokens": 1}}"#,
  );
}

#[test]
fn a_run_array_started_at_fails_capture() {
  assert_run_started_at_fails(
    r#"{"backend": "claude-main", "model": "vendor/claude-run-ts", "started_at": [1], "ended_at": "2026-09-11T21:00:00+00:00"}"#,
  );
}

#[test]
fn a_run_map_started_at_fails_capture() {
  assert_run_started_at_fails(
    r#"{"backend": "claude-main", "model": "vendor/claude-run-ts", "started_at": {"a": 1}, "ended_at": "2026-09-11T21:00:00+00:00"}"#,
  );
}

const MASTER_RESULT: &str =
  r#"{"type": "result", "usage": {"input_tokens": 20, "cached_tokens": 4, "output_tokens": 7}}"#;

#[test]
fn malformed_master_model_shapes_capture_the_recorded_rows() {
  charliebot_core::instance_zone::install("America/Los_Angeles");
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  write_master(
    &home,
    "s-model",
    "2026-09-01T00:00:00Z",
    &events(&[
      r#"{"type": "context", "model": 7}"#,
      r#"{"type": "context", "model": 1.5}"#,
      r#"{"type": "context", "model": true}"#,
      r#"{"type": "context", "model": [1]}"#,
      r#"{"type": "context", "model": {"a": 1}}"#,
      r#"{"type": "context", "model": "vendor/native-model"}"#,
      MASTER_RESULT,
    ]),
  );
  write_master(
    &home,
    "s-model",
    "2026-09-02T00:00:00Z",
    &events(&[r#"{"type": "context", "model": 7}"#]),
  );
  let mut ledger = UsageLedger::in_memory().unwrap();
  assert_eq!(
    capture_charliebot(
      &mut ledger,
      HOST,
      &config.sessions_dir(),
      &config,
      &registry,
      &BTreeMap::new()
    )
    .unwrap(),
    1
  );
  let rows = charlie_rows(&mut ledger);
  let native = row(&rows, "charlie-bot", "native-model");
  assert_eq!(
    (native.calls, native.in_fresh, native.cache_read, native.output, native.total),
    (1, Count::Int(16), Count::Int(4), Count::Int(7), Count::Int(27))
  );
  assert_eq!((native.first.as_str(), native.last.as_str()), ("2026-08-31", "2026-08-31"));
  assert_eq!(
    native.accounts.iter().map(|account| account.name.as_str()).collect::<Vec<_>>(),
    ["charlie-code-native"]
  );
  // A non-string model that is the last truthy one when the row is built fails the model split, so the capture raises.
  let raising: [[&str; 3]; 2] = [
    [
      r#"{"type": "context", "model": "vendor/native-model"}"#,
      r#"{"type": "context", "model": 7}"#,
      MASTER_RESULT,
    ],
    [r#"{"type": "context", "model": 7}"#, r#"{"type": "context", "model": ""}"#, MASTER_RESULT],
  ];
  for lines in raising {
    let path = write_master(&home, "s-invalid-model", "2026-09-03T00:00:00Z", &events(&lines));
    let captured = ledger.captured_sigs(HOST).unwrap();
    assert!(
      capture_charliebot(&mut ledger, HOST, &config.sessions_dir(), &config, &registry, &captured)
        .is_err()
    );
    fs::remove_file(path).unwrap();
  }
}

const TS_A: &str = "2026-01-10T08:00:00+00:00";

/// A finished run's raw log, compressed, keeps the ledger's totals. The capture keys the ledger by the plain path and
/// signs it from the file that holds the bytes. It then re-reads the decompressed content into the same rows.
#[test]
fn a_compressed_run_log_keeps_the_same_usage_totals() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  let raw = write_run(
    &home,
    "run-session",
    "run-claude",
    "claude-main",
    None,
    Some("claude-run"),
    &events(&[&session_line("claude-run"), &result_line(TS_A, 13, 3, 2, 6)]),
  );
  let mut ledger = UsageLedger::open(dir.path().join("ledger.sqlite3")).unwrap();
  capture_runs(
    &mut ledger,
    HOST,
    &config.sessions_dir(),
    &config,
    &registry,
    &BTreeMap::new(),
    &mut CapturePhases::start(),
  )
  .unwrap();
  let before = page_rows(&mut ledger);
  assert!(!before.is_empty(), "the run log recorded usage");

  let compressed = charliebot_store::run_logs::compressed_path(&raw);
  fs::write(&compressed, zstd::stream::encode_all(fs::read(&raw).unwrap().as_slice(), 3).unwrap())
    .unwrap();
  fs::remove_file(&raw).unwrap();
  assert!(compressed.is_file() && !raw.exists(), "the run log is stored compressed");

  let captured = ledger.captured_sigs(HOST).unwrap();
  capture_runs(
    &mut ledger,
    HOST,
    &config.sessions_dir(),
    &config,
    &registry,
    &captured,
    &mut CapturePhases::start(),
  )
  .unwrap();
  assert_eq!(
    page_rows(&mut ledger),
    before,
    "the compressed log yields the same totals, none counted twice"
  );
  let key = raw.to_str().unwrap();
  let current = ledger.captured_sig(HOST, key).unwrap().unwrap();
  assert!(crate::run_stamp::archived(&current));
  let old = format!("p3:{}", file_signature(&fs::metadata(&compressed).unwrap()));
  ledger.record_file(HOST, key, &old, &[]).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 0);
  let captured = ledger.captured_sigs(HOST).unwrap();
  assert_eq!(captured[key], current);
  assert!(
    super::run_logs(&config.sessions_dir(), &captured, &mut CapturePhases::start())
      .unwrap()
      .is_empty()
  );
  fs::remove_dir_all(raw.parent().unwrap()).unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 0);
  assert_eq!(page_rows(&mut ledger), before);
}

#[test]
fn acp_response_usage_is_captured_once_after_an_empty_capture() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  let raw = write_run(
    &home,
    "session",
    "run-acp",
    "agy-gemini-flash",
    Some("gemini-4-hydrogen-high"),
    None,
    &events(&[
      r#"{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn","usage":{"inputTokens":498781,"outputTokens":6931,"cachedReadTokens":1956197,"cachedWriteTokens":0,"thoughtTokens":1208,"totalTokens":2461909}}}"#,
    ]),
  );
  let ledger_path = dir.path().join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(&ledger_path).unwrap();
  ledger
    .record_file(HOST, raw.to_str().unwrap(), &file_signature(&fs::metadata(&raw).unwrap()), &[])
    .unwrap();
  let captured = ledger.captured_sigs(HOST).unwrap();
  assert_eq!(
    capture_runs(
      &mut ledger,
      HOST,
      &config.sessions_dir(),
      &config,
      &registry,
      &captured,
      &mut CapturePhases::start()
    )
    .unwrap(),
    1
  );
  let conn = Connection::open(&ledger_path).unwrap();
  let counts: (i64, i64, i64, i64) = conn
    .query_row(
      "SELECT in_fresh, output, cache_read, cache_write FROM usage WHERE record_id = 'run:run-acp'",
      [],
      |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
    .unwrap();
  assert_eq!(counts, (498781, 6931, 1956197, 0));
  let captured = ledger.captured_sigs(HOST).unwrap();
  assert_eq!(
    capture_runs(
      &mut ledger,
      HOST,
      &config.sessions_dir(),
      &config,
      &registry,
      &captured,
      &mut CapturePhases::start()
    )
    .unwrap(),
    0
  );
}

#[test]
fn acp_response_usage_sums_rotated_segments_with_restarted_response_ids() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  let raw = write_run(
    &home,
    "session",
    "run-acp-rotated",
    "agy-gemini-flash",
    Some("gemini-4-hydrogen-high"),
    None,
    &events(&[
      r#"{"jsonrpc":"2.0","id":4,"result":{"usage":{"inputTokens":10,"outputTokens":1,"cachedReadTokens":5,"cachedWriteTokens":2}}}"#,
    ]),
  );
  let rotated = raw.with_file_name("agent.raw.ndjson.1");
  fs::rename(&raw, &rotated).unwrap();
  let compressed = charliebot_store::run_logs::compressed_path(&rotated);
  fs::write(
    &compressed,
    zstd::stream::encode_all(fs::read(&rotated).unwrap().as_slice(), 3).unwrap(),
  )
  .unwrap();
  fs::remove_file(&rotated).unwrap();
  fs::write(
    &raw,
    events(&[
      r#"{"jsonrpc":"2.0","id":4,"result":{"usage":{"inputTokens":100,"outputTokens":7,"cachedReadTokens":50,"cachedWriteTokens":3}}}"#,
    ]),
  )
  .unwrap();
  let ledger_path = dir.path().join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(&ledger_path).unwrap();
  ledger
    .record_file(HOST, raw.to_str().unwrap(), &file_signature(&fs::metadata(&raw).unwrap()), &[])
    .unwrap();
  let captured = ledger.captured_sigs(HOST).unwrap();
  assert_eq!(
    capture_runs(
      &mut ledger,
      HOST,
      &config.sessions_dir(),
      &config,
      &registry,
      &captured,
      &mut CapturePhases::start()
    )
    .unwrap(),
    1
  );
  let conn = Connection::open(&ledger_path).unwrap();
  let counts: (i64, i64, i64, i64) = conn
    .query_row(
      "SELECT in_fresh, output, cache_read, cache_write FROM usage WHERE record_id = 'run:run-acp-rotated'",
      [],
      |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
    .unwrap();
  assert_eq!(counts, (110, 8, 55, 5));
  let captured = ledger.captured_sigs(HOST).unwrap();
  assert_eq!(
    capture_runs(
      &mut ledger,
      HOST,
      &config.sessions_dir(),
      &config,
      &registry,
      &captured,
      &mut CapturePhases::start()
    )
    .unwrap(),
    0
  );
}

#[test]
fn revisiting_empty_captures_does_not_admit_unchanged_legacy_runs() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture(&home);
  let raw = write_run(
    &home,
    "session",
    "run-legacy",
    "charlie-code-native",
    Some("vendor/native-model"),
    None,
    &events(&[r#"{"type":"result","usage":{"input_tokens":30,"output_tokens":5}}"#]),
  );
  let mut ledger = UsageLedger::in_memory().unwrap();
  ledger
    .record_file(HOST, raw.to_str().unwrap(), &file_signature(&fs::metadata(&raw).unwrap()), &[])
    .unwrap();
  let captured = ledger.captured_sigs(HOST).unwrap();
  assert_eq!(
    capture_runs(
      &mut ledger,
      HOST,
      &config.sessions_dir(),
      &config,
      &registry,
      &captured,
      &mut CapturePhases::start()
    )
    .unwrap(),
    0
  );
  let captured = ledger.captured_sigs(HOST).unwrap();
  assert_eq!(
    capture_runs(
      &mut ledger,
      HOST,
      &config.sessions_dir(),
      &config,
      &registry,
      &captured,
      &mut CapturePhases::start()
    )
    .unwrap(),
    0
  );
}

/// A Claude Code run with two assistant messages and no transcript in the ledger. Its result sums the messages.
const CLAUDE_CALLS: &str = r#"{"type": "assistant", "message": {"id": "m1", "model": "vendor/claude-model", "usage": {"input_tokens": 60, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 4, "output_tokens": 5}}}
{"type": "assistant", "message": {"id": "m2", "model": "vendor/claude-model", "usage": {"input_tokens": 40, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 6, "output_tokens": 6}}}
{"type": "result", "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 10, "output_tokens": 20}}
"#;

/// The record ids of the usage table, in order.
fn record_ids(ledger_path: &Path) -> Vec<String> {
  let conn = Connection::open(ledger_path).unwrap();
  let mut statement = conn.prepare("SELECT record_id FROM usage ORDER BY record_id").unwrap();
  statement
    .query_map([], |row| row.get(0))
    .unwrap()
    .collect::<rusqlite::Result<Vec<String>>>()
    .unwrap()
}

/// A Claude Code run the ledger holds no transcript for is captured as one row per call, its figures are the run's
/// totals, and a rebuild after that finds nothing left to split.
#[test]
fn a_claude_code_run_without_a_transcript_captures_one_row_per_call() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = claude_fixture(&home);
  write_run(
    &home,
    "s1",
    "r1",
    "claude-main",
    Some("vendor/claude-model"),
    Some("native-1"),
    CLAUDE_CALLS.as_bytes(),
  );
  let ledger_path = dir.path().join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(ledger_path.clone()).unwrap();
  capture_round(&mut ledger, &config, &registry);

  assert_eq!(record_ids(&ledger_path), ["call:r1/m1", "call:r1/m2"]);
  let rows = page_rows(&mut ledger);
  let claude: Vec<&LedgerRow> =
    rows.iter().filter(|row| row.model.ends_with("claude-model")).collect();
  assert_eq!(claude.len(), 1, "the calls of one model read as one row");
  let totals = claude[0];
  assert_eq!((totals.in_fresh.int(), totals.cache_read.int(), totals.output.int()), (100, 10, 20));
  let rebuilt = rebuild_run_records(&mut ledger, HOST, &config, &registry, &[]).unwrap();
  assert!(rebuilt.split.split.is_empty());
  assert_eq!(record_ids(&ledger_path), ["call:r1/m1", "call:r1/m2"]);
}

/// A Claude Code run of two turns. Each turn's result holds that turn's counts, as Claude Code writes them, and an
/// auth failure then adds a result with zero counts. The run's totals are the sum of its results.
const CLAUDE_TURNS: &str = r#"{"type": "assistant", "message": {"id": "m1", "model": "vendor/claude-model", "usage": {"input_tokens": 60, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 4, "output_tokens": 5}}}
{"type": "result", "usage": {"input_tokens": 60, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 4, "output_tokens": 5}}
{"type": "assistant", "message": {"id": "m2", "model": "vendor/claude-model", "usage": {"input_tokens": 40, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 6, "output_tokens": 6}}}
{"type": "result", "usage": {"input_tokens": 40, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 6, "output_tokens": 6}}
{"type": "result", "is_error": true, "usage": {"input_tokens": 0, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 0}}
"#;

/// A two-turn Claude Code run splits into one row per call, its totals the sum of its results. Its last result is an
/// auth failure with zero counts, so the last result alone does not add up to the messages.
#[test]
fn a_claude_code_run_whose_turns_each_report_their_counts_splits_into_its_calls() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = claude_fixture(&home);
  write_run(
    &home,
    "s1",
    "r1",
    "claude-main",
    Some("vendor/claude-model"),
    Some("native-1"),
    CLAUDE_TURNS.as_bytes(),
  );
  let ledger_path = dir.path().join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(ledger_path.clone()).unwrap();
  capture_round(&mut ledger, &config, &registry);

  assert_eq!(record_ids(&ledger_path), ["call:r1/m1", "call:r1/m2"]);
  let rows = page_rows(&mut ledger);
  let claude: Vec<&LedgerRow> =
    rows.iter().filter(|row| row.model.ends_with("claude-model")).collect();
  assert_eq!(claude.len(), 1);
  let totals = claude[0];
  assert_eq!((totals.in_fresh.int(), totals.cache_read.int(), totals.output.int()), (100, 10, 11));
}

/// A Claude Code run that grows between captures counts each call once. Its first turn splits on its own, then the
/// second turn's capture rewrites the first turn's call row, not a second copy of it.
#[test]
fn a_claude_code_run_that_grows_between_captures_counts_each_call_once() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = claude_fixture(&home);
  let first_turn: String = CLAUDE_TURNS.lines().take(2).map(|line| format!("{line}\n")).collect();
  write_run(
    &home,
    "s1",
    "r1",
    "claude-main",
    Some("vendor/claude-model"),
    Some("native-1"),
    first_turn.as_bytes(),
  );
  let ledger_path = dir.path().join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(ledger_path.clone()).unwrap();
  capture_round(&mut ledger, &config, &registry);
  assert_eq!(record_ids(&ledger_path), ["call:r1/m1"]);

  write_run(
    &home,
    "s1",
    "r1",
    "claude-main",
    Some("vendor/claude-model"),
    Some("native-1"),
    CLAUDE_TURNS.as_bytes(),
  );
  capture_round(&mut ledger, &config, &registry);
  assert_eq!(record_ids(&ledger_path), ["call:r1/m1", "call:r1/m2"]);
  let rows = page_rows(&mut ledger);
  let claude: Vec<&LedgerRow> =
    rows.iter().filter(|row| row.model.ends_with("claude-model")).collect();
  assert_eq!((claude.len(), claude[0].calls, claude[0].in_fresh.int()), (1, 2, 100));
  assert_eq!((claude[0].cache_read.int(), claude[0].output.int()), (10, 11));
}

/// One run that cannot be read does not stop the capture of the others. The capture fails and names the run and its
/// cause, and the other runs are recorded. A repeated capture counts no record twice. Once the run reads, the next
/// capture records it, and the others still count once.
#[test]
fn an_unreadable_run_fails_the_capture_and_the_other_runs_are_recorded_once() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = claude_fixture(&home);
  for (session, run, events) in [
    ("s1", "r1", CLAUDE_CALLS),
    ("s2", "r2", CLAUDE_TURNS),
    ("s3", "r3", CLAUDE_CALLS),
    ("s4", "bad", CLAUDE_MISMATCH),
  ] {
    write_run(
      &home,
      session,
      run,
      "claude-main",
      Some("vendor/claude-model"),
      Some(format!("native-{run}").as_str()),
      events.as_bytes(),
    );
  }
  let ledger_path = dir.path().join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(ledger_path.clone()).unwrap();
  let good = ["call:r1/m1", "call:r1/m2", "call:r2/m1", "call:r2/m2", "call:r3/m1", "call:r3/m2"];

  let error =
    capture_usage(&mut ledger, HOST, &config.sessions_dir(), &config, &registry).unwrap_err();
  let text = format!("{error:#}");
  assert!(text.contains("1 run(s) could not be captured"), "{text}");
  assert!(text.contains("capturing run bad: run bad does not split"), "{text}");
  assert!(text.contains("its results to 31"), "{text}");
  assert_eq!(record_ids(&ledger_path), good);
  assert!(ledger.last_capture_at(HOST).unwrap().is_none());

  let error =
    capture_usage(&mut ledger, HOST, &config.sessions_dir(), &config, &registry).unwrap_err();
  assert!(format!("{error:#}").contains("run bad does not split"));
  assert_eq!(record_ids(&ledger_path), good);
  let rows = page_rows(&mut ledger);
  let claude: Vec<&LedgerRow> =
    rows.iter().filter(|row| row.model.ends_with("claude-model")).collect();
  assert_eq!((claude.len(), claude[0].calls, claude[0].in_fresh.int()), (1, 6, 300));

  let fixed = CLAUDE_MISMATCH.replace("\"input_tokens\": 31", "\"input_tokens\": 30");
  write_run(
    &home,
    "s4",
    "bad",
    "claude-main",
    Some("vendor/claude-model"),
    Some("native-bad"),
    fixed.as_bytes(),
  );
  capture_round(&mut ledger, &config, &registry);
  assert_eq!(
    record_ids(&ledger_path),
    [
      "call:bad/m1",
      "call:r1/m1",
      "call:r1/m2",
      "call:r2/m1",
      "call:r2/m2",
      "call:r3/m1",
      "call:r3/m2",
    ]
  );
  assert!(ledger.last_capture_at(HOST).unwrap().is_some());
  let rows = page_rows(&mut ledger);
  let claude: Vec<&LedgerRow> =
    rows.iter().filter(|row| row.model.ends_with("claude-model")).collect();
  assert_eq!((claude.len(), claude[0].calls, claude[0].in_fresh.int()), (1, 7, 330));
}

/// A run of a model other than Claude, which a Claude Code backend routes, keeps its row whole even when its per-call
/// counts do not add up to its result. The split covers the Claude models, so the capture does not fail on this run.
#[test]
fn a_non_claude_run_routed_by_claude_code_stays_whole_and_its_mismatch_does_not_fail_a_capture() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = claude_fixture(&home);
  write_run(
    &home,
    "s1",
    "r1",
    "claude-main",
    Some("vendor/deepseek-flash"),
    Some("native-1"),
    CLAUDE_MISMATCH.as_bytes(),
  );
  let ledger_path = dir.path().join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(ledger_path.clone()).unwrap();
  capture_round(&mut ledger, &config, &registry);
  assert_eq!(record_ids(&ledger_path), ["run:r1"]);
}

/// A run marked to stay whole is one `run:` row through a capture. Once its mark is removed, a rebuild splits it.
#[test]
fn a_run_kept_whole_stays_one_row_until_its_mark_is_removed_and_a_rebuild_splits_it() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = claude_fixture(&home);
  write_run(
    &home,
    "s1",
    "r1",
    "claude-main",
    Some("vendor/claude-model"),
    Some("native-1"),
    CLAUDE_CALLS.as_bytes(),
  );
  let ledger_path = dir.path().join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(ledger_path.clone()).unwrap();
  mark_keep_whole(&ledger, &["r1".to_string()]).unwrap();
  capture_round(&mut ledger, &config, &registry);
  assert_eq!(record_ids(&ledger_path), ["run:r1"]);

  Connection::open(&ledger_path)
    .unwrap()
    .execute("DELETE FROM ledger_meta WHERE key = 'keep_whole:r1'", [])
    .unwrap();
  let rebuilt = rebuild_run_records(&mut ledger, HOST, &config, &registry, &[]).unwrap();
  assert_eq!(rebuilt.split.split, ["r1"]);
  assert_eq!(record_ids(&ledger_path), ["call:r1/m1", "call:r1/m2"]);
}

/// A rebuild names the runs it keeps whole in two kinds: the runs kept by `--keep-whole` (marked here), and the runs
/// whose log holds no API call, which stay whole at 0 USD.
#[test]
fn a_rebuild_lists_kept_whole_runs_and_zero_call_runs_apart() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = claude_fixture(&home);
  write_run(
    &home,
    "s1",
    "r1",
    "claude-main",
    Some("vendor/claude-model"),
    Some("native-1"),
    CLAUDE_CALLS.as_bytes(),
  );
  let result_only = b"{\"type\": \"result\", \"usage\": {\"input_tokens\": 5, \"cache_creation_input_tokens\": 0, \"cache_read_input_tokens\": 0, \"output_tokens\": 2}}\n";
  write_run(
    &home,
    "s1",
    "r2",
    "claude-main",
    Some("vendor/claude-model"),
    Some("native-2"),
    result_only,
  );
  write_run(
    &home,
    "s1",
    "r3",
    "claude-main",
    Some("vendor/claude-model"),
    Some("native-3"),
    CLAUDE_CALLS.as_bytes(),
  );
  let ledger_path = dir.path().join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(ledger_path.clone()).unwrap();
  mark_keep_whole(&ledger, &["r1".to_string(), "r3".to_string()]).unwrap();
  capture_round(&mut ledger, &config, &registry);
  assert_eq!(record_ids(&ledger_path), ["run:r1", "run:r2", "run:r3"]);

  Connection::open(&ledger_path)
    .unwrap()
    .execute("DELETE FROM ledger_meta WHERE key = 'keep_whole:r1'", [])
    .unwrap();
  let rebuilt = rebuild_run_records(&mut ledger, HOST, &config, &registry, &[]).unwrap();
  assert_eq!(rebuilt.split.split, ["r1"]);
  assert_eq!(rebuilt.split.kept_whole, ["r3"]);
  assert_eq!(rebuilt.split.zero_calls, ["r2"]);
  assert_eq!(record_ids(&ledger_path), ["call:r1/m1", "call:r1/m2", "run:r2", "run:r3"]);
}

/// A Claude Code run whose raw log rotated: its first message sits in the plain `.1` part, and the rest, with the result,
/// in the live log, compressed. The capture reads both parts and splits the run into its two calls.
#[test]
fn a_claude_code_run_whose_log_rotated_splits_across_its_parts() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = claude_fixture(&home);
  let rotated = r#"{"type": "assistant", "message": {"id": "m1", "model": "vendor/claude-model", "usage": {"input_tokens": 60, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 4, "output_tokens": 5}}}
"#;
  let live = r#"{"type": "assistant", "message": {"id": "m2", "model": "vendor/claude-model", "usage": {"input_tokens": 40, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 6, "output_tokens": 6}}}
{"type": "result", "usage": {"input_tokens": 100, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 10, "output_tokens": 20}}
"#;
  let run =
    write_run(&home, "s1", "r1", "claude-main", Some("vendor/claude-model"), Some("native-1"), b"");
  fs::write(run.with_file_name("agent.raw.ndjson.1"), rotated).unwrap();
  fs::remove_file(&run).unwrap();
  fs::write(
    run.with_file_name("agent.raw.ndjson.zst"),
    zstd::stream::encode_all(live.as_bytes(), 0).unwrap(),
  )
  .unwrap();
  let ledger_path = dir.path().join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(ledger_path.clone()).unwrap();
  capture_round(&mut ledger, &config, &registry);

  assert_eq!(record_ids(&ledger_path), ["call:r1/m1", "call:r1/m2"]);
  let rows = page_rows(&mut ledger);
  let claude: Vec<&LedgerRow> =
    rows.iter().filter(|row| row.model.ends_with("claude-model")).collect();
  assert_eq!(claude.len(), 1);
  assert_eq!(
    (claude[0].in_fresh.int(), claude[0].cache_read.int(), claude[0].output.int()),
    (100, 10, 20)
  );
}

#[test]
fn cut_run_is_revisited_after_only_its_metadata_changes() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = claude_fixture(&home);
  let metadata = r#"{"backend":"claude-main","model":"vendor/claude-model","started_at":"2026-01-10T08:00:00Z","native_session_id":"native-1","ended_at":null}"#;
  let partial = format!("{}\n", CLAUDE_TURNS.lines().next().unwrap());
  let raw = write_run_json(&home, "s1", "r1", metadata, partial.as_bytes());
  let ledger_path = dir.path().join("ledger.sqlite3");
  let mut ledger = UsageLedger::open(&ledger_path).unwrap();
  let old = format!("p2:{}", file_signature(&fs::metadata(&raw).unwrap()));
  ledger.record_file(HOST, raw.to_str().unwrap(), &old, &[]).unwrap();
  // While the run has not ended, no capture queries the usage table for run origins: with the table away, a query
  // would fail the call.
  let captured = ledger.captured_sigs(HOST).unwrap();
  let rename = |from: &str, to: &str| format!("ALTER TABLE {from} RENAME TO {to}");
  ledger.connection().execute_batch(&rename("usage", "usage_away")).unwrap();
  capture_runs(
    &mut ledger,
    HOST,
    &config.sessions_dir(),
    &config,
    &registry,
    &captured,
    &mut CapturePhases::start(),
  )
  .unwrap();
  ledger.connection().execute_batch(&rename("usage_away", "usage")).unwrap();
  capture_round(&mut ledger, &config, &registry);
  assert!(record_ids(&ledger_path).is_empty());
  fs::write(
    raw.with_file_name("metadata.json"),
    metadata.replace("null", r#""2026-01-10T09:00:00Z""#),
  )
  .unwrap();
  capture_round(&mut ledger, &config, &registry);
  assert_eq!(record_ids(&ledger_path), ["call:r1/m1"]);
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 0);
}

#[test]
fn old_devin_response_is_backed_up_and_replaced_once() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("devin-swe2", "devin", "vendor/swe-2"));
  let log = events(&[
    r#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"usage_update","_meta":{"cognition.ai/inputTokens":100,"cognition.ai/outputTokens":16,"cognition.ai/cachedReadTokens":90}}}}"#,
    r#"{"jsonrpc":"2.0","id":4,"result":{"usage":{"inputTokens":10,"outputTokens":2}}}"#,
  ]);
  let raw = write_run(&home, "s1", "r1", "devin-swe2", Some("vendor/swe-2"), None, &log);
  let mut ledger = UsageLedger::in_memory().unwrap();
  capture_round(&mut ledger, &config, &registry);
  let db = ledger.connection();
  db.execute("UPDATE usage SET output = 2", []).unwrap();
  db.execute("UPDATE captured_files SET sig = ?1", [file_signature(&fs::metadata(raw).unwrap())])
    .unwrap();
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 1);
  assert_eq!(count_of(&capture_round(&mut ledger, &config, &registry), "charlie-bot"), 0);
  let counts: (i64, i64, i64) = ledger.connection().query_row(
    "SELECT in_fresh, output, json_extract(usage_json, '$.output') FROM usage CROSS JOIN run_row_backup",
    [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
  assert_eq!(counts, (10, 16, 2));
  assert_eq!(crate::run_split::restore_runs(&ledger).unwrap(), 1);
  let restored: i64 =
    ledger.connection().query_row("SELECT output FROM usage", [], |row| row.get(0)).unwrap();
  assert_eq!(restored, 2);
}

/// The listing as one thread walks it, the reference for the threaded one.
fn one_thread_listing(
  sessions_dir: &Path,
  captured: &BTreeMap<String, String>,
) -> anyhow::Result<Vec<(PathBuf, String)>> {
  let mut logs = Vec::new();
  for session in super::subdirs(sessions_dir)?.unwrap_or_default() {
    for run in super::subdirs(&layout::runs_dir(&session))?.unwrap_or_default() {
      let path = run.join(RAW_LOG_NAME);
      if path.to_str().and_then(|key| captured.get(key)).is_some_and(|sig| archived(sig)) {
        continue;
      }
      if let Some(stamp) =
        RunStamp::read(&path).with_context(|| format!("statting {}", path.display()))?
      {
        logs.push((path, stamp.signature()));
      }
    }
  }
  Ok(logs)
}

fn assert_listing_matches_one_thread(sessions_dir: &Path, captured: &BTreeMap<String, String>) {
  let listed = super::run_logs(sessions_dir, captured, &mut CapturePhases::start()).map(|logs| {
    logs.into_iter().map(|(path, stamp)| (path, stamp.signature())).collect::<Vec<_>>()
  });
  match (listed, one_thread_listing(sessions_dir, captured)) {
    (Ok(listed), Ok(expected)) => assert_eq!(listed, expected),
    (Err(listed), Err(expected)) => assert_eq!(format!("{listed:#}"), format!("{expected:#}")),
    (listed, expected) => panic!("listed {listed:?}, one thread gives {expected:?}"),
  }
}

/// A tree past the size at which the walk splits across threads, with each kind of run log.
#[test]
fn threaded_run_listing_keeps_the_one_thread_order_and_first_error() {
  let dir = tempfile::tempdir().unwrap();
  let sessions = dir.path().join("sessions");
  let mut captured = BTreeMap::new();
  for session in 0..80 {
    let runs = layout::runs_dir(&sessions.join(format!("s{session}")));
    for kind in ["plain", "compressed", "missing", "compacted"] {
      let run = runs.join(kind);
      fs::create_dir_all(&run).unwrap();
      let raw = run.join(RAW_LOG_NAME);
      match kind {
        "plain" => fs::write(&raw, "{}").unwrap(),
        "missing" => {}
        _ => fs::write(charliebot_store::run_logs::compressed_path(&raw), "z").unwrap(),
      }
      if kind == "compacted" {
        captured.insert(raw.to_str().unwrap().to_string(), "p3:zst:seen".to_string());
      }
    }
  }
  assert_listing_matches_one_thread(&sessions, &captured);
  assert_eq!(one_thread_listing(&sessions, &captured).unwrap().len(), 160);

  let walked = super::subdirs(&sessions).unwrap().unwrap();
  // A raw log that links to itself fails its stat; a runs directory that is a file fails its listing.
  let break_stat = |session: &Path| {
    let raw = layout::runs_dir(session).join("missing").join(RAW_LOG_NAME);
    std::os::unix::fs::symlink(&raw, &raw).unwrap();
  };
  let break_listing = |session: &Path| {
    fs::remove_dir_all(layout::runs_dir(session)).unwrap();
    fs::write(layout::runs_dir(session), "").unwrap();
  };
  break_listing(&walked[70]);
  break_stat(&walked[75]);
  assert_listing_matches_one_thread(&sessions, &captured);
  break_stat(&walked[60]);
  break_stat(&walked[20]);
  assert_listing_matches_one_thread(&sessions, &captured);
  break_listing(&walked[5]);
  assert_listing_matches_one_thread(&sessions, &captured);
}

#[test]
fn the_phase_record_counts_the_listing_stats_and_disk_bytes() {
  let dir = tempfile::tempdir().unwrap();
  let runs = layout::runs_dir(&dir.path().join("sessions/s"));
  for run in ["plain", "missing"] {
    fs::create_dir_all(runs.join(run)).unwrap();
  }
  fs::write(runs.join("plain").join(RAW_LOG_NAME), "{}").unwrap();
  let recorded = RecordedEvents::default();
  let _guard = install_events(Arc::new(recorded.clone()));
  let mut phases = CapturePhases::start();
  super::run_logs(&dir.path().join("sessions"), &BTreeMap::new(), &mut phases).unwrap();
  drop(phases);
  let events = recorded.events();
  let record = events.iter().find(|event| event["message"] == "usage_capture_phases").unwrap();
  // One stat finds the plain log; the missing one is looked for in both its forms.
  assert_eq!(record["run_listing_stat_calls"], "3");
  assert!(record["run_listing_read_bytes"].parse::<u64>().is_ok());
}

#[test]
fn rotated_inferences_reach_the_page_and_backfill_once() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("devin-test", "devin", "model-a"));
  let update = |n| {
    json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{
    "sessionUpdate":"usage_update","_meta":{"cognition.ai/inputTokens":n,"cognition.ai/outputTokens":2}}}})
  };
  let log = format!("{}\n{}\n{}\n", update(20), update(30), update(30));
  let raw = write_run(&home, "s1", "r1", "devin-test", Some("model-a"), None, log.as_bytes());
  fs::write(raw.with_file_name("agent.raw.ndjson.1"), format!("{}\n", update(10))).unwrap();
  let mut ledger = UsageLedger::in_memory().unwrap();
  capture_round(&mut ledger, &config, &registry);
  let week = crate::calendar::Week::last_before("2026-11-03T20:00:00Z".parse().unwrap()).unwrap();
  let fresh = ledger.read_page(week, HOST).unwrap();
  assert_eq!(fresh.rows[0].calls, 3);
  let db = ledger.connection();
  db.execute("UPDATE usage SET calls=NULL", []).unwrap();
  assert_eq!(ledger.read_page(week, HOST).unwrap().rows[0].accounts[0].unknown_runs, 1);
  let before = ledger.read_page(week, HOST).unwrap();
  assert_eq!(before.usd, fresh.usd);
  assert_eq!(before.curves, fresh.curves);
  for expected in [1, 0] {
    let report = super::backfill_calls(&ledger, &config, &registry).unwrap();
    let totals = &serde_json::to_value(report).unwrap()["devin-test"];
    assert_eq!(totals, &json!({"filled":expected, "calls":3*expected, "left_null":0}));
    let restored = ledger.read_page(week, HOST).unwrap();
    assert_eq!(restored.rows, fresh.rows);
    assert_eq!(restored.usd, fresh.usd);
    assert_eq!(restored.curves, fresh.curves);
  }
  ledger.connection().execute("UPDATE usage SET calls=NULL,output=9", []).unwrap();
  for _ in 0..2 {
    let report = super::backfill_calls(&ledger, &config, &registry).unwrap();
    assert_eq!(serde_json::to_value(report).unwrap()["devin-test"]["left_null"], 1);
    assert_eq!(ledger.read_page(week, HOST).unwrap().rows[0].accounts[0].unknown_runs, 1);
    if raw.exists() {
      fs::remove_file(&raw).unwrap();
    }
  }
}

#[test]
fn only_claude_threads_count_distinct_assistant_ids_per_result() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("opencode-test", "opencode", "model-b"));
  let event = |id, model| json!({"type":"assistant","message":{"id":id,"model":model,"usage":{"input_tokens":1}}});
  let a = event("a", "model-a");
  let b = event("b", "model-a");
  let synthetic = event("c", charliebot_core::model_id::SYNTHETIC_MODEL);
  let result = result_line(TS_A, 20, 0, 4, 2);
  let log = format!("{a}\n{b}\n{a}\n{synthetic}\n{result}{a}\n{result}{}", session_line("sample"));
  for account in ["claude-main", "opencode-test", "codex-main"] {
    write_thread(&home, "s", account, Some((account, None)), log.as_bytes());
  }
  let mut ledger = UsageLedger::in_memory().unwrap();
  capture_round(&mut ledger, &config, &registry);
  let week = crate::calendar::Week::last_before("2026-11-03T20:00:00Z".parse().unwrap()).unwrap();
  let page = ledger.read_page(week, HOST).unwrap();
  assert_eq!(page.rows.len(), 3);
  for account in page.rows.iter().flat_map(|r| &r.accounts) {
    let expected = if account.name == "claude-main" { (3, 0) } else { (2, 2) };
    assert_eq!((account.calls, account.unknown_runs), expected);
  }
}

#[test]
fn backfill_goes_on_past_a_log_that_does_not_read() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("home");
  let (config, registry) = fixture_with(&home, &option("opencode-test", "opencode", "model-b"));
  let log = format!("{}{}", result_line(TS_A, 20, 0, 4, 2), session_line("sample"));
  // Sorted by path, the log that breaks comes before the one that stays good.
  let broken =
    write_thread(&home, "a", "opencode-test", Some(("opencode-test", None)), log.as_bytes());
  let event =
    json!({"type":"assistant","message":{"id":"m","model":"model-a","usage":{"input_tokens":1}}});
  let good = format!("{event}\n{log}");
  let claude =
    write_thread(&home, "b", "claude-main", Some(("claude-main", None)), good.as_bytes());
  let mut ledger = UsageLedger::in_memory().unwrap();
  capture_round(&mut ledger, &config, &registry);
  ledger.connection().execute("UPDATE usage SET calls=NULL", []).unwrap();
  fs::write(broken, "{\"type\": \"result\", \"usage\": 5}\n").unwrap();
  // Older Claude Code logs hold a 1-hour split that does not add up to their cache writes.
  let text = fs::read_to_string(&claude).unwrap();
  let split =
    "\"cache_creation\": {\"ephemeral_5m_input_tokens\": 9, \"ephemeral_1h_input_tokens\": 9}, ";
  fs::write(
    &claude,
    text.replace(
      "\"usage\": {\"input_tokens\": 20",
      &format!("\"usage\": {{{split}\"input_tokens\": 20"),
    ),
  )
  .unwrap();
  let report =
    serde_json::to_value(super::backfill_calls(&ledger, &config, &registry).unwrap()).unwrap();
  assert_eq!(report["claude-main"], json!({"filled":1, "calls":1, "left_null":0}));
  assert_eq!(report["opencode-test"], json!({"filled":0, "calls":0, "left_null":1}));
}
