//! A `cc-claude` entry of `backends.options` that names no `account`, on a host whose `accounts.claude` lists logins,
//! stands for one option per login plus a priority pool of them. The loader replaces such an entry with these, so every
//! reader of `BackendsConfig` sees plain options and pools.
//!
//! An *entry* is one item of the written `backends.options` list. An *expanded option* is one the loader makes from an
//! entry. The entry's own id names the pool.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value as Json;

use super::error::ConfigError;
use super::option::{
  BACKENDS_KEY, BACKENDS_OPTIONS_KEY, BackendOption, OPTION_ID_KEY, OPTION_TYPE_KEY,
};
use super::pool::{PoolConfig, PoolMember, PoolRule};
use crate::accounts::{ACCOUNT_KEY, ACCOUNTS_SECTION_KEY, ClaudeAccount};
use crate::backend_types;

/// The entry behind each option id and each automatic pool id of a loaded config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendEntries(BTreeMap<String, WrittenEntry>);

impl BackendEntries {
  /// How a message names the entry behind `id`, an option or an automatic pool: its index in the written
  /// `backends.options` list and its id. `None` for any other id.
  pub fn location(&self, id: &str) -> Option<String> {
    self.0.get(id).map(WrittenEntry::location)
  }

  /// Whether option `id` is one of several that the loader made from an entry with another id.
  pub fn is_expanded_option(&self, id: &str) -> bool {
    self.0.get(id).is_some_and(|entry| entry.id != id)
  }
}

/// The entry of the file that an option or an automatic pool comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WrittenEntry {
  /// The entry's position in the written `backends.options` list.
  index: usize,
  id: String,
}

impl WrittenEntry {
  /// How a message names the entry.
  fn location(&self) -> String {
    format!("backends.options[{}] id '{}'", self.index, self.id)
  }
}

/// The written options after expansion.
pub(super) struct Expansion {
  /// The options in entry order, each expanded entry replaced by its options in login order.
  pub(super) options: Vec<BackendOption>,
  pub(super) entries: BackendEntries,
  /// The expanded option ids of each expanded entry, by entry id.
  pub(super) groups: HashMap<String, Vec<String>>,
  /// The pool of each expanded entry, in entry order.
  pub(super) pools: Vec<PoolConfig>,
}

fn expanded_id(entry_id: &str, login: &str) -> String {
  format!("{entry_id}-{login}")
}

/// Expand `written`, whose ids the caller has checked to be distinct. `pools` are the written pools: an expanded id or
/// an automatic pool id that another option or pool holds refuses the file.
pub(super) fn expand(
  config_path: &str,
  written: Vec<BackendOption>,
  pools: &[PoolConfig],
  logins: &[ClaudeAccount],
) -> Result<Expansion, ConfigError> {
  let written_ids: HashMap<String, usize> =
    written.iter().enumerate().map(|(index, option)| (option.id.clone(), index)).collect();
  let mut expansion = Expansion {
    options: Vec::new(),
    entries: BackendEntries::default(),
    groups: HashMap::new(),
    pools: Vec::new(),
  };
  for (index, option) in written.into_iter().enumerate() {
    let entry = WrittenEntry { index, id: option.id.clone() };
    let names_no_account =
      option.type_fields.get(ACCOUNT_KEY).is_none_or(serde_yaml::Value::is_null);
    if option.backend_type != backend_types::CC_CLAUDE || !names_no_account || logins.is_empty() {
      expansion.entries.0.insert(option.id.clone(), entry);
      expansion.options.push(option);
      continue;
    }
    let refuse =
      |reason: String| ConfigError(format!("{config_path}: {}: {reason}", entry.location()));
    if option.billing.is_none() {
      return Err(refuse(format!(
        "billing is missing; an entry without {ACCOUNT_KEY} runs as a priority pool of the logins in \
         {ACCOUNTS_SECTION_KEY}.claude, which needs billing: subscription or payg"
      )));
    }
    if let Some(pool) = pools.iter().position(|pool| pool.id == option.id) {
      return Err(refuse(format!(
        "the entry runs as a pool of this id, and backends.pools[{pool}] already has it"
      )));
    }
    let mut members = Vec::new();
    for login in logins {
      let id = expanded_id(&option.id, &login.label);
      let holder = if let Some(other) = written_ids.get(&id) {
        Some(format!("backends.options[{other}] already has that id"))
      } else if let Some(pool) = pools.iter().position(|pool| pool.id == id) {
        Some(format!("backends.pools[{pool}] already has that id"))
      } else {
        expansion.entries.0.get(&id).map(|other| format!("{} expands to it too", other.location()))
      };
      if let Some(holder) = holder {
        return Err(refuse(format!("the entry expands to option '{id}', and {holder}")));
      }
      let mut expanded = option.clone();
      expanded.id = id.clone();
      expanded.label = format!("{} · {}", option.label, login.label);
      expanded.visible = false;
      expanded.type_fields.insert(ACCOUNT_KEY.into(), login.label.clone().into());
      expansion.entries.0.insert(id.clone(), entry.clone());
      expansion.options.push(expanded);
      members.push(id);
    }
    expansion.pools.push(PoolConfig {
      id: option.id.clone(),
      label: option.label,
      rule: PoolRule::Priority,
      members: members.iter().map(|id| PoolMember { backend: id.clone() }).collect(),
      fallback: Vec::new(),
      visible: option.visible,
    });
    expansion.groups.insert(option.id.clone(), members);
    expansion.entries.0.insert(option.id, entry);
  }
  Ok(expansion)
}

/// Each option id that the loader adds to the raw `document`, with the id of its entry. For a reader that takes the file
/// without loading it, which `load_config` refuses for an unregistered backend type.
pub fn expanded_ids_of_document(document: &Json) -> Vec<(String, String)> {
  let text = |value: &Json, key: &str| value.get(key).and_then(Json::as_str).map(str::to_string);
  let list = |section: &str, key: &str| {
    document.get(section).and_then(|section| section.get(key)).and_then(Json::as_array)
  };
  let logins: Vec<String> = list(ACCOUNTS_SECTION_KEY, "claude")
    .into_iter()
    .flatten()
    .filter_map(|login| text(login, "label"))
    .collect();
  let mut ids = Vec::new();
  for option in list(BACKENDS_KEY, BACKENDS_OPTIONS_KEY).into_iter().flatten() {
    let is_claude = text(option, OPTION_TYPE_KEY).as_deref() == Some(backend_types::CC_CLAUDE);
    if !is_claude || option.get(ACCOUNT_KEY).is_some_and(|account| !account.is_null()) {
      continue;
    }
    let Some(entry_id) = text(option, OPTION_ID_KEY) else { continue };
    ids.extend(logins.iter().map(|login| (expanded_id(&entry_id, login), entry_id.clone())));
  }
  ids
}

#[cfg(test)]
mod tests {
  use crate::config::{CharlieBotConfig, ConfigError, ConfigSchema, PoolRule, load_config};

  const LOGINS: &str = "accounts:
  claude:
    - {label: a, config_dir: /synthetic/a}
    - {label: b, config_dir: /synthetic/b}
    - {label: c, config_dir: /synthetic/c}
";

  fn load(backends: &str) -> Result<CharlieBotConfig, ConfigError> {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), format!("{backends}{LOGINS}")).unwrap();
    let schema =
      ConfigSchema { backend_types: vec!["cc-claude", "codex"], ..ConfigSchema::default() };
    load_config(home.path(), &schema)
  }

  #[test]
  fn an_entry_without_an_account_loads_as_the_written_out_form() {
    let short = load(
      "backends:
  options:
    - {id: opus, label: Opus, type: cc-claude, model: m, billing: subscription, effort: high}
    - {id: fixed, label: Fixed, type: cc-claude, model: m, billing: payg, account: b}
  pools:
    - {id: mixed, label: Mixed, members: [fixed, opus]}
  calls: {worker: opus, review: opus-c, new_session: mixed}
",
    )
    .unwrap();
    let long = load(
      "backends:
  options:
    - {id: opus-a, label: Opus · a, type: cc-claude, model: m, billing: subscription, effort: high, account: a, visible: false}
    - {id: opus-b, label: Opus · b, type: cc-claude, model: m, billing: subscription, effort: high, account: b, visible: false}
    - {id: opus-c, label: Opus · c, type: cc-claude, model: m, billing: subscription, effort: high, account: c, visible: false}
    - {id: fixed, label: Fixed, type: cc-claude, model: m, billing: payg, account: b}
  pools:
    - {id: mixed, label: Mixed, rule: priority, members: [fixed, opus-a, opus-b, opus-c]}
    - {id: opus, label: Opus, rule: priority, members: [opus-a, opus-b, opus-c]}
  calls: {worker: opus, review: opus-c, new_session: mixed}
",
    )
    .unwrap();
    assert_eq!(short.backends.options, long.backends.options);
    assert_eq!(short.backends.pools, long.backends.pools);
    assert_eq!(short.backends.calls, long.backends.calls);
    assert_eq!(short.backends.picker_entries(), long.backends.picker_entries());
    assert_eq!(short.backends.pools[0].rule, PoolRule::Priority);
  }

  #[test]
  fn an_error_names_the_written_entry_by_its_index_and_id() {
    // `first` expands to three options, so an index of the expanded list would differ from the written one.
    const FIRST: &str = "    - {id: first, label: F, type: cc-claude, model: m, billing: payg}\n";
    let setting = "    - {id: opus, label: O, type: cc-claude, model: m, billing: payg}\n";
    for (entries, pools, expected) in [
      (
        "    - {id: opus, label: O, type: cc-claude, model: m}\n".to_string(),
        "",
        vec!["backends.options[1] id 'opus': billing is missing"],
      ),
      (
        format!("{setting}    - {{id: opus-b, label: B, type: codex, model: m}}\n"),
        "",
        vec!["backends.options[1] id 'opus'", "'opus-b'", "backends.options[2]"],
      ),
      (
        setting.to_string(),
        "  pools:\n    - {id: opus-c, label: P, rule: rotate, members: [first]}\n",
        vec!["backends.options[1] id 'opus'", "'opus-c'", "backends.pools[0]"],
      ),
      (
        setting.to_string(),
        "  pools:\n    - {id: opus, label: P, rule: rotate, members: [first]}\n",
        vec!["backends.options[1] id 'opus': the entry runs as a pool", "backends.pools[0]"],
      ),
      (
        format!("{setting}    - {{id: opus, label: O, type: codex, model: m}}\n"),
        "",
        vec!["backends.options[2] repeats id 'opus'"],
      ),
      (
        "    - {id: opus, label: O, type: cc-claude, model: m, billing: free}\n".to_string(),
        "",
        vec!["backends.options[1].billing", "(entry id 'opus')"],
      ),
      (
        "    - {id: opus, label: O, type: cc-claude, model: m, visible: 1}\n".to_string(),
        "",
        vec!["backends.options[1].visible", "(entry id 'opus')"],
      ),
    ] {
      let error = load(&format!("backends:\n  options:\n{FIRST}{entries}{pools}")).unwrap_err().0;
      for part in expected {
        assert!(error.contains(part), "expected {part} in {error}");
      }
    }
  }
}
