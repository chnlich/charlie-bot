//! The pieces every diag client event shares: the envelope's `kind` key and the kinds it names, the timestamp bound and
//! the log value of an optional field.

/// The envelope key that names an event's kind. Every kind's body carries it, and the browser writes the same name in
/// `web/features/diag/templates/diag/client-events.js`, a file that no Rust const can reach.
pub(crate) const KIND_FIELD: &str = "kind";

/// One client event kind: the six kinds the route accepts, with their wire names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventKind {
  Switch,
  Send,
  Socket,
  PageLoad,
  Traffic,
  VersionMismatch,
}

impl EventKind {
  /// Every kind, in the envelope's declaration and log-line order.
  pub(crate) const ALL: [Self; 6] =
    [Self::Switch, Self::Send, Self::Socket, Self::PageLoad, Self::Traffic, Self::VersionMismatch];

  /// The wire name the client sends and the log line carries.
  pub(crate) const fn as_str(self) -> &'static str {
    match self {
      Self::Switch => "switch",
      Self::Send => "send",
      Self::Socket => "socket",
      Self::PageLoad => "page_load",
      Self::Traffic => "traffic",
      Self::VersionMismatch => "version_mismatch",
    }
  }

  /// The kind a wire name names, or None for a name outside the six.
  pub(crate) fn parse(name: &str) -> Option<Self> {
    Self::ALL.into_iter().find(|kind| kind.as_str() == name)
  }
}

/// The largest length of `client_ts` and of the other timestamp strings the client sends.
pub(crate) const MAX_TIMESTAMP_CHARS: usize = 64;

/// One loggable value: a string or integer as itself, and a missing optional as `null`, which the
/// console renderer spells `None` for and the JSON line spells `null`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum LogValue<'a> {
  Str(&'a str),
  Int(i128),
  Null,
}

impl<'a> LogValue<'a> {
  pub(crate) fn of(value: Option<&'a str>) -> Self {
    match value {
      Some(text) => Self::Str(text),
      None => Self::Null,
    }
  }

  pub(crate) fn of_int(value: Option<i128>) -> Self {
    match value {
      Some(value) => Self::Int(value),
      None => Self::Null,
    }
  }
}

impl std::fmt::Display for LogValue<'_> {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Str(text) => formatter.write_str(text),
      Self::Int(value) => write!(formatter, "{value}"),
      Self::Null => formatter.write_str("null"),
    }
  }
}
