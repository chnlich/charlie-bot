//! The NDJSON stream translators of the codex, charlie-code and gemini drivers. A stream line is one JSON object, and a
//! driver's event translation takes that object.

use anyhow::bail;
use charliebot_registry::backend::Translate;
use serde_json::{Map, Value};

/// A driver's event translation. `DRIVER` names the driver in the refusal of a line that is not a JSON object.
pub trait NdjsonEvents: Send + 'static {
  const DRIVER: &'static str;

  /// The events of one stream object.
  fn translate_object(&mut self, event: &Map<String, Value>) -> anyhow::Result<Vec<Value>>;

  /// The events of one stream line; a line that is not a JSON object fails here.
  fn translate_event(&mut self, event: &Value) -> anyhow::Result<Vec<Value>> {
    let Some(object) = event.as_object() else {
      bail!("{} event is not a JSON object: {event}", Self::DRIVER);
    };
    self.translate_object(object)
  }
}

/// The `Translate` of a driver whose stream is NDJSON.
pub struct NdjsonTranslator<E>(pub E);

impl<E: NdjsonEvents> Translate for NdjsonTranslator<E> {
  fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>> {
    self.0.translate_event(&raw)
  }
}
