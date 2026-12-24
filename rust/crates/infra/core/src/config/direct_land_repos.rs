//! Reading `github.direct_land_repos`: every entry is an `<owner>/<repo>` name, and any other entry is a config error
//! that names it.

use serde::de::Error;
use serde::{Deserialize, Deserializer};

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
  let entries = Option::<Vec<String>>::deserialize(deserializer)?;
  let name = |part: &str| {
    !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
  };
  for entry in entries.iter().flatten() {
    let valid = entry
      .split_once('/')
      .is_some_and(|(owner, repo)| name(owner) && name(repo) && !repo.ends_with(".git"));
    if !valid {
      return Err(D::Error::custom(format!("entry '{entry}' is not <owner>/<repo>")));
    }
  }
  Ok(entries)
}
