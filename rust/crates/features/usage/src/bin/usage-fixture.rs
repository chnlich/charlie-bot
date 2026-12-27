use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, anyhow, bail};
use charliebot_core::backend_types;
use charliebot_core::config::{self, CharlieBotConfig, ConfigSchema};
use charliebot_services::usage::{
  NativeCacheRead, NativeInput, NativeScope, RecordKind, SNAPSHOT_CACHE_READ_TOKENS,
  SNAPSHOT_CACHE_WRITE_TOKENS, UsageOps, UsageRecord, UsageSource, UsageSourceImpl,
};
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_usage_page::{LedgerRow, UsageLedger, capture_usage};
use serde_json::{Value, json};

struct FixtureSource {
  codex_rule: bool,
}

impl UsageSourceImpl for FixtureSource {
  fn ops(&self) -> UsageOps {
    UsageOps { logs: true, read: true, live_cli_sessions: self.codex_rule, quota_accounts: false }
  }

  fn logs(&self, _config: &CharlieBotConfig) -> anyhow::Result<Vec<(PathBuf, String)>> {
    Ok(Vec::new())
  }

  fn read(
    &self,
    path: &Path,
    _account: &str,
    _previous: Option<&str>,
  ) -> anyhow::Result<(String, Vec<UsageRecord>)> {
    bail!("fixture source has no log files: {}", path.display())
  }

  fn live_cli_sessions(&self, _config: &CharlieBotConfig) -> anyhow::Result<HashSet<String>> {
    if !self.codex_rule {
      bail!("fixture source does not declare live_cli_sessions");
    }
    let path = env::var_os("FIXTURE_LIVE_SESSIONS")
      .map(PathBuf::from)
      .ok_or_else(|| anyhow!("FIXTURE_LIVE_SESSIONS is required"))?;
    let content =
      fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(content.lines().map(str::to_string).collect())
  }
}

fn register_fixture_sources(registry: &mut RuntimeHooks) -> Result<(), HookError> {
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
  registry.attribute_backend_type(backend_types::CHARLIE_CODE, "CLC")?;
  registry.usage_source(UsageSource {
    name: "Codex",
    id_prefixes: &["codex-"],
    ids_by_config: false,
    run_logs_only: false,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: Some(Arc::new(FixtureSource { codex_rule: true })),
  })?;
  registry.attribute_backend_type(backend_types::CODEX, "Codex")?;
  registry.usage_source(UsageSource {
    name: "Claude Code",
    id_prefixes: &["claude-"],
    ids_by_config: false,
    run_logs_only: false,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: Some(Arc::new(FixtureSource { codex_rule: false })),
  })?;
  registry.attribute_backend_type(backend_types::CC_CLAUDE, "Claude Code")?;
  Ok(())
}

fn main() -> anyhow::Result<()> {
  charliebot_core::config::source::set_config_star_evaluator(charliebot_config_star::evaluate);
  let mut args = env::args_os().skip(1);
  let command = args
    .next()
    .ok_or_else(|| anyhow!("usage: usage-fixture <open|fill|capture|rows> <path> [ledger]"))?;
  let command = command.to_str().ok_or_else(|| anyhow!("command is not UTF-8"))?;
  let path = args.next().map(PathBuf::from).ok_or_else(|| anyhow!("a path is required"))?;
  match command {
    "open" => UsageLedger::open(path)?.close()?,
    "fill" => fill_ledger(&path)?,
    "capture" => {
      let ledger_path =
        args.next().map(PathBuf::from).ok_or_else(|| anyhow!("capture requires a ledger path"))?;
      let value = capture(&path, &ledger_path)?;
      println!("{}", serde_json::to_string(&value)?);
    }
    "rows" => {
      let mut ledger = UsageLedger::open(path)?;
      let (rows, starts) = ledger.model_rows_with_native_starts()?;
      let value = rows_value(rows, starts);
      println!("{}", serde_json::to_string(&value)?);
    }
    _ => bail!("unknown command {command:?}"),
  }
  Ok(())
}

fn fill_ledger(path: &Path) -> anyhow::Result<()> {
  let mut ledger = UsageLedger::open(path)?;
  ledger.record_file(
    "fixture-host",
    "/home/fixture/sessions/native/log.jsonl",
    "native-sig",
    &[UsageRecord {
      record_id: "native-call".to_string(),
      kind: RecordKind::Native,
      source: "Codex".to_string(),
      model: "gpt-fixture".to_string(),
      account: "fixture-codex".to_string(),
      ts: "2026-10-18T10:00:00+00:00".to_string(),
      in_fresh: 11,
      cache_write: 0,
      cache_read: 2,
      in_unsplit: 0,
      output: 5,
      cache_write_1h: Some(0),
      sessions: vec!["fixture-session".to_string()],
    }],
  )?;
  ledger.record_file(
    "fixture-host",
    "/home/fixture/sessions/fallback/log.jsonl",
    "fallback-sig",
    &[UsageRecord {
      record_id: "fallback-call".to_string(),
      kind: RecordKind::Fallback,
      source: "Claude Code".to_string(),
      model: "claude-fixture".to_string(),
      account: "fixture-claude".to_string(),
      ts: "2026-10-17T10:00:00+00:00".to_string(),
      in_fresh: 7,
      cache_write: 3,
      cache_read: 1,
      in_unsplit: 0,
      output: 4,
      cache_write_1h: None,
      sessions: vec!["fallback-session".to_string()],
    }],
  )?;
  ledger.mark_capture_finished("fixture-host")?;
  Ok(())
}

fn capture(home: &Path, ledger_path: &Path) -> anyhow::Result<Value> {
  let schema = ConfigSchema {
    sections: Vec::new(),
    legacy_keys: Vec::new(),
    backend_types: vec![
      backend_types::CHARLIE_CODE,
      backend_types::CODEX,
      backend_types::CC_CLAUDE,
    ],
  };
  let config = config::load_config(home, &schema)?;
  let mut registry = RuntimeHooks::new();
  register_fixture_sources(&mut registry)?;
  registry.add_page_package("usage-fixture")?;
  let mut ledger = UsageLedger::open(ledger_path)?;
  let sources =
    capture_usage(&mut ledger, "fixture-host", &config.sessions_dir(), &config, &registry)?;
  let (rows, starts) = ledger.model_rows_with_native_starts()?;
  Ok(json!({"sources": sources, "rows": rows_value(rows, starts)}))
}

fn rows_value(rows: Vec<LedgerRow>, starts: BTreeMap<String, String>) -> Value {
  let rows = rows
    .into_iter()
    .map(|row| {
      let accounts = row
        .accounts
        .into_iter()
        .map(|account| {
          json!({
            "name": account.name,
            "calls": account.calls,
            "output": Value::from(account.output),
            "total": Value::from(account.total),
          })
        })
        .collect::<Vec<_>>();
      json!({
        "source": row.source,
        "model": row.model,
        "in_fresh": Value::from(row.in_fresh),
        (SNAPSHOT_CACHE_WRITE_TOKENS): Value::from(row.cache_write),
        (SNAPSHOT_CACHE_READ_TOKENS): Value::from(row.cache_read),
        "in_unsplit": Value::from(row.in_unsplit),
        "output": Value::from(row.output),
        "calls": row.calls,
        "total": Value::from(row.total),
        "first": row.first,
        "last": row.last,
        "fallback_calls": row.fallback_calls,
        "fallback_output": Value::from(row.fallback_output),
        "accounts": accounts,
      })
    })
    .collect::<Vec<_>>();
  json!({"rows": rows, "native_starts": starts})
}
