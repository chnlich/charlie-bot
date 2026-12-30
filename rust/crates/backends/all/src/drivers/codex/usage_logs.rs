//! The Codex usage source's log side: the rollouts, their records, and the session ids they register.
//!
//! Record id: `codex-total:<root session id>:<total input>:<total cached>:<total output>`, one per `token_count` event.
//! The root is the rollout's first `session_meta` session id, which a whole fork tree shares. A forked copy of an
//! event therefore lands on the original event's id and counts once.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::text_repr::value_str;
use charliebot_services::usage::{
  QuotaAccount, RecordKind, UsageOps, UsageRecord, UsageSourceImpl, file_signature, timestamp_of,
};
use memchr::{memmem, memrchr};
use serde_json::{Map, Value};

use super::logins::{self, Login};
use super::rollout::{self, SESSION_META, TURN_CONTEXT, token_count_payload, walk_files};
use super::text::{count_or_zero, is_truthy, object_or_empty, text_of};
use super::usage_fields;
use super::usage_quota::CodexQuotaAccount;
use crate::shared::quota::PanelAccount;

/// The usage source's name: the ledger's source value and the usage page's card title.
pub const USAGE_SOURCE: &str = "Codex";

/// The ledger account of the default home; a listed login's records take its label.
const ACCOUNT: &str = "work (default)";

/// The byte markers of the record types this reader parses. A line without one is never parsed.
const MARKERS: [&[u8]; 3] = [b"\"session_meta\"", b"\"turn_context\"", b"\"token_count\""];

/// The `Codex` usage source: the rollouts under the default home and each `accounts.codex` home, with one quota
/// account per login.
pub struct CodexLogs {
  codex_home: PathBuf,
  /// The quota account of each login seen so far, so an account keeps its state while it stays in the config.
  quota: Mutex<HashMap<Login, Arc<dyn QuotaAccount>>>,
}

impl CodexLogs {
  pub fn new(codex_home: PathBuf) -> Self {
    Self { codex_home, quota: Mutex::new(HashMap::new()) }
  }

  fn log_paths(home: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let sessions = home.join(super::rollout::CODEX_SESSIONS_DIR_NAME);
    if !sessions.is_dir() {
      return Ok(Vec::new());
    }
    walk_files(&sessions, |name| name.ends_with(".jsonl"))
      .with_context(|| format!("listing codex logs under {}", sessions.display()))
  }
}

impl UsageSourceImpl for CodexLogs {
  fn ops(&self) -> UsageOps {
    UsageOps { logs: true, read: true, live_cli_sessions: true, quota_accounts: true }
  }

  fn logs(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let mut logs = Vec::new();
    for login in logins::all(cfg, &self.codex_home) {
      let account = if login.is_default() { ACCOUNT.to_string() } else { login.label };
      logs.extend(Self::log_paths(&login.home)?.into_iter().map(|path| (path, account.clone())));
    }
    Ok(logs)
  }

  fn read(
    &self,
    path: &Path,
    account: &str,
    _previous: Option<&str>,
  ) -> anyhow::Result<(String, Vec<UsageRecord>)> {
    // The home is the directory that holds the `sessions` tree the file sits in.
    let home = path
      .ancestors()
      .find(|ancestor| ancestor.ends_with(super::rollout::CODEX_SESSIONS_DIR_NAME))
      .and_then(Path::parent)
      .unwrap_or(&self.codex_home);
    read_rollout(home, path, account)
  }

  fn live_cli_sessions(&self, cfg: &CharlieBotConfig) -> anyhow::Result<HashSet<String>> {
    let mut sessions = HashSet::new();
    for login in logins::all(cfg, &self.codex_home) {
      for path in Self::log_paths(&login.home)? {
        sessions.insert(session_id(&path, &login.home)?);
      }
    }
    Ok(sessions)
  }

  fn quota_accounts(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> {
    let mut known = self.quota.lock().expect("the codex quota accounts are not poisoned");
    Ok(
      logins::all(cfg, &self.codex_home)
        .into_iter()
        .map(|login| {
          Arc::clone(known.entry(login).or_insert_with_key(|login| {
            Arc::new(PanelAccount(CodexQuotaAccount::for_login(&login.label, &login.home)))
          }))
        })
        .collect(),
    )
  }
}

/// The session a rollout registers: the thread id its name embeds, or the path relative to the codex home for any other
/// file name.
pub fn session_id(path: &Path, codex_home: &Path) -> anyhow::Result<String> {
  let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
  if let Some(thread_id) = rollout::rollout_thread_id(&name) {
    return Ok(thread_id);
  }
  let relative = path.strip_prefix(codex_home).with_context(|| {
    format!("{} is not under the codex home {}", path.display(), codex_home.display())
  })?;
  Ok(relative.to_string_lossy().into_owned())
}

/// One rollout's records and its `<mtime_ns>:<size>` signature, taken before the read.
///
/// A `token_count` event yields no record while its info is null or its `last_token_usage` is all zero: such an event
/// restates the previous one. A `token_count` event with no `session_meta` session id above it, or one that carries a
/// count without `total_token_usage`, is an error. The model in force comes from the `session_meta` and
/// `turn_context` lines, and the file's first model also covers a `token_count` event that precedes it.
fn read_rollout(
  codex_home: &Path,
  path: &Path,
  account: &str,
) -> anyhow::Result<(String, Vec<UsageRecord>)> {
  let metadata = fs::metadata(path).with_context(|| format!("statting {}", path.display()))?;
  let signature = file_signature(&metadata);
  let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
  let lines = marker_lines(&bytes)?;
  let session = session_id(path, codex_home)?;

  let mut model = None;
  let context_lines = lines.iter().filter(|line| is_context(line));
  for line in context_lines {
    if let Some(named) = payload_model(line)? {
      model = Some(named);
      break;
    }
  }
  let mut root = None;
  if let Some(line) = lines.iter().find(|line| text_of(line, "type") == Some(SESSION_META)) {
    root = payload_root(line)?;
  }
  let mut seen = HashSet::new();
  let mut records = Vec::new();
  for line in &lines {
    if is_context(line) {
      if let Some(named) = payload_model(line)? {
        model = Some(named);
      }
      if root.is_none() && text_of(line, "type") == Some(SESSION_META) {
        root = payload_root(line)?;
      }
      continue;
    }
    let Some(payload) = token_count_payload(line)? else {
      continue;
    };
    let root = root.as_deref().with_context(|| {
      format!("{}: token_count event with no session_meta session_id above it", path.display())
    })?;
    let info = object_or_empty(payload, "info")?;
    let last = object_or_empty(info, usage_fields::LAST_TOKEN_USAGE)?;
    let cached = count_or_zero(last, usage_fields::CACHED_INPUT_TOKENS)?;
    let fresh = count_or_zero(last, usage_fields::INPUT_TOKENS)? - cached;
    let output = count_or_zero(last, usage_fields::OUTPUT_TOKENS)?;
    if fresh == 0 && cached == 0 && output == 0 {
      continue;
    }
    let Some(total) = info.get(usage_fields::TOTAL_TOKEN_USAGE).and_then(Value::as_object) else {
      bail!("{}: token_count event without total_token_usage", path.display());
    };
    let total_in = count_or_zero(total, usage_fields::INPUT_TOKENS)?;
    let total_cached = count_or_zero(total, usage_fields::CACHED_INPUT_TOKENS)?;
    let total_out = count_or_zero(total, usage_fields::OUTPUT_TOKENS)?;
    // Within one file only the first record per id is kept.
    let record_id = format!("codex-total:{root}:{total_in}:{total_cached}:{total_out}");
    if !seen.insert(record_id.clone()) {
      continue;
    }
    records.push(UsageRecord {
      record_id,
      kind: RecordKind::Native,
      source: USAGE_SOURCE.to_string(),
      model: model.clone().unwrap_or_else(|| "unknown".to_string()),
      account: account.to_string(),
      ts: timestamp_of(line),
      in_fresh: fresh,
      cache_write: 0,
      cache_write_1h: Some(0),
      cache_read: cached,
      output,
      in_unsplit: 0,
      sessions: vec![session.clone()],
    });
  }
  Ok((signature, records))
}

/// The complete lines of `bytes` that carry a marker, parsed. A trailing fragment without its newline waits for a
/// later read. A line that does not parse is dropped. A valid JSON value that is not an object fails when read.
fn marker_lines(bytes: &[u8]) -> anyhow::Result<Vec<Map<String, Value>>> {
  let Some(last_newline) = memrchr(b'\n', bytes) else {
    return Ok(Vec::new());
  };
  let mut records = Vec::new();
  let matching_lines = bytes[..=last_newline]
    .split(|byte| *byte == b'\n')
    .filter(|line| MARKERS.iter().any(|marker| memmem::find(line, marker).is_some()));
  for line in matching_lines {
    match serde_json::from_slice::<Value>(line) {
      Ok(Value::Object(record)) => records.push(record),
      Ok(other) => anyhow::bail!("codex rollout marker line is not a JSON object: {other}"),
      Err(_) => {}
    }
  }
  Ok(records)
}

fn is_context(line: &Map<String, Value>) -> bool {
  matches!(text_of(line, "type"), Some(SESSION_META | TURN_CONTEXT))
}

/// The truthy `model` a record's payload names, as text.
fn payload_model(line: &Map<String, Value>) -> anyhow::Result<Option<String>> {
  let payload = object_or_empty(line, "payload")?;
  Ok(payload.get("model").filter(|model| is_truthy(*model)).map(value_str))
}

/// The `session_id` of a record's payload, as text, when it has one.
fn payload_root(line: &Map<String, Value>) -> anyhow::Result<Option<String>> {
  let payload = object_or_empty(line, "payload")?;
  Ok(payload.get("session_id").filter(|session_id| !session_id.is_null()).map(value_str))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn session_ids_come_from_the_rollout_name_or_the_relative_path() {
    let home = Path::new("/synthetic/home/.codex");
    let rollout = home.join(
      "sessions/2026/10/18/rollout-2026-10-18T10-00-00-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl",
    );
    assert_eq!(session_id(&rollout, home).unwrap(), "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
    assert_eq!(
      session_id(&home.join("sessions/other.jsonl"), home).unwrap(),
      "sessions/other.jsonl"
    );
  }

  #[test]
  fn marker_lines_skip_a_trailing_fragment_and_unmarked_lines() {
    let bytes = b"{\"type\":\"token_count\"}\n{\"type\":\"token_count\"\n{\"a\":1}\n{\"type\":\"turn_context\"}";
    let lines = marker_lines(bytes).unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["type"], "token_count");
  }

  #[test]
  fn a_marked_non_object_record_fails() {
    assert!(marker_lines(b"[\"token_count\"]\n").is_err());
  }
}
