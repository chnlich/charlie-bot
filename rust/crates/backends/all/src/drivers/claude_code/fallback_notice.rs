//! The detector of one Claude Code process's model fallback: it reads the process's stream events as they arrive and
//! returns each `model_fallback_notice` they call for, so a run writes the notice while the process still runs. A run
//! builds a fresh detector per process, so a re-attached run may announce a fallback the dead process already announced.

use std::collections::HashSet;

use charliebot_core::config::BackendOption;
use charliebot_core::event_types;
use charliebot_core::model_id::SYNTHETIC_MODEL;
use charliebot_core::text_repr::is_truthy;
use charliebot_services::backend::FallbackDetector;
use serde_json::{Value, json};

/// Claude Code's own error messages carry this model id; it names no serving model.
/// The families a subagent shares with the session's configured model. A subagent on another family is a deliberate
/// choice and writes no notice.
const SUBAGENT_FAMILIES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];

/// The detector of one process's event stream. It announces each answering model once per process, for the main
/// conversation and for subagents separately.
pub struct ClaudeFallbackDetector {
  backend: String,
  configured: String,
  /// The comparison form of `configured`.
  configured_key: String,
  /// The answering models the main conversation already announced.
  announced_main: HashSet<String>,
  /// The answering models a subagent already announced.
  announced_subagents: HashSet<String>,
}

impl ClaudeFallbackDetector {
  /// The detector for the process `option` launches, or `None` when the option names no model.
  pub fn new(option: &BackendOption) -> Option<Self> {
    let configured = option.model.trim();
    let configured_key = model_key(configured)?.to_string();
    Some(Self {
      configured_key,
      backend: option.id.clone(),
      configured: configured.to_string(),
      announced_main: HashSet::new(),
      announced_subagents: HashSet::new(),
    })
  }

  /// The notice `served` answering for the configured model calls for in the main conversation, or `None` when this
  /// process already announced it or it is the configured model itself.
  fn main_notice(&mut self, served: &str, reason: Option<String>) -> Option<Value> {
    let served = model_key(served)?.to_string();
    if served == self.configured_key || !self.announced_main.insert(served.clone()) {
      return None;
    }
    Some(self.notice(&served, reason, false))
  }

  /// The notice `served` calls for as a subagent's answer: only a same-family version change, announced once per
  /// process and separately from the main conversation.
  fn subagent_notice(&mut self, served: &str) -> Option<Value> {
    let served = model_key(served)?.to_string();
    if !same_family_other_version(&served, &self.configured_key)
      || !self.announced_subagents.insert(served.clone())
    {
      return None;
    }
    Some(self.notice(&served, None, true))
  }

  fn notice(&self, served: &str, reason: Option<String>, subagent: bool) -> Value {
    let mut notice = json!({
      "type": event_types::MODEL_FALLBACK_NOTICE,
      "backend": self.backend,
      event_types::CONFIGURED_MODEL: self.configured,
      event_types::SERVED_MODELS: [served],
    });
    let fields = notice.as_object_mut().expect("a notice is a JSON object");
    if let Some(reason) = reason {
      fields.insert(event_types::FALLBACK_NOTICE_REASON.to_string(), json!(reason));
    }
    if subagent {
      fields.insert(event_types::FALLBACK_NOTICE_SUBAGENT.to_string(), json!(true));
    }
    notice
  }

  /// A `model_refusal_fallback` of the session's own conversation announces the substitute with its reason. A `local`
  /// scope names a subagent's or side question's response, which the assistant rule covers.
  fn refusal_fallback(&mut self, event: &Value) -> Option<Value> {
    if event.get("subtype").and_then(Value::as_str) != Some(event_types::MODEL_REFUSAL_FALLBACK) {
      return None;
    }
    match event.get("scope").and_then(Value::as_str) {
      None | Some("session") => {}
      Some(_) => return None,
    }
    let served = event.get("fallback_model").and_then(Value::as_str)?;
    self.main_notice(served, Some(refusal_reason(event)))
  }

  /// An assistant message announces its model when it is not the configured one; tool-only messages count. A message
  /// with a `parent_tool_use_id` is a subagent's and announces only a same-family version change.
  fn assistant_model(&mut self, event: &Value) -> Option<Value> {
    let served =
      event.get("message").and_then(|message| message.get("model")).and_then(Value::as_str)?;
    if event.get(event_types::PARENT_TOOL_USE_ID).is_some_and(is_truthy) {
      self.subagent_notice(served)
    } else {
      self.main_notice(served, None)
    }
  }
}

impl FallbackDetector for ClaudeFallbackDetector {
  fn observe(&mut self, event: &Value) -> Option<Value> {
    match event.get("type").and_then(Value::as_str) {
      Some(event_types::SYSTEM) => self.refusal_fallback(event),
      Some(event_types::ASSISTANT) => self.assistant_model(event),
      _ => None,
    }
  }
}

/// The reason a refusal fallback carries: a safeguard refusal, naming the API's category when it reported one.
fn refusal_reason(event: &Value) -> String {
  match event
    .get("api_refusal_category")
    .and_then(Value::as_str)
    .filter(|category| !category.is_empty())
  {
    Some(category) => format!("safeguard refusal ({category})"),
    None => "safeguard refusal".to_string(),
  }
}

/// The comparison form of a model id, configured or served: its context-window (`[...]`) and date (`-YYYYMMDD`)
/// suffixes stripped, so neither suffix reads as another model. `None` for an id that names no serving model.
fn model_key(model: &str) -> Option<&str> {
  let model = model.trim();
  let model = model.split_once('[').map_or(model, |(base, _)| base);
  if model.is_empty() || model == SYNTHETIC_MODEL {
    return None;
  }
  Some(strip_date_suffix(model))
}

/// The `claude-<family>-<version>` parts of a model id whose family a subagent shares with the session.
fn family_version(model: &str) -> Option<(&str, &str)> {
  let rest = model.strip_prefix("claude-")?;
  let (family, version) = rest.split_once('-')?;
  SUBAGENT_FAMILIES.contains(&family).then_some((family, version))
}

/// Whether `served` is the configured model's family at another version.
fn same_family_other_version(served: &str, configured: &str) -> bool {
  match (family_version(served), family_version(configured)) {
    (Some((served_family, served_version)), Some((configured_family, configured_version))) => {
      served_family == configured_family && served_version != configured_version
    }
    _ => false,
  }
}

fn strip_date_suffix(model: &str) -> &str {
  if let Some((prefix, suffix)) = model.rsplit_once('-')
    && suffix.len() == 8
    && suffix.bytes().all(|byte| byte.is_ascii_digit())
  {
    prefix
  } else {
    model
  }
}

#[cfg(test)]
mod tests {
  use charliebot_core::config::BackendOption;
  use serde_yaml::Mapping;

  use super::*;

  fn option(model: &str) -> BackendOption {
    BackendOption {
      id: "opt".to_string(),
      label: "Opt".to_string(),
      model: model.to_string(),
      prompt_overlay: None,
      billing: None,
      backend_type: "cc-claude".to_string(),
      type_fields: Mapping::new(),
      visible: true,
    }
  }

  fn detector(model: &str) -> ClaudeFallbackDetector {
    ClaudeFallbackDetector::new(&option(model)).expect("the option names a model")
  }

  fn refusal_event(category: Option<&str>) -> Value {
    let mut event = json!({
      "type": "system",
      "subtype": "model_refusal_fallback",
      "trigger": "refusal",
      "direction": "retry",
      "scope": "session",
      "original_model": "claude-opus-5-6",
      "fallback_model": "claude-opus-4-8",
    });
    if let Some(category) = category {
      event["api_refusal_category"] = json!(category);
    }
    event
  }

  fn assistant(model: &str) -> Value {
    json!({"type": "assistant", "message": {"model": model, "content": [{"type": "text", "text": "hi"}]}})
  }

  #[test]
  fn a_session_refusal_fallback_writes_one_notice_with_its_reason() {
    let mut detector = detector("claude-opus-5-6");
    let notice = detector
      .observe(&refusal_event(Some("cyber")))
      .expect("the refusal announces the substitute");
    assert_eq!(notice["type"], event_types::MODEL_FALLBACK_NOTICE);
    assert_eq!(notice["backend"], "opt");
    assert_eq!(notice[event_types::CONFIGURED_MODEL], "claude-opus-5-6");
    assert_eq!(notice[event_types::SERVED_MODELS], json!(["claude-opus-4-8"]));
    assert_eq!(notice[event_types::FALLBACK_NOTICE_REASON], "safeguard refusal (cyber)");
    assert!(notice.get(event_types::FALLBACK_NOTICE_SUBAGENT).is_none());

    // The substitute's first message and a repeated event announce nothing more.
    assert!(detector.observe(&assistant("claude-opus-4-8")).is_none());
    assert!(detector.observe(&refusal_event(Some("cyber"))).is_none());
  }

  #[test]
  fn a_refusal_without_a_category_or_scope_still_writes_the_notice() {
    let mut detector = detector("claude-opus-5-6");
    let mut event = refusal_event(None);
    event.as_object_mut().unwrap().remove("scope");
    let notice = detector.observe(&event).expect("an absent scope is the session's");
    assert_eq!(notice[event_types::FALLBACK_NOTICE_REASON], "safeguard refusal");
  }

  #[test]
  fn a_local_refusal_fallback_writes_nothing() {
    let mut detector = detector("claude-opus-5-6");
    let mut event = refusal_event(Some("cyber"));
    event["scope"] = json!("local");
    assert!(detector.observe(&event).is_none());
  }

  #[test]
  fn a_main_conversation_message_from_another_model_writes_a_reasonless_notice() {
    let mut detector = detector("claude-opus-5-6");
    let tool_only = json!({"type": "assistant", "message": {"model": "claude-opus-4-8", "content": [{"type": "tool_use"}]}});
    let notice =
      detector.observe(&tool_only).expect("a tool-only message still announces the model");
    assert_eq!(notice[event_types::SERVED_MODELS], json!(["claude-opus-4-8"]));
    assert!(notice.get(event_types::FALLBACK_NOTICE_REASON).is_none());

    assert!(detector.observe(&assistant("claude-opus-4-8")).is_none(), "one pair announces once");
    assert!(
      detector.observe(&assistant("claude-opus-5-6")).is_none(),
      "the configured model announces nothing"
    );
    assert!(
      detector.observe(&assistant("<synthetic>")).is_none(),
      "the synthetic model announces nothing"
    );
  }

  #[test]
  fn a_subagent_message_announces_only_a_same_family_version_change() {
    let mut detector = detector("claude-opus-5-6");
    let subagent = |model: &str| json!({"type": "assistant", "parent_tool_use_id": "toolu_1", "message": {"model": model, "content": [{"type": "text"}]}});

    let notice = detector
      .observe(&subagent("claude-opus-4-8"))
      .expect("a same-family version change announces");
    assert_eq!(notice[event_types::FALLBACK_NOTICE_SUBAGENT], true);
    assert!(notice.get(event_types::FALLBACK_NOTICE_REASON).is_none());
    assert!(
      detector.observe(&subagent("claude-opus-4-8")).is_none(),
      "one subagent model announces once"
    );

    assert!(
      detector.observe(&subagent("claude-sonnet-4-5")).is_none(),
      "another family is deliberate"
    );
    assert!(
      detector.observe(&subagent("claude-opus-5-6")).is_none(),
      "the configured version announces nothing"
    );
  }

  #[test]
  fn the_main_conversation_and_subagents_announce_separately() {
    let mut detector = detector("claude-opus-5-6");
    assert!(detector.observe(&assistant("claude-opus-4-8")).is_some());
    let subagent = json!({"type": "assistant", "parent_tool_use_id": "toolu_1", "message": {"model": "claude-opus-4-8"}});
    assert!(detector.observe(&subagent).is_some(), "a subagent's same model announces on its own");
  }

  #[test]
  fn a_served_model_with_a_date_suffix_compares_as_its_base() {
    let mut detector = detector("claude-opus-5-6");
    assert!(detector.observe(&assistant("claude-opus-5-6-20251001")).is_none());
  }

  #[test]
  fn a_configured_model_with_a_suffix_announces_only_another_model() {
    for configured in ["claude-opus-5-6-20251001", "claude-opus-5-6[1m]"] {
      let mut detector = detector(configured);
      assert!(detector.observe(&assistant("claude-opus-5-6")).is_none(), "{configured}");
      let notice = detector.observe(&assistant("claude-opus-4-8")).expect(configured);
      assert_eq!(notice[event_types::CONFIGURED_MODEL], configured);
      assert_eq!(notice[event_types::SERVED_MODELS], json!(["claude-opus-4-8"]));
    }
    assert!(ClaudeFallbackDetector::new(&option("")).is_none());
  }

  #[test]
  fn a_new_detector_announces_again() {
    let mut first = detector("claude-opus-5-6");
    assert!(first.observe(&refusal_event(Some("cyber"))).is_some());
    let mut second = detector("claude-opus-5-6");
    assert!(
      second.observe(&refusal_event(Some("cyber"))).is_some(),
      "a new process announces again"
    );
  }
}
