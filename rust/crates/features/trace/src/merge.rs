//! Trace decoding, event rewriting, gzip output and the per-profile cache.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs::{self, File, FileTimes};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use charliebot_compat::json::fast_json_bytes;
use charliebot_core::fsutil;
use charliebot_core::text_repr::{self, is_truthy, type_name, value_str};
use charliebot_core::timefmt;
use charliebot_services::FeatureContext;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use charliebot_services::service_names;
use flate2::{Compression, GzBuilder};
use futures_util::future::BoxFuture;
use memchr::{memchr, memchr_iter, memchr2, memrchr};
use serde::Serialize;
use serde_json::ser::Formatter;
use serde_json::{Map, Number, Serializer, Value};
use tokio::sync::watch::Receiver;
use tokio::sync::{Mutex, Semaphore, watch};

const MERGE_CACHE_LIMIT: usize = 24;
const MERGE_BATCH_EVENTS: usize = 512;
const MEMBER_ID_STRIDE: u64 = 1 << 24;
const DIRECT_MODE: &str = "gzip";
const MERGE_MODE: &str = "merge";

type PidLabelOrder = Vec<(String, String)>;
type PidLabelLookup = HashMap<String, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BuildMode {
  DirectPass,
  Merge,
}

/// The artifact a merge writes: every event, or the slim artifact with the instant events dropped and only each
/// event's `stream` argument kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ArtifactShape {
  Full,
  Slim,
}

impl From<bool> for ArtifactShape {
  /// The shape the `slim` query value and the golden fixtures name: `true` is the slim artifact.
  fn from(value: bool) -> Self {
    if value { ArtifactShape::Slim } else { ArtifactShape::Full }
  }
}

impl ArtifactShape {
  fn is_slim(self) -> bool {
    matches!(self, ArtifactShape::Slim)
  }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum BuildFailure {
  NotATrace(String),
  Parse(String),
  Failed(String),
}

impl BuildFailure {
  pub(super) fn message(&self) -> &str {
    match self {
      BuildFailure::NotATrace(message)
      | BuildFailure::Parse(message)
      | BuildFailure::Failed(message) => message,
    }
  }

  pub(super) fn is_not_a_trace(&self) -> bool {
    matches!(self, BuildFailure::NotATrace(_))
  }
}

type FlightResult = Result<PathBuf, BuildFailure>;

struct MergeRuntime {
  gate: Arc<Semaphore>,
  flights: Mutex<HashMap<String, Receiver<Option<FlightResult>>>>,
}

#[derive(Clone)]
struct BuildPlan {
  cache_dir: PathBuf,
  cache_path: PathBuf,
  paths: Vec<PathBuf>,
  shape: ArtifactShape,
  mode: BuildMode,
}

/// The registry service for the merge runtime. The runtime starts on its first merge (see `runtime`), so the
/// service's start and stop do no work.
pub(crate) struct MergePool;

impl Service for MergePool {
  fn name(&self) -> &'static str {
    service_names::MERGE_POOL
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, _ctx: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }
}

static RUNTIME: OnceLock<Arc<MergeRuntime>> = OnceLock::new();

fn runtime() -> Arc<MergeRuntime> {
  Arc::clone(RUNTIME.get_or_init(|| {
    // SAFETY: `sysconf` takes an integer name and no pointers, and it only reads system configuration, so the call
    // has no memory-safety precondition. It returns -1 when the value cannot be determined; the check below falls
    // back to 2 CPUs for any result under 1.
    let cpu_count = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    let cpus = if cpu_count < 1 { 2 } else { cpu_count as usize };
    Arc::new(MergeRuntime {
      gate: Arc::new(Semaphore::new(cpus.min(4))),
      flights: Mutex::new(HashMap::new()),
    })
  }))
}

pub(super) async fn cached_build(
  features: Arc<FeatureContext>,
  paths: Vec<PathBuf>,
  shape: ArtifactShape,
  mode: BuildMode,
) -> Result<PathBuf, BuildFailure> {
  let cache_mode = match mode {
    BuildMode::DirectPass => DIRECT_MODE,
    BuildMode::Merge => MERGE_MODE,
  };
  let key = merge_cache_key(&paths, shape, cache_mode)?;
  let cfg = features.config.get().map_err(|error| BuildFailure::Failed(error.to_string()))?;
  let cache_dir = cfg.charliebot_home.join("cache").join("perfetto_merge");
  fs::create_dir_all(&cache_dir).map_err(io_failure)?;
  let cache_path = cache_dir.join(format!("{key}.json.gz"));
  if cache_path.is_file() {
    touch(&cache_path)?;
    return Ok(cache_path);
  }

  let plan = BuildPlan { cache_dir, cache_path: cache_path.clone(), paths, shape, mode };
  let runtime = runtime();
  let receiver = {
    let mut flights = runtime.flights.lock().await;
    if let Some(receiver) = flights.get(&key) {
      receiver.clone()
    } else {
      if plan.cache_path.is_file() {
        touch(&plan.cache_path)?;
        return Ok(plan.cache_path.clone());
      }
      let (sender, receiver) = watch::channel(None);
      flights.insert(key.clone(), receiver.clone());
      let runtime = Arc::clone(&runtime);
      tokio::spawn(async move {
        let result = match runtime.gate.clone().acquire_owned().await {
          Ok(permit) => tokio::task::spawn_blocking(move || {
            let _permit = permit;
            build_cached(&plan)
          })
          .await
          .unwrap_or_else(|error| {
            Err(BuildFailure::Failed(format!("trace build task failed: {error}")))
          }),
          Err(error) => Err(BuildFailure::Failed(format!("trace build gate failed: {error}"))),
        };
        sender.send_replace(Some(result));
        runtime.flights.lock().await.remove(&key);
      });
      receiver
    }
  };
  await_flight(receiver).await
}

async fn await_flight(mut receiver: Receiver<Option<FlightResult>>) -> FlightResult {
  loop {
    if let Some(result) = receiver.borrow().clone() {
      return result;
    }
    if receiver.changed().await.is_err() {
      if let Some(result) = receiver.borrow().clone() {
        return result;
      }
      return Err(BuildFailure::Failed("trace build ended without a result".to_string()));
    }
  }
}

fn build_cached(plan: &BuildPlan) -> FlightResult {
  // The cached artifact is owner-only: it is published with mode 0600.
  fsutil::atomic_build_mode(&plan.cache_path, 0o600, |temporary| match plan.mode {
    BuildMode::DirectPass => direct_pass(&plan.paths[0], temporary),
    BuildMode::Merge => merge_artifact(&plan.paths, temporary, plan.shape),
  })?;
  prune_cache(&plan.cache_dir, &plan.cache_path)?;
  Ok(plan.cache_path.clone())
}

fn merge_cache_key(
  paths: &[PathBuf],
  shape: ArtifactShape,
  mode: &str,
) -> Result<String, BuildFailure> {
  #[derive(Serialize)]
  struct CacheKeyPayload<'a> {
    paths: Vec<(String, u64, i64)>,
    /// The shape as the recorded Python build wrote it: `true` is the slim artifact.
    slim: bool,
    mode: &'a str,
  }

  let mut path_rows = Vec::with_capacity(paths.len());
  for path in paths {
    let metadata = fs::metadata(path).map_err(io_failure)?;
    path_rows.push((
      path.to_string_lossy().into_owned(),
      metadata.size(),
      timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec()) as i64,
    ));
  }
  let payload = CacheKeyPayload { paths: path_rows, slim: shape.is_slim(), mode };
  let mut encoded = Vec::new();
  let mut serializer = Serializer::with_formatter(&mut encoded, AsciiFormatter);
  payload.serialize(&mut serializer).map_err(|error| BuildFailure::Failed(error.to_string()))?;
  Ok(charliebot_core::text_repr::sha256_bytes_hex(&encoded))
}

struct AsciiFormatter;

impl Formatter for AsciiFormatter {
  fn write_string_fragment<W>(&mut self, writer: &mut W, fragment: &str) -> std::io::Result<()>
  where
    W: ?Sized + Write,
  {
    let mut start = 0;
    let non_ascii = fragment.char_indices().filter(|(_, character)| !character.is_ascii());
    for (index, character) in non_ascii {
      writer.write_all(&fragment.as_bytes()[start..index])?;
      let code = character as u32;
      if code <= 0xffff {
        write!(writer, "\\u{code:04x}")?;
      } else {
        let code = code - 0x10000;
        write!(writer, "\\u{:04x}\\u{:04x}", 0xd800 + (code >> 10), 0xdc00 + (code & 0x3ff))?;
      }
      start = index + character.len_utf8();
    }
    writer.write_all(&fragment.as_bytes()[start..])
  }
}

fn touch(path: &Path) -> Result<(), BuildFailure> {
  let file = File::open(path).map_err(io_failure)?;
  let now = SystemTime::now();
  file.set_times(FileTimes::new().set_accessed(now).set_modified(now)).map_err(io_failure)
}

fn prune_cache(cache_dir: &Path, fresh_path: &Path) -> Result<(), BuildFailure> {
  let mut entries = Vec::new();
  for entry in fs::read_dir(cache_dir).map_err(io_failure)? {
    let path = entry.map_err(io_failure)?.path();
    if path == fresh_path
      || !path.file_name().is_some_and(|name| name.to_string_lossy().ends_with(".json.gz"))
    {
      continue;
    }
    let metadata = fs::metadata(&path).map_err(io_failure)?;
    entries.push((metadata.mtime(), metadata.mtime_nsec(), path));
  }
  entries.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
  let stale_entries = entries.into_iter().skip(MERGE_CACHE_LIMIT - 1);
  for (_, _, stale_path) in stale_entries {
    fs::remove_file(stale_path).map_err(io_failure)?;
  }
  Ok(())
}

fn io_failure(error: std::io::Error) -> BuildFailure {
  BuildFailure::Failed(error.to_string())
}

impl From<std::io::Error> for BuildFailure {
  fn from(error: std::io::Error) -> Self {
    io_failure(error)
  }
}

pub(super) fn is_json_trace(path: &Path) -> Result<bool, BuildFailure> {
  let mut trace = File::open(path).map_err(io_failure)?;
  let mut prefix = [0; 64];
  let length = trace.read(&mut prefix).map_err(io_failure)?;
  Ok(
    prefix[..length]
      .iter()
      .find(|byte| !b" \t\n\r".contains(byte))
      .is_some_and(|byte| b"{[".contains(byte)),
  )
}

fn direct_pass(path: &Path, out_path: &Path) -> Result<(), BuildFailure> {
  let source = fs::read(path).map_err(io_failure)?;
  let document = match parse_document(&source) {
    Ok(document) => document,
    Err(BuildFailure::Parse(message)) => {
      return Err(BuildFailure::Parse(format!("trace failed to parse: {message}")));
    }
    Err(error) => return Err(error),
  };
  trace_events_or_raise(&document, path)?;
  gzip_bytes(&source, out_path)
}

fn merge_artifact(
  paths: &[PathBuf],
  out_path: &Path,
  shape: ArtifactShape,
) -> Result<(), BuildFailure> {
  let document = if paths.len() == 1 {
    merge_traces(paths, shape)?
  } else {
    build_multi_trace_merge(paths, shape)?
  };
  gzip_bytes(&document, out_path)
}

fn gzip_bytes(document: &[u8], out_path: &Path) -> Result<(), BuildFailure> {
  let out_file = File::create(out_path).map_err(io_failure)?;
  let mut encoder = GzBuilder::new().mtime(0).write(out_file, Compression::new(1));
  encoder.write_all(document).map_err(io_failure)?;
  encoder.finish().map_err(io_failure)?;
  Ok(())
}

fn parse_document(source: &[u8]) -> Result<Value, BuildFailure> {
  serde_json::from_slice(source)
    .map_err(|error| BuildFailure::Parse(orjson_error_text(source, &error)))
}

fn trace_events_or_raise<'a>(
  document: &'a Value,
  path: &Path,
) -> Result<&'a Vec<Value>, BuildFailure> {
  match document {
    Value::Array(events) => Ok(events),
    Value::Object(fields) => match fields.get("traceEvents") {
      Some(Value::Array(events)) => Ok(events),
      _ => Err(BuildFailure::NotATrace(format!(
        "Not a Chrome-JSON trace (no traceEvents array): {}",
        path.display()
      ))),
    },
    _ => Err(BuildFailure::NotATrace(format!(
      "Not a Chrome-JSON trace (no traceEvents array): {}",
      path.display()
    ))),
  }
}

fn merge_traces(paths: &[PathBuf], shape: ArtifactShape) -> Result<Vec<u8>, BuildFailure> {
  let mut output = Vec::new();
  output.extend_from_slice(b"{\"traceEvents\":[");
  let mut batcher = EventBatcher::new(&mut output);
  let mut tid_seq = IdSequencer::new(1);
  let mut flow_seq = IdSequencer::new(1);
  let indexed_paths = paths.iter().enumerate();
  for (file_index, path) in indexed_paths {
    tid_seq.start_trace();
    flow_seq.start_trace();
    let source = fs::read(path).map_err(io_failure)?;
    let document = parse_document(&source)?;
    merge_one_trace(&document, path, file_index, &mut batcher, &mut tid_seq, &mut flow_seq, shape)?;
  }
  output.extend_from_slice(b"]}");
  Ok(output)
}

fn build_multi_trace_merge(
  paths: &[PathBuf],
  shape: ArtifactShape,
) -> Result<Vec<u8>, BuildFailure> {
  let mut output = Vec::new();
  output.extend_from_slice(b"{\"traceEvents\":[");
  let mut emitted_any = false;
  let mut skipped = 0;
  let indexed_paths = paths.iter().enumerate();
  for (file_index, path) in indexed_paths {
    let mut fragment = Vec::new();
    let mut batcher = EventBatcher::new(&mut fragment);
    let start = 1 + file_index as u64 * MEMBER_ID_STRIDE;
    let mut tid_seq = IdSequencer::new(start);
    let mut flow_seq = IdSequencer::new(start);
    let source = fs::read(path).map_err(io_failure)?;
    let document = parse_document(&source)?;
    match merge_one_trace(
      &document,
      path,
      file_index,
      &mut batcher,
      &mut tid_seq,
      &mut flow_seq,
      shape,
    ) {
      Ok(()) => {
        if !fragment.is_empty() {
          if emitted_any {
            output.push(b',');
          }
          output.extend_from_slice(&fragment);
          emitted_any = true;
        }
      }
      Err(error @ BuildFailure::NotATrace(_)) => {
        tracing::warn!(path = %path.display(), error = %error.message(), "perfetto_merge_member_skipped");
        skipped += 1;
      }
      Err(error) => return Err(error),
    }
  }
  output.extend_from_slice(b"]}");
  if !paths.is_empty() && skipped == paths.len() {
    return Err(BuildFailure::Failed(format!(
      "multi-trace merge rejected every member as a non-Chrome-JSON trace: {}",
      paths.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join(", ")
    )));
  }
  Ok(output)
}

struct EventBatcher<'a> {
  output: &'a mut Vec<u8>,
  emitted_any: bool,
}

impl<'a> EventBatcher<'a> {
  fn new(output: &'a mut Vec<u8>) -> EventBatcher<'a> {
    EventBatcher { output, emitted_any: false }
  }

  fn flush(&mut self, pending: &mut Vec<Value>) {
    if pending.is_empty() {
      return;
    }
    if self.emitted_any {
      self.output.push(b',');
    }
    self.emitted_any = true;
    self.output.extend_from_slice(&fast_json_bytes(&Value::Array(std::mem::take(pending)))[1..]);
    let last = self.output.len() - 1;
    self.output.remove(last);
  }
}

struct IdSequencer {
  next_id: u64,
  seen: HashMap<String, u64>,
}

impl IdSequencer {
  fn new(start: u64) -> IdSequencer {
    IdSequencer { next_id: start, seen: HashMap::new() }
  }

  fn start_trace(&mut self) {
    self.seen.clear();
  }

  fn admit(&mut self, original: &Value) -> (u64, bool) {
    let key = value_str(original);
    match self.seen.entry(key) {
      Entry::Occupied(entry) => (*entry.get(), false),
      Entry::Vacant(entry) => {
        let id = self.next_id;
        entry.insert(id);
        self.next_id += 1;
        (id, true)
      }
    }
  }
}

fn merge_one_trace(
  document: &Value,
  path: &Path,
  file_index: usize,
  batcher: &mut EventBatcher<'_>,
  tid_seq: &mut IdSequencer,
  flow_seq: &mut IdSequencer,
  shape: ArtifactShape,
) -> Result<(), BuildFailure> {
  let events = trace_events_or_raise(document, path)?;
  let rank_label = rank_label(path);
  let (pid_labels, pid_label_lookup) = collect_pid_labels(events)?;
  let mut synthetic_meta = Vec::new();
  let mut synthetic_meta_index = HashMap::new();
  for (_, label) in &pid_labels {
    let synthetic_pid =
      if label == "CPU" { rank_label.clone() } else { format!("{rank_label}/{label}") };
    let base = file_index as u64 * 10000;
    let meta = if label == "CPU" {
      (base, format!("{rank_label} CPU"))
    } else {
      let gpu_index = gpu_index(label).unwrap_or(0);
      (base + 1000 + gpu_index, format!("{rank_label} {label}"))
    };
    if let Some(index) = synthetic_meta_index.get(&synthetic_pid).copied() {
      synthetic_meta[index] = (synthetic_pid.clone(), meta);
    } else {
      synthetic_meta_index.insert(synthetic_pid.clone(), synthetic_meta.len());
      synthetic_meta.push((synthetic_pid, meta));
    }
  }

  let mut pending = Vec::with_capacity(MERGE_BATCH_EVENTS);
  for original in events {
    let Some(mut event) = original.as_object().cloned() else {
      return Err(attribute_failure(original, "get"));
    };
    let remap_flow_id = matches!(event.get("ph").and_then(Value::as_str), Some("s" | "t" | "f"));
    if walk_drops(&event, event.get("ph").unwrap_or(&Value::Null), shape)? {
      continue;
    }
    if shape.is_slim()
      && let Some(Value::Object(args)) = event.get("args")
    {
      let stream = args.get("stream").cloned();
      match stream {
        Some(value) => {
          let mut reduced = Map::new();
          reduced.insert("stream".to_string(), value);
          event.insert("args".to_string(), Value::Object(reduced));
        }
        None => {
          event.shift_remove("args");
        }
      }
    }
    let pid_key = value_str(event.get("pid").unwrap_or(&Value::Null));
    let synthetic_pid = pid_label_lookup
      .get(&pid_key)
      .map(
        |label| if label == "CPU" { rank_label.clone() } else { format!("{rank_label}/{label}") },
      )
      .unwrap_or_else(|| rank_label.clone());
    event.insert("pid".to_string(), Value::String(synthetic_pid.clone()));

    if let Some(original_tid) = event.get("tid") {
      let (synthetic_tid, first_sight) = tid_seq.admit(original_tid);
      if first_sight {
        pending.push(thread_name_event(&synthetic_pid, synthetic_tid, original_tid, &rank_label));
        if pending.len() >= MERGE_BATCH_EVENTS {
          batcher.flush(&mut pending);
        }
      }
      event.insert("tid".to_string(), Value::Number(Number::from(synthetic_tid)));
    }
    if remap_flow_id && let Some(original_id) = event.get("id") {
      let (synthetic_id, _) = flow_seq.admit(original_id);
      event.insert("id".to_string(), Value::Number(Number::from(synthetic_id)));
    }
    pending.push(Value::Object(event));
    if pending.len() >= MERGE_BATCH_EVENTS {
      batcher.flush(&mut pending);
    }
  }

  let (meta_tid, _) = tid_seq.admit(&Value::String("meta".to_string()));
  for (synthetic_pid, (sort_index, label)) in synthetic_meta {
    for (name, args) in [
      ("process_name", serde_json::json!({"name": label})),
      ("process_labels", serde_json::json!({"labels": label})),
      ("process_sort_index", serde_json::json!({"sort_index": sort_index})),
    ] {
      pending.push(metadata_event(&synthetic_pid, meta_tid, name, args));
      if pending.len() >= MERGE_BATCH_EVENTS {
        batcher.flush(&mut pending);
      }
    }
  }
  batcher.flush(&mut pending);
  Ok(())
}

fn collect_pid_labels(events: &[Value]) -> Result<(PidLabelOrder, PidLabelLookup), BuildFailure> {
  let mut ordered: PidLabelOrder = Vec::new();
  let mut positions: HashMap<String, usize> = HashMap::new();
  let mut labels = HashMap::new();
  for event in events {
    let event = event.as_object().ok_or_else(|| attribute_failure(event, "get"))?;
    if event.get("ph").and_then(Value::as_str) != Some("M")
      || event.get("name").and_then(Value::as_str) != Some("process_labels")
    {
      continue;
    }
    let Some(args_value) = event.get("args") else {
      continue;
    };
    if !is_truthy(args_value) {
      continue;
    }
    let args = args_value.as_object().ok_or_else(|| attribute_failure(args_value, "get"))?;
    let key = value_str(event.get("pid").unwrap_or(&Value::Null));
    let raw_label = args.get("labels").cloned().unwrap_or(Value::Null);
    let label = if is_truthy(&raw_label) { value_str(&raw_label) } else { String::new() };
    if let Some(index) = positions.get(&key).copied() {
      ordered[index].1 = label.clone();
    } else {
      positions.insert(key.clone(), ordered.len());
      ordered.push((key.clone(), label.clone()));
    }
    labels.insert(key, label);
  }
  Ok((ordered, labels))
}

fn walk_drops(
  event: &Map<String, Value>,
  phase: &Value,
  shape: ArtifactShape,
) -> Result<bool, BuildFailure> {
  if phase.as_str() == Some("M") {
    let name = event.get("name").unwrap_or(&Value::Null);
    if is_truthy(name) {
      let name = name.as_str().ok_or_else(|| attribute_failure(name, "startswith"))?;
      if name.starts_with("process_") {
        return Ok(true);
      }
    }
  }
  Ok(shape.is_slim() && event.get("cat").and_then(Value::as_str) == Some("cpu_instant_event"))
}

fn rank_label(path: &Path) -> String {
  let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
  let lower = name.to_ascii_lowercase();
  if let Some(index) = lower.find("rank") {
    let digits: String = name[index + 4..].chars().take_while(char::is_ascii_digit).collect();
    if !digits.is_empty() {
      return format!("rank{digits}");
    }
  }
  if lower.ends_with(".json") { name[..name.len() - 5].to_string() } else { name.to_string() }
}

fn gpu_index(label: &str) -> Option<u64> {
  let lower = label.to_ascii_lowercase();
  let bytes = lower.as_bytes();
  for start in 0..bytes.len().saturating_sub(2) {
    if &bytes[start..start + 3] == b"gpu" {
      let mut index = start + 3;
      while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
        index += 1;
      }
      let end = (index..bytes.len())
        .find(|position| !bytes[*position].is_ascii_digit())
        .unwrap_or(bytes.len());
      if end > index {
        return lower[index..end].parse().ok();
      }
    }
  }
  None
}

fn attribute_failure(value: &Value, attribute: &str) -> BuildFailure {
  BuildFailure::Failed(text_repr::no_attribute(type_name(value), attribute))
}

fn thread_name_event(pid: &str, tid: u64, raw: &Value, rank_label: &str) -> Value {
  serde_json::json!({"ph":"M","pid":pid,"tid":tid,"name":"thread_name","args":{"name":format!("{rank_label}/{}", value_str(raw))}})
}

fn metadata_event(pid: &str, tid: u64, name: &str, args: Value) -> Value {
  serde_json::json!({"ph":"M","pid":pid,"tid":tid,"name":name,"args":args})
}

fn orjson_error_text(source: &[u8], error: &serde_json::Error) -> String {
  let serde_offset =
    if error.is_eof() { source.len() } else { byte_offset(source, error.line(), error.column()) };
  let error_text = error.to_string();
  let message = if source.is_empty() {
    "Input is a zero-length, empty document"
  } else if error.is_eof() {
    "unexpected end of data"
  } else if error_text.contains("trailing characters") {
    "unexpected content after document"
  } else if source.get(serde_offset).is_some_and(|byte| byte.is_ascii_digit())
    && serde_offset > 0
    && source[serde_offset - 1] == b'0'
  {
    "number with leading zero is not allowed"
  } else if error_text.contains("key must be a string") {
    "unexpected character, expected a string key"
  } else if error_text.contains("expected `:`") {
    "unexpected character, expected ':' after key"
  } else if error_text.contains("expected `,` or `}`") {
    "unexpected character, expected ',' or '}'"
  } else if error_text.contains("expected `,` or `]`") {
    "unexpected character, expected ',' or ']'"
  } else if error_text.contains("invalid escape") {
    "invalid escaped sequence in string"
  } else if error_text.contains("control character") {
    "unexpected control character in string"
  } else if error_text.contains("number out of range") {
    "number is infinity when parsed as double"
  } else if source.get(serde_offset.saturating_sub(1)) == Some(&b'-') {
    "no digit after sign"
  } else {
    "unexpected character, expected a JSON value"
  };
  let offset = match message {
    "invalid escaped sequence in string" => string_escape_start(source, serde_offset),
    "number with leading zero is not allowed" => serde_offset.saturating_sub(1),
    "unexpected control character in string" => string_control_offset(source, serde_offset),
    "number is infinity when parsed as double" => number_start(source, serde_offset),
    "Input is a zero-length, empty document"
    | "unexpected end of data"
    | "unexpected content after document"
    | "unexpected character, expected a string key"
    | "unexpected character, expected ':' after key"
    | "unexpected character, expected ',' or '}'"
    | "unexpected character, expected ',' or ']'"
    | "no digit after sign"
    | "unexpected character, expected a JSON value" => serde_offset,
    other => unreachable!("orjson_error_text produced an unknown message {other:?}"),
  };
  let (line, column, char_offset) = error_position(source, offset);
  format!("{message}: line {line} column {column} (char {char_offset})")
}

fn string_escape_start(source: &[u8], end: usize) -> usize {
  let end = end.min(source.len());
  let mut in_string = false;
  let mut escaped = false;
  let mut escape_start = None;
  let mut index = 0;
  while let Some(offset) = memchr2(b'"', b'\\', &source[index..end]) {
    index += offset;
    let byte = source[index];
    if !in_string {
      if byte == b'"' {
        in_string = true;
      }
    } else if escaped {
      escaped = false;
    } else if byte == b'\\' {
      escaped = true;
      escape_start = Some(index);
    } else if byte == b'"' {
      in_string = false;
    }
    index += 1;
  }
  escape_start.unwrap_or_else(|| end.saturating_sub(1))
}

fn string_control_offset(source: &[u8], end: usize) -> usize {
  let end = end.min(source.len());
  let mut in_string = false;
  let mut escaped = false;
  let mut index = 0;
  while index < end {
    if !in_string {
      let Some(offset) = memchr(b'"', &source[index..end]) else {
        break;
      };
      index += offset + 1;
      in_string = true;
      continue;
    }
    if escaped {
      escaped = false;
      index += 1;
      continue;
    }
    let remaining = &source[index..end];
    let event = [memchr2(b'"', b'\\', remaining), first_control_offset(remaining)]
      .into_iter()
      .flatten()
      .min();
    let Some(offset) = event else {
      break;
    };
    index += offset;
    match source[index] {
      b'\\' => {
        escaped = true;
        index += 1;
      }
      b'"' => {
        in_string = false;
        index += 1;
      }
      byte if byte < 0x20 => return index,
      other => unreachable!("no scan stops on byte {other:#04x}"),
    }
  }
  end
}

fn first_control_offset(source: &[u8]) -> Option<usize> {
  (0..0x20).filter_map(|byte| memchr(byte, source)).min()
}

fn number_start(source: &[u8], end: usize) -> usize {
  let prefix = &source[..end.min(source.len())];
  [
    memrchr(b',', prefix),
    memrchr(b'[', prefix),
    memrchr(b'{', prefix),
    memrchr(b':', prefix),
    memrchr(b' ', prefix),
    memrchr(b'\t', prefix),
    memrchr(b'\n', prefix),
    memrchr(b'\r', prefix),
  ]
  .into_iter()
  .flatten()
  .max()
  .map_or(0, |delimiter| delimiter + 1)
}

fn byte_offset(source: &[u8], line: usize, column: usize) -> usize {
  let line_start = if line <= 1 {
    0
  } else {
    memchr_iter(b'\n', source).nth(line - 2).map_or(source.len(), |offset| offset + 1)
  };
  (line_start + column.saturating_sub(1)).min(source.len())
}

fn error_position(source: &[u8], offset: usize) -> (usize, usize, usize) {
  let prefix = &source[..offset.min(source.len())];
  let line = prefix.iter().filter(|byte| **byte == b'\n').count() + 1;
  let line_start = prefix.iter().rposition(|byte| *byte == b'\n').map_or(0, |index| index + 1);
  let line_column = std::str::from_utf8(&source[line_start..offset.min(source.len())])
    .map_or(offset.saturating_sub(line_start), |text| text.chars().count());
  let char_offset = std::str::from_utf8(prefix).map_or(offset, |text| text.chars().count());
  (line, line_column + 1, char_offset)
}

#[cfg(test)]
mod tests {
  use std::io::Read;

  use flate2::read::GzDecoder;
  use tempfile::tempdir;

  use super::*;

  fn write_trace(path: &Path, trace: &str) {
    fs::write(path, trace).unwrap();
  }

  #[test]
  fn json_parse_errors_keep_message_and_character_positions() {
    let cases: [(&[u8], &str); 5] = [
      (br#"{"x":"\q"}"#, "invalid escaped sequence in string: line 1 column 7 (char 6)"),
      (b"{\"x\":\"a\nb\"}", "unexpected control character in string: line 1 column 8 (char 7)"),
      (br#"{"x":01}"#, "number with leading zero is not allowed: line 1 column 6 (char 5)"),
      (br#"{"x":1e9999}"#, "number is infinity when parsed as double: line 1 column 6 (char 5)"),
      (
        "{\"é\": }".as_bytes(),
        "unexpected character, expected a JSON value: line 1 column 7 (char 6)",
      ),
    ];
    for (source, expected) in cases {
      let error = serde_json::from_slice::<Value>(source).expect_err("the input is invalid JSON");
      assert_eq!(orjson_error_text(source, &error), expected, "source {source:?}");
    }
  }

  #[test]
  fn direct_pass_compresses_original_bytes_and_rejects_non_traces() {
    let directory = tempdir().unwrap();
    let trace = directory.path().join("trace.json");
    let output = directory.path().join("trace.json.gz");
    let original =
      "{\"traceEvents\":[{\"ph\":\"X\",\"pid\":1,\"tid\":2}],\"note\":\"é\"} \n".as_bytes();
    fs::write(&trace, original).unwrap();
    direct_pass(&trace, &output).unwrap();
    let mut decompressed = Vec::new();
    GzDecoder::new(File::open(&output).unwrap()).read_to_end(&mut decompressed).unwrap();
    assert_eq!(decompressed, original);

    write_trace(&trace, "{\"analysis\":[]}");
    assert!(matches!(direct_pass(&trace, &output), Err(BuildFailure::NotATrace(_))));
  }

  #[test]
  fn merge_rewrites_ids_labels_flows_and_slim_arguments() {
    let directory = tempdir().unwrap();
    let trace = directory.path().join("trace_rank3.json");
    write_trace(
      &trace,
      r#"{"deviceProperties":[{"gpu":0}],"traceEvents":[{"ph":"M","name":"process_labels","pid":7,"args":{"labels":"GPU 2"}},{"ph":"X","pid":7,"tid":"4","name":"span","args":{"stream":2,"large":true}},{"ph":"s","pid":7,"tid":4,"id":"f","cat":"cpu_instant_event","name":"flow"}]}"#,
    );
    let merged = merge_traces(std::slice::from_ref(&trace), ArtifactShape::Slim).unwrap();
    let result: Value = serde_json::from_slice(&merged).unwrap();
    let events = result["traceEvents"].as_array().unwrap();
    assert_eq!(events[0]["name"], "thread_name");
    assert_eq!(events[0]["args"]["name"], "rank3/4");
    assert_eq!(events[1]["pid"], "rank3/GPU 2");
    assert_eq!(events[1]["args"], serde_json::json!({"stream":2}));
    assert_eq!(events.len(), 5);
    assert_eq!(events[2]["name"], "process_name");
  }

  #[test]
  fn multi_merge_skips_non_traces_and_fails_when_every_member_is_skipped() {
    let directory = tempdir().unwrap();
    let trace = directory.path().join("trace_rank0.json");
    let sidecar = directory.path().join("analysis.json");
    write_trace(&trace, "{\"traceEvents\":[{\"ph\":\"X\",\"pid\":1,\"tid\":1}]}");
    write_trace(&sidecar, "{\"analysis\":[]}");
    let merged =
      build_multi_trace_merge(&[trace.clone(), sidecar.clone()], ArtifactShape::Full).unwrap();
    assert!(String::from_utf8(merged).unwrap().contains("thread_name"));
    let failure =
      build_multi_trace_merge(std::slice::from_ref(&sidecar), ArtifactShape::Full).unwrap_err();
    assert_eq!(
      failure.message(),
      format!(
        "multi-trace merge rejected every member as a non-Chrome-JSON trace: {}",
        sidecar.display()
      )
    );
  }
}

#[cfg(test)]
mod differential_tests {
  use std::fs;
  use std::fs::File;
  use std::fs::FileTimes;
  use std::io::Read;
  use std::path::{Path, PathBuf};
  use std::time::{Duration, SystemTime};

  use charliebot_core::str_methods;
  use flate2::read::GzDecoder;
  use serde::{Deserialize, Serialize};
  use serde_json::Value;
  use serde_json::value::RawValue;
  use sha2::{Digest, Sha256};
  use tempfile::tempdir;

  use super::*;

  const FIXED_MTIME_NS: u64 = 1_700_000_000_123_456_789;

  fn actual_artifact(
    builder: &str,
    paths: &[PathBuf],
    shape: ArtifactShape,
    output: &Path,
  ) -> Result<Vec<u8>, String> {
    match builder {
      "merge" => {
        let document = merge_traces(paths, shape).map_err(|error| error.message().to_string())?;
        gzip_bytes(&document, output).map_err(|error| error.message().to_string())?;
      }
      "multi" => {
        let document =
          build_multi_trace_merge(paths, shape).map_err(|error| error.message().to_string())?;
        gzip_bytes(&document, output).map_err(|error| error.message().to_string())?;
      }
      "direct" => direct_pass(&paths[0], output).map_err(|error| error.message().to_string())?,
      _ => panic!("unknown differential builder: {builder}"),
    }
    fs::read(output).map_err(|error| error.to_string())
  }

  fn decompress(bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    GzDecoder::new(bytes).read_to_end(&mut output).unwrap();
    output
  }

  #[derive(Serialize)]
  struct CacheKey<'a> {
    paths: Vec<(String, u64, i64)>,
    slim: bool,
    mode: &'a str,
  }

  /// The fixture's borrowed form: `RawValue` and `&str` references leave the corpus bytes in the fixture,
  /// so a case parses only its own paths and references.
  #[derive(Deserialize)]
  struct GoldenFixture<'a> {
    source: Value,
    #[serde(borrow)]
    corpus: HashMap<String, &'a RawValue>,
    #[serde(borrow)]
    case: &'a RawValue,
  }

  #[derive(Deserialize)]
  struct GoldenCase<'a> {
    #[serde(borrow)]
    name: &'a str,
    #[serde(borrow)]
    paths: Vec<&'a str>,
    slim: bool,
    #[serde(borrow)]
    references: HashMap<String, GoldenReference<'a>>,
    #[serde(borrow)]
    cache_keys: HashMap<String, &'a RawValue>,
  }

  #[derive(Deserialize)]
  struct GoldenReference<'a> {
    #[serde(borrow)]
    gzip_hex: Option<&'a str>,
    #[serde(borrow)]
    json_hex: Option<&'a str>,
    #[serde(borrow)]
    error: Option<&'a str>,
  }

  macro_rules! recorded_trace_case {
    ($name:ident, $fixture:literal) => {
      #[test]
      fn $name() {
        compare_recorded_trace_builders(include_str!($fixture), &["merge", "multi", "direct"]);
      }
    };
  }

  recorded_trace_case!(recorded_trace_bare_array, "../tests/fixtures/trace_cases/case-00.json");
  recorded_trace_case!(
    recorded_trace_metadata_siblings_and_numbers,
    "../tests/fixtures/trace_cases/case-01.json"
  );
  recorded_trace_case!(
    recorded_trace_missing_and_string_tids,
    "../tests/fixtures/trace_cases/case-02.json"
  );
  recorded_trace_case!(recorded_trace_flow_id_phases, "../tests/fixtures/trace_cases/case-03.json");
  recorded_trace_case!(
    recorded_trace_process_labels_and_slim,
    "../tests/fixtures/trace_cases/case-04.json"
  );
  recorded_trace_case!(
    recorded_trace_multi_member_skip,
    "../tests/fixtures/trace_cases/case-05.json"
  );
  recorded_trace_case!(recorded_trace_empty_file, "../tests/fixtures/trace_cases/case-06.json");
  recorded_trace_case!(
    recorded_trace_all_members_non_trace,
    "../tests/fixtures/trace_cases/case-07.json"
  );
  recorded_trace_case!(
    recorded_trace_non_object_event,
    "../tests/fixtures/trace_cases/case-08.json"
  );
  recorded_trace_case!(
    recorded_trace_truthy_non_object_label_args,
    "../tests/fixtures/trace_cases/case-09.json"
  );
  recorded_trace_case!(
    recorded_trace_truthy_non_string_metadata_name,
    "../tests/fixtures/trace_cases/case-10.json"
  );
  recorded_trace_case!(recorded_trace_unexpected_end, "../tests/fixtures/trace_cases/case-11.json");
  recorded_trace_case!(
    recorded_trace_trailing_content,
    "../tests/fixtures/trace_cases/case-12.json"
  );
  recorded_trace_case!(recorded_trace_missing_colon, "../tests/fixtures/trace_cases/case-13.json");
  recorded_trace_case!(recorded_trace_missing_comma, "../tests/fixtures/trace_cases/case-14.json");
  recorded_trace_case!(recorded_trace_invalid_value, "../tests/fixtures/trace_cases/case-15.json");
  recorded_trace_case!(recorded_trace_invalid_escape, "../tests/fixtures/trace_cases/case-16.json");
  recorded_trace_case!(
    recorded_trace_unterminated_string,
    "../tests/fixtures/trace_cases/case-17.json"
  );
  recorded_trace_case!(recorded_trace_leading_zero, "../tests/fixtures/trace_cases/case-18.json");
  recorded_trace_case!(
    recorded_trace_invalid_object_key,
    "../tests/fixtures/trace_cases/case-19.json"
  );
  recorded_trace_case!(
    recorded_trace_missing_array_comma,
    "../tests/fixtures/trace_cases/case-20.json"
  );
  recorded_trace_case!(
    recorded_trace_missing_object_value,
    "../tests/fixtures/trace_cases/case-21.json"
  );
  recorded_trace_case!(recorded_trace_nan_literal, "../tests/fixtures/trace_cases/case-22.json");
  recorded_trace_case!(
    recorded_trace_infinity_literal,
    "../tests/fixtures/trace_cases/case-23.json"
  );
  recorded_trace_case!(
    recorded_trace_negative_infinity_literal,
    "../tests/fixtures/trace_cases/case-24.json"
  );
  recorded_trace_case!(
    recorded_trace_control_character,
    "../tests/fixtures/trace_cases/case-25.json"
  );
  recorded_trace_case!(recorded_trace_overflow_float, "../tests/fixtures/trace_cases/case-26.json");
  recorded_trace_case!(
    recorded_trace_invalid_unicode_escape,
    "../tests/fixtures/trace_cases/case-27.json"
  );

  #[test]
  fn merge_batches_keep_the_event_after_a_full_batch() {
    let document = serde_json::json!({
      "traceEvents": (0..=MERGE_BATCH_EVENTS).map(|_| serde_json::json!({"ph": "X"})).collect::<Vec<_>>(),
    });
    let mut output = Vec::new();
    let mut batcher = EventBatcher::new(&mut output);
    let mut tid_seq = IdSequencer::new(1);
    let mut flow_seq = IdSequencer::new(1);
    merge_one_trace(
      &document,
      Path::new("rank513.json"),
      0,
      &mut batcher,
      &mut tid_seq,
      &mut flow_seq,
      ArtifactShape::Full,
    )
    .unwrap();

    let fragment = String::from_utf8(output).unwrap();
    let events: Vec<Value> = serde_json::from_str(&format!("[{fragment}]")).unwrap();
    assert_eq!(events.len(), MERGE_BATCH_EVENTS + 1);
    assert_eq!(events[MERGE_BATCH_EVENTS]["pid"], "rank513");
  }

  #[test]
  fn recorded_trace_merge_builder_matches_seeded_corpus_last_slice() {
    compare_recorded_trace_builders(
      include_str!("../tests/fixtures/trace_cases/case-28.json"),
      &["merge"],
    );
  }

  #[test]
  fn recorded_trace_multi_builder_matches_seeded_corpus_last_slice() {
    compare_recorded_trace_builders(
      include_str!("../tests/fixtures/trace_cases/case-28.json"),
      &["multi"],
    );
  }

  #[test]
  fn recorded_trace_direct_builder_matches_seeded_corpus_last_slice() {
    compare_recorded_trace_builders(
      include_str!("../tests/fixtures/trace_cases/case-28.json"),
      &["direct"],
    );
  }

  fn compare_recorded_trace_builders(contents: &str, builders: &[&str]) {
    let fixture: GoldenFixture = serde_json::from_str(contents).unwrap();
    assert_eq!(fixture.source["base_commit"], "a572e7ca71858d9ba52f0abc2726fa44213210ac");
    assert_eq!(fixture.source["mtime_ns"], "$FIXED_MTIME_NS");
    let cases = [serde_json::from_str::<GoldenCase>(fixture.case.get()).unwrap()];

    let root = tempdir().unwrap();
    for case in &cases {
      for &relative in &case.paths {
        let encoded: &str = serde_json::from_str(fixture.corpus[relative].get()).unwrap();
        let path = root.path().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, decode_hex(encoded)).unwrap();
        let modified = SystemTime::UNIX_EPOCH
          + Duration::new(FIXED_MTIME_NS / 1_000_000_000, (FIXED_MTIME_NS % 1_000_000_000) as u32);
        File::options()
          .write(true)
          .open(path)
          .unwrap()
          .set_times(FileTimes::new().set_modified(modified))
          .unwrap();
      }
    }

    let mut comparisons = 0;
    let mut differences = Vec::new();
    for case in &cases {
      let name = case.name;
      let paths: Vec<PathBuf> =
        case.paths.iter().map(|relative| root.path().join(relative)).collect();
      let output = tempdir().unwrap();
      let case_paths = paths.as_slice();
      let output_dir = output.path();
      let corpus_root = root.path();
      let builder_checks = std::thread::scope(|scope| {
        builders
          .iter()
          .map(|&builder| {
            scope.spawn(move || {
              check_builder(
                builder,
                case,
                case_paths,
                ArtifactShape::from(case.slim),
                output_dir,
                corpus_root,
              )
            })
          })
          .collect::<Vec<_>>()
          .into_iter()
          .map(|handle| match handle.join() {
            Ok(differences) => differences,
            Err(payload) => std::panic::resume_unwind(payload),
          })
          .collect::<Vec<_>>()
      });
      comparisons += builder_checks.len();
      differences.extend(builder_checks.into_iter().flatten());
      for mode in ["gzip", "merge"] {
        let key: Value = serde_json::from_str(case.cache_keys[mode].get()).unwrap();
        assert_eq!(key["recorded_python_key"], "$SHA256(paths, slim, mode)");
        let expected = cache_key(&key, root.path(), ArtifactShape::from(case.slim), mode);
        match merge_cache_key(&paths, ArtifactShape::from(case.slim), mode) {
          Ok(actual) if actual == expected => {}
          Ok(actual) => {
            differences.push(format!("cache key differs for {name}/{mode}: {actual} != {expected}"))
          }
          Err(error) => {
            differences.push(format!("cache key failed for {name}/{mode}: {}", error.message()))
          }
        }
      }
    }
    println!("matched {comparisons} builder results and {} cache keys", cases.len() * 2);
    assert!(
      differences.is_empty(),
      "{} differential mismatches:\n{}",
      differences.len(),
      differences.join("\n")
    );
  }

  fn check_builder(
    builder: &str,
    case: &GoldenCase<'_>,
    paths: &[PathBuf],
    shape: ArtifactShape,
    output: &Path,
    root: &Path,
  ) -> Vec<String> {
    let name = case.name;
    let reference = &case.references[builder];
    let artifact = output.join(format!("{builder}.json.gz"));
    let actual = actual_artifact(builder, paths, shape, &artifact);
    let mut differences = Vec::new();
    if let Some(expected_error) = reference.error {
      match actual {
        Err(actual_error) if normalize_root(&actual_error, root) == expected_error => {}
        Err(actual_error) => differences.push(format!(
          "error text differs for {name}/{builder}: {:?} != {:?}",
          normalize_root(&actual_error, root),
          expected_error
        )),
        Ok(_) => {
          differences.push(format!("Rust succeeded for failing Python case {name}/{builder}"))
        }
      }
    } else {
      let recorded = decode_hex(reference.gzip_hex.unwrap());
      let expected_json = decode_hex(reference.json_hex.unwrap());
      if decompress(&recorded) != expected_json {
        differences.push(format!(
          "recorded reference gzip does not decompress to its JSON for {name}/{builder}"
        ));
      }
      match actual {
        Ok(actual) => {
          if decompress(&actual) != expected_json {
            differences.push(format!("JSON bytes differ for {name}/{builder}"));
          }
        }
        Err(error) => {
          differences.push(format!("unexpected Rust error for {name}/{builder}: {error}"))
        }
      }
    }
    differences
  }

  fn cache_key(reference: &Value, root: &Path, shape: ArtifactShape, mode: &str) -> String {
    let paths = reference["paths"]
      .as_array()
      .unwrap()
      .iter()
      .map(|entry| {
        assert_eq!(entry["mtime_ns"], "$FIXED_MTIME_NS");
        let path = root.join(entry["path"].as_str().unwrap());
        (
          path.to_string_lossy().into_owned(),
          entry["size"].as_u64().unwrap(),
          FIXED_MTIME_NS as i64,
        )
      })
      .collect();
    let payload = CacheKey { paths, slim: shape.is_slim(), mode };
    format!("{:x}", Sha256::digest(serde_json::to_vec(&payload).unwrap()))
  }

  fn normalize_root(value: &str, root: &Path) -> String {
    value.replace(root.to_str().unwrap(), "$TMPROOT")
  }

  fn decode_hex(value: &str) -> Vec<u8> {
    value
      .as_bytes()
      .as_chunks::<2>()
      .0
      .iter()
      .map(|pair| {
        let high = str_methods::hex_value(char::from(pair[0])).unwrap();
        let low = str_methods::hex_value(char::from(pair[1])).unwrap();
        (high << 4) | low
      })
      .collect()
  }
}
