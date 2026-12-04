//! The text of an event field. Aggregator rows and listener messages read their text fields through this one helper.

use charliebot_core::event_types::EventFields;
use charliebot_core::text_repr::value_str;

/// The text of a field value. A string is read in place. Other shapes take the text `text_repr::value_str` renders.
pub(crate) fn event_str<E: EventFields>(value: &E) -> String {
  match value.as_str_field() {
    Some(text) => text.to_string(),
    None => value_str(&value.to_owned_value()),
  }
}
