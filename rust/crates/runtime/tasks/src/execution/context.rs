//! The prompt context that each kind of run is given: batch-only, later-messages, review, work, cold-read and step.

use super::failover::*;
use super::model::*;
use super::outside_stop;
use super::support::*;
use crate::cold_read::{self};
use crate::landing_result_input;
use crate::prompts::{self};
use crate::review;
use crate::review_overlap;
use crate::review_text::{self, ReviewCommits};
use crate::review_verdict;
use crate::task_input_prompt::compose_input_prompt;
use crate::{cold_read_shorthand, reader_vocabulary};
use anyhow::{Context, anyhow};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::fsutil;
use charliebot_core::text_repr;
use charliebot_store::ChatEventHistory;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{COLD_READ_PAGE_PATH_FIELD, SessionMetadata, TaskType};
use charliebot_store::run_records::{self, RunKind, RunRecord};
use serde_json::{Map, json};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

impl TaskExecutionAdapter {
  pub(super) async fn batch_only_context(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
  ) -> anyhow::Result<String> {
    let batch = self
      .features
      .store
      .chat_events_by_ids_in_history_order_sync(&meta.id, &run.input_event_ids)?;
    let provenance = if batch.is_empty() {
      Map::new()
    } else {
      self.dispatch.child_report_provenances(&batch).await?
    };
    let (content, _) = compose_input_prompt(&self.features, meta, &batch, &provenance)?;
    if content.trim().is_empty() {
      // An outside stop's continuation of a run that claimed no chat events — a first work run's
      // input is its launch prompt — resumes the conversation that already holds that prompt, so
      // its input only says to continue.
      if outside_stop::is_continuation(&meta.id, run) {
        return Ok(outside_stop::CONTINUATION_INPUT.to_string());
      }
      anyhow::bail!("run {} continues a conversation but claims no consumable input", run.id);
    }
    let record = crate::land::read_landing_record(&self.features.store.session_dir(&meta.id))?;
    Ok(landing_result_input::with_landing_note(run.kind, &batch, record.as_ref(), content))
  }

  pub(super) async fn later_messages_section(
    &self,
    meta: &SessionMetadata,
    work_run: &RunRecord,
    history: &ChatEventHistory,
  ) -> anyhow::Result<String> {
    let mut claimed_ids = Vec::new();
    let mut found_work_run = false;
    for run in self.features.store.list_run_records_sync(&meta.id)? {
      if run.kind != RunKind::Work {
        continue;
      }
      claimed_ids.extend(run.input_event_ids);
      if run.id == work_run.id {
        found_work_run = true;
        break;
      }
    }
    anyhow::ensure!(
      found_work_run,
      "review of run {}: it is not a work run of node {}",
      work_run.id,
      meta.id
    );
    if claimed_ids.is_empty() {
      return Ok(String::new());
    }
    let mut events_by_id = HashMap::new();
    for event in history.iter() {
      if let Some(id) = event.get("id").and_then(CompactValue::as_str) {
        events_by_id.insert(id, event);
      }
    }
    let events = claimed_ids
      .iter()
      .map(|event_id| {
        events_by_id.get(event_id.as_str()).map(|event| (*event).clone()).ok_or_else(|| {
          anyhow!("review input event {event_id} is missing from node {} history", meta.id)
        })
      })
      .collect::<anyhow::Result<Vec<_>>>()?;
    let provenance = self.dispatch.child_report_provenances(&events).await?;
    let (content, _) = compose_input_prompt(&self.features, meta, &events, &provenance)?;
    if content.trim().is_empty() {
      return Ok(String::new());
    }
    Ok(format!("**Later Messages:**\n{content}"))
  }

  pub(super) async fn build_review_context(
    &self,
    session_id: &str,
    work_run: &RunRecord,
    review_run: &RunRecord,
    history: &ChatEventHistory,
  ) -> anyhow::Result<String> {
    if review_verdict::has_no_repository(work_run) {
      return self.build_repo_less_review_context(session_id, work_run, history).await;
    }
    anyhow::ensure!(
      work_run.branch_name.as_deref().is_some_and(|value| !value.is_empty())
        && work_run.worktree_path.as_deref().is_some_and(|value| !value.is_empty())
        && work_run.repo_path.as_deref().is_some_and(|value| !value.is_empty())
        && work_run.base_branch.as_deref().is_some_and(|value| !value.is_empty()),
      "review of work run {} needs its exact repo/base/branch/worktree provenance; an unset base is never silently replaced with main",
      work_run.id
    );
    let meta = self.features.store.load_meta(session_id).await?;
    anyhow::ensure!(
      meta.as_ref().is_some_and(|meta| meta.task.is_some()),
      "review of work run {} needs its node's task record for the spec",
      work_run.id
    );
    let meta = meta.expect("the task record was checked above");
    let spec = review_text::review_spec_text(
      meta.task.as_ref().expect("the task record was checked above"),
    )?;
    let worker_log_path =
      self.features.store.run_dir(session_id, &work_run.id).join(run_records::RUN_EVENTS_NAME);
    let worker_summary =
      review::extract_review_context(session_id, &work_run.id, &worker_log_path).await;
    let branch = work_run.branch_name.as_deref().expect("the review provenance was checked above");
    let worktree =
      work_run.worktree_path.as_deref().expect("the review provenance was checked above");
    let base = work_run.base_branch.as_deref().expect("the review provenance was checked above");
    let overlap = review_overlap::overlap_context(Path::new(worktree), branch, base).await;
    let mut context_lines = review_text::review_context_lines(
      &spec,
      &self.later_messages_section(&meta, work_run, history).await?,
      worker_summary.as_deref(),
      overlap.as_deref(),
      &format!("(work run {})", work_run.id),
    );
    if let Some(head) = self.queued_moved_head(session_id, review_run)? {
      context_lines.insert(0, review_text::queued_moved_head_line(&head));
    }
    let work_commits = review_run.work_commits.ok_or_else(|| {
      anyhow!(
        "review run {} of a repo task records no work_commits; the review cannot pick its steps",
        review_run.id
      )
    })?;
    let landing = crate::land::read_landing_record(&self.features.store.session_dir(session_id))?;
    let batch = self
      .features
      .store
      .chat_events_by_ids_in_history_order_sync(session_id, &review_run.input_event_ids)?;
    if let Some(note) =
      landing_result_input::landing_note(RunKind::Review, &batch, landing.as_ref())
    {
      context_lines.insert(0, note);
    }
    let commits = ReviewCommits {
      work_commits,
      fix_rounds_left: crate::land::fix_rounds_left(landing.as_ref()),
    };
    Ok(prompts::review_task_context(
      branch,
      worktree,
      base,
      commits,
      crate::delivery_mode::of_task(meta.task.as_ref()),
      &worker_log_path,
      &context_lines.join("\n"),
    ))
  }

  pub(super) async fn build_repo_less_review_context(
    &self,
    session_id: &str,
    work_run: &RunRecord,
    history: &ChatEventHistory,
  ) -> anyhow::Result<String> {
    let meta = self.features.store.load_meta(session_id).await?;
    anyhow::ensure!(
      meta.as_ref().is_some_and(|meta| meta.task.is_some()),
      "review of work run {} needs its node's task record for the spec",
      work_run.id
    );
    let meta = meta.expect("the task record was checked above");
    let spec = review_text::review_spec_text(
      meta.task.as_ref().expect("the task record was checked above"),
    )?;
    let worker_log_path =
      self.features.store.run_dir(session_id, &work_run.id).join(run_records::RUN_EVENTS_NAME);
    let worker_summary =
      review::extract_review_context(session_id, &work_run.id, &worker_log_path).await;
    Ok(prompts::repo_less_review_task_context(
      &worker_log_path,
      &spec,
      &self.later_messages_section(&meta, work_run, history).await?,
      worker_summary.as_deref(),
    ))
  }

  pub(super) async fn work_description(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
  ) -> anyhow::Result<String> {
    let spec_text = meta
      .task
      .as_ref()
      .map(|task| task.goal.as_str())
      .filter(|goal| !goal.trim().is_empty())
      .unwrap_or_default();
    let batch = self
      .features
      .store
      .chat_events_by_ids_in_history_order_sync(&meta.id, &run.input_event_ids)?;
    let provenance = if batch.is_empty() {
      Map::new()
    } else {
      self.dispatch.child_report_provenances(&batch).await?
    };
    let (content, _) = compose_input_prompt(&self.features, meta, &batch, &provenance)?;
    let description = [spec_text, content.as_str()]
      .into_iter()
      .filter(|part| !part.is_empty())
      .collect::<Vec<_>>()
      .join("\n\n");
    if description.trim().is_empty() {
      anyhow::bail!("run {} has no task spec and no input; nothing to execute", run.id);
    }
    Ok(description)
  }

  pub(super) async fn build_work_context(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    run: &RunRecord,
    task_type: TaskType,
  ) -> anyhow::Result<String> {
    if task_type == TaskType::ColdRead {
      return self.build_cold_read_context(meta, run);
    }
    let description = self.work_description(meta, run).await?;
    if task_type == TaskType::Verify {
      let checkout = self.features.services.repo_root.clone();
      return prompts::render_task_body(&checkout, &description);
    }
    let checkout = self.features.services.repo_root.clone();
    let mut parts = vec![prompts::render_session_info(&checkout, &meta.name)?];
    let task = meta.task.as_ref();
    let Some(task_repo) = task.and_then(|task| task.repo_path.as_deref()) else {
      parts.push(prompts::render_task_body(&checkout, &description)?);
      return Ok(
        parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n"),
      );
    };
    if backend_runs_beyond_this_host(meta) {
      // The launcher decides where the process works, so this host prepares no worktree and the brief names none:
      // a path here would be a place that exists on this host only, and the round's protocol owns the real one.
      parts.push(prompts::render_task_body(&checkout, &description)?);
      return Ok(
        parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n"),
      );
    }
    let repo_path =
      fs::canonicalize(task_repo).with_context(|| format!("resolving repository {task_repo}"))?;
    let mut base_branch =
      run.base_branch.clone().or_else(|| task.and_then(|task| task.base_branch.clone()));
    let mut branch_name = run.branch_name.clone();
    let mut worktree_path = run.worktree_path.clone();
    let mut start_point = None;
    if base_branch.is_none() || branch_name.is_none() || worktree_path.is_none() {
      let (resolved_base, resolved_branch, resolved_worktree, resolved_start) =
        self.prepare_worktree(cfg, meta, run, &repo_path).await?;
      base_branch = Some(resolved_base);
      branch_name = Some(resolved_branch);
      worktree_path = Some(resolved_worktree);
      start_point = Some(resolved_start);
    }
    let base_branch = base_branch.context("worktree preparation returned no base branch")?;
    let branch_name = branch_name.context("worktree preparation returned no branch name")?;
    let worktree_path = worktree_path.context("worktree preparation returned no worktree path")?;
    let origin = format!("`{base_branch}`")
      + &start_point.map_or_else(String::new, |point| format!(" @ `{point}`"));
    parts.push(prompts::render_worktree_bindings(
      &checkout,
      task_type,
      &prompts::binding_intro(&checkout, run)?,
      &branch_name,
      &origin,
      &worktree_path,
      &repo_path.to_string_lossy(),
    )?);
    parts.push(prompts::render_task_body(&checkout, &description)?);
    if task.is_some_and(|task| task.keep_worktree) {
      parts.push(prompts::render_worktree_persistence(&checkout)?);
    }
    Ok(parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n"))
  }

  /// The cold-read run's whole input: the page text, one blank line, then the questions. The launch records the page's
  /// sha256 on the run's evidence file first, so the report states what this run read (`_build_cold_read_context`).
  pub(super) fn build_cold_read_context(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
  ) -> anyhow::Result<String> {
    let cold = cold_spec(meta, &run.id)?;
    let page_bytes = fs::read(&cold.page_path)
      .with_context(|| format!("reading cold-read page {}", cold.page_path))?;
    let evidence = json!({ (COLD_READ_PAGE_PATH_FIELD): cold.page_path, "page_sha256": cold_read::page_sha256(&page_bytes) });
    let evidence_path =
      self.features.store.run_dir(&meta.id, &run.id).join(cold_read::EVIDENCE_FILENAME);
    fsutil::atomic_write_text_renamed(
      &evidence_path,
      &text_repr::json_dumps(&evidence, &text_repr::DEFAULT_JSON),
    )?;
    let checkout = self.features.services.repo_root.clone();
    let (_system_prompt, questions) = cold_read::load_texts(&checkout)?;
    let page_text = String::from_utf8(page_bytes)
      .with_context(|| format!("decoding cold-read page {}", cold.page_path))?;
    let config = self.features.config.get()?;
    let rule = cold_read_shorthand::page_rule(
      &self.features.hooks,
      &config.charliebot_home,
      &checkout,
      &page_text,
    )?;
    let vocabulary = reader_vocabulary::probe_block(&checkout, &config.ui)?;
    cold_read::probe_input(&page_text, &vocabulary, &rule, &questions, &cold.trigger)
  }

  pub(super) fn build_step_context(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    step_prompt: &str,
    task_type: TaskType,
  ) -> anyhow::Result<String> {
    let checkout = self.features.services.repo_root.clone();
    let mut parts = vec![prompts::render_session_info(&checkout, &meta.name)?];
    if let (Some(repo_path), Some(base_branch), Some(branch_name), Some(worktree_path)) =
      (&run.repo_path, &run.base_branch, &run.branch_name, &run.worktree_path)
    {
      parts.push(prompts::render_worktree_bindings(
        &checkout,
        task_type,
        &prompts::binding_intro(&checkout, run)?,
        branch_name,
        &format!("`{base_branch}`"),
        worktree_path,
        repo_path,
      )?);
    }
    parts.push(prompts::render_task_body(&checkout, step_prompt)?);
    Ok(parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n"))
  }
}
