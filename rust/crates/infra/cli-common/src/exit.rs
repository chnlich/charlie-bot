//! CLI exits that carry their own stderr object: the `exit_usage_error` / `exit_error` contract.

use std::fmt::Display;
use std::path::PathBuf;

use charliebot_core::run_token::RUN_IDENTITY_UNKNOWN_DETAIL;
use serde_json::{Value, json};

/// The hint for the server's ended-run refusal: the process outlived its run, and the fix shape that the
/// trigger wake makes possible.
const ENDED_RUN_HINT: &str = "this process outlived its run, and a run token is refused once its run has ended. \
   Fix: detect the condition, write the result to a file and exit; a trigger wake then starts a live run that makes \
   this call.";

/// The hint that explains the server's refusal `detail`, or `None` for any other refusal.
pub fn ended_run_hint(detail: &str) -> Option<&'static str> {
  (detail == RUN_IDENTITY_UNKNOWN_DETAIL).then_some(ENDED_RUN_HINT)
}

/// The exit code of a held submission: a cold read or a gate refused what the caller submitted, printed why, and
/// stored, posted or started nothing. The caller revises and submits again.
pub const HELD_EXIT_CODE: i32 = 3;

/// One CLI failure: the JSON object for stderr and the process exit code.
///
/// A verb returns this instead of exiting, so library tests can assert on the object and code.
/// The binary's `main` prints the body one-line and exits.
#[derive(Debug, Clone, PartialEq)]
pub struct CliExit {
  pub code: i32,
  pub body: Value,
}

impl CliExit {
  /// A usage failure: `{"error": <message>}` on stderr, exit 2.
  pub fn usage(message: impl Into<String>) -> CliExit {
    CliExit { code: 2, body: json!({ "error": message.into() }) }
  }

  /// A general failure: the failure contract's JSON object, exit 1.
  pub fn error(message: impl Into<String>) -> CliExit {
    CliExit { code: 1, body: json!({ "error": message.into() }) }
  }

  /// An exit-1 failure that names the whole cause chain of `error`, such as an
  /// `anyhow::Error`: the alternate format joins each cause with `: `.
  pub fn error_chain(error: impl Display) -> CliExit {
    CliExit::error(format!("{error:#}"))
  }

  /// A failure object that already carries its `code`/`effect` fields (the client contract's shapes).
  pub fn contract(error: Value, code: i32) -> CliExit {
    CliExit { code, body: error }
  }
}

/// The profile home directory. A `CHARLIEBOT_HOME` value that names no usable home fails with the exit 1 object
/// that carries the home error's message.
pub fn charliebot_home_or_exit() -> Result<PathBuf, CliExit> {
  charliebot_core::home::charliebot_home_dir().map_err(|error| CliExit::error(error.to_string()))
}

/// The error and each source, joined for a CLI failure message.
pub fn source_chain(error: &dyn std::error::Error) -> String {
  let mut messages = Vec::new();
  let mut current = Some(error);
  while let Some(error) = current {
    messages.push(error.to_string());
    current = error.source();
  }
  messages.join(": ")
}
