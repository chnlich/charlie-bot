//! Reading `github.retired_branches`: each key is an `<owner>/<repo>` name, and each branch, retired or replacing, is a
//! bare branch name. A replacement is not itself retired. Any other entry is a config error that names it.

use std::collections::BTreeMap;

use serde::de::Error;
use serde::{Deserialize, Deserializer};

use super::direct_land_repos::is_repository_name;
use crate::git::{HEADS_REF_PREFIX, strip_remote_ref};

/// `github.retired_branches`: repository name to (retired branch to replacement branch).
pub type RetiredBranches = BTreeMap<String, BTreeMap<String, String>>;

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<RetiredBranches, D::Error> {
  let entries = RetiredBranches::deserialize(deserializer)?;
  let bare = |branch: &str| {
    !branch.is_empty()
      && !branch.chars().any(char::is_whitespace)
      && !branch.starts_with(HEADS_REF_PREFIX)
      && strip_remote_ref(branch).is_none()
  };
  for (repository, branches) in &entries {
    if !is_repository_name(repository) {
      return Err(D::Error::custom(format!("key '{repository}' is not <owner>/<repo>")));
    }
    for (retired, replacement) in branches {
      if !bare(retired) || !bare(replacement) || branches.contains_key(replacement) {
        return Err(D::Error::custom(format!(
          "entry '{repository}: {retired}: {replacement}' does not map a bare branch name to a bare, live one"
        )));
      }
    }
  }
  Ok(entries)
}

#[cfg(test)]
mod tests {
  use crate::config::{CONFIG_FILENAME, ConfigSchema, load_config};

  #[test]
  fn loads_bare_names_and_refuses_other_entries() {
    let load = |entry: &str| {
      let home = tempfile::tempdir().unwrap();
      let yaml = format!("github:\n  retired_branches:\n    {entry}\n");
      std::fs::write(home.path().join(CONFIG_FILENAME), yaml).unwrap();
      load_config(home.path(), &ConfigSchema::default()).map(|cfg| cfg.github.retired_branches)
    };
    let loaded = load("acme/widget: {old/main: new/main}").unwrap();
    assert_eq!(loaded["acme/widget"]["old/main"], "new/main");
    for entry in [
      "widget: {old: new}",
      "acme/widget: old",
      "acme/widget: {origin/old: new}",
      "acme/widget: {old: refs/heads/new}",
      "acme/widget: {old: old}",
    ] {
      let error = load(entry).unwrap_err().to_string();
      assert!(error.contains("retired_branches"), "{entry}: {error}");
    }
  }
}
