//! `config.star` against the whole registry: every field of `config.proto` is one the Rust types accept, every key a
//! Rust config type reads is a field of the matching proto message, both formats load to equal values, and a broken
//! file is refused with the place of the fault.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use charliebot_artifacts::cli::publish::check_publish_config;
use charliebot_config_star::{FieldDescriptor, Kind, MessageDescriptor};
use charliebot_core::config::source::{self, read_config_document, set_config_star_evaluator};
use charliebot_core::config::{
  BACKENDS_FIELD_NAMES, BACKENDS_KEY, BACKENDS_OPTIONS_KEY, CHARLIEBOT_HOME_KEY, CallClass,
  CharlieBotConfig, ConfigError, ConfigSchema, OPTION_SHARED_FIELD_NAMES,
  TOP_LEVEL_CONFIG_FIELD_NAMES, load_config, load_config_document,
};
use charliebot_core::home_init::init_charliebot_home;
use charliebot_core::hot_reload::HotReload;
use charliebot_services::RuntimeHooks;
use serde_json::Value;
use serde_yaml::Value as Yaml;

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

// ---- the reverse direction: every key a Rust config type reads is a field of the matching proto message ----

/// The key planted in a doctored copy of the document at the probed position. No config type knows it, so a
/// `deny_unknown_fields` type refuses it and serde's refusal lists the field names the type accepts.
const PROBE_KEY: &str = "__config_star_reverse_probe__";

/// One step from the document root to a probed position: a mapping key or a list index.
#[derive(Clone)]
enum Nav {
  Key(String),
  Index(usize),
}

/// How the field names at one proto message position are learned.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Probe {
  /// The top level: the field names `CharlieBotConfig` declares plus the keys the registered sections own.
  Root,
  /// `backends`: the keys `parse_backends` accepts.
  Backends,
  /// `backends.options[]`: the shared keys `parse_option` reads and each backend type's option schema.
  Option,
  /// `publish`: the section stays raw at load; `check_publish_config` is the typed reader `charliebot publish` runs.
  Publish,
  /// Any other message: serde's refusal of [`PROBE_KEY`] in a doctored document, through `load_config_document`.
  Load,
}

/// What a [`Probe::Load`] probe of one position found.
enum LoadFields {
  /// The field names the type at the position accepts.
  Names(BTreeSet<String>),
  /// The load accepted [`PROBE_KEY`]: the reader takes a mapping of no fixed keys.
  Arbitrary,
  /// The probe gave no answer.
  Failed(String),
}

/// Keys a Rust type reads that `config.proto` does not declare on purpose, each a full config path with its reason.
/// A missing proto field for any other key fails
/// [`every_key_a_rust_config_type_reads_is_a_field_of_the_proto_message`].
const STAYS_OUT: &[(&str, &str)] = &[
  // The profile home is chosen by the environment; the loader reads the key only to refuse it by name.
  (CHARLIEBOT_HOME_KEY, "the profile home comes from the environment"),
];

/// Blocks whose reader takes a mapping of no fixed keys, each a config path with its reason. The probe names every
/// block that takes arbitrary keys; each must be listed here, and each entry must be reached. A listed block is still
/// checked, by the keys its loaded type serializes.
const RAW_BLOCKS: &[(&str, &str)] = &[
  // `RawTalkSettings` flattens every key it does not name into `unread`, so a block an older release wrote still
  // loads; the server names them at start. The block's named keys are those `TalkSettings` serializes, and
  // `voice.talk.trial` is also probed through `RawTrialSettings`' own fields.
  ("voice.talk", "the keys voice.talk does not name stay unread for the startup notice"),
];

/// The walk over `config.proto` and the document of `full.star` that compares the keys the Rust types read with the
/// fields the proto messages declare.
struct Reverse<'a> {
  registry: &'a RuntimeHooks,
  schema: &'a ConfigSchema,
  /// A copy of the evaluated `full.star`, doctored per probe.
  document: Yaml,
  home: &'a Path,
  /// Keys a Rust type reads that the matching proto message lacks, as full config paths.
  missing: BTreeSet<String>,
  /// Positions the probe could not read field names at.
  problems: Vec<String>,
  /// Message positions whose reader takes a mapping of no fixed keys, as config paths.
  arbitrary: BTreeSet<String>,
}

impl Reverse<'_> {
  /// Check the message `desc` at `path`, whose raw value is `raw`, reached through `nav` in the document.
  fn visit(&mut self, desc: &MessageDescriptor, raw: &Yaml, path: &str, nav: &[Nav], probe: Probe) {
    let names = match probe {
      Probe::Root => Some(self.root_names()),
      Probe::Backends => Some(BACKENDS_FIELD_NAMES.iter().map(|name| name.to_string()).collect()),
      Probe::Option => Some(self.option_names()),
      Probe::Publish => match self.publish_names(raw) {
        Ok(names) => Some(names),
        Err(error) => {
          self.problems.push(format!("{path}: {error}"));
          None
        }
      },
      Probe::Load => match self.load_names(nav) {
        LoadFields::Names(names) => Some(names),
        LoadFields::Arbitrary => {
          self.arbitrary.insert(path.to_string());
          match self.dumped_names(nav) {
            Ok(names) => Some(names),
            Err(error) => {
              self.problems.push(format!("{path}: {error}"));
              None
            }
          }
        }
        LoadFields::Failed(error) => {
          self.problems.push(format!("{path}: {error}"));
          None
        }
      },
    };
    if let Some(names) = names {
      let proto: BTreeSet<String> = desc.fields().map(|field| field.name().to_string()).collect();
      for name in names.difference(&proto) {
        let full = join(path, name);
        if !STAYS_OUT.iter().any(|(kept, _)| *kept == full.as_str()) {
          self.missing.insert(full);
        }
      }
    }
    for field in desc.fields() {
      self.visit_field(desc, field, raw, path, nav);
    }
  }

  /// Recurse into the message `field` names under `parent`, at each instance `raw` holds of it.
  fn visit_field(
    &mut self,
    parent: &MessageDescriptor,
    field: FieldDescriptor,
    raw: &Yaml,
    path: &str,
    nav: &[Nav],
  ) {
    let Some(inner) = message_under(&field) else { return };
    // A `google.protobuf.Struct` field takes any key by construction, so no key it carries can be missing.
    if inner.full_name() == "google.protobuf.Struct" {
      return;
    }
    let field_path = join(path, field.name());
    let Some(value) = raw.get(field.name()) else {
      self.problems.push(format!("{field_path} has no instance in full.star"));
      return;
    };
    if value.is_null() {
      self.problems.push(format!("{field_path} has no instance in full.star"));
      return;
    }
    let probe = child_probe(parent.full_name(), field.name());
    let mut child_nav = nav.to_vec();
    child_nav.push(Nav::Key(field.name().to_string()));
    if field.is_map() {
      let Some(entries) = value.as_mapping() else {
        self.problems.push(format!("{field_path} has no instance in full.star"));
        return;
      };
      if entries.is_empty() {
        self.problems.push(format!("{field_path} has no instance in full.star"));
        return;
      }
      for (key, item) in entries {
        let Some(key) = key.as_str() else { continue };
        let mut nav = child_nav.clone();
        nav.push(Nav::Key(key.to_string()));
        self.visit(&inner, item, &format!("{field_path}.{key}"), &nav, probe);
      }
    } else if field.is_list() {
      let Some(items) = value.as_sequence() else {
        self.problems.push(format!("{field_path} has no instance in full.star"));
        return;
      };
      if items.is_empty() {
        self.problems.push(format!("{field_path} has no instance in full.star"));
        return;
      }
      for (index, item) in items.iter().enumerate() {
        let mut nav = child_nav.clone();
        nav.push(Nav::Index(index));
        // An option's field set is the same for every entry, so the union check reports at `backends.options`.
        let item_path = if probe == Probe::Option {
          field_path.clone()
        } else {
          format!("{field_path}[{index}]")
        };
        self.visit(&inner, item, &item_path, &nav, probe);
      }
    } else {
      self.visit(&inner, value, &field_path, &child_nav, probe);
    }
  }

  /// The names the top level of the document may carry: `CharlieBotConfig`'s fields and the registered sections.
  fn root_names(&self) -> BTreeSet<String> {
    let mut names: BTreeSet<String> =
      TOP_LEVEL_CONFIG_FIELD_NAMES.iter().map(|name| name.to_string()).collect();
    names.extend(self.schema.sections.iter().map(|section| section.key.to_string()));
    names
  }

  /// The names a `backends.options[]` entry may carry: the shared keys `parse_option` reads and each registered
  /// backend type's option schema.
  fn option_names(&self) -> BTreeSet<String> {
    let mut names: BTreeSet<String> =
      OPTION_SHARED_FIELD_NAMES.iter().map(|name| name.to_string()).collect();
    for backend_type in &self.schema.backend_types {
      if let Some(schema) = self.registry.registered_option_schema(backend_type) {
        names.extend(schema.iter().map(|field| field.name.to_string()));
      }
    }
    names
  }

  /// The field names the type at `nav` accepts, from a doctored copy of the document and the server's document load.
  fn load_names(&self, nav: &[Nav]) -> LoadFields {
    let mut document = self.document.clone();
    let Some(slot) = navigate(&mut document, nav) else {
      return LoadFields::Failed("the probe cannot reach the position".to_string());
    };
    let Yaml::Mapping(mapping) = slot else {
      return LoadFields::Failed("the position is not a mapping".to_string());
    };
    mapping.insert(Yaml::String(PROBE_KEY.to_string()), Yaml::Null);
    match load_config_document(self.home, &document, self.schema) {
      Ok(_) => LoadFields::Arbitrary,
      Err(error) => match field_names_of(&error.to_string()) {
        Some(names) => LoadFields::Names(names),
        None => LoadFields::Failed(format!(
          "the load refused the probe without naming the fields: {error}"
        )),
      },
    }
  }

  /// The keys the loaded section type writes back at `nav`: what states the named keys of a block that takes any key.
  fn dumped_names(&self, nav: &[Nav]) -> Result<BTreeSet<String>, String> {
    let cfg = load_config_document(self.home, &self.document, self.schema)
      .map_err(|error| error.to_string())?;
    let Some((Nav::Key(key), rest)) = nav.split_first() else {
      return Err("the position is outside every section".to_string());
    };
    let section = self
      .schema
      .sections
      .iter()
      .find(|section| section.key == key.as_str())
      .ok_or_else(|| "no registered section dumps the position".to_string())?;
    let value = cfg.section_value(section.key).ok_or("the section did not load")?;
    let mut dumped = &(section.dump)(value)?;
    for step in rest {
      dumped = match step {
        Nav::Key(key) => dumped.get(key.as_str()),
        Nav::Index(index) => dumped.get(*index),
      }
      .ok_or_else(|| "the section dump lacks the position".to_string())?;
    }
    let object = dumped.as_object().ok_or("the section dump holds no mapping there")?;
    Ok(object.keys().cloned().collect())
  }

  /// The field names `PublishConfig` accepts, from the typed check `charliebot publish` runs on the raw section.
  fn publish_names(&self, raw: &Yaml) -> Result<BTreeSet<String>, String> {
    let mut doctored = raw.clone();
    let Yaml::Mapping(mapping) = &mut doctored else {
      return Err("publish is not a mapping".to_string());
    };
    mapping.insert(Yaml::String(PROBE_KEY.to_string()), Yaml::Null);
    let config_path = self.home.join(source::CONFIG_STAR_FILENAME);
    match check_publish_config(&config_path, &doctored) {
      Ok(()) => Err("the publish check accepted the probe key".to_string()),
      Err(exit) => {
        let message =
          exit.body.get("error").and_then(|error| error.as_str()).unwrap_or_default().to_string();
        field_names_of(&message).ok_or_else(|| {
          format!("the publish check refused the probe without naming the fields: {message}")
        })
      }
    }
  }
}

/// How the field names under `parent`'s `field` are learned; `parent` is the proto message's full name.
fn child_probe(parent: &str, field: &str) -> Probe {
  match (parent, field) {
    ("charliebot.Config", "publish") => Probe::Publish,
    ("charliebot.Config", BACKENDS_KEY) => Probe::Backends,
    ("charliebot.Backends", BACKENDS_OPTIONS_KEY) => Probe::Option,
    _ => Probe::Load,
  }
}

/// The message a proto field holds, through its list or map wrapper; `None` for a scalar field.
fn message_under(field: &FieldDescriptor) -> Option<MessageDescriptor> {
  let kind = if field.is_map() {
    let Kind::Message(entry) = field.kind() else { return None };
    entry.map_entry_value_field().kind()
  } else {
    field.kind()
  };
  match kind {
    Kind::Message(desc) => Some(desc),
    _ => None,
  }
}

/// The value at `nav` inside `document`, or `None` when a step does not exist.
fn navigate<'a>(document: &'a mut Yaml, nav: &[Nav]) -> Option<&'a mut Yaml> {
  let mut current = document;
  for step in nav {
    current = match step {
      Nav::Key(key) => current.get_mut(key.as_str())?,
      Nav::Index(index) => current.get_mut(*index)?,
    };
  }
  Some(current)
}

/// The field names of serde's `unknown field` refusal of [`PROBE_KEY`], or `None` when the message is another.
fn field_names_of(error: &str) -> Option<BTreeSet<String>> {
  let marker = format!("unknown field `{PROBE_KEY}`");
  let rest = error.get(error.find(&marker)? + marker.len()..)?.strip_prefix(", ")?;
  if rest.starts_with("there are no fields") {
    return Some(BTreeSet::new());
  }
  if !rest.starts_with("expected") {
    return None;
  }
  // The names are the backtick-quoted words of "expected `a` or `b`" and "expected one of `a`, `b`, `c`".
  let mut names = BTreeSet::new();
  let mut name = String::new();
  let mut quoted = false;
  for ch in rest.chars() {
    if ch == '`' {
      if quoted {
        names.insert(std::mem::take(&mut name));
      }
      quoted = !quoted;
    } else if quoted {
      name.push(ch);
    }
  }
  Some(names)
}

fn join(path: &str, name: &str) -> String {
  if path.is_empty() { name.to_string() } else { format!("{path}.{name}") }
}

/// The reverse of [`a_sample_that_fills_every_proto_field_loads_and_equals_its_yaml_form`]: every key a Rust
/// config type reads, in the core config and every registered section at every depth and inside lists and maps, is
/// a field of the matching `config.proto` message. The keys come from the types themselves — serde's
/// `deny_unknown_fields` refusal of [`PROBE_KEY`] inside a doctored `full.star`, through `load_config_document`, and
/// for a block in [`RAW_BLOCKS`] the keys its loaded type serializes —
/// so a new field or section needs no edit of this test.
#[test]
fn every_key_a_rust_config_type_reads_is_a_field_of_the_proto_message() {
  let registry = registry();
  let home = tempfile::tempdir().unwrap();
  fs::write(home.path().join("config.star"), FULL_SAMPLE).unwrap();
  let document = read_config_document(&home.path().join("config.star")).unwrap();
  let schema = registry.config_schema();
  let root =
    charliebot_config_star::schema().message(charliebot_config_star::CONFIG_MESSAGE).unwrap();
  let mut check = Reverse {
    registry: &registry,
    schema: &schema,
    document: document.clone(),
    home: home.path(),
    missing: BTreeSet::new(),
    problems: Vec::new(),
    arbitrary: BTreeSet::new(),
  };
  check.visit(&root, &document, "", &[], Probe::Root);

  for &(listed, reason) in RAW_BLOCKS {
    assert!(
      check.arbitrary.contains(listed),
      "RAW_BLOCKS names {listed} ({reason}), which no probed block leaves open"
    );
  }
  for path in &check.arbitrary {
    assert!(
      RAW_BLOCKS.iter().any(|(listed, _)| *listed == path.as_str()),
      "{path} reads a mapping of no fixed keys and RAW_BLOCKS does not list it"
    );
  }
  assert!(check.problems.is_empty(), "config probes failed:\n{}", check.problems.join("\n"));
  assert!(
    check.missing.is_empty(),
    "the Rust config types read keys config.proto lacks:\n{}",
    check.missing.iter().map(String::as_str).collect::<Vec<_>>().join("\n")
  );
}
