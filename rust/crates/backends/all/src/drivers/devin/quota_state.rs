//! The status reading of one Devin login. The login's panel account writes it, and its pool-member reader reads it.

use std::collections::HashSet;

use serde_json::{Map, Value};

use crate::shared::quota::CachedQuotaState;

/// The status reading and the free models of the Devin login: what the panel account and the pool-member reader share.
#[derive(Default)]
pub struct DevinReading {
  pub(crate) status: Option<Map<String, Value>>,
  pub(crate) free_models: HashSet<String>,
}

/// The state shared by the Devin panel account and its pool-member reader.
pub type DevinQuotaState = CachedQuotaState<DevinReading>;

impl DevinQuotaState {
  /// Whether the catalog names `model` a free model, which carries no quota window. A model is paid until a catalog
  /// names it free.
  pub(crate) fn is_free_model(&self, model: &str) -> bool {
    self.lock().reading.free_models.contains(&model_key(model))
  }

  /// Store a successful status reading and the catalog's free models, and clear the last error.
  pub(crate) fn install_reading(&self, entry: Map<String, Value>, free_models: HashSet<String>) {
    let mut current = self.lock();
    current.reading = DevinReading { status: Some(entry), free_models };
    current.last_error.clear();
  }
}

/// The key that compares a model id with the ids of the CLI's catalog.
pub(crate) fn model_key(model: &str) -> String {
  model.trim().to_lowercase()
}
