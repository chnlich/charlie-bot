//! The refusal signals a backend's stream carries and the [`Refusal`] record they fold into.

use charliebot_core::event_types as ET;
use serde_json::Value;

/// What one refusal event carries: the API's category and explanation when it reported them, the refused user
/// message's id, and the substitute model the backend's own fallback would have used.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Refusal {
  pub category: Option<String>,
  pub refused_user_uuid: Option<String>,
  pub fallback_model: Option<String>,
  pub explanation: Option<String>,
}

impl Refusal {
  /// Fills the fields still empty from a later signal of the same attempt: only the no-fallback record names the
  /// category and the refused message, and the assistant and result signals follow it.
  pub(super) fn fill_from(&mut self, later: Refusal) {
    self.category = self.category.take().or(later.category);
    self.refused_user_uuid = self.refused_user_uuid.take().or(later.refused_user_uuid);
    self.fallback_model = self.fallback_model.take().or(later.fallback_model);
    self.explanation = self.explanation.take().or(later.explanation);
  }
}

/// Whether `event` is the errored result a refusal ends its attempt with: the one refusal signal that is an error
/// record. The retry loops hold it back instead of persisting it, since the refusal decision — retry, fallback, or
/// the refusal's own report — owns how the attempt's failure is recorded.
pub(crate) fn refusal_error_result(event: &Value) -> bool {
  event.get("type").and_then(Value::as_str) == Some(ET::RESULT) && refusal_of(event).is_some()
}

/// The refusal a stream event carries, or `None` when the event is no refusal signal. The signals are the
/// no-fallback system record, an assistant message that ended on `stop_reason: "refusal"`, and an errored result
/// that ended on that stop reason or names a refusal field.
pub(crate) fn refusal_of(event: &Value) -> Option<Refusal> {
  let refusal = |event: &Value| Refusal {
    category: text_field(event, "api_refusal_category", "apiRefusalCategory")
      .or_else(|| stop_details_category(event)),
    refused_user_uuid: text_field(event, "refused_user_message_uuid", "refusedUserMessageUuid"),
    fallback_model: text_field(event, "fallback_model", "fallbackModel"),
    explanation: text_field(event, "api_refusal_explanation", "apiRefusalExplanation"),
  };
  match event.get("type").and_then(Value::as_str)? {
    ET::SYSTEM
      if event.get("subtype").and_then(Value::as_str) == Some(ET::MODEL_REFUSAL_NO_FALLBACK) =>
    {
      Some(refusal(event))
    }
    ET::ASSISTANT if stop_reason_is_refusal(event) => Some(refusal(event)),
    ET::RESULT
      if event.get(ET::IS_ERROR).and_then(Value::as_bool) == Some(true)
        && (stop_reason_is_refusal(event)
          || text_field(event, "api_refusal_category", "apiRefusalCategory").is_some()
          || stop_details_category(event).is_some()
          || text_field(event, "refused_user_message_uuid", "refusedUserMessageUuid")
            .is_some()) =>
    {
      Some(refusal(event))
    }
    _ => None,
  }
}

/// Whether an event ended on a refusal: the stop reason sits on the message or the event itself.
fn stop_reason_is_refusal(event: &Value) -> bool {
  event.get("stop_reason").or_else(|| event.pointer("/message/stop_reason")).and_then(Value::as_str)
    == Some("refusal")
}

/// A non-empty string field of `event` under its snake_case or camelCase spelling.
fn text_field(event: &Value, snake: &str, camel: &str) -> Option<String> {
  event
    .get(snake)
    .or_else(|| event.get(camel))
    .and_then(Value::as_str)
    .filter(|value| !value.is_empty())
    .map(str::to_string)
}

/// The category a `stop_details` object reports, under either spelling.
fn stop_details_category(event: &Value) -> Option<String> {
  let details = event.get("stop_details")?;
  details
    .get("category")
    .or_else(|| details.get("api_refusal_category"))
    .and_then(Value::as_str)
    .filter(|value| !value.is_empty())
    .map(str::to_string)
}
