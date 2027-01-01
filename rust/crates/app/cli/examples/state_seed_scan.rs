//! `state_seed_scan`: the measurement behind seeding the server's session lists from `state.sqlite3`.
//!
//! generate <dir> [session_sizes.txt] [run_sizes.txt]
//!     Write `<dir>/state.sqlite3` and `<dir>/sessions/<id>/metadata.json` in the live shape: one session row
//!     per id whose `doc` is the exact bytes of its `metadata.json`, sized by the given lists (one document byte
//!     length per line, in row order) or, without them, by a fixed synthesis of the live quantiles; run rows of
//!     about 1.5 KB each across the sessions. The database ends checkpointed, `user_version` 1.
//!
//! measure <dir> [runs]
//!     Time four passes `runs` times warm and `runs` times cold — a cold run first drops the file's pages from
//!     the page cache with `posix_fadvise` on that file only — and print one JSON summary:
//!     (a) `stream_sessions` with `doc`, alone and with each doc parsed by `SessionMetadata::from_json`, the parse
//!     the metadata cache pays; (b) `stream_sessions` without `doc`; (c) today's read of the same `metadata.json` files
//!     through `read_session_metadata` over `parallel_walk` workers, the listing check's own shape (directory
//!     listing, one stat and one typed read per file).

use std::convert::Infallible;
use std::fs;
use std::os::fd::AsFd;
use std::path::Path;
use std::time::Instant;

use anyhow::Context as _;
use charliebot_core::parallel_walk;
use charliebot_state_db::{
  FileMark, OpenOptions, RunRow, SessionRow, StateDb, USER_VERSION, stream_sessions,
};
use charliebot_store::metadata::{SessionMetadata, read_session_metadata};
use nix::fcntl::{PosixFadviseAdvice, posix_fadvise};
use serde_json::{Map, Value, json};

/// The corpus size when no size lists are given: the live counts rounded.
const FALLBACK_SESSIONS: usize = 44_600;
const FALLBACK_RUNS: usize = 187_000;
/// Sessions per write job during generation.
const GENERATE_BATCH: usize = 800;

fn main() -> anyhow::Result<()> {
  let args: Vec<String> = std::env::args().collect();
  match args.get(1).map(String::as_str) {
    Some("generate") if args.len() >= 3 => {
      generate(Path::new(&args[2]), args.get(3).map(Path::new), args.get(4).map(Path::new))
    }
    Some("measure") if args.len() >= 3 => {
      let runs = args.get(3).map_or(5, |s| s.parse().unwrap_or(5)).max(1);
      measure(Path::new(&args[2]), runs)
    }
    _ => anyhow::bail!(
      "usage: state_seed_scan generate <dir> [session_sizes.txt] [run_sizes.txt] | measure <dir> [runs]"
    ),
  }
}

fn generate(
  dir: &Path,
  session_sizes_path: Option<&Path>,
  run_sizes_path: Option<&Path>,
) -> anyhow::Result<()> {
  let session_sizes = match session_sizes_path {
    Some(path) => read_sizes(path)?,
    None => (0..FALLBACK_SESSIONS).map(|i| synth_size(i as u64, true)).collect::<Vec<_>>(),
  };
  let run_sizes = match run_sizes_path {
    Some(path) => read_sizes(path)?,
    None => (0..FALLBACK_RUNS).map(|i| synth_size(i as u64, false)).collect::<Vec<_>>(),
  };
  let sessions = session_sizes.len();
  let runs = run_sizes.len();
  anyhow::ensure!(sessions > 0 && runs > 0, "the size lists are empty");
  // Session `i` owns run indices `[run_start(i), run_start(i) + run_count(i))`: `base` runs each, the first
  // `extra` sessions one more, so the ranges stay contiguous.
  let base = runs / sessions;
  let extra = runs % sessions;
  let run_start = move |i: usize| base * i + i.min(extra);
  let run_count = move |i: usize| base + usize::from(i < extra);

  let sessions_dir = dir.join("sessions");
  fs::create_dir_all(&sessions_dir)?;
  let db_path = dir.join("state.sqlite3");
  let session_sizes = std::sync::Arc::new(session_sizes);
  let run_sizes = std::sync::Arc::new(run_sizes);
  let db = StateDb::open(&db_path, OpenOptions::default())?;
  let mut first = 0;
  while first < sessions {
    let last = (first + GENERATE_BATCH).min(sessions);
    let ss = std::sync::Arc::clone(&session_sizes);
    let rs = std::sync::Arc::clone(&run_sizes);
    db.write(move |tx| {
      for i in first..last {
        let id = session_id(i);
        let doc = session_doc(&id, i, ss[i] as usize);
        let doc_len = doc.len() as u64;
        let mut row = SessionRow::new(id.clone(), doc, session_facts(i));
        row.meta_sig = Some(FileMark::agreed(doc_len, mark_time(i)));
        row.log_sig =
          Some(FileMark::agreed(4096 + (i % 9000) as u64, mark_time(i).wrapping_add(1)));
        row.runs_sig =
          Some(FileMark::agreed(64 * run_count(i) as u64, mark_time(i).wrapping_add(2)));
        tx.upsert_session(&row)?;
        for (seq, r) in (run_start(i)..run_start(i) + run_count(i)).enumerate() {
          let rid = run_id(r);
          let rdoc = run_doc(&rid, &id, r, rs[r] as usize);
          let rdoc_len = rdoc.len() as u64;
          let mut rrow = RunRow::new(rid, id.clone(), rdoc, run_facts(r, seq));
          rrow.file_sig = Some(FileMark::agreed(rdoc_len, mark_time(r)));
          tx.upsert_run(&rrow)?;
        }
      }
      Ok(())
    })?;
    eprintln!("state_seed_scan: wrote sessions {first}..{last}");
    first = last;
  }
  db.set_user_version(USER_VERSION)?;
  db.close()?;
  drop(db);
  // One clean file for the measurement: fold the WAL back and drop the side files.
  {
    let conn = rusqlite::Connection::open(&db_path).context("reopen the generated database")?;
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").context("checkpoint")?;
  }
  // The `metadata.json` files the file-side pass reads; each is the row's `doc` byte for byte.
  let metas = (0..sessions).collect::<Vec<_>>();
  let ss = std::sync::Arc::clone(&session_sizes);
  let written = parallel_walk::map(&metas, |&i| -> std::io::Result<()> {
    let id = session_id(i);
    let dir = sessions_dir.join(&id);
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("metadata.json"), session_doc(&id, i, ss[i] as usize))
  });
  for result in written {
    result.context("write metadata.json")?;
  }
  println!(
    "{}",
    json!({
      "dir": dir.display().to_string(),
      "sessions": sessions,
      "runs": runs,
      "db_bytes": fs::metadata(&db_path)?.len(),
      "session_doc_bytes": session_sizes.iter().sum::<u64>(),
      "run_doc_bytes": run_sizes.iter().sum::<u64>(),
    })
  );
  Ok(())
}

#[derive(Default)]
struct ScanStats {
  rows: u64,
  id_bytes: u64,
  doc_bytes: u64,
  parsed: u64,
  empty: u64,
  errors: u64,
  error: Option<String>,
}

impl ScanStats {
  fn json(&self) -> Value {
    json!({
      "rows": self.rows,
      "id_bytes": self.id_bytes,
      "doc_bytes": self.doc_bytes,
      "parsed": self.parsed,
      "empty": self.empty,
      "errors": self.errors,
      "error": self.error,
    })
  }
}

struct Cell {
  name: &'static str,
  warm: Vec<f64>,
  cold: Vec<f64>,
  stats: ScanStats,
}

impl Cell {
  fn json(&self) -> Value {
    let (warm_best, warm_median) = best_median(&self.warm);
    let (cold_best, cold_median) = best_median(&self.cold);
    json!({
      "name": self.name,
      "warm": {"runs": self.warm, "best": warm_best, "median": warm_median},
      "cold": {"runs": self.cold, "best": cold_best, "median": cold_median},
      "stats": self.stats.json(),
    })
  }
}

fn measure(dir: &Path, runs: usize) -> anyhow::Result<()> {
  let db_path = dir.join("state.sqlite3");
  let sessions_dir = dir.join("sessions");
  anyhow::ensure!(db_path.is_file(), "no database at {}", db_path.display());
  anyhow::ensure!(sessions_dir.is_dir(), "no sessions dir at {}", sessions_dir.display());

  let cells = [
    measure_cell("a_doc", runs, &|| drop_db_cache(&db_path), &|| scan_db(&db_path, true, false)),
    measure_cell("a_doc_and_parse", runs, &|| drop_db_cache(&db_path), &|| {
      scan_db(&db_path, true, true)
    }),
    measure_cell("b_state_marks_only", runs, &|| drop_db_cache(&db_path), &|| {
      scan_db(&db_path, false, false)
    }),
    measure_cell("c_metadata_files", runs, &|| drop_files_cache(&sessions_dir), &|| {
      scan_files(&sessions_dir)
    }),
  ];
  println!(
    "{}",
    json!({
      "dir": dir.display().to_string(),
      "db_bytes": fs::metadata(&db_path)?.len(),
      "cells": cells.iter().map(Cell::json).collect::<Vec<_>>(),
    })
  );
  Ok(())
}

fn measure_cell(
  name: &'static str,
  runs: usize,
  drop_cache: &dyn Fn(),
  op: &dyn Fn() -> ScanStats,
) -> Cell {
  let mut warm = Vec::with_capacity(runs);
  let mut cold = Vec::with_capacity(runs);
  let mut stats = ScanStats::default();
  for _ in 0..runs {
    let start = Instant::now();
    stats = op();
    warm.push(start.elapsed().as_secs_f64());
  }
  for _ in 0..runs {
    drop_cache();
    let start = Instant::now();
    stats = op();
    cold.push(start.elapsed().as_secs_f64());
  }
  Cell { name, warm, cold, stats }
}

/// Pass (a) and (b): one `stream_sessions` call; `parse` adds the `SessionMetadata::from_json` the metadata
/// cache pays per doc.
fn scan_db(path: &Path, with_doc: bool, parse: bool) -> ScanStats {
  let mut stats = ScanStats::default();
  let result = stream_sessions(path, with_doc, |seed| {
    stats.rows += 1;
    stats.id_bytes += seed.id.len() as u64;
    if let Some(doc) = &seed.doc {
      stats.doc_bytes += doc.len() as u64;
      if parse {
        match SessionMetadata::from_json(doc, None) {
          Ok(_) => stats.parsed += 1,
          Err(_) => stats.errors += 1,
        }
      }
    }
    Ok::<(), Infallible>(())
  });
  if let Err(error) = result {
    stats.error = Some(error.to_string());
  }
  stats
}

/// Pass (c): the listing check's own shape — the sessions directory's names, then per name one stat and the
/// store's typed `metadata.json` read, side by side on `parallel_walk` workers.
fn scan_files(sessions_dir: &Path) -> ScanStats {
  let mut stats = ScanStats::default();
  let ids = match session_dir_names(sessions_dir) {
    Ok(ids) => ids,
    Err(error) => {
      stats.error = Some(error.to_string());
      return stats;
    }
  };
  stats.rows = ids.len() as u64;
  let dir = sessions_dir.to_path_buf();
  let found = parallel_walk::map(&ids, |id| {
    let path = dir.join(id).join("metadata.json");
    let size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    (size, read_session_metadata(&path))
  });
  for (size, meta) in found {
    stats.doc_bytes += size;
    match meta {
      Ok(Some(_)) => stats.parsed += 1,
      Ok(None) => stats.empty += 1,
      Err(_) => stats.errors += 1,
    }
  }
  stats
}

fn session_dir_names(sessions_dir: &Path) -> std::io::Result<Vec<String>> {
  let mut names = Vec::new();
  for entry in fs::read_dir(sessions_dir)? {
    let entry = entry?;
    if entry.file_type()?.is_dir() {
      names.push(entry.file_name().to_string_lossy().into_owned());
    }
  }
  Ok(names)
}

fn drop_file_cache(path: &Path) {
  if let Ok(file) = fs::File::open(path) {
    let _ = posix_fadvise(file.as_fd(), 0, 0, PosixFadviseAdvice::POSIX_FADV_DONTNEED);
  }
}

fn drop_db_cache(db_path: &Path) {
  drop_file_cache(db_path);
  for suffix in ["-wal", "-shm"] {
    let mut name = db_path.as_os_str().to_owned();
    name.push(suffix);
    drop_file_cache(Path::new(&name));
  }
}

fn drop_files_cache(sessions_dir: &Path) {
  let Ok(ids) = session_dir_names(sessions_dir) else { return };
  for id in ids {
    drop_file_cache(&sessions_dir.join(id).join("metadata.json"));
  }
}

fn best_median(runs: &[f64]) -> (f64, f64) {
  let mut sorted = runs.to_vec();
  sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
  (sorted[0], sorted[sorted.len() / 2])
}

fn read_sizes(path: &Path) -> anyhow::Result<Vec<u64>> {
  let text =
    std::fs::read_to_string(path).with_context(|| format!("read size list {}", path.display()))?;
  let mut sizes = Vec::new();
  for line in text.lines() {
    let line = line.trim();
    if line.is_empty() {
      continue;
    }
    sizes
      .push(line.parse::<u64>().with_context(|| format!("{}: bad size {line:?}", path.display()))?);
  }
  Ok(sizes)
}

/// A splitmix64 step: the deterministic stream ids, timestamps offsets and fallback sizes draw from.
fn mix(seed: u64) -> u64 {
  let mut z = seed.wrapping_add(0x9E3779B97F4A7C15);
  z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
  z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
  z ^ (z >> 31)
}

/// A uuid-shaped id from `seed`: the live ids are uuids, and the shape keeps generated paths realistic.
fn uuid_like(seed: u64) -> String {
  let h1 = mix(seed);
  let h2 = mix(seed ^ 0x517CC1B727220A95);
  let mut digits: Vec<char> = format!("{h1:016x}{h2:016x}").chars().collect();
  digits[12] = '5';
  digits[16] = ['8', '9', 'a', 'b'][(h2 & 3) as usize];
  let s: String = digits.into_iter().collect();
  format!("{}-{}-{}-{}-{}", &s[0..8], &s[8..12], &s[12..16], &s[16..20], &s[20..])
}

fn session_id(index: usize) -> String {
  uuid_like(index as u64)
}

fn run_id(index: usize) -> String {
  uuid_like(index as u64 ^ 0xD1B54A32D192ED03)
}

/// The live state mix: mostly `completed`, then `archived`, `cancelled`, `open`.
fn state_of(index: usize) -> &'static str {
  match index % 1000 {
    0..=6 => "open",
    7..=33 => "cancelled",
    34..=217 => "archived",
    _ => "completed",
  }
}

fn session_facts(index: usize) -> String {
  let state = state_of(index);
  match index % 5 {
    0 => format!(r#"{{"state":"{state}","page_handed_over":true,"user_spoke_after_page":true}}"#),
    1 => format!(r#"{{"state":"{state}","page_handed_over":true}}"#),
    2 => format!(r#"{{"state":"{state}","user_spoke_after_page":true}}"#),
    _ => format!(r#"{{"state":"{state}"}}"#),
  }
}

/// The live outcome mix: about 97% `success`, the rest `failed`, `interrupted`, and a handful unended (`{}`).
fn run_facts(index: usize, seq: usize) -> String {
  if index.is_multiple_of(1738) {
    "{}".to_string()
  } else if index.is_multiple_of(63) {
    format!(r#"{{"outcome":"failed","finish_seq":{seq}}}"#)
  } else if index.is_multiple_of(71) {
    format!(r#"{{"outcome":"interrupted","finish_seq":{seq}}}"#)
  } else {
    format!(r#"{{"outcome":"success","finish_seq":{seq}}}"#)
  }
}

/// A deterministic RFC 3339 timestamp inside 2025: month 01-12, day 01-28 (valid in every month).
fn timestamp(index: usize) -> String {
  format!(
    "2025-{:02}-{:02}T{:02}:{:02}:{:02}Z",
    1 + (index / 28) % 12,
    1 + index % 28,
    index % 24,
    (index / 24) % 60,
    (index * 7) % 60,
  )
}

/// A plausible agreed-mark time in nanoseconds since the epoch.
fn mark_time(index: usize) -> i64 {
  1_750_000_000_000_000_000i64 + (index as i64) * 1_000_000
}

/// The session's `metadata.json` bytes at exactly `target` length: the rich key set when it fits, else the lean
/// one, with the slack absorbed by `task.goal` or a top-level `pad`.
fn session_doc(id: &str, index: usize, target: usize) -> String {
  let state = state_of(index);
  let rich = session_fields(id, index, state, true);
  if pretty_len(&rich) <= target {
    return fit(rich, target, true);
  }
  fit(session_fields(id, index, state, false), target, false)
}

fn session_fields(id: &str, index: usize, state: &str, rich: bool) -> Map<String, Value> {
  let mut map = Map::new();
  map.insert("id".into(), json!(id));
  map.insert("name".into(), json!(format!("session {index}")));
  let status = if state == "archived" { "archived" } else { "active" };
  map.insert("status".into(), json!(status));
  map.insert("has_unread".into(), json!(index.is_multiple_of(7)));
  map.insert("starred".into(), json!(index.is_multiple_of(31)));
  map.insert("created_at".into(), json!(timestamp(index)));
  map.insert("updated_at".into(), json!(timestamp(index + 1)));
  map.insert("backend".into(), json!("claude"));
  map.insert("schema_version".into(), json!(2));
  map.insert("profile".into(), json!(if index.is_multiple_of(23) { "manager" } else { "worker" }));
  map.insert("archive_offset".into(), json!(0));
  if !rich {
    return map;
  }
  // Nullable session fields and store extras: `null` parses for every one of them.
  for key in [
    "last_seen_seq",
    "last_viewed_at",
    "work_state",
    "next_trigger_at",
    "thinking_since",
    "run_backend",
    "cc_session_id",
    "cc_session_started_at",
    "schedule_cron",
    "schedule_enabled",
    "schedule_next_run",
    "schedule_timezone",
    "schedule_allow_failure",
    "parent_session_id",
    "successor_session_id",
    "task_parent_id",
    "created_by_event",
    "origin_ref",
    "subtree_prompt_ref",
    "node_prompt_ref",
    "native_prompt_hash",
    "native_backend",
    "native_model",
    "group",
    "route",
    "web_status",
    "status_checks",
    "slack_origin",
    "discord_origin",
    "feishu_origin",
    "claude_account",
    "pool_member",
    "task_schedule_slots",
    "archive_mode",
    "archive_inbound_at",
    "rating",
    "last_run_status",
    "last_scheduled_cron",
    "last_scheduled_run",
  ] {
    map.insert(key.into(), Value::Null);
  }
  for key in ["has_running_tasks", "has_pending_trigger", "has_pending_plan_approval"] {
    map.insert(key.into(), json!(false));
  }
  map.insert("task".into(), json!({"goal": ""}));
  map
}

/// The run record's bytes at exactly `target` length, padded by a top-level `pad`.
fn run_doc(id: &str, session_id: &str, index: usize, target: usize) -> String {
  let mut map = Map::new();
  map.insert("id".into(), json!(id));
  map.insert("session_id".into(), json!(session_id));
  map.insert("kind".into(), json!("task"));
  map.insert("pid".into(), json!(40_000 + index % 20_000));
  map.insert("started_at".into(), json!(timestamp(index)));
  map.insert("ended_at".into(), Value::Null);
  map.insert("exit_code".into(), Value::Null);
  map.insert("backend".into(), json!("claude"));
  map.insert("model".into(), json!("example-model"));
  map.insert("task_spec_hash".into(), json!(format!("{:016x}", mix(index as u64))));
  map.insert("repo_path".into(), json!("/home/user/repo"));
  map.insert("base_branch".into(), json!("main"));
  map.insert("branch_name".into(), json!(format!("task/{index}")));
  map.insert("charliebot_home".into(), json!("/home/user/.charliebot"));
  fit(map, target, false)
}

/// Pad `map` to exactly `target` bytes. `goal_pad` fills `task.goal`, else a top-level `pad` takes the slack:
/// the member starts empty, the pretty length is measured, and `x` bytes — one byte each, no escapes — close
/// the gap exactly.
fn fit(mut map: Map<String, Value>, target: usize, goal_pad: bool) -> String {
  if goal_pad {
    if let Some(Value::Object(task)) = map.get_mut("task") {
      task.insert("goal".into(), json!(""));
    }
  } else {
    map.insert("pad".into(), json!(""));
  }
  let pad = target.saturating_sub(pretty_len(&map));
  if goal_pad {
    if let Some(Value::Object(task)) = map.get_mut("task") {
      task.insert("goal".into(), json!("x".repeat(pad)));
    }
  } else {
    map.insert("pad".into(), json!("x".repeat(pad)));
  }
  serde_json::to_string_pretty(&map).expect("a document serializes")
}

fn pretty_len(map: &Map<String, Value>) -> usize {
  serde_json::to_string_pretty(map).expect("a document serializes").len()
}

/// A fallback document size with the live quantiles: lognormal around the median, clamped to the live range.
fn synth_size(i: u64, session: bool) -> u64 {
  let (median, sigma, lo, hi) =
    if session { (5153.0_f64, 0.9, 735.0, 123_000.0) } else { (1474.0, 0.18, 712.0, 5_835.0) };
  let u1 = unit(i.wrapping_mul(2).wrapping_add(1));
  let u2 = unit(i.wrapping_mul(2).wrapping_add(2));
  let z = (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos();
  (median.ln() + sigma * z).exp().round().clamp(lo, hi) as u64
}

/// A deterministic uniform in (0, 1] from a splitmix64 step.
fn unit(seed: u64) -> f64 {
  let mut z = seed;
  z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
  z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
  z ^= z >> 31;
  ((z >> 11) as f64) / ((1u64 << 53) as f64) + f64::EPSILON
}
