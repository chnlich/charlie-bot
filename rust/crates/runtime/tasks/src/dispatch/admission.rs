//! The caller-side choices of one admitted input, which `Dispatcher::admit_input_with_admission` reads.

/// The caller-side choices of one admitted input: the session whose `session send` carries it, when one does, and the
/// call that runs once the input is appended.
pub(crate) struct Admission<'a, F> {
  /// The sender of a `session send` message. An archived manager below the sender reopens for it (`archived_relay`).
  pub relay_from: Option<&'a str>,
  pub on_admitted: F,
}
