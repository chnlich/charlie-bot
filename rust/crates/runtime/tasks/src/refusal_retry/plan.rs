//! The launch changes the next process takes after a refusal decision: [`RefusalRetry::plan_next`] decides them,
//! [`RefusalRetry::apply_pending`] and [`RefusalRetry::apply_fallback_flag`] write them onto a `Launch`.

use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::backend::{
  BackendLifecycle, CLAUDE_SESSION_ID_FIELD, EXTRA_FLAGS_BACKEND_KWARG, Launch,
};
use serde_json::{Map, Value, json};

use super::detect::Refusal;
use super::rewrite::substitute_words;
use super::state::RefusalRetry;
use super::{
  CATEGORY_FRONTIER_LLM, MAX_REFUSAL_RETRIES, REFUSAL_CONTINUATION_PROMPT, REFUSAL_PREFIX,
};

/// The launch changes the next process takes after a refusal decision. The caller applies them to its cloned
/// `Launch`; `Terminal` ends the turn instead of launching.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PendingLaunch {
  /// Resume `resume_id` when set, start a fresh conversation on `fresh`, send `prompt` (`None` restores the run's
  /// own prompt over any retry rewrite), and pass `--model model` when set. A `None` resume on a non-fresh launch
  /// keeps the launch's own target. `notice` is the `command_progress` text the run persists for the step.
  Launch {
    resume_id: Option<String>,
    fresh: bool,
    prompt: Option<String>,
    model: Option<String>,
    notice: String,
  },
  /// The turn ends on the refusal; `message` is the error text the run reports.
  Terminal { message: String },
}

impl RefusalRetry {
  /// The fallback model the lifecycle routes the refusal's category to, preferring the substitute the refusal
  /// event itself names. `None` when the category has no official target.
  fn fallback_model(
    &self,
    lifecycle: &dyn BackendLifecycle,
    option: &BackendOption,
  ) -> Option<String> {
    let refusal = self.refused.as_ref()?;
    lifecycle.refusal_fallback_model(
      option,
      refusal.fallback_model.as_deref(),
      refusal.category.as_deref(),
    )
  }

  /// Decides the next process after the refused attempt ended, updates the state, and returns the launch plan or
  /// the terminal error. `session_id` is the conversation the refused attempt ran on; `prompt` is the run's own
  /// prompt, before any retry rewrite.
  pub(crate) async fn plan_next(
    &mut self,
    lifecycle: &dyn BackendLifecycle,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    backend_kwargs: &Map<String, Value>,
    session_id: Option<&str>,
    prompt: &str,
  ) -> anyhow::Result<PendingLaunch> {
    let attempt_output = self.pending_output.take().unwrap_or(false);
    let Some(refusal) = self.refused.clone() else {
      return Ok(PendingLaunch::Terminal { message: refusal_message(None) });
    };
    // A fallback run that is refused again ends the turn: no second switch, no further retry.
    if self.state.model_override.is_some() {
      return Ok(PendingLaunch::Terminal { message: refusal_message(Some(&refusal)) });
    }
    let category = refusal.category.as_deref();
    let frontier = category == Some(CATEGORY_FRONTIER_LLM);
    if frontier && !attempt_output && self.state.attempts < MAX_REFUSAL_RETRIES {
      self.state.attempts += 1;
      let second = self.state.attempts >= 2;
      if second {
        self.state.rewritten = true;
        // The second retry truncates the transcript before the first refused user message. A transcript with no
        // clean predecessor starts a fresh conversation instead.
        if let (Some(uuid), Some(session)) =
          (self.state.first_refused_user_uuid.clone(), session_id)
        {
          self.pre_fork_session_id = Some(session.to_string());
          match lifecycle.refusal_fork(cfg, option, backend_kwargs, session, &uuid).await? {
            Some(fork_id) => self.state.fork_resume_id = Some(fork_id),
            None => self.state.fork_resume_id = None,
          }
        }
      }
      let rewritten_prompt =
        if self.state.rewritten { substitute_words(prompt) } else { prompt.to_string() };
      let fresh = second && self.state.fork_resume_id.is_none();
      let notice = if self.state.attempts >= MAX_REFUSAL_RETRIES {
        format!(
          "Refusal retry {}/{}: retrying {} with a rewritten prompt{}",
          self.state.attempts,
          MAX_REFUSAL_RETRIES,
          option.model,
          if fresh { " on a fresh session" } else { " on a forked transcript" },
        )
      } else {
        format!(
          "Refusal retry 1/{}: retrying {} with the original prompt",
          MAX_REFUSAL_RETRIES, option.model
        )
      };
      return Ok(PendingLaunch::Launch {
        resume_id: self.state.fork_resume_id.clone().or_else(|| session_id.map(str::to_string)),
        fresh,
        prompt: Some(format!("{REFUSAL_PREFIX}{rewritten_prompt}")),
        model: None,
        notice,
      });
    }
    // The fallback run: the category's routed model. With output the run continues the session on the
    // continuation prompt; without it the refused attempt's own prompt goes out again — a stale retry rewrite
    // must not ride along. The frontier fallback returns to the conversation the fork truncated.
    let Some(model) = self.fallback_model(lifecycle, option) else {
      return Ok(PendingLaunch::Terminal { message: refusal_message(Some(&refusal)) });
    };
    self.state.model_override = Some(model.clone());
    self.state.prompt_override = attempt_output.then(|| REFUSAL_CONTINUATION_PROMPT.to_string());
    let resume_id = if frontier && !attempt_output && self.state.attempts >= MAX_REFUSAL_RETRIES {
      self.pre_fork_session_id.clone().or_else(|| session_id.map(str::to_string))
    } else {
      session_id.map(str::to_string)
    };
    let sent_prompt = self.state.prompt_override.clone().unwrap_or_else(|| prompt.to_string());
    Ok(PendingLaunch::Launch {
      resume_id,
      fresh: false,
      prompt: Some(sent_prompt),
      model: Some(model.clone()),
      notice: format!("Refusal fallback: continuing on {model}"),
    })
  }

  /// Applies a [`PendingLaunch`] to `launch`: the resume target, the prompt override, the preassigned-session move
  /// a worker's first retry needs, and the fallback's `--model` flag. `fresh` clears the resume id; the caller
  /// rotates any preassigned conversation id itself.
  pub(crate) fn apply_pending(launch: &mut Launch, pending: &PendingLaunch) {
    let PendingLaunch::Launch { resume_id, fresh, prompt, model, .. } = pending else { return };
    if *fresh {
      launch.resume_id = None;
    } else if let Some(resume_id) = resume_id {
      launch.resume_id = Some(resume_id.clone());
      // `--resume` carries the conversation now; a `--session-id` naming the pre-fork session must not ride along.
      launch.backend_kwargs.remove(CLAUDE_SESSION_ID_FIELD);
    } else if launch.resume_id.is_none()
      && let Some(preassigned) = launch
        .backend_kwargs
        .get(CLAUDE_SESSION_ID_FIELD)
        .and_then(Value::as_str)
        .map(str::to_string)
    {
      // A worker's first process names its conversation with `--session-id`; the retry continues it with
      // `--resume` instead, so the refused transcript and its cache stay.
      launch.resume_id = Some(preassigned);
      launch.backend_kwargs.remove(CLAUDE_SESSION_ID_FIELD);
    }
    launch.prompt = prompt.clone();
    if let Some(model) = model {
      ensure_model_flag(&mut launch.backend_kwargs, model);
    }
  }

  /// Re-applies the fallback's `--model` flag to a fresh launch object while `model_override` stands, so a relay
  /// keeps the fallback model.
  pub(crate) fn apply_fallback_flag(&self, launch: &mut Launch) {
    if let Some(model) = &self.state.model_override {
      ensure_model_flag(&mut launch.backend_kwargs, model);
    }
  }
}

/// Adds `--model model` to a launch's extra flags, replacing a pair an earlier application left. The flag lands
/// after the configured model's own `--model`, so the last one wins.
fn ensure_model_flag(backend_kwargs: &mut Map<String, Value>, model: &str) {
  let mut flags = backend_kwargs
    .get(EXTRA_FLAGS_BACKEND_KWARG)
    .and_then(Value::as_array)
    .map(|flags| {
      flags.iter().filter_map(|flag| flag.as_str().map(str::to_string)).collect::<Vec<_>>()
    })
    .unwrap_or_default();
  let mut cleaned = Vec::with_capacity(flags.len());
  let mut iter = flags.drain(..);
  while let Some(flag) = iter.next() {
    if flag == "--model" {
      iter.next();
      continue;
    }
    cleaned.push(flag);
  }
  cleaned.push("--model".to_string());
  cleaned.push(model.to_string());
  backend_kwargs.insert(EXTRA_FLAGS_BACKEND_KWARG.to_string(), json!(cleaned));
}

/// The error text a turn that ends on a refusal reports. It names the safety refusal and its category, and it
/// stays clear of every quota, policy and access pattern so the member-failure sort reads it as an ordinary error.
pub(super) fn refusal_message(refusal: Option<&Refusal>) -> String {
  match refusal.and_then(|refusal| refusal.category.as_deref()) {
    Some(category) if !category.is_empty() => {
      format!(
        "the model declined this request under its safety checks (refusal category: {category})"
      )
    }
    _ => "the model declined this request under its safety checks".to_string(),
  }
}
