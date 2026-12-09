//! The reads and argument checks that the `release-helper` and `switch-helper` verbs share: one JSON document, an exact
//! argument count and the profile home's credentials. Each verb keeps its own failure text, so a caller maps the error
//! it gets here to the message its verb prints.

use std::fs;
use std::path::Path;

use anyhow::Context as _;
use charliebot_core::credentials::{self, Credentials};
use serde_json::Value;

/// One JSON document parsed from a file. A failure names its step: `read PATH` when the file cannot be read, and
/// `parse PATH` when its text is not JSON. The cause is the error's root, which a caller can print after the path.
pub(crate) fn read_json(path: &Path) -> anyhow::Result<Value> {
  let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
  serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

/// The arguments as `N` names, or `None` when the count differs. A caller maps `None` to its own usage error.
pub(crate) fn exact_count<const N: usize, T: AsRef<str>>(args: &[T]) -> Option<[&str; N]> {
  (args.len() == N).then(|| std::array::from_fn(|index| args[index].as_ref()))
}

/// The `credentials.yaml` of a profile home, loaded as the sections the core reads. A missing file loads as no
/// sections.
pub(crate) fn load_home_credentials(home: &Path) -> anyhow::Result<Credentials> {
  Ok(credentials::load_credentials(home)?)
}
