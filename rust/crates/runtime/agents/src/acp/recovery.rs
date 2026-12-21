//! The one automatic continuation of an ACP turn: after the first rejected prompt that the dialect marks recoverable,
//! the codec owes the session one more prompt, and a later rejection ends its prompt as usual.

#[derive(Default)]
pub(crate) struct Recovery {
  /// Whether a recoverable rejection has been read.
  seen: bool,
  /// The continuation text that still awaits its write.
  owed: Option<&'static str>,
  /// The request id of the written continuation.
  continuation: Option<u64>,
}

impl Recovery {
  /// Takes over one recoverable rejection, returning false for every rejection after the first. A restarted codec
  /// that already holds the written continuation owes nothing when it reads the first rejection again.
  pub(crate) fn take_over(&mut self, text: &'static str) -> bool {
    if self.seen {
      return false;
    }
    self.seen = true;
    if self.continuation.is_none() {
      self.owed = Some(text);
    }
    true
  }

  pub(crate) fn owed(&self) -> Option<&'static str> {
    self.owed
  }

  pub(crate) fn written(&mut self, id: u64) {
    self.owed = None;
    self.continuation = Some(id);
  }

  pub(crate) fn is_continuation(&self, id: u64) -> bool {
    self.continuation == Some(id)
  }
}
