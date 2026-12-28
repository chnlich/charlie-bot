//! The `config` verb: `get` prints one top-level config value on stdout.
//!
//! `config.yaml` holds the whole sectioned mapping and the loader is its only reader, so `get`
//! resolves the key through the same load, validation and defaults the server uses rather than
//! opening the file itself:
//!
//! ```text
//! charliebot config get <key>
//! ```
//!
//! Stdout carries exactly the value — a scalar as its plain text, `remote_run.hosts` one entry per line, other lists,
//! mappings and models as compact JSON — so a caller can substitute `$(charliebot config get <key>)` into a command.
//! Diagnostics go to stderr: an unknown key exits 2, an unset (null) value exits 1. The nested keys the command
//! reads are `server.public_url`, the local work guard's `server.enable_local_work_guard`, the runner's
//! `remote_run.hosts`, `remote_run.min_free_gib` and `remote_run.remote_base`, and the delegate preflight's
//! `delegate.origin_reading_entries`.

use std::ffi::OsString;

use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_cli_common::json_out;
use charliebot_core::accounts::{self, ACCOUNTS_SECTION_KEY};
use charliebot_core::config::{self, BackendOption, CharlieBotConfig, OptionFieldKind};
use charliebot_core::home;
use charliebot_core::linear_config::LINEAR_KEY;
use charliebot_core::paths;
use charliebot_services::RuntimeHooks;
use charliebot_tasks::delegate_origin::{
  CONFIG_SECTION as DELEGATE_CONFIG_SECTION, DelegateConfig, ORIGIN_READING_ENTRIES_KEY,
};
use clap::{Parser, Subcommand};
use serde::Serialize;
use serde_json::{Map, Number, Value, json};

#[derive(Parser)]
#[command(name = "config", about = "Read CharlieBot config values through the loader")]
struct ConfigCli {
  #[command(subcommand)]
  verb: ConfigVerb,
}

#[derive(Subcommand)]
enum ConfigVerb {
  /// Print a config key's value to stdout (nothing else)
  Get {
    /// Top-level CharlieBotConfig field or registered section name
    key: String,
  },
}

/// A `config get` failure: the stderr line and the exit code. These diagnostics are plain text, not the CLI's
/// shared JSON failure object.
#[derive(Debug)]
struct Failure {
  message: String,
  code: i32,
}

impl Failure {
  fn unknown_key(key: &str) -> Failure {
    Failure {
      message: format!(
        "error: unknown config key: {key} (not a CharlieBotConfig field or registered section)"
      ),
      code: 2,
    }
  }

  fn unset(key: &str) -> Failure {
    Failure { message: format!("error: config key {key} is unset"), code: 1 }
  }

  fn value(message: String) -> Failure {
    Failure { message: format!("error: {message}"), code: 1 }
  }
}

/// One resolved value: plain text, a list printed one entry per line, or a JSON value.
enum Rendered {
  Scalar(String),
  Lines(Vec<String>),
  Json(Value),
}

/// Parse the arguments and run one verb. Parser errors print and exit on their own
/// (help exits 0, a usage error exits 2).
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let cli: ConfigCli = cli_args::parse("charliebot config", args);
  let ConfigVerb::Get { key } = cli.verb;

  let registry = charliebot_wiring::hooks().map_err(|error| CliExit::error(error.to_string()))?;
  // The key check takes the schema only: an unknown key is a usage error even when `config.yaml`
  // itself would fail to load.
  if !known_key(&key, &registry) {
    let failure = Failure::unknown_key(&key);
    eprintln!("{}", failure.message);
    std::process::exit(failure.code);
  }
  let home = charliebot_home_or_exit()?;
  let cfg = registry.load_config(&home).map_err(|error| CliExit::error(error.to_string()))?;
  match get(&key, &cfg, &registry) {
    Ok(text) => {
      print!("{text}");
      Ok(())
    }
    Err(failure) => {
      eprintln!("{}", failure.message);
      std::process::exit(failure.code);
    }
  }
}

/// The home fact that is no config field: the state directory `CHARLIEBOT_HOME` selects when it is unset or
/// blank. [`charliebot_core::home`] owns the value; the launcher scripts read it the same way they read
/// `charliebot_home`.
const DEFAULT_HOME_KEY: &str = "default_charliebot_home";

/// The nested keys the command reads: the address a person reaches the server at, the local work guard's switch,
/// the build-host keys the runner reads, and the delegate preflight's entry list. The unset optionals are null.
const PUBLIC_URL_KEY: &str = "server.public_url";
const GUARD_SWITCH_KEY: &str = "server.enable_local_work_guard";
const RUNNER_HOSTS_KEY: &str = "remote_run.hosts";
const RUNNER_MIN_FREE_KEY: &str = "remote_run.min_free_gib";
const RUNNER_BASE_KEY: &str = "remote_run.remote_base";

/// True for a top-level field, a registered section, the default-home fact, or one of the nested keys.
fn known_key(key: &str, registry: &RuntimeHooks) -> bool {
  key == DEFAULT_HOME_KEY
    || key == PUBLIC_URL_KEY
    || key == GUARD_SWITCH_KEY
    || key == RUNNER_HOSTS_KEY
    || key == RUNNER_MIN_FREE_KEY
    || key == RUNNER_BASE_KEY
    || key == ORIGIN_READING_ENTRIES_KEY
    || config::TOP_LEVEL_CONFIG_FIELD_NAMES.contains(&key)
    || registry.config_sections().any(|section| section.key == key)
}

/// One key's stdout text, or the failure that exits.
fn get(key: &str, cfg: &CharlieBotConfig, registry: &RuntimeHooks) -> Result<String, Failure> {
  render(key, value(key, cfg, registry)?)
}

/// The stdout text for one resolved value, or the failure that exits. `None` is a null value:
/// no top-level field or registered section of `CharlieBotConfig` at `f2b57d3f8` can be null (every field is
/// non-optional and every section defaults to a model), so the command's unset branch is the loader's safety net
/// for a future nullable key; the test calls this function directly because no `config.yaml` reaches it.
fn render(key: &str, value: Option<Rendered>) -> Result<String, Failure> {
  match value {
    None => Err(Failure::unset(key)),
    Some(Rendered::Scalar(text)) => Ok(format!("{text}\n")),
    Some(Rendered::Lines(lines)) => Ok(lines.iter().map(|line| format!("{line}\n")).collect()),
    Some(Rendered::Json(value)) => Ok(json_out::render(&value, None)),
  }
}

/// Resolve one key to its value. An unknown key is a usage error; a null value is unset.
fn value(
  key: &str,
  cfg: &CharlieBotConfig,
  registry: &RuntimeHooks,
) -> Result<Option<Rendered>, Failure> {
  let rendered = match key {
    config::CHARLIEBOT_HOME_KEY => Rendered::Scalar(paths::display(&cfg.charliebot_home)),
    DEFAULT_HOME_KEY => Rendered::Scalar(paths::display(&home::default_charliebot_home())),
    config::HEADLESS_CHROME_BIN_KEY => Rendered::Scalar(cfg.headless_chrome_bin.clone()),
    config::SERVER_KEY => Rendered::Json(cfg.server.dump_json()),
    PUBLIC_URL_KEY => match &cfg.server.public_url {
      Some(url) => Rendered::Scalar(url.clone()),
      None => Rendered::Json(Value::Null),
    },
    GUARD_SWITCH_KEY => Rendered::Scalar(cfg.server.enable_local_work_guard.to_string()),
    config::REMOTE_RUN_KEY => Rendered::Json(serialize_section(&cfg.remote_run)?),
    RUNNER_HOSTS_KEY => host_lines_or_null(&cfg.remote_run.hosts),
    RUNNER_MIN_FREE_KEY => Rendered::Scalar(cfg.remote_run.min_free_gib.to_string()),
    RUNNER_BASE_KEY => Rendered::Scalar(cfg.remote_run.remote_base.clone()),
    ORIGIN_READING_ENTRIES_KEY => Rendered::Json(json!(
      cfg.section::<DelegateConfig>(DELEGATE_CONFIG_SECTION).origin_reading_entries
    )),
    config::PATHS_KEY => Rendered::Json(serialize_section(&cfg.paths)?),
    config::BACKENDS_KEY => Rendered::Json(backends_json(cfg, registry).map_err(Failure::value)?),
    config::UI_KEY => Rendered::Json(serialize_section(&cfg.ui)?),
    config::TELEGRAM_KEY => Rendered::Json(serialize_section(&cfg.telegram)?),
    config::GITHUB_KEY => Rendered::Json(serialize_section(&cfg.github)?),
    LINEAR_KEY => Rendered::Json(serialize_section(&cfg.linear)?),
    ACCOUNTS_SECTION_KEY => {
      Rendered::Json(accounts::dump_accounts(&cfg.accounts).map_err(Failure::value)?)
    }
    _ => {
      let Some(section) = registry.config_sections().find(|section| section.key == key) else {
        return Err(Failure::unknown_key(key));
      };
      let raw = cfg
        .section_value(key)
        .ok_or_else(|| Failure::value(format!("config section {key:?} was not parsed")))?;
      Rendered::Json((section.dump)(raw).map_err(Failure::value)?)
    }
  };
  // `None` (unset) is what the command refuses to print, so a null section dump takes the same exit.
  Ok(match rendered {
    Rendered::Json(value) if value.is_null() => None,
    other => Some(other),
  })
}

fn serialize_section<T: Serialize>(section: &T) -> Result<Value, Failure> {
  serde_json::to_value(section).map_err(|error| Failure::value(error.to_string()))
}

/// The build hosts in their order, one per line; an empty list is unset (null), which the caller reads as "unset".
fn host_lines_or_null(hosts: &[String]) -> Rendered {
  if hosts.is_empty() {
    return Rendered::Json(Value::Null);
  }
  Rendered::Lines(hosts.to_vec())
}

/// `backends`, with each option rendered from its registered schema: the shared fields, then the type's own
/// fields in declaration order, each present whether the entry set it or takes the field's default.
fn backends_json(cfg: &CharlieBotConfig, registry: &RuntimeHooks) -> Result<Value, String> {
  let options = cfg
    .backends
    .options
    .iter()
    .map(|option| option_json(option, registry))
    .collect::<Result<Vec<_>, _>>()?;
  cfg.backends.dump_json(options).map_err(|error| error.to_string())
}

fn option_json(option: &BackendOption, registry: &RuntimeHooks) -> Result<Value, String> {
  let schema = registry
    .registered_option_schema(&option.backend_type)
    .ok_or_else(|| format!("backend type {:?} registers no option schema", option.backend_type))?;
  let mut object = Map::new();
  object.insert(config::OPTION_ID_KEY.to_string(), Value::String(option.id.clone()));
  object.insert(config::OPTION_LABEL_KEY.to_string(), Value::String(option.label.clone()));
  object.insert(config::OPTION_MODEL_KEY.to_string(), Value::String(option.model.clone()));
  object.insert(
    config::OPTION_PROMPT_OVERLAY_KEY.to_string(),
    option.prompt_overlay.clone().map_or(Value::Null, Value::String),
  );
  object.insert(
    config::OPTION_BILLING_KEY.to_string(),
    option.billing.map_or(Value::Null, |billing| json!(billing.key())),
  );
  object.insert(config::OPTION_TYPE_KEY.to_string(), Value::String(option.backend_type.clone()));
  for field in schema {
    let value = match option.type_fields.get(field.name) {
      Some(raw) => option_field_json(raw, field.kind)?,
      None => field.default.json().ok_or_else(|| {
        format!(
          "backend {:?} omits the required {:?} option field {:?}",
          option.id, option.backend_type, field.name
        )
      })?,
    };
    object.insert(field.name.to_string(), value);
  }
  Ok(Value::Object(object))
}

fn option_field_json(raw: &serde_yaml::Value, kind: OptionFieldKind) -> Result<Value, String> {
  if raw.is_null() {
    return Ok(Value::Null);
  }
  match kind {
    OptionFieldKind::AsIs => config::yaml_to_json(raw),
    // A `float` field: an integer entry prints as a float (`1` prints `1.0`).
    OptionFieldKind::Float => {
      let number = raw
        .as_f64()
        .ok_or_else(|| format!("expected a number, got {}", config::yaml_value_kind(raw)))?;
      Number::from_f64(number)
        .map(Value::Number)
        .ok_or_else(|| "a non-finite number has no JSON form".to_string())
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use tempfile::TempDir;

  use super::*;

  /// A profile home holding the committed synthetic `config.yaml`.
  fn fixture_home() -> TempDir {
    let home = tempfile::tempdir().expect("a temp dir");
    std::fs::write(
      home.path().join(config::CONFIG_FILENAME),
      include_str!("../../tests/fixtures/config_get/config.yaml"),
    )
    .expect("write the fixture config");
    home
  }

  /// The recorded stdout, with the provenance header lines dropped.
  fn recorded(text: &str) -> String {
    let body: Vec<&str> = text.lines().filter(|line| !line.starts_with('#')).collect();
    format!("{}\n", body.join("\n"))
  }

  fn run(key: &str) -> Result<String, Failure> {
    let home = fixture_home();
    let registry = charliebot_wiring::hooks().expect("the packages register");
    let cfg = registry.load_config(home.path()).expect("the synthetic config loads");
    get(key, &cfg, &registry)
  }

  #[test]
  fn backends_prints_the_recorded_value() {
    let stdout = run("backends").expect("backends prints");
    let printed: Value = serde_json::from_str(stdout.trim_end()).expect("one JSON value");
    let expected_text =
      recorded(include_str!("../../tests/fixtures/config_get/backends_golden.txt"));
    let expected: Value =
      serde_json::from_str(expected_text.trim_end()).expect("the recorded Python line is JSON");
    assert_eq!(printed, expected);
    for key in ["pools", "calls", "routing", "options"] {
      assert!(printed.get(key).is_some(), "backends output lacks {key}");
    }
  }

  #[test]
  fn backends_prints_the_options_and_pool_of_an_entry_without_an_account() {
    let yaml = "backends:\n  options:\n    - {id: claude-opus, label: Opus, type: cc-claude, model: m, billing: payg}\n\
                accounts:\n  claude:\n    - {label: a, config_dir: /synthetic/a}\n    - {label: b, config_dir: /synthetic/b}\n";
    let (_home, registry, cfg) = load_yaml(yaml);
    let stdout = get("backends", &cfg, &registry).expect("backends prints");
    let printed: Value = serde_json::from_str(stdout.trim_end()).expect("one JSON value");
    let ids = |key: &str| -> Vec<Value> {
      printed[key].as_array().expect("a list").iter().map(|item| item["id"].clone()).collect()
    };
    assert_eq!(ids("options"), ["claude-opus-a", "claude-opus-b"]);
    assert_eq!(ids("pools"), ["claude-opus"]);
    assert_eq!(printed["pools"][0]["members"], json!(["claude-opus-a", "claude-opus-b"]));
  }

  #[test]
  fn a_scalar_prints_as_str_prints_it() {
    let stdout = run("headless_chrome_bin").expect("the scalar prints");
    assert_eq!(
      stdout,
      recorded(include_str!("../../tests/fixtures/config_get/headless_chrome_bin_golden.txt"))
    );
  }

  #[test]
  fn a_model_keeps_its_null_optional_fields() {
    let stdout = run("telegram").expect("telegram prints");
    let expected_text =
      recorded(include_str!("../../tests/fixtures/config_get/telegram_golden.txt"));
    assert_eq!(stdout, expected_text);
    assert_eq!(
      serde_json::from_str::<Value>(stdout.trim_end()).unwrap(),
      json!({ "chat_id": null })
    );
  }

  #[test]
  fn github_prints_its_token_commands() {
    let yaml = "github:\n  user_token_command: /synthetic/user-token\n  app_token_command: /synthetic/app-token\n  app_login: synthetic-app\n";
    let (_home, registry, cfg) = load_yaml(yaml);
    assert!(known_key("github", &registry));
    let stdout = get("github", &cfg, &registry).expect("github prints");
    assert_eq!(
      serde_json::from_str::<Value>(stdout.trim_end()).unwrap(),
      json!({
        "user_token_command": "/synthetic/user-token",
        "app_token_command": "/synthetic/app-token",
        "app_login": "synthetic-app"
      })
    );
  }

  #[test]
  fn an_unknown_key_exits_2_naming_the_rule() {
    let failure = run("server.port").expect_err("a nested key is not a top-level key");
    assert_eq!(failure.code, 2);
    assert_eq!(
      failure.message,
      "error: unknown config key: server.port (not a CharlieBotConfig field or registered section)"
    );
  }

  /// The stdout of `key` against a profile home whose `config.yaml` is `yaml`.
  fn run_yaml(yaml: &str, key: &str) -> Result<String, Failure> {
    let (_home, registry, cfg) = load_yaml(yaml);
    get(key, &cfg, &registry)
  }

  fn load_yaml(yaml: &str) -> (TempDir, Arc<RuntimeHooks>, CharlieBotConfig) {
    let home = tempfile::tempdir().expect("a temp dir");
    std::fs::write(home.path().join(config::CONFIG_FILENAME), yaml).expect("write the config");
    let registry = charliebot_wiring::hooks().expect("the packages register");
    let cfg = registry.load_config(home.path()).expect("the synthetic config loads");
    (home, registry, cfg)
  }

  #[test]
  fn a_public_url_prints_the_configured_address() {
    let yaml = "server:\n  public_url: https://synthetic.example.test:18498\n";
    let stdout = run_yaml(yaml, "server.public_url").expect("the address prints");
    assert_eq!(stdout, "https://synthetic.example.test:18498\n");
  }

  #[test]
  fn an_unset_public_url_exits_1_naming_the_key() {
    // The fixture sets no address, so the key is null and the command refuses to print it.
    let failure = run("server.public_url").expect_err("an unset address is refused");
    assert_eq!(failure.code, 1);
    assert_eq!(failure.message, "error: config key server.public_url is unset");
  }

  #[test]
  fn the_guard_switch_prints_its_boolean_and_the_runner_keys_print_their_values() {
    let yaml =
      "server:\n  enable_local_work_guard: false\nremote_run:\n  hosts: [build-a, build-b]\n";
    let (_home, registry, cfg) = load_yaml(yaml);
    assert_eq!(
      get("server.enable_local_work_guard", &cfg, &registry).expect("the switch prints"),
      "false\n"
    );
    assert_eq!(
      get("remote_run.hosts", &cfg, &registry).expect("the hosts print"),
      "build-a\nbuild-b\n",
    );
    assert_eq!(
      get("remote_run.remote_base", &cfg, &registry).expect("the default base prints"),
      "scripts/remote-run\n",
    );
    assert_eq!(
      get("remote_run.min_free_gib", &cfg, &registry).expect("the default floor prints"),
      "100\n"
    );
    let set = "remote_run:\n  hosts: [build-a]\n  min_free_gib: 250\n";
    let (_set_home, set_registry, set_cfg) = load_yaml(set);
    assert_eq!(
      get("remote_run.min_free_gib", &set_cfg, &set_registry).expect("the set floor prints"),
      "250\n"
    );
    let printed: Value = serde_json::from_str(
      get("remote_run", &cfg, &registry).expect("the section prints").trim_end(),
    )
    .unwrap();
    assert_eq!(
      printed,
      json!({ "hosts": ["build-a", "build-b"], "min_free_gib": 100, "remote_base": "scripts/remote-run" })
    );
    let unset = "server:\n  enable_local_work_guard: false\n";
    let (_unset_home, unset_registry, unset_cfg) = load_yaml(unset);
    let failure =
      get("remote_run.hosts", &unset_cfg, &unset_registry).expect_err("an empty host list is null");
    assert_eq!(failure.code, 1);
    assert_eq!(failure.message, "error: config key remote_run.hosts is unset");
  }

  #[test]
  fn delegate_origin_reading_entries_print_their_list() {
    let yaml = "delegate:\n  origin_reading_entries: [queue submit, record review]\n";
    let stdout = run_yaml(yaml, ORIGIN_READING_ENTRIES_KEY).expect("the entry list prints");
    assert_eq!(
      serde_json::from_str::<Value>(stdout.trim_end()).unwrap(),
      json!(["queue submit", "record review"])
    );
    let section = run_yaml(yaml, "delegate").expect("the section prints");
    assert_eq!(
      serde_json::from_str::<Value>(section.trim_end()).unwrap(),
      json!({"origin_reading_entries": ["queue submit", "record review"]})
    );
    let empty = run_yaml("", ORIGIN_READING_ENTRIES_KEY).expect("the default entry list prints");
    assert_eq!(serde_json::from_str::<Value>(empty.trim_end()).unwrap(), json!([]));
  }

  #[test]
  fn an_unset_value_exits_1() {
    // No top-level field or registered section can hold null at f2b57d3f8 (the fields are non-optional and a
    // section defaults to a model), so the unset branch is exercised where the resolved value arrives.
    let failure = render("telegram", None).expect_err("an unset value is refused");
    assert_eq!(failure.code, 1);
    assert_eq!(failure.message, "error: config key telegram is unset");
  }

  #[test]
  fn server_paths_and_ui_print_their_core_fields() {
    let yaml = concat!(
      "server:\n  port: 18499\n",
      "paths:\n  workspace_dirs: [/synthetic/repo]\n  worktree_dir: /synthetic/worktrees\n  scratch_dir: /synthetic/scripts\n",
      "ui:\n  home_services:\n    - name: Svc\n      description: Desc\n      url: https://synthetic.example\n",
    );
    let (_home, registry, cfg) = load_yaml(yaml);
    let server: Value =
      serde_json::from_str(get("server", &cfg, &registry).unwrap().trim_end()).unwrap();
    assert_eq!(
      server,
      json!({
        "host": "127.0.0.1",
        "port": 18499,
        "subprocess_buffer_limit_mb": 1024,
        "session_memory_max_mb": 12288,
        "session_swap_max_mb": 0,
        "session_tasks_max": 4096,
        "min_free_disk_gib": 10,
        "public_url": null,
      })
    );
    let paths_val: Value =
      serde_json::from_str(get("paths", &cfg, &registry).unwrap().trim_end()).unwrap();
    assert_eq!(
      paths_val,
      json!({
        "workspace_dirs": ["/synthetic/repo"],
        "worktree_dir": "/synthetic/worktrees",
        "scratch_dir": "/synthetic/scripts",
      })
    );
    let ui: Value = serde_json::from_str(get("ui", &cfg, &registry).unwrap().trim_end()).unwrap();
    assert_eq!(
      ui,
      json!({
        "home_services": [{ "name": "Svc", "description": "Desc", "url": "https://synthetic.example" }],
        "user_name": null,
        "known_terms": [],
      })
    );
  }
}
