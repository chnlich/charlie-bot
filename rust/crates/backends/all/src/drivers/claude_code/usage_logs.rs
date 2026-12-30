//! Claude Code's usage log, read for the "Claude Code" usage source.
//!
//! Each Claude login directory keeps its transcripts at `<config_dir>/projects/**/*.jsonl`, and every assistant line
//! carries `message.usage` and `message.model`. The login directories are the default `~/.claude` plus each
//! `accounts.claude` entry of the config.
//!
//! Record id: `claude:<message id, else requestId, else uuid>`, one per response. Claude Code replays history verbatim
//! on resume and fork, so a response dedupes on its id within a file. The record's session is the transcript's file
//! stem.
//!
//! The registry passes the loaded config to `logs`, so this source reads `accounts.claude` through that config.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use charliebot_core::model_id::SYNTHETIC_MODEL;
use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types::{
  USAGE_CACHE_CREATION_INPUT_TOKENS, USAGE_CACHE_READ_INPUT_TOKENS, USAGE_INPUT_TOKENS,
  USAGE_OUTPUT_TOKENS,
};
use charliebot_core::gemini_implicit_cache::implicit_cache_split;
use charliebot_core::home::CLAUDE_CONFIG_DIR_NAME;
use charliebot_core::text_repr::{is_truthy, value_str};
use charliebot_services::log_vanished::LogVanished;
use charliebot_services::usage::{
  CLAUDE_CODE_SOURCE, QuotaAccount, RecordKind, UsageOps, UsageRecord, UsageSourceImpl,
  cache_write_1h_split, file_signature, timestamp_of,
};
use memchr::memmem;
use serde_json::{Map, Value};
use walkdir::WalkDir;

use super::claude_accounts::ClaudeAccountState;
use super::login_dirs::{ClaudeHost, PROJECTS_DIR_NAME};
use super::usage_quota::{QuotaAccounts, QuotaHttp};
use crate::shared::usage_io;

/// The usage source's name: the ledger's source value and the usage page's card title.
pub const USAGE_SOURCE: &str = CLAUDE_CODE_SOURCE;

/// The byte marker of the lines this reader parses. A line without it is never parsed.
const MARKER: &[u8] = b"\"usage\"";

/// The `Claude Code` usage source: the transcripts of every login directory, with its quota accounts.
pub struct ClaudeLogs {
  host: ClaudeHost,
  quota: Arc<QuotaAccounts>,
}

impl ClaudeLogs {
  pub fn new(host: ClaudeHost, state: Arc<ClaudeAccountState>, http: Arc<QuotaHttp>) -> Self {
    Self::with_quota(host, Arc::new(QuotaAccounts::new(state, http)))
  }

  /// The source over quota accounts that another reader of the logins shares.
  pub(crate) fn with_quota(host: ClaudeHost, quota: Arc<QuotaAccounts>) -> Self {
    Self { host, quota }
  }

  /// The current config's login directories: the default one and every `accounts.claude` entry, sorted and deduplicated.
  fn login_dirs(&self, cfg: &CharlieBotConfig) -> Vec<PathBuf> {
    let mut dirs = BTreeSet::from([self.host.default_dir()]);
    for account in &cfg.accounts.claude {
      dirs.insert(self.host.expand(&account.config_dir));
    }
    dirs.into_iter().collect()
  }
}

impl UsageSourceImpl for ClaudeLogs {
  fn ops(&self) -> UsageOps {
    UsageOps { logs: true, read: true, live_cli_sessions: false, quota_accounts: true }
  }

  fn logs(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let mut logs = Vec::new();
    for (label, login_dir) in labeled_login_dirs(&self.login_dirs(cfg)) {
      for path in walk_jsonl(&login_dir.join(PROJECTS_DIR_NAME))? {
        logs.push((path, label.clone()));
      }
    }
    Ok(logs)
  }

  /// A transcript that a disk sweep deleted after the listing fails with [`LogVanished`]. This
  /// reader is the only one that returns it.
  fn read(
    &self,
    path: &Path,
    account: &str,
    _previous: Option<&str>,
  ) -> anyhow::Result<(String, Vec<UsageRecord>)> {
    read_transcript(path, account)
  }

  fn quota_accounts(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> {
    self.quota.derive(&self.host, cfg)
  }
}

/// The account label of a login directory: `work (default)` for `.claude`, else the name after `.claude-`.
fn account_label(dir: &Path) -> String {
  let name = dir.file_name().unwrap_or_default();
  if name == OsStr::new(CLAUDE_CONFIG_DIR_NAME) {
    return "work (default)".to_string();
  }
  let name = name.to_string_lossy();
  name.strip_prefix(".claude-").unwrap_or(&name).to_string()
}

/// The login directories that hold transcripts, by account label. Two directories with one label keep the later one,
/// in the position of the first.
fn labeled_login_dirs(dirs: &[PathBuf]) -> Vec<(String, PathBuf)> {
  let mut labeled: Vec<(String, PathBuf)> = Vec::new();
  let login_dirs = dirs.iter().filter(|dir| dir.join(PROJECTS_DIR_NAME).is_dir());
  for dir in login_dirs {
    let label = account_label(dir);
    match labeled.iter_mut().find(|(known, _)| *known == label) {
      Some((_, path)) => *path = dir.clone(),
      None => labeled.push((label, dir.clone())),
    }
  }
  labeled
}

/// Every `.jsonl` file under `root`. A directory is not a transcript, and a symlinked directory is
/// not entered (`ndjson.iter_jsonl_files`). A sidecar directory that a sweep removes after the
/// listing is skipped; a missing `root` fails.
fn walk_jsonl(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
  jsonl_files(WalkDir::new(root).follow_links(false))
    .with_context(|| format!("listing {}", root.display()))
}

/// The `.jsonl` files of `walk`, in walk order.
fn jsonl_files(walk: WalkDir) -> Result<Vec<PathBuf>, walkdir::Error> {
  usage_io::walk_files_tolerating_vanished(walk, |entry| {
    !entry.path().is_dir() && entry.file_name().to_string_lossy().ends_with(".jsonl")
  })
}

/// The stat or open of a listed transcript. NotFound means a disk sweep deleted the transcript
/// after the listing, so the read fails with `LogVanished`; any other error keeps its context.
fn listed<T>(path: &Path, step: &str, result: io::Result<T>) -> anyhow::Result<T> {
  match result {
    Ok(value) => Ok(value),
    Err(error) if error.kind() == ErrorKind::NotFound => {
      Err(LogVanished { path: path.to_path_buf() }.into())
    }
    Err(error) => Err(error).with_context(|| format!("{step} {}", path.display())),
  }
}

/// One transcript's records and its `<mtime_ns>:<size>` signature, taken before the read.
///
/// The file streams line by line. Only complete lines parse: a trailing fragment without its newline waits for a
/// later read. A marker line that does not parse is skipped. One that parses to a non-object fails the read.
pub fn read_transcript(path: &Path, account: &str) -> anyhow::Result<(String, Vec<UsageRecord>)> {
  let metadata = listed(path, "statting", fs::metadata(path))?;
  let signature = file_signature(&metadata);
  let session = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
  let mut reader = BufReader::new(listed(path, "opening", File::open(path))?);
  let mut seen = HashSet::new();
  let mut records = Vec::new();
  let mut raw = Vec::new();
  loop {
    raw.clear();
    let read =
      reader.read_until(b'\n', &mut raw).with_context(|| format!("reading {}", path.display()))?;
    if read == 0 || raw.last() != Some(&b'\n') {
      break;
    }
    if memmem::find(&raw, MARKER).is_none() {
      continue;
    }
    let Some(line) = parse_marker_line(&raw, path)? else {
      continue;
    };
    let Some(Value::Object(message)) = line.get("message") else {
      continue;
    };
    let Some(Value::Object(usage)) = message.get("usage") else {
      continue;
    };
    let Some(model) = message.get("model").filter(|model| is_truthy(*model)) else {
      continue;
    };
    let model = value_str(model);
    if model == SYNTHETIC_MODEL {
      continue;
    }
    let key = usage_key(message, &line);
    if !seen.insert(key.clone()) {
      continue;
    }
    let record_id = format!("claude:{key}");
    let ts = timestamp_of(&line);
    let explicit_write = usage_count(usage, USAGE_CACHE_CREATION_INPUT_TOKENS)?;
    let cache_read = usage_count(usage, USAGE_CACHE_READ_INPUT_TOKENS)?;
    let (in_fresh, cache_write) = implicit_cache_split(
      &model,
      &ts,
      usage_count(usage, USAGE_INPUT_TOKENS)?,
      explicit_write,
      cache_read,
    )
    .with_context(|| format!("{record_id} ({model}): its usage time {ts:?} is not RFC 3339"))?;
    records.push(UsageRecord {
      cache_write_1h: cache_write_1h_split(usage, explicit_write, &record_id)?,
      record_id,
      kind: RecordKind::Native,
      source: USAGE_SOURCE.to_string(),
      model,
      account: account.to_string(),
      ts,
      in_fresh,
      cache_write,
      cache_read,
      output: usage_count(usage, USAGE_OUTPUT_TOKENS)?,
      in_unsplit: 0,
      sessions: vec![session.clone()],
    });
  }
  Ok((signature, records))
}

/// The JSON object a marker line holds. A line that does not parse is skipped with a debug event.
fn parse_marker_line(raw: &[u8], path: &Path) -> anyhow::Result<Option<Map<String, Value>>> {
  // Invalid UTF-8 decodes with replacement characters.
  let text = String::from_utf8_lossy(raw);
  match serde_json::from_str::<Value>(&text) {
    Ok(Value::Object(line)) => Ok(Some(line)),
    Ok(other) => bail!("{}: a marker line is not a JSON object: {other}", path.display()),
    Err(error) => {
      tracing::debug!(
        target: AGENTS_LOG_TARGET,
        path = %path.display(),
        error = %error,
        "claude_transcript_parse_skip"
      );
      Ok(None)
    }
  }
}

/// The response's key: the first truthy one of the message id, the line's `requestId` and its `uuid`. When none is
/// truthy, the key is the line's `uuid` as text, or `None` when the line has no `uuid`.
fn usage_key(message: &Map<String, Value>, line: &Map<String, Value>) -> String {
  let candidates: [Option<&Value>; 3] =
    [message.get("id"), line.get("requestId"), line.get("uuid")];
  match candidates.into_iter().flatten().find(|value| is_truthy(*value)) {
    Some(value) => value_str(value),
    None => line.get("uuid").map_or_else(|| "None".to_string(), value_str),
  }
}

/// A count field: a missing or falsy value is 0, and a truthy one must be an integer.
fn usage_count(usage: &Map<String, Value>, key: &str) -> anyhow::Result<i64> {
  match usage.get(key) {
    Some(value) if is_truthy(value) => {
      value.as_i64().with_context(|| format!("usage {key} is not an integer: {value}"))
    }
    Some(_) | None => Ok(0),
  }
}

#[cfg(test)]
mod tests {
  use std::fs::OpenOptions;
  use std::io::Write;
  use std::sync::atomic::{AtomicBool, Ordering};

  use super::*;

  fn message_line(id: &str, model: &str, timestamp: &str, input: i64, output: i64) -> String {
    format!(
      "{{\"message\":{{\"id\":\"{id}\",\"model\":\"{model}\",\"usage\":{{\"input_tokens\":{input},\
       \"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":{output}}}}},\
       \"requestId\":\"req-{id}\",\"uuid\":\"u-{id}\",\"timestamp\":\"{timestamp}\"}}\n"
    )
  }

  fn write_lines(path: &Path, lines: &[String]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, lines.concat()).unwrap();
  }

  fn gemini_line(
    id: &str,
    timestamp: &str,
    input: i64,
    cache_write: i64,
    cache_read: i64,
  ) -> String {
    format!(
      "{{\"message\":{{\"id\":\"{id}\",\"model\":\"gemini-4-neon\",\"usage\":{{\"input_tokens\":{input},\
       \"cache_creation_input_tokens\":{cache_write},\"cache_read_input_tokens\":{cache_read},\
       \"output_tokens\":1}}}},\"requestId\":\"req-{id}\",\"uuid\":\"u-{id}\",\"timestamp\":\"{timestamp}\"}}\n"
    )
  }

  #[test]
  fn a_gemini_4_response_before_the_cutover_keeps_its_input_fresh() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("projects/rel/sess1/sess1.jsonl");
    write_lines(&path, &[gemini_line("g1", "2027-01-11T23:59:59Z", 1000, 0, 3096)]);
    let (_, records) = read_transcript(&path, "work (default)").unwrap();
    assert_eq!((records[0].in_fresh, records[0].cache_write), (1000, 0));
    assert_eq!(records[0].cache_read, 3096);
  }

  #[test]
  fn a_gemini_4_response_from_the_cutover_moves_a_cacheable_prompt_into_cache_write() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("projects/rel/sess1/sess1.jsonl");
    write_lines(
      &path,
      &[
        // A 4096-token prompt: 1000 uncached input plus 3096 cached.
        gemini_line("g1", "2027-01-12T00:00:00Z", 1000, 0, 3096),
        // A 1000-token prompt is under the floor, so its input stays fresh.
        gemini_line("g2", "2027-01-12T00:00:01Z", 1000, 0, 0),
      ],
    );
    let (_, records) = read_transcript(&path, "work (default)").unwrap();
    assert_eq!((records[0].in_fresh, records[0].cache_write), (0, 1000));
    assert_eq!(records[0].cache_read, 3096);
    assert_eq!((records[1].in_fresh, records[1].cache_write), (1000, 0));
  }

  #[test]
  fn a_gemini_4_explicit_cache_write_is_recorded_as_written() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("projects/rel/sess1/sess1.jsonl");
    write_lines(&path, &[gemini_line("g1", "2027-01-12T00:00:00Z", 1000, 500, 0)]);
    let (_, records) = read_transcript(&path, "work (default)").unwrap();
    assert_eq!((records[0].in_fresh, records[0].cache_write), (1000, 500));
  }

  #[test]
  fn replays_synthetic_and_unusable_lines_are_skipped_and_a_response_counts_once() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("projects/rel/sess1/sess1.jsonl");
    write_lines(
      &path,
      &[
        message_line("m1", "claude-opus-5-5", "2024-01-01T00:00:00Z", 100, 30),
        message_line("m1", "claude-opus-5-5", "2024-01-01T00:00:00Z", 100, 30),
        message_line("s1", "<synthetic>", "2024-01-01T00:00:01Z", 9, 9),
        "{\"message\":{\"id\":\"n1\",\"model\":\"\",\"usage\":{\"input_tokens\":5}}}\n".to_string(),
        "{\"message\":{\"id\":\"n2\",\"model\":\"claude-opus-5-5\"}}\n".to_string(),
        "{\"usage\": \"not a message\"\n".to_string(),
        message_line("m2", "claude-opus-5-5", "2024-01-02T00:00:00Z", 7, 3),
      ],
    );
    let mut trailing = OpenOptions::new().append(true).open(&path).unwrap();
    trailing.write_all(b"{\"message\":{\"id\":\"m3\",\"usage\":{\"input_tokens\":1}}}").unwrap();

    let (signature, records) = read_transcript(&path, "work (default)").unwrap();

    let metadata = fs::metadata(&path).unwrap();
    assert_eq!(signature, file_signature(&metadata));
    let ids: Vec<&str> = records.iter().map(|record| record.record_id.as_str()).collect();
    assert_eq!(ids, ["claude:m1", "claude:m2"]);
    assert_eq!(records[0].in_fresh, 100);
    assert_eq!(records[0].output, 30);
    assert_eq!(records[0].kind, RecordKind::Native);
    assert_eq!(records[0].source, "Claude Code");
    assert_eq!(records[0].account, "work (default)");
    assert_eq!(records[0].sessions, vec!["sess1".to_string()]);
    assert_eq!(records[1].ts, "2024-01-02T00:00:00Z");
  }

  #[test]
  fn a_resumed_transcript_reads_whole_and_its_signature_moves() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("projects/rel/sess1/sess1.jsonl");
    write_lines(&path, &[message_line("m1", "claude-opus-5-5", "2024-01-01T00:00:00Z", 10, 5)]);
    let (previous, first) = read_transcript(&path, "work (default)").unwrap();
    assert_eq!(first.len(), 1);

    let mut resumed = OpenOptions::new().append(true).open(&path).unwrap();
    resumed
      .write_all(message_line("m1", "claude-opus-5-5", "2024-01-01T00:00:00Z", 10, 5).as_bytes())
      .unwrap();
    resumed
      .write_all(message_line("m2", "claude-opus-5-5", "2024-01-02T00:00:00Z", 3, 3).as_bytes())
      .unwrap();
    drop(resumed);

    let (signature, records) = read_transcript(&path, "work (default)").unwrap();
    assert_ne!(signature, previous);
    let ids: Vec<&str> = records.iter().map(|record| record.record_id.as_str()).collect();
    assert_eq!(ids, ["claude:m1", "claude:m2"]);
  }

  #[test]
  fn a_marker_line_that_is_not_an_object_fails_the_read() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("bad.jsonl");
    fs::write(&path, "[\"usage\"]\n").unwrap();
    assert!(read_transcript(&path, "work (default)").is_err());
  }

  #[test]
  fn a_transcript_deleted_after_its_listing_is_vanished_and_the_others_read() {
    let root = tempfile::tempdir().unwrap();
    let projects = root.path().join("projects");
    let gone = projects.join("rel/gone/gone.jsonl");
    let kept = projects.join("rel/kept/kept.jsonl");
    write_lines(&gone, &[message_line("g1", "claude-opus-5-5", "2024-01-01T00:00:00Z", 100, 30)]);
    write_lines(&kept, &[message_line("k1", "claude-opus-5-5", "2024-01-02T00:00:00Z", 7, 3)]);
    assert_eq!(walk_jsonl(&projects).unwrap().len(), 2);
    fs::remove_file(&gone).unwrap();

    let error = read_transcript(&gone, "work (default)").unwrap_err();
    assert!(error.downcast_ref::<LogVanished>().is_some(), "{error:#}");
    let (_, records) = read_transcript(&kept, "work (default)").unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(
      (records[0].record_id.as_str(), records[0].in_fresh, records[0].output),
      ("claude:k1", 7, 3)
    );
  }

  #[test]
  fn a_read_that_fails_for_another_reason_is_not_vanished() {
    // A directory opens, and its read fails with EISDIR: an IO error that is not NotFound.
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("projects/as-dir.jsonl");
    fs::create_dir_all(&path).unwrap();
    let error = read_transcript(&path, "work (default)").unwrap_err();
    assert!(error.downcast_ref::<LogVanished>().is_none(), "{error:#}");
    let io_kind =
      error.chain().find_map(|cause| cause.downcast_ref::<io::Error>()).map(io::Error::kind);
    assert_eq!(io_kind, Some(ErrorKind::IsADirectory));
  }

  #[test]
  fn a_sidecar_directory_a_sweep_removes_after_the_listing_is_skipped() {
    let root = tempfile::tempdir().unwrap();
    let projects = root.path().join("projects");
    let kept = projects.join("rel/s1.jsonl");
    let sidecar = projects.join("rel/s1");
    write_lines(&kept, &[message_line("k1", "claude-opus-5-5", "2024-01-02T00:00:00Z", 7, 3)]);
    write_lines(
      &sidecar.join("subagents/agent.jsonl"),
      &[message_line("a1", "claude-opus-5-5", "2024-01-03T00:00:00Z", 5, 1)],
    );
    // `sort_by` reads a directory's children before it yields any of them. Its comparator therefore
    // runs after the listing of `rel` and before the walk descends into the sidecar. It removes the
    // sidecar there.
    let swept = AtomicBool::new(false);
    let walk = WalkDir::new(&projects).follow_links(false).sort_by(move |_, _| {
      if !swept.swap(true, Ordering::SeqCst) {
        fs::remove_dir_all(&sidecar).unwrap();
      }
      std::cmp::Ordering::Equal
    });
    assert_eq!(jsonl_files(walk).unwrap(), vec![kept]);
  }

  #[test]
  fn a_listing_root_that_is_missing_still_fails() {
    let root = tempfile::tempdir().unwrap();
    let error = walk_jsonl(&root.path().join("projects")).unwrap_err();
    assert!(format!("{error:#}").starts_with("listing "), "{error:#}");
  }

  #[test]
  fn login_directories_are_labelled_and_a_shared_label_keeps_the_later_directory() {
    let root = tempfile::tempdir().unwrap();
    let default = root.path().join(".claude");
    let ext = root.path().join(".claude-ext-1");
    let shared = root.path().join("accounts/ext-1");
    for dir in [&default, &ext, &shared] {
      fs::create_dir_all(dir.join("projects")).unwrap();
    }
    let mut dirs = vec![default.clone(), ext.clone(), shared.clone()];
    dirs.sort();

    assert_eq!(
      labeled_login_dirs(&dirs),
      vec![("work (default)".to_string(), default), ("ext-1".to_string(), shared)]
    );
  }

  #[test]
  fn logs_read_current_login_directories_without_a_quota_or_sweep_call() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("profile");
    let worktrees = root.path().join("worktrees");
    let default_dir = root.path().join(".claude");
    let first_dir = root.path().join(".claude-ext-1");
    let second_dir = root.path().join(".claude-ext-2");
    for dir in [&default_dir, &first_dir, &second_dir] {
      fs::create_dir_all(dir.join("projects")).unwrap();
      fs::write(dir.join("projects/session.jsonl"), "synthetic\n").unwrap();
    }
    let host =
      ClaudeHost { home: root.path().to_path_buf(), claude_config_dir: default_dir.clone() };
    let initial_cfg =
      super::super::test_support::load_config(&profile, &[("ext-1", &first_dir)], &worktrees);
    let source = ClaudeLogs::new(
      host,
      Arc::new(ClaudeAccountState::new()),
      Arc::new(super::super::test_support::quota_http()),
    );

    assert!(!root.path().join(charliebot_core::config::CONFIG_FILENAME).exists());
    let initial = source.logs(&initial_cfg).unwrap();
    assert_eq!(initial.len(), 2);
    assert!(
      initial.contains(&(default_dir.join("projects/session.jsonl"), "work (default)".to_string()))
    );
    assert!(initial.contains(&(first_dir.join("projects/session.jsonl"), "ext-1".to_string())));

    let refreshed_cfg =
      super::super::test_support::load_config(&profile, &[("ext-2", &second_dir)], &worktrees);
    let refreshed = source.logs(&refreshed_cfg).unwrap();
    assert_eq!(refreshed.len(), 2);
    assert!(
      refreshed
        .contains(&(default_dir.join("projects/session.jsonl"), "work (default)".to_string()))
    );
    assert!(refreshed.contains(&(second_dir.join("projects/session.jsonl"), "ext-2".to_string())));
  }

  #[test]
  fn usage_keys_follow_the_or_chain() {
    let message: Map<String, Value> = serde_json::from_str(r#"{"id": ""}"#).unwrap();
    let line: Map<String, Value> =
      serde_json::from_str(r#"{"requestId": "r1", "uuid": "u1"}"#).unwrap();
    assert_eq!(usage_key(&message, &line), "r1");
    let bare: Map<String, Value> = serde_json::from_str(r#"{"uuid": 0}"#).unwrap();
    assert_eq!(usage_key(&message, &bare), "0");
    let empty: Map<String, Value> = Map::new();
    assert_eq!(usage_key(&message, &empty), "None");
  }
}
