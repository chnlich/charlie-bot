//! A typed cell that a registration captures before the hooks are shared, and that the wiring fills once the object it
//! names is built.
//!
//! The hooks freeze into the `FeatureContext` before the objects that the registrations serve exist, because those
//! objects hold the context. Each registration therefore captures a `Late<T>` clone and reads it when a route, service
//! or gate runs. The wiring sets each cell once, after it builds the object.

use std::sync::{Arc, OnceLock};

/// One object of type `T`, set once by the wiring and read by the registrations that captured the cell.
pub struct Late<T>(Arc<OnceLock<Arc<T>>>);

impl<T> Late<T> {
  /// An empty cell. The wiring sets it once.
  pub fn new() -> Self {
    Self(Arc::new(OnceLock::new()))
  }

  /// Fills the cell. A second fill is a wiring bug and stops the boot.
  pub fn set(&self, value: Arc<T>) {
    if self.0.set(value).is_err() {
      panic!("the wiring fills each late cell once");
    }
  }

  /// The object the wiring filled. A read before the fill is a wiring bug and stops the boot.
  pub fn get(&self) -> Arc<T> {
    match self.0.get() {
      Some(value) => Arc::clone(value),
      None => panic!("a registration read its late cell before the wiring filled it"),
    }
  }
}

impl<T> Default for Late<T> {
  fn default() -> Self {
    Self::new()
  }
}

impl<T> Clone for Late<T> {
  fn clone(&self) -> Self {
    Self(Arc::clone(&self.0))
  }
}
