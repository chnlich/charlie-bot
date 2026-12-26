//! The items every switch helper shares: the group's usage line, the argument shapes, the failure code and the profile
//! home's config read. No module here reads another module of this crate, so every helper can use them.

use std::ffi::OsString;
use std::fmt::Display;
use std::path::Path;

use charliebot_cli_common::exit::CliExit;
use charliebot_core::config::source::{config_path, read_config_document};
use charliebot_store::metadata::MetadataReadError;
use serde_json::Value;

use crate::commands::helper_shared::exact_count;

/// The repr of a loaded JSON value, from the module that owns it.
pub(crate) use charliebot_core::text_repr::value_repr;

/// The group's usage line, printed for `--help` and for a bad name or argument count.
pub(crate) const USAGE: &str = "usage: charliebot switch-helper <name> [args...]";

/// Exactly `N` positional arguments, as text. Any other count, or an argument that is not UTF-8, is a usage error.
pub(crate) fn exact<const N: usize>(args: &[OsString]) -> Result<[String; N], CliExit> {
  let texts = args
    .iter()
    .map(|arg| arg.to_str().ok_or_else(|| CliExit::usage(USAGE)))
    .collect::<Result<Vec<&str>, _>>()?;
  exact_count::<N, _>(texts.as_slice())
    .map(|words| words.map(str::to_string))
    .ok_or_else(|| CliExit::usage(USAGE))
}

/// The failure of a helper's work: a broken file or a bad record exits 1.
pub(crate) fn failed(error: impl Display) -> CliExit {
  CliExit::error(error.to_string())
}

/// A helper that reports a plain exit code instead of a `CliExit` body, for the polled helpers whose no-match is
/// silent. `code` is 0 or 1.
pub(crate) fn exit_with(code: i32) -> ! {
  std::process::exit(code)
}

/// The failure text of a metadata read: the verb names the step that failed, as `helper_shared::read_json` reports it.
/// An unreadable file reads `read <path>` and a file that is not JSON reads `parse <path>`.
pub(crate) fn metadata_read_failure(path: &Path, error: MetadataReadError) -> String {
  match error {
    MetadataReadError::Io(_) => format!("read {}", path.display()),
    MetadataReadError::Json(_) => format!("parse {}", path.display()),
  }
}

/// The profile home's configuration file as a JSON value. The switch reads the raw file rather than the loaded
/// `CharlieBotConfig`. The scan reports a backend option whose type no package registers, and the loader refuses such
/// a config instead.
pub(crate) fn read_config(home: &Path) -> anyhow::Result<Value> {
  Ok(serde_json::to_value(read_config_document(&config_path(home))?)?)
}
