mod input;
#[cfg(test)]
mod tests;

use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use charliebot_agents::agent_environment;
use charliebot_agents::tool_less_pool::{ToolLessCall, tool_less_text};
use charliebot_compat::routing;
use charliebot_core::config::CallClass;
use charliebot_core::secret_mask::SecretMask;
use charliebot_services::{HookError, Late, RuntimeHooks, caller};
use charliebot_store::ChatEvent;
use charliebot_store::control_events::SOURCE_SESSION_ID_FIELD;
use charliebot_store::layout::data_dir;
use charliebot_tasks::task_runtime::TaskRuntime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::fs::OpenOptions;
use tokio::io::AsyncWriteExt;

const PATH: &str = "/api/sessions/{session_id}/english-lines";
const FILE: &str = "english_lines.jsonl";
const SYSTEM: &str = include_str!("english_line_prompt.md");
const LIMIT: Duration = Duration::from_secs(30);

#[derive(Serialize, Deserialize)]
struct Line {
  event_id: String,
  en: String,
  why: String,
}

pub fn register(hooks: &mut RuntimeHooks, tasks: &Late<TaskRuntime>) -> Result<(), HookError> {
  hooks.template_global_stable("english_enabled", |features| {
    let cfg = features.config.get().map_err(|e| e.to_string())?;
    Ok(cfg.backends.calls.get(CallClass::English).is_some().into())
  })?;
  let runtime = tasks.clone();
  hooks.stored_input_hooks.push(Arc::new(move |event| {
    let tasks = runtime.get();
    Box::pin(async move {
      if let Err(reason) = suggest(tasks, event).await {
        tracing::info!(reason, "english_line_skipped");
      }
    })
  }));
  let runtime = tasks.clone();
  hooks.router_patterns(
    move |_| Router::new().route(PATH, routing::get_only(read)).with_state(runtime.get()),
    &[PATH],
  )
}

async fn read(
  State(tasks): State<Arc<TaskRuntime>>,
  Path(id): Path<String>,
  headers: HeaderMap,
) -> Response {
  let features = &tasks.features;
  match caller::resolve_caller(&headers, features) {
    Ok(user) if user.is_operator() => {}
    Ok(_) => return StatusCode::FORBIDDEN.into_response(),
    Err(response) => return response,
  }
  if !id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    || !features.config.get().is_ok_and(|cfg| cfg.backends.calls.get(CallClass::English).is_some())
  {
    return StatusCode::NOT_FOUND.into_response();
  }
  let file = data_dir(&features.store.session_dir(&id)).join(FILE);
  let mut rows = Vec::new();
  match tokio::fs::read_to_string(file).await {
    Ok(text) => {
      for row in text.lines() {
        let Ok(line) = serde_json::from_str::<Line>(row) else {
          return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        rows.push(line);
      }
    }
    Err(e) if e.kind() == ErrorKind::NotFound => {}
    Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
  }
  Json(rows).into_response()
}

async fn suggest(tasks: Arc<TaskRuntime>, event: ChatEvent) -> Result<(), &'static str> {
  let features = &tasks.features;
  let cfg = features.config.get().map_err(|_| "configuration")?;
  if cfg.backends.calls.get(CallClass::English).is_none() {
    return Ok(());
  }
  let field = |key| event.get(key).and_then(ChatEvent::as_str);
  let id = field(SOURCE_SESSION_ID_FIELD).ok_or("session")?;
  let event_id = field("id").ok_or("event")?;
  let message = input::message(&event).ok_or("input")?;
  let store = features.store.clone();
  let session = id.to_owned();
  let target = event_id.to_owned();
  let home = cfg.charliebot_home.clone();
  let prompt = tokio::task::spawn_blocking(move || {
    let history = store.load_chat_events_shared_sync(&session).map_err(|_| "history")?;
    let end = history
      .iter()
      .position(|e| e.get("id").and_then(ChatEvent::as_str) == Some(&target))
      .ok_or("history")?;
    let mask = SecretMask::load(&home).map_err(|_| "mask")?;
    let mut parts = Vec::new();
    let mut left = 7000;
    for e in history[..end].iter().rev() {
      if let Some(text) = input::dialog(e) {
        let text = mask.mask_str(&text).unwrap_or(text);
        let start = text.char_indices().rev().nth(left).map_or(0, |(i, c)| i + c.len_utf8());
        left -= text[start..].chars().count();
        parts.push(text[start..].to_owned());
        if left == 0 {
          break;
        }
      }
    }
    parts.reverse();
    let message = mask.mask_str(&message).unwrap_or(message);
    Ok::<_, &'static str>(format!("Conversation:\n{}\nMessage:\n{message}", parts.concat()))
  })
  .await
  .map_err(|_| "context")??;
  let base = agent_environment::spawn_base_environment(features).map_err(|_| "environment")?;
  let call = ToolLessCall {
    cfg: &cfg,
    registry: features.hooks.clone(),
    base_env: &base.values,
    pool: tasks.pool.clone(),
    class: CallClass::English,
    timeout: LIMIT,
  };
  let line = answer(event_id, async {
    tool_less_text(&call, &prompt, SYSTEM).await.map(|answer| answer.text).map_err(|_| "backend")
  })
  .await?;
  let path = data_dir(&features.store.session_dir(id)).join(FILE);
  let mut bytes = serde_json::to_vec(&line).map_err(|_| "serialize")?;
  bytes.push(b'\n');
  let mut file =
    OpenOptions::new().create(true).append(true).open(path).await.map_err(|_| "open")?;
  file.write_all(&bytes).await.map_err(|_| "write")?;
  file.flush().await.map_err(|_| "flush")?;
  let mut frame = json!(line);
  frame["type"] = json!("english_line");
  features.store.broadcast_only(id, frame).await.map_err(|_| "broadcast")?;
  Ok(())
}

async fn answer(
  event_id: &str,
  call: impl Future<Output = Result<String, &'static str>>,
) -> Result<Line, &'static str> {
  let raw = tokio::time::timeout(LIMIT, call).await.map_err(|_| "timeout")??;
  let value: Value = serde_json::from_str(&raw).map_err(|_| "invalid")?;
  if value.get("skip").is_some() {
    return Err("skip");
  }
  let field =
    |key: &str| value[key].as_str().map(one_line).filter(|s| !s.is_empty()).ok_or("invalid");
  Ok(Line { event_id: event_id.to_owned(), en: field("en")?, why: field("why")? })
}

fn one_line(text: &str) -> String {
  text.split_whitespace().collect::<Vec<_>>().join(" ")
}
