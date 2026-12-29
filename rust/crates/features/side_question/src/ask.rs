//! The route: which conversation a session works in, the refusals that start no process, and the answer.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::response::Response;
use charliebot_agents::agent_environment;
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_compat::extract::ValidatedJson;
use charliebot_compat::responses;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::logging::AGENTS_LOG_TARGET;
use charliebot_services::backend::{SideAnswer, SideFork, SideForkRequest, SideRefusal};
use charliebot_services::usage::{SNAPSHOT_CACHE_READ_TOKENS, SNAPSHOT_CACHE_WRITE_TOKENS};
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_tasks::master_state::RequestIdentity;
use charliebot_tasks::spawner_backends;
use charliebot_tasks::task_runtime::TaskRuntime;
use http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::process;

/// The text every side question starts with.
const PREAMBLE: &str = "This is a side question, asked beside the main task, which goes on. Answer it briefly, in \
the language of the question.";

pub(super) const LIVE_CALL: &str = "If the conversation ends with a tool result that reads aborted, or one marked \
[Tool call interrupted: the session ended before this call's result was recorded...], the call is still running in the main task. \
Only this copy lacks its result.";

/// One earlier question and answer of the same pane.
#[derive(Deserialize)]
pub struct Earlier {
  question: String,
  answer: String,
}

#[derive(Deserialize)]
pub struct SideQuestion {
  question: String,
  #[serde(default)]
  quote: Option<String>,
  #[serde(default)]
  earlier: Vec<Earlier>,
}

/// Why a question starts no process. Its code is stable; its sentence is what the page shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
  NotManager,
  NotSupported,
  NoConversation,
  CacheExpired(Duration),
  AccountOrModelChanged,
  Unverified,
}

impl Refusal {
  pub fn code(self) -> &'static str {
    match self {
      Refusal::NotManager => "not_manager",
      Refusal::NotSupported => "not_supported",
      Refusal::NoConversation => "no_conversation",
      Refusal::CacheExpired(_) => "cache_expired",
      Refusal::Unverified => "request_unverified",
      Refusal::AccountOrModelChanged => "account_or_model_changed",
    }
  }

  fn detail(self) -> String {
    let text = match self {
      Refusal::NotManager => "Side questions work in manager sessions only.",
      Refusal::NotSupported => "This session's backend cannot reuse its cache for a side question.",
      Refusal::NoConversation => "This session has no conversation to ask beside yet.",
      Refusal::CacheExpired(ttl) => {
        let limit = match ttl.as_secs() {
          3600 => "an hour".to_string(),
          60 => "a minute".to_string(),
          seconds => format!("{} minutes", seconds / 60),
        };
        return format!("The last request was over {limit} ago, so its cache has expired.");
      }
      Refusal::AccountOrModelChanged => {
        "The account or model changed, so the last request's cache cannot be reused."
      }
      Refusal::Unverified => "Wait for a main chat response to verify the account and model.",
    };
    text.to_string()
  }
}

impl Refusal {
  fn of(refusal: SideRefusal, fork: &dyn SideFork) -> Self {
    match refusal {
      SideRefusal::NoConversation => Refusal::NoConversation,
      SideRefusal::CacheExpired => Refusal::CacheExpired(fork.cache_ttl()),
    }
  }
}

/// The conversation a session works in: the running turn's while one runs, else the last turn's.
struct Conversation {
  running: bool,
  native_id: Option<String>,
  option: Option<BackendOption>,
  account_label: Option<String>,
}

fn conversation(
  tasks: &TaskRuntime,
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
) -> anyhow::Result<Result<(Conversation, BackendOption), Refusal>> {
  let hooks = &tasks.features.hooks;
  if let Some(live) = tasks.queue.conversations.live(&meta.id) {
    let option = live.option.clone();
    let conversation = Conversation {
      running: true,
      native_id: live.native_id,
      option: Some(live.option),
      account_label: live.account_label,
    };
    return Ok(Ok((conversation, option)));
  }
  let (backend_id, _) =
    spawner_backends::current_turn_backend_model(cfg, &tasks.features.store, meta)?;
  let Some(current) = cfg.get_backend_option(&backend_id).cloned() else {
    return Ok(Err(Refusal::NotSupported));
  };
  let option = meta.native_backend.as_deref().and_then(|id| cfg.get_backend_option(id)).cloned();
  let account_label = hooks.lifecycle_for(&current.backend_type)?.account_label(meta);
  let conversation =
    Conversation { running: false, native_id: meta.cc_session_id.clone(), option, account_label };
  Ok(Ok((conversation, current)))
}

/// The prompt of one question: the preamble, what the pane asked before, the quoted text and the question.
fn prompt(request: &SideQuestion, tools_note: &str, running: bool) -> String {
  let mut text = format!("{PREAMBLE} {tools_note}");
  if running {
    text.push(' ');
    text.push_str(LIVE_CALL);
  }
  if !request.earlier.is_empty() {
    text.push_str("\n\nEarlier in this side pane:");
    for earlier in &request.earlier {
      text.push_str(&format!("\nQ: {}\nA: {}", earlier.question, earlier.answer));
    }
  }
  if let Some(quote) = request.quote.as_deref().filter(|quote| !quote.trim().is_empty()) {
    text.push_str(&format!(
      "\n\nThe question is about this quoted text:\n> {}",
      quote.replace('\n', "\n> ")
    ));
  }
  text.push_str(&format!("\n\nQuestion: {}", request.question));
  text
}

/// The outcome of one question: an answer, or a refusal that started no process.
enum Outcome {
  Answered(SideAnswer),
  Refused(Refusal),
}

async fn ask(
  tasks: &TaskRuntime,
  meta: &SessionMetadata,
  request: &SideQuestion,
) -> anyhow::Result<Outcome> {
  if meta.profile != TaskProfile::Manager {
    return Ok(Outcome::Refused(Refusal::NotManager));
  }
  let features = &tasks.features;
  let cfg = features.config.get()?;
  let (conversation, current) = match conversation(tasks, &cfg, meta)? {
    Ok(found) => found,
    Err(refusal) => return Ok(Outcome::Refused(refusal)),
  };
  let lifecycle = features.hooks.lifecycle_for(&current.backend_type)?;
  if lifecycle.side_fork(&current)?.is_none() {
    return Ok(Outcome::Refused(Refusal::NotSupported));
  }
  let (Some(native_id), Some(option)) = (
    conversation.native_id.filter(|id| !id.is_empty()),
    conversation.option.filter(|option| option.backend_type == current.backend_type),
  ) else {
    return Ok(Outcome::Refused(Refusal::NoConversation));
  };
  // The cache is the one that the conversation's option wrote, so that option's fork sets the limit.
  let Some(fork) = lifecycle.side_fork(&option)? else {
    return Ok(Outcome::Refused(Refusal::NotSupported));
  };
  let account_label = fork.held_login(&option, conversation.account_label)?;
  // A prompt cache serves only the login and model that wrote it.
  if current.model != option.model
    || (!conversation.running
      && fork.pinned_login(&current)?.is_some_and(|login| account_label.as_ref() != Some(&login)))
  {
    return Ok(Outcome::Refused(Refusal::AccountOrModelChanged));
  }
  let base_env = agent_environment::spawn_base_environment(features)?.values;
  let mut last_request_at = tasks.queue.last_request_at(&meta.id, meta)?;
  let queued = fork.records_requests().then(|| tasks.queue.conversations.last_request(&meta.id));
  let last = match queued.flatten() {
    Some(last) => last,
    // The queue holds none after a restart, or for this backend ever, so the backend's files answer.
    None => {
      // The session log's time is never older than the last request, so an expiry it shows holds for any login.
      if !conversation.running && fork.cache_expired(last_request_at) {
        return Ok(Outcome::Refused(Refusal::CacheExpired(fork.cache_ttl())));
      }
      let Some(recorded) = fork.recorded_request(&cfg, &option, &native_id, &base_env)? else {
        return Ok(Outcome::Refused(Refusal::Unverified));
      };
      // The log also times a run that made no request; the recorded time is the request's own.
      last_request_at = Some(recorded.at);
      RequestIdentity { account_label: recorded.account_label, model: recorded.model }
    }
  };
  if last.model != option.model || last.account_label != account_label {
    return Ok(Outcome::Refused(Refusal::AccountOrModelChanged));
  }
  let command = match fork.command(SideForkRequest {
    registry: Arc::clone(&features.hooks),
    cfg: &cfg,
    option: &option,
    account_label: account_label.as_deref(),
    session_id: &meta.id,
    native_id: &native_id,
    base_env: &base_env,
    last_request_at,
  })? {
    Ok(command) => command,
    Err(refusal) => return Ok(Outcome::Refused(Refusal::of(refusal, fork.as_ref()))),
  };
  let started = Instant::now();
  let stdout = process::run(
    command,
    cfg.sessions_dir().join(&meta.id),
    prompt(request, fork.tools_note(), conversation.running),
    SessionCgroupConfig::from_config(&cfg),
    process::TIMEOUT,
  )
  .await?;
  let answer = fork.answer(&stdout, &option.model)?;
  log(meta, &option, account_label.as_deref(), &answer, started);
  Ok(Outcome::Answered(answer))
}

/// Whether at least half of the call's input tokens came from the cache. `None` for an answer without its own usage.
fn cache_hit(answer: &SideAnswer) -> Option<bool> {
  answer
    .usage
    .map(|usage| usage.cache_read * 2 >= usage.cache_read + usage.cache_write + usage.input)
}

fn log(
  meta: &SessionMetadata,
  option: &BackendOption,
  account: Option<&str>,
  answer: &SideAnswer,
  started: Instant,
) {
  let usage = answer.usage;
  let hit = cache_hit(answer);
  macro_rules! line {
    ($level:ident) => {
      tracing::$level!(
        target: AGENTS_LOG_TARGET,
        session = %meta.id,
        model = %option.model,
        account,
        cache_read = usage.map(|usage| usage.cache_read),
        cache_write = usage.map(|usage| usage.cache_write),
        input = usage.map(|usage| usage.input),
        output = usage.map(|usage| usage.output),
        cost_usd = answer.cost_usd,
        duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        cache_hit = hit,
        "side_question"
      )
    };
  }
  if hit == Some(false) { line!(warn) } else { line!(info) }
}

fn body(answer: &SideAnswer) -> Value {
  let usage = answer.usage.map(|usage| {
    json!({
      (SNAPSHOT_CACHE_READ_TOKENS): usage.cache_read,
      (SNAPSHOT_CACHE_WRITE_TOKENS): usage.cache_write,
      "input": usage.input,
      "output": usage.output,
    })
  });
  json!({
    "answer": answer.answer,
    "usage": usage,
    "cost_usd": answer.cost_usd,
    "cache_hit": cache_hit(answer),
  })
}

/// `POST /api/sessions/{session_id}/side-question`. A dropped request drops this future, which ends the fork.
pub async fn post_side_question(
  State(tasks): State<Arc<TaskRuntime>>,
  Path(session_id): Path<String>,
  ValidatedJson(request): ValidatedJson<SideQuestion>,
) -> Response {
  if request.question.trim().is_empty() {
    return responses::json(StatusCode::BAD_REQUEST, &json!({"detail": "The question is empty."}));
  }
  let meta = match tasks.features.store.get_session(&session_id).await {
    Ok(Some(meta)) => meta,
    Ok(None) => {
      return responses::json(StatusCode::NOT_FOUND, &json!({"detail": "session not found"}));
    }
    Err(error) => return responses::internal_error("RuntimeError", format!("{error:#}")),
  };
  match ask(&tasks, &meta, &request).await {
    Ok(Outcome::Answered(answer)) => responses::fast_json(StatusCode::OK, &body(&answer)),
    Ok(Outcome::Refused(refusal)) => responses::json(
      StatusCode::CONFLICT,
      &json!({"reason": refusal.code(), "detail": refusal.detail()}),
    ),
    Err(error) => {
      tracing::warn!(target: AGENTS_LOG_TARGET, session = %meta.id, error = %format!("{error:#}"), "side_question_failed");
      responses::json(StatusCode::BAD_GATEWAY, &json!({"detail": format!("{error:#}")}))
    }
  }
}
