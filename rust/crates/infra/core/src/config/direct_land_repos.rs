//! Reading `github.direct_land_repos`: every entry is an `<owner>/<repo>` name, and any other entry is a config error
//! that names it.

use serde::de::Error;
use serde::{Deserialize, Deserializer};

/// Whether `entry` is an `<owner>/<repo>` repository name.
pub(super) fn is_repository_name(entry: &str) -> bool {
  let name = |part: &str| {
    !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
  };
  entry
    .split_once('/')
    .is_some_and(|(owner, repo)| name(owner) && name(repo) && !repo.ends_with(".git"))
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
  let entries = Option::<Vec<String>>::deserialize(deserializer)?;
  for entry in entries.iter().flatten() {
    if !is_repository_name(entry) {
      return Err(D::Error::custom(format!("entry '{entry}' is not <owner>/<repo>")));
    }
  }
  Ok(entries)
}
