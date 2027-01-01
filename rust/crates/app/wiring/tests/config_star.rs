//! `config.star` against the whole registry: every field of `config.proto` is one the Rust types accept, both formats
//! load to equal values, and a broken file is refused with the place of the fault.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use charliebot_artifacts::cli::publish::check_publish_config;
use charliebot_config_star::{Kind, MessageDescriptor};
use charliebot_core::config::source::{read_config_document, set_config_star_evaluator};
use charliebot_core::config::{
  CallClass, CharlieBotConfig, ConfigError, ConfigSchema, load_config,
};
use charliebot_core::home_init::init_charliebot_home;
use charliebot_core::hot_reload::HotReload;
use charliebot_services::RuntimeHooks;
use serde_json::Value;

const FULL_SAMPLE: &str = include_str!("fixtures/config_star/full.star");

fn registry() -> Arc<RuntimeHooks> {
  set_config_star_evaluator(charliebot_config_star::evaluate);
  charliebot_wiring::hooks().unwrap()
}

fn load(
  registry: &RuntimeHooks,
  home: &Path,
  name: &str,
  text: &str,
) -> Result<CharlieBotConfig, String> {
  fs::write(home.join(name), text).unwrap();
  registry.load_config(home).map_err(|error| error.to_string())
}

/// Every value of the loaded config but `backends`, with the home's path taken out. `backends` is compared as a value:
/// its call table prints in no fixed order.
fn values(registry: &RuntimeHooks, cfg: &CharlieBotConfig) -> String {
  let sections: BTreeMap<_, _> = registry
    .config_sections()
    .map(|section| (section.key, (section.dump)(cfg.section_value(section.key).unwrap()).unwrap()))
    .collect();
  let mut rest = cfg.clone();
  rest.backends = Default::default();
  format!("{rest:?}{sections:?}").replace(&cfg.charliebot_home.display().to_string(), "<home>")
}

fn assert_equal_configs(registry: &RuntimeHooks, star: &CharlieBotConfig, yaml: &CharlieBotConfig) {
  assert_eq!(star.backends, yaml.backends);
  assert_eq!(values(registry, star), values(registry, yaml));
}

/// The fields that `value` sets, as `Message.field` names.
fn set_fields(desc: &MessageDescriptor, value: &Value, out: &mut BTreeSet<String>) {
  let Value::Object(map) = value else { return };
  for field in desc.fields() {
    let Some(item) = map.get(field.name()).filter(|item| !item.is_null()) else { continue };
    out.insert(field.full_name().to_string());
    let (kind, items): (Kind, Vec<&Value>) = if field.is_map() {
      let Kind::Message(entry) = field.kind() else { unreachable!() };
      let entries = item.as_object().unwrap().values().collect();
      (entry.map_entry_value_field().kind(), entries)
    } else if field.is_list() {
      (field.kind(), item.as_array().unwrap().iter().collect())
    } else {
      (field.kind(), vec![item])
    };
    if let Kind::Message(inner) = kind {
      for item in items {
        set_fields(&inner, item, out);
      }
    }
  }
}

/// Every field of `desc` and of the messages under it.
fn all_fields(desc: &MessageDescriptor, out: &mut BTreeSet<String>) {
  if desc.full_name() == "google.protobuf.Struct" {
    return;
  }
  for field in desc.fields() {
    out.insert(field.full_name().to_string());
    let kind = match field.kind() {
      Kind::Message(entry) if field.is_map() => entry.map_entry_value_field().kind(),
      kind => kind,
    };
    if let Kind::Message(inner) = kind {
      all_fields(&inner, out);
    }
  }
}

#[test]
fn a_sample_that_fills_every_proto_field_loads_and_equals_its_yaml_form() {
  let registry = registry();
  let star_home = tempfile::tempdir().unwrap();
  let cfg = load(&registry, star_home.path(), "config.star", FULL_SAMPLE).unwrap();
  let document = read_config_document(&star_home.path().join("config.star")).unwrap();

  let root = charliebot_config_star::schema().message("charliebot.Config").unwrap();
  let (mut set, mut all) = (BTreeSet::new(), BTreeSet::new());
  set_fields(&root, &serde_json::to_value(&document).unwrap(), &mut set);
  all_fields(&root, &mut all);
  assert_eq!(all.difference(&set).collect::<Vec<_>>(), Vec::<&String>::new(), "fields not filled");

  // The publish section stays raw at load, and its two lanes exclude each other.
  let publish = cfg.section::<serde_yaml::Value>("publish").as_mapping().unwrap().clone();
  for unused in [vec!["command"], vec!["dir", "public_base_url"]] {
    let mut lane = publish.clone();
    for key in unused {
      lane.remove(key).unwrap();
    }
    check_publish_config(&cfg.config_file(), &lane.into()).unwrap();
  }

  let yaml_home = tempfile::tempdir().unwrap();
  let yaml = serde_yaml::to_string(&document).unwrap();
  let from_yaml = load(&registry, yaml_home.path(), "config.yaml", &yaml).unwrap();
  assert_equal_configs(&registry, &cfg, &from_yaml);
}

const YAML_SAMPLE: &str = r#"
server:
  port: 18000
backends:
  options:
    - {id: claude-low, label: Low, type: cc-claude, model: m, effort: low, billing: subscription}
    - {id: claude-high, label: High, type: cc-claude, model: m, effort: high, billing: subscription}
  pools:
    - {id: both, label: Both, members: [claude-low, claude-high]}
  calls:
    new_session: claude-low
    worker: both
"#;

const STAR_SAMPLE: &str = r#"
def claude(effort, label):
  return {
    "id": "claude-" + effort,
    "label": label,
    "type": "cc-claude",
    "model": "m",
    "effort": effort,
    "billing": "subscription",
  }

options = [claude("low", "Low"), claude("high", "High")]

{
  "server": {"port": 18000},
  "backends": {
    "options": options,
    "pools": [{"id": "both", "label": "Both", "members": [o["id"] for o in options]}],
    "calls": {"new_session": "claude-low", "worker": "both"},
  },
}
"#;

#[test]
fn both_formats_of_one_config_load_to_equal_values() {
  let registry = registry();
  let (yaml_home, star_home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
  let yaml = load(&registry, yaml_home.path(), "config.yaml", YAML_SAMPLE).unwrap();
  let star = load(&registry, star_home.path(), "config.star", STAR_SAMPLE).unwrap();
  assert_equal_configs(&registry, &star, &yaml);
}

#[test]
fn a_broken_config_star_is_refused_with_the_place_of_the_fault() {
  let registry = registry();
  let home = tempfile::tempdir().unwrap();
  let cases = [
    // (what to replace, with what, what the message names)
    ("options = [", "options = [[", "config.star:"),
    ("claude(\"low\", \"Low\")", "claude(\"low\", \"Low\", speed = 1)", "speed"),
    ("\"port\": 18000", "\"prot\": 18000", "server.prot: unknown field"),
    (
      "\"port\": 18000",
      "\"port\": \"18000\"",
      "server.port: expected a whole number, got a string",
    ),
    (
      "claude(\"high\", \"High\")",
      "claude(\"lwo\", \"High\")",
      "backends.options[1].effort: \"lwo\" is not one of low, medium, high, xhigh, max",
    ),
    ("\"label\": \"Both\", ", "", "backends.pools[0].label: required field is missing"),
    (
      "\"label\": \"Both\", ",
      "\"label\": \"Both\", \"rule\": \"priority\", ",
      "backends.pools[0].rule: unknown field",
    ),
    (
      "\"label\": \"Both\", ",
      "\"label\": \"Both\", \"fallback\": [], ",
      "backends.pools[0].fallback: unknown field",
    ),
    (
      "[o[\"id\"] for o in options]",
      "[\"claude-low\", \"claude-low\"]",
      "backends.pools[0].members[1]: backend 'claude-low' appears twice",
    ),
    (
      "\"worker\": \"both\"",
      "\"worker\": \"nobody\"",
      "backends.calls.worker: backend 'nobody' is not",
    ),
  ];
  for (from, to, expected) in cases {
    assert!(STAR_SAMPLE.contains(from), "{from}");
    let text = STAR_SAMPLE.replace(from, to);
    let error = load(&registry, home.path(), "config.star", &text).expect_err(to);
    assert!(error.contains("config.star"), "{error}");
    assert!(error.contains(expected), "expected {expected} in {error}");
  }
  // A syntax error states its source line.
  let error = load(&registry, home.path(), "config.star", "x = 1\n{\"a\": }\n").unwrap_err();
  assert!(error.contains("config.star:2:"), "{error}");
}

fn load_core(home: &Path) -> Result<CharlieBotConfig, ConfigError> {
  let schema = ConfigSchema { sections: Vec::new(), backend_types: vec![] };
  load_config(home, &schema)
}

fn config_cache(home: &Path) -> HotReload<CharlieBotConfig> {
  let owned = home.to_path_buf();
  HotReload::for_config(home.to_path_buf(), "reload_failed", Box::new(move || load_core(&owned)))
}

#[test]
fn hot_reload_follows_config_star_and_keeps_the_old_value_on_a_broken_edit() {
  set_config_star_evaluator(charliebot_config_star::evaluate);
  let home = tempfile::tempdir().unwrap();
  let yaml = home.path().join("config.yaml");
  let star = home.path().join("config.star");
  fs::write(&yaml, "server:\n  port: 1001\n").unwrap();
  let cache = config_cache(home.path());
  assert_eq!(cache.get().unwrap().server.port, 1001);

  fs::write(&star, "{\"server\": {\"port\": 1002}}\n").unwrap();
  load_core(home.path()).unwrap();
  assert_eq!(cache.get().unwrap().server.port, 1002, "config.star appearing is followed");
  fs::write(&star, "{\"server\": {\"port\": 10030}}\n").unwrap();
  assert_eq!(cache.get().unwrap().server.port, 10030);
  fs::write(&star, "{\"server\": {\"port\": \"1\"}}\n").unwrap();
  assert_eq!(cache.get().unwrap().server.port, 10030, "a broken edit keeps the old value");
  // A size no earlier write had: two writes within one mtime tick differ by size alone.
  fs::write(&star, "{\"server\": {\"port\": 1004}}\n\n\n\n").unwrap();
  assert_eq!(cache.get().unwrap().server.port, 1004);
  fs::remove_file(&star).unwrap();
  assert_eq!(cache.get().unwrap().server.port, 1001, "config.star disappearing is followed");
}

#[test]
fn a_home_with_only_config_star_gains_no_config_yaml() {
  set_config_star_evaluator(charliebot_config_star::evaluate);
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let repo = root.path().join("repo");
  fs::create_dir_all(&home).unwrap();
  fs::create_dir_all(repo.join("configs")).unwrap();
  fs::write(repo.join("configs/config.example.yaml"), "server:\n  port: 1\n").unwrap();
  fs::write(repo.join("configs/credentials.example.yaml"), "{}\n").unwrap();
  fs::write(home.join("config.star"), "{}\n").unwrap();
  init_charliebot_home(&load_core(&home).unwrap(), &repo).unwrap();
  assert!(!home.join("config.yaml").exists());
  assert!(home.join("credentials.yaml").exists());
}

/// The repository root, where `configs/` lives.
fn repo_root() -> &'static Path {
  Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("the crate lies under the repo")
}

/// The starter config `setup` seeds resolves each call class a fresh instance's ordinary work answers through —
/// the one-shot checks of `cold_read` and `probe`, and the plan-close read of `judge` — to members the file itself
/// lists as options.
#[test]
fn the_example_config_resolves_the_calls_a_fresh_instance_answers_through() {
  let registry = registry();
  let example = fs::read_to_string(repo_root().join("configs/config.example.yaml"))
    .expect("the example config is read");
  let home = tempfile::tempdir().unwrap();
  let cfg = load(&registry, home.path(), "config.yaml", &example).unwrap();
  for class in [CallClass::ColdRead, CallClass::Probe, CallClass::Judge] {
    let (_target, members) = charliebot_agents::call_resolve::call_target_members(&cfg, class)
      .unwrap_or_else(|error| panic!("backends.calls.{}: {error}", class.key()));
    assert!(!members.is_empty(), "backends.calls.{} names no member", class.key());
    for member in members {
      assert!(
        cfg.get_backend_option(&member).is_some(),
        "backends.calls.{} member '{member}' is not a backends.options id",
        class.key()
      );
    }
  }
}

#[test]
fn an_entry_without_an_account_expands_alike_in_both_formats() {
  const YAML: &str = r#"
backends:
  options:
    - {id: claude-opus, label: Opus, type: cc-claude, model: m, billing: subscription}
  pools:
    - {id: both, label: Both, members: [claude-opus]}
  calls:
    new_session: claude-opus
accounts:
  claude:
    - {label: a, config_dir: /synthetic/a}
    - {label: b, config_dir: /synthetic/b}
"#;
  const STAR: &str = r#"
{
  "backends": {
    "options": [{"id": "claude-opus", "label": "Opus", "type": "cc-claude", "model": "m", "billing": "subscription"}],
    "pools": [{"id": "both", "label": "Both", "members": ["claude-opus"]}],
    "calls": {"new_session": "claude-opus"},
  },
  "accounts": {"claude": [{"label": n, "config_dir": "/synthetic/" + n} for n in ["a", "b"]]},
}
"#;
  let registry = registry();
  let (star_home, yaml_home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
  let star = load(&registry, star_home.path(), "config.star", STAR).unwrap();
  let yaml = load(&registry, yaml_home.path(), "config.yaml", YAML).unwrap();
  assert_equal_configs(&registry, &star, &yaml);
  assert_eq!(star.backends.options.len(), 2);

  let wrong = STAR.replace("\"billing\": \"subscription\"", "\"billing\": \"free\"");
  let error = load(&registry, star_home.path(), "config.star", &wrong).unwrap_err();
  assert!(
    error.contains("backends.options[0].billing") && error.contains("(entry id 'claude-opus')"),
    "{error}"
  );
}
