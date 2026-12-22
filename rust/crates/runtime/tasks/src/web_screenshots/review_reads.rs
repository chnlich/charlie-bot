//! The image reads that a review run shows it made, read in the record format that its backend type writes
//! (`ReviewImageReads`).
//!
//! A `ReadTool` run writes a raw event stream: each read is a `tool_use` named `Read` in its assistant events, and the
//! `tool_result` of the same id in its user events. A `ViewImage` run records each view as an `ImageView` item in the
//! Codex rollout of its thread, a file named for the thread id under the Codex home's `sessions` tree.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, bail};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types::{
  CODEX_EVENT_MSG, IS_ERROR, MESSAGE_CONTENT_POINTER, READ_TOOL, TOOL_INPUT_FILE_PATH, TOOL_RESULT,
  TOOL_USE, TOOL_USE_ID,
};
use charliebot_core::home::{
  CODEX_HOME_ENV, CODEX_ROLLOUT_PREFIX, CODEX_SESSIONS_DIR_NAME, codex_home_dir, process_home_dir,
};
use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::ReviewImageReads;
use charliebot_services::usage::CODEX_THREAD_STARTED;
use charliebot_store::run_records::{RunRecord, read_run_record_file};
use serde_json::Value;
use url::Url;

/// The payload type of a Codex rollout event that carries one completed item, and the item type that records an image
/// view.
const ITEM_COMPLETED: &str = "item_completed";
const IMAGE_VIEW_ITEM: &str = "ImageView";
/// Reads the metadata of the review run whose raw record is `record`, from the record's own run directory. Its `backend`
/// names the backend that ran the review.
pub fn run_metadata(record: &Path) -> anyhow::Result<RunRecord> {
  let path =
    record.parent().context("the review record has no run directory")?.join(METADATA_FILE_NAME);
  read_run_record_file(&path)
    .with_context(|| format!("cannot read the review run's {}", path.display()))
}

/// The image-read format that the option `option_id` declares: its backend type's `review_image_reads`.
pub fn declared_reads(
  registry: &RuntimeHooks,
  cfg: &CharlieBotConfig,
  option_id: &str,
) -> anyhow::Result<ReviewImageReads> {
  let option = cfg.get_backend_option(option_id).with_context(|| {
    format!("the review backend {option_id} is not a configured backends.options entry")
  })?;
  let registration = registry
    .backend_type_of(&option.backend_type)
    .expect("the loader accepts only registered backend types");
  Ok(registration.traits.review_image_reads)
}

/// The image-read format that `backend` declares: a registered backend type's own `review_image_reads` (which the
/// improve host passes from `review/option.json` without a local `config.yaml`), or an option's type's
/// `review_image_reads` when `config.yaml` under `home` configures `backend` as a `backends.options` id.
pub fn declared_reads_for_round(
  registry: &RuntimeHooks,
  home: &Path,
  backend: &str,
) -> anyhow::Result<ReviewImageReads> {
  if let Some(registration) = registry.backend_type_of(backend) {
    return Ok(registration.traits.review_image_reads);
  }
  let cfg = registry.load_config(home)?;
  declared_reads(registry, &cfg, backend)
}

/// The thread id that a Codex record names in its `thread.started` event. The event is written when the run starts, so the
/// id is readable while the run is still running; the run's metadata gets its `native_session_id` only when it ends.
fn record_thread_id(record: &Path) -> anyhow::Result<String> {
  let text = fs::read_to_string(record)
    .with_context(|| format!("cannot read the review record {}", record.display()))?;
  for line in text.lines().filter(|line| !line.trim().is_empty()) {
    let event: Value = serde_json::from_str(line)
      .with_context(|| format!("a line of the review record {} is not JSON", record.display()))?;
    if event.get("type").and_then(Value::as_str) == Some(CODEX_THREAD_STARTED) {
      return event.get("thread_id").and_then(Value::as_str).map(str::to_string).with_context(
        || format!("the thread.started event of {} names no thread_id", record.display()),
      );
    }
  }
  bail!("the review record {} holds no thread.started event", record.display())
}

/// The image paths that the review run in `record` read, as the record writes them. A `ViewImage` run reads the rollout
/// under the Codex home of the thread that its record's `thread.started` event names.
pub fn read_paths(format: ReviewImageReads, record: &Path) -> anyhow::Result<Vec<PathBuf>> {
  read_paths_in(format, record, &codex_home()?)
}

/// `read_paths` with the Codex home given: a `ViewImage` run's rollouts are read under `codex_home`.
fn read_paths_in(
  format: ReviewImageReads,
  record: &Path,
  codex_home: &Path,
) -> anyhow::Result<Vec<PathBuf>> {
  match format {
    ReviewImageReads::None => {
      bail!(
        "the review's backend type cannot read images, so its review run shows no read of a screenshot"
      )
    }
    ReviewImageReads::ReadTool { .. } => claude_read_paths(record),
    ReviewImageReads::ViewImage => codex_view_paths(codex_home, &record_thread_id(record)?),
  }
}

/// The Codex home: `CODEX_HOME` when it is set, else `~/.codex`, as the Codex child process resolves it.
fn codex_home() -> anyhow::Result<PathBuf> {
  let codex_home = std::env::var_os(CODEX_HOME_ENV).map(PathBuf::from);
  let home = process_home_dir();
  codex_home_dir(codex_home.as_deref(), Some(home.as_path()))
    .context("neither CODEX_HOME nor a home directory names the Codex home")
}

/// The `Read` calls of a raw event stream whose result was not an error. A call with no result, or with an error result,
/// is not a read.
fn claude_read_paths(record: &Path) -> anyhow::Result<Vec<PathBuf>> {
  let text = fs::read_to_string(record)
    .with_context(|| format!("cannot read the review record {}", record.display()))?;
  let mut reads: Vec<(String, PathBuf)> = Vec::new();
  let mut succeeded: Vec<String> = Vec::new();
  for (index, line) in text.lines().enumerate().filter(|(_, line)| !line.trim().is_empty()) {
    let event: Value = serde_json::from_str(line).with_context(|| {
      format!("line {} of the review record {} is not JSON", index + 1, record.display())
    })?;
    let Some(blocks) = event.pointer(MESSAGE_CONTENT_POINTER).and_then(Value::as_array) else {
      continue;
    };
    for block in blocks {
      match block.get("type").and_then(Value::as_str) {
        Some(TOOL_USE) if block.get("name").and_then(Value::as_str) == Some(READ_TOOL) => {
          let id = block.get("id").and_then(Value::as_str);
          let file = block
            .get("input")
            .and_then(|input| input.get(TOOL_INPUT_FILE_PATH))
            .and_then(Value::as_str);
          if let (Some(id), Some(file)) = (id, file) {
            reads.push((id.to_string(), PathBuf::from(file)));
          }
        }
        Some(TOOL_RESULT) if block.get(IS_ERROR).and_then(Value::as_bool) != Some(true) => {
          if let Some(id) = block.get(TOOL_USE_ID).and_then(Value::as_str) {
            succeeded.push(id.to_string());
          }
        }
        _ => {}
      }
    }
  }
  Ok(reads.into_iter().filter(|(id, _)| succeeded.contains(id)).map(|(_, path)| path).collect())
}

/// The images that the newest rollout of `thread_id` under `codex_home` records as viewed. A failed view writes no
/// `ImageView` item, so every item is a successful read.
fn codex_view_paths(codex_home: &Path, thread_id: &str) -> anyhow::Result<Vec<PathBuf>> {
  let sessions = codex_home.join(CODEX_SESSIONS_DIR_NAME);
  let suffix = format!("{thread_id}.jsonl");
  let mut rollouts = Vec::new();
  collect_rollouts(&sessions, &suffix, &mut rollouts)?;
  let newest = rollouts
    .into_iter()
    .map(|path| Ok((modified(&path)?, path)))
    .collect::<anyhow::Result<Vec<(SystemTime, PathBuf)>>>()?
    .into_iter()
    .max_by_key(|(time, _)| *time)
    .with_context(|| {
      format!("no Codex rollout of thread {thread_id} under {}", sessions.display())
    })?
    .1;
  let text = fs::read_to_string(&newest)
    .with_context(|| format!("cannot read the rollout {}", newest.display()))?;
  let mut paths = Vec::new();
  for line in text.lines().filter(|line| !line.trim().is_empty()) {
    let event: Value = serde_json::from_str(line)
      .with_context(|| format!("a line of the rollout {} is not JSON", newest.display()))?;
    let payload = event.get("payload");
    let is_view = event.get("type").and_then(Value::as_str) == Some(CODEX_EVENT_MSG)
      && payload.and_then(|payload| payload.get("type")).and_then(Value::as_str)
        == Some(ITEM_COMPLETED)
      && payload.and_then(|payload| payload.pointer("/item/type")).and_then(Value::as_str)
        == Some(IMAGE_VIEW_ITEM);
    if !is_view {
      continue;
    }
    let url = payload
      .and_then(|payload| payload.pointer("/item/path"))
      .and_then(Value::as_str)
      .with_context(|| format!("an ImageView item of {} names no path", newest.display()))?;
    let path = Url::parse(url)
      .with_context(|| format!("an ImageView path of {} is not a URL: {url}", newest.display()))?
      .to_file_path()
      .map_err(|()| {
        anyhow::anyhow!("an ImageView path of {} is not a file URL: {url}", newest.display())
      })?;
    paths.push(path);
  }
  Ok(paths)
}

/// Collects each file under `root` whose name is a rollout's and ends with `suffix`.
fn collect_rollouts(root: &Path, suffix: &str, found: &mut Vec<PathBuf>) -> anyhow::Result<()> {
  if !root.is_dir() {
    return Ok(());
  }
  for entry in fs::read_dir(root).with_context(|| format!("cannot list {}", root.display()))? {
    let path = entry.with_context(|| format!("cannot list {}", root.display()))?.path();
    if path.is_dir() {
      collect_rollouts(&path, suffix, found)?;
    } else if path
      .file_name()
      .and_then(|name| name.to_str())
      .is_some_and(|name| name.starts_with(CODEX_ROLLOUT_PREFIX) && name.ends_with(suffix))
    {
      found.push(path);
    }
  }
  Ok(())
}

fn modified(path: &Path) -> anyhow::Result<SystemTime> {
  fs::metadata(path)
    .and_then(|metadata| metadata.modified())
    .with_context(|| format!("cannot stat {}", path.display()))
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::*;
  use crate::web_screenshots::check_review_reads;

  /// The Codex positive: a rollout fixture that views the seven named screenshots and the demo.
  const CODEX_IMAGE_VIEWS: &str =
    include_str!("../../tests/fixtures/review_reads/codex_rollout_image_views.jsonl");
  /// The Codex negative: the rollout of run 01a268fd, whose `view_image` names a missing file.
  const CODEX_FAILED_VIEW: &str =
    include_str!("../../tests/fixtures/review_reads/codex_failed_view_rollout.jsonl");
  /// The Claude negative: run d7d42450's five `Read` calls of PNG files, each answered by an error.
  const CLAUDE_PNG_READS: &str =
    include_str!("../../tests/fixtures/review_reads/claude_run_png_reads.ndjson");
  const CODEX_RUN_RECORD: &str =
    include_str!("../../tests/fixtures/review_reads/codex_run_agent.raw.ndjson");
  const CODEX_RUN_METADATA: &str =
    include_str!("../../tests/fixtures/review_reads/codex_run_metadata.json");

  const CODEX_THREAD: &str = "01a26861-85cc-7290-bee1-b3237d236dac";
  const FAILED_VIEW_THREAD: &str = "review-failed-view-test-thread";
  const SYNTHETIC_THREAD: &str = "review-test-thread";
  /// The seven screenshots that the review of run 4777b481 was asked to read, by file name.
  const NAMED: [&str; 7] = [
    "sitrep_new_1920x955.png",
    "sitrep_new_1920x955_full.png",
    "sitrep_new_2560x955.png",
    "sitrep_new_3840x955.png",
    "sitrep_new_411x830.png",
    "sitrep_new_859x826.png",
    "sitrep_new_954x730.png",
  ];

  /// The evidence directory of a test: the seven named screenshots, each an empty file.
  fn evidence_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temporary directory is available");
    for name in NAMED.iter().chain(["demo_approved_1920x955.png"].iter()) {
      fs::write(dir.path().join(name), b"").expect("the screenshot is written");
    }
    dir
  }

  /// A fixture with its evidence placeholder replaced by the test's evidence directory.
  fn rooted(text: &str, dir: &Path) -> String {
    text.replace("__EVIDENCE__", &dir.display().to_string())
  }

  fn named() -> Vec<String> {
    NAMED.iter().map(|name| name.to_string()).collect()
  }

  /// A Codex home whose rollout of `thread` holds `text`, at the path the Codex CLI writes.
  fn codex_home_with_rollout(thread: &str, text: &str) -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("temporary directory is available");
    let day = home.path().join("sessions/2026/12/11");
    fs::create_dir_all(&day).expect("the sessions tree is created");
    fs::write(day.join(format!("rollout-2026-12-11T19-52-31-{thread}.jsonl")), text)
      .expect("the rollout is written");
    home
  }

  fn codex_record_with_thread(evidence: &Path, thread: &str) -> PathBuf {
    let record = evidence.join("agent.raw.ndjson");
    let event = serde_json::json!({"type": CODEX_THREAD_STARTED, "thread_id": thread});
    fs::write(&record, format!("{event}\n")).expect("the record is written");
    record
  }

  /// The run metadata of the Codex review as it reads while the run is still running: no `native_session_id` yet.
  fn running_metadata() -> String {
    serde_json::json!({
      "id": "synthetic-run",
      "session_id": "synthetic-session",
      "backend": "synthetic-codex",
    })
    .to_string()
  }

  /// A rollout with an `ImageView` for each named evidence file.
  fn codex_rollout(evidence: &Path, viewed: &[&str]) -> String {
    viewed
      .iter()
      .map(|name| {
        let path =
          url::Url::from_file_path(evidence.join(name)).expect("the evidence path is a file URL");
        serde_json::json!({
          "type": CODEX_EVENT_MSG,
          "payload": {
            "type": ITEM_COMPLETED,
            "item": {"type": IMAGE_VIEW_ITEM, "path": path.to_string()},
          }
        })
        .to_string()
      })
      .collect::<Vec<_>>()
      .join("\n")
  }

  /// A rollout fixture rooted at the test evidence directory and rewritten to its synthetic thread id.
  fn rooted_rollout(text: &str, evidence: &Path, thread: &str) -> String {
    rooted(text, evidence)
      .lines()
      .map(|line| {
        let mut event: Value =
          serde_json::from_str(line).expect("the rollout fixture line is JSON");
        if let Some(payload) = event.get_mut("payload").and_then(Value::as_object_mut)
          && payload.contains_key("thread_id")
        {
          payload.insert("thread_id".to_string(), Value::String(thread.to_string()));
        }
        event.to_string()
      })
      .collect::<Vec<_>>()
      .join("\n")
  }

  #[test]
  fn a_codex_run_that_viewed_each_named_screenshot_passes_the_check() {
    let evidence = evidence_dir();
    let home = codex_home_with_rollout(
      SYNTHETIC_THREAD,
      &rooted_rollout(CODEX_IMAGE_VIEWS, evidence.path(), SYNTHETIC_THREAD),
    );
    let record = codex_record_with_thread(evidence.path(), SYNTHETIC_THREAD);

    let reads = read_paths_in(ReviewImageReads::ViewImage, &record, home.path())
      .expect("the rollout's views are read");
    assert_eq!(reads.len(), 8, "the seven named views and the demo");

    check_review_reads(&record, &reads, evidence.path(), &named())
      .expect("every named screenshot was viewed");
  }

  #[test]
  fn a_codex_run_still_running_with_views_of_each_named_screenshot_passes_the_landing_reading() {
    let evidence = evidence_dir();
    let viewed: Vec<&str> = NAMED.iter().copied().chain(["demo_approved_1920x955.png"]).collect();
    let home = codex_home_with_rollout(SYNTHETIC_THREAD, &codex_rollout(evidence.path(), &viewed));
    let record = codex_record_with_thread(evidence.path(), SYNTHETIC_THREAD);
    fs::write(evidence.path().join(METADATA_FILE_NAME), running_metadata())
      .expect("the metadata is written");

    let metadata = run_metadata(&record).expect("the metadata reads");
    assert_eq!(
      metadata.native_session_id, None,
      "the run has not ended, so its metadata names no session"
    );
    let reads = read_paths_in(ReviewImageReads::ViewImage, &record, home.path())
      .expect("the record names the rollout's thread");

    check_review_reads(&record, &reads, evidence.path(), &named())
      .expect("every named screenshot was viewed");
  }

  #[test]
  fn a_codex_run_still_running_that_did_not_view_one_named_screenshot_is_refused() {
    let evidence = evidence_dir();
    let viewed: Vec<&str> =
      NAMED.iter().copied().filter(|name| *name != "sitrep_new_954x730.png").collect();
    let home = codex_home_with_rollout(SYNTHETIC_THREAD, &codex_rollout(evidence.path(), &viewed));
    let record = codex_record_with_thread(evidence.path(), SYNTHETIC_THREAD);

    let reads = read_paths_in(ReviewImageReads::ViewImage, &record, home.path())
      .expect("the rollout is read");
    let refusal = check_review_reads(&record, &reads, evidence.path(), &named())
      .expect_err("one view is missing");
    assert!(refusal.to_string().contains("shows no read of sitrep_new_954x730.png"), "{refusal:#}");
  }

  #[test]
  fn a_codex_record_without_a_thread_started_event_is_refused() {
    let evidence = evidence_dir();
    let home = tempfile::tempdir().expect("temporary directory is available");
    let record = evidence.path().join("agent.raw.ndjson");
    fs::write(&record, "{\"type\":\"turn.started\"}\n").expect("the record is written");

    let refusal = read_paths_in(ReviewImageReads::ViewImage, &record, home.path())
      .expect_err("the record names no thread");
    assert!(refusal.to_string().contains("holds no thread.started event"), "{refusal:#}");
  }

  #[test]
  fn a_codex_record_with_no_rollout_is_refused() {
    let evidence = evidence_dir();
    let record = codex_record_with_thread(evidence.path(), SYNTHETIC_THREAD);
    let home = tempfile::tempdir().expect("temporary directory is available");

    let refusal = read_paths_in(ReviewImageReads::ViewImage, &record, home.path())
      .expect_err("the record's rollout is missing")
      .to_string();
    assert!(refusal.contains("no Codex rollout of thread review-test-thread"), "{refusal}");
  }

  #[test]
  fn a_codex_view_that_failed_writes_no_read_so_the_check_names_the_screenshot() {
    let evidence = evidence_dir();
    let home = codex_home_with_rollout(
      FAILED_VIEW_THREAD,
      &rooted_rollout(CODEX_FAILED_VIEW, evidence.path(), FAILED_VIEW_THREAD),
    );
    let record = codex_record_with_thread(evidence.path(), FAILED_VIEW_THREAD);

    let reads = read_paths_in(ReviewImageReads::ViewImage, &record, home.path())
      .expect("the rollout is read");
    assert!(reads.is_empty(), "a failed view_image writes no ImageView item: {reads:?}");

    let refusal = check_review_reads(&record, &reads, evidence.path(), &named())
      .expect_err("nothing was viewed");
    assert!(
      refusal.to_string().contains("shows no read of sitrep_new_1920x955.png"),
      "{refusal:#}"
    );
  }

  #[test]
  fn a_claude_run_whose_png_reads_all_failed_shows_no_read() {
    let evidence = evidence_dir();
    let record = evidence.path().join("agent.raw.ndjson");
    fs::write(&record, rooted(CLAUDE_PNG_READS, evidence.path())).expect("the record is written");

    let reads = read_paths(ReviewImageReads::ReadTool { per_option: false }, &record)
      .expect("the record is read");
    assert!(reads.is_empty(), "every PNG read answered with an error: {reads:?}");

    let refusal = check_review_reads(&record, &reads, evidence.path(), &named())
      .expect_err("no read succeeded");
    assert!(refusal.to_string().contains("shows no read of"), "{refusal:#}");
  }

  #[test]
  fn the_thread_of_a_codex_record_is_the_thread_it_starts() {
    let dir = tempfile::tempdir().expect("temporary directory is available");
    let record = dir.path().join("agent.raw.ndjson");
    fs::write(&record, CODEX_RUN_RECORD).expect("the record is written");

    assert_eq!(record_thread_id(&record).expect("the record names its thread"), CODEX_THREAD);
  }

  #[test]
  fn the_run_metadata_names_the_backend_of_its_record() {
    let dir = tempfile::tempdir().expect("temporary directory is available");
    fs::write(dir.path().join("metadata.json"), CODEX_RUN_METADATA)
      .expect("the metadata is written");
    let record = dir.path().join("agent.raw.ndjson");

    let metadata = run_metadata(&record).expect("the metadata reads");
    assert_eq!(metadata.backend.as_deref(), Some("codex-gpt-luna"));
  }

  #[test]
  fn a_backend_type_that_reads_no_image_refuses_to_show_a_read() {
    let dir = tempfile::tempdir().expect("temporary directory is available");
    let record = dir.path().join("agent.raw.ndjson");

    let refusal = read_paths(ReviewImageReads::None, &record)
      .expect_err("no format reads an image")
      .to_string();
    assert!(refusal.contains("cannot read images"), "{refusal}");
  }

  #[test]
  fn round_reads_resolve_a_registered_backend_type_without_config_yaml() {
    use charliebot_core::config::BackendOption;
    use charliebot_services::backend::{
      AgentBackend, BackendFactory, BackendTraits, BackendTypeRegistration, LaunchArgs, ResumeStyle,
    };
    use std::sync::Arc;

    struct NoFactory;
    impl BackendFactory for NoFactory {
      fn build(
        &self,
        _option: Option<&BackendOption>,
        _cfg: &CharlieBotConfig,
        _launch: LaunchArgs,
      ) -> anyhow::Result<Box<dyn AgentBackend>> {
        anyhow::bail!("unused")
      }
    }

    let mut hooks = RuntimeHooks::new();
    hooks
      .backend_type(BackendTypeRegistration {
        type_name: "codex",
        traits: BackendTraits {
          resume: ResumeStyle::NativeId,
          restart_reattach: true,
          preassigned_session_id: false,
          family_prefix: None,
          manual_compact: false,
          compact_hint: None,
          resume_reloads_instructions: true,
          review_image_reads: ReviewImageReads::ViewImage,
        },
        option_model: |_| Ok(()),
        factory: Arc::new(NoFactory),
        lifecycle: None,
        translate_fallback: false,
      })
      .unwrap();
    let home = tempfile::tempdir().expect("temporary directory is available");
    let format = declared_reads_for_round(&hooks, home.path(), "codex")
      .expect("type resolves without config.yaml");
    assert_eq!(format, ReviewImageReads::ViewImage);
  }
}
