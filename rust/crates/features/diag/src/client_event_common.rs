//! The pieces every diag client event shares: the kinds' wire names, the timestamp bound and the log value of an
//! optional field.

use std::fmt::{Display, Formatter};

use serde::Deserialize;

/// One client event kind: the seven kinds the route accepts, with their wire names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EventKind {
  Switch,
  Send,
  Socket,
  PageLoad,
  Traffic,
  VersionMismatch,
  PageLifecycle,
}

impl EventKind {
  /// The wire name the client sends and the log line carries.
  pub(crate) const fn as_str(self) -> &'static str {
    match self {
      Self::Switch => "switch",
      Self::Send => "send",
      Self::Socket => "socket",
      Self::PageLoad => "page_load",
      Self::Traffic => "traffic",
      Self::VersionMismatch => "version_mismatch",
      Self::PageLifecycle => "page_lifecycle",
    }
  }
}

/// The largest length of `client_ts` and of the other timestamp strings the client sends.
pub(crate) const MAX_TIMESTAMP_CHARS: usize = 64;

/// The largest tab id the client sends: the temporary id each page load names itself with.
pub(crate) const MAX_TAB_ID_CHARS: usize = 128;

/// One loggable value: a string, integer or flag as itself, and a missing optional as `null`, which the
/// console renderer spells `None` for and the JSON line spells `null`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum LogValue<'a> {
  Str(&'a str),
  Int(i128),
  Bool(bool),
  Null,
}

impl<'a> LogValue<'a> {
  pub(crate) fn of(value: Option<&'a str>) -> Self {
    match value {
      Some(text) => Self::Str(text),
      None => Self::Null,
    }
  }

  /// An optional integer of any width the body's fields hold: the value prints in full, so an unsigned generation
  /// above `i64::MAX` is logged as sent.
  pub(crate) fn of_int(value: Option<impl Into<i128>>) -> Self {
    match value {
      Some(value) => Self::Int(value.into()),
      None => Self::Null,
    }
  }

  pub(crate) fn of_bool(value: Option<bool>) -> Self {
    match value {
      Some(value) => Self::Bool(value),
      None => Self::Null,
    }
  }
}

impl Display for LogValue<'_> {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Str(text) => formatter.write_str(text),
      Self::Int(value) => write!(formatter, "{value}"),
      Self::Bool(value) => write!(formatter, "{value}"),
      Self::Null => formatter.write_str("null"),
    }
  }
}
