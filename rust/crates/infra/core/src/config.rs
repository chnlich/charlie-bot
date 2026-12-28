//! `config.yaml` loading: the typed configuration model.
//!
//! The file is a mapping of sections. The core sections (`server`, `paths`, `backends`, `ui`,
//! `telegram`) and `headless_chrome_bin` parse into the structs below, each refusing unknown keys.
//! A section a package registered ([`ConfigSchema::sections`]) parses with the package's own parser, and
//! the type-specific fields of a backend option stay raw until their backend type's package parses
//! them. The schema comes from the registered packages (`charliebot-services` builds it). The checks
//! that run before validation (stray `config.d/*.yaml` files, retired keys, a `charliebot_home` key)
//! and their messages follow `load_config`.

use std::any::Any;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::{self, Debug, Formatter};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Map;
use serde_yaml::{Mapping, Value};

mod direct_land_repos;
mod error;
pub mod gate;
mod retired_branches;
mod section_error;
mod server_port;
pub use error::ConfigError;
pub use retired_branches::RetiredBranches;
pub use section_error::{SectionError, parse_section_value};
use server_port::SERVER_PORT_KEY;
pub use server_port::update_server_port;
pub mod source;
pub use source::{CONFIG_FILENAME, read_yaml_document};

use self::source::{
  config_file_name, config_path, is_star, name_config_file, read_config_document,
};
use crate::accounts::{
  ACCOUNT_KEY, ACCOUNTS_SECTION_KEY, AccountsConfig, CodexAccount, check_accounts, parse_accounts,
};
use crate::backend_types;
pub use crate::instance_zone::TIMEZONE_KEY;
use crate::instance_zone::{self, LOCAL_ZONE};
use crate::linear_config::{LINEAR_KEY, LinearConfig};
pub use crate::remote_run_config::{REMOTE_RUN_KEY, RemoteRunConfig};
use crate::repo_root::{CONFIG_EXAMPLE_FILE_NAME, CONFIGS_DIR_NAME};
use crate::ui_config::check_ui;
use crate::{paths, text_repr};

pub const CREDENTIALS_FILENAME: &str = "credentials.yaml";
/// The profile home's directory of per-service secret files.
pub const CREDENTIALS_DIR_NAME: &str = "credentials";
/// The profile home's directory of session directories, one per session.
pub const SESSIONS_DIR_NAME: &str = "sessions";
/// The profile home's directory of configuration fragments, one YAML file per job or section.
pub const CONFIG_D_DIR_NAME: &str = "config.d";
/// The `config.d` subdirectory that holds the scheduled job files, one YAML file per job.
pub const CRON_D_DIR_NAME: &str = "cron.d";

/// A legacy-key value under this prefix names a `credentials.yaml` key path (`CREDENTIALS_PREFIX`).
pub const CREDENTIALS_PREFIX: &str = "credentials: ";

/// The `api_base` key of a `backends.options[]` entry: the upstream endpoint several backend types read. They import
/// this name instead of each spelling it.
pub const API_BASE_KEY: &str = "api_base";

/// The `credential` key of a `backends.options[]` entry: the `credentials.yaml` section whose `api_key` authenticates
/// the entry. The option schemas and the CLI's readers import this name instead of each spelling it.
pub const CREDENTIAL_KEY: &str = "credential";

/// The `context_window` key of a `backends.options[]` entry: the declared window in tokens. The option schemas and
/// the CLI's reviewer import this name instead of each spelling it.
pub const CONTEXT_WINDOW_KEY: &str = "context_window";

/// The `proxy_url` key of a `backends.options[]` entry: the proxy the backend's child process routes its outbound
/// traffic through. The option schemas import this name instead of each spelling it.
pub const PROXY_URL_KEY: &str = "proxy_url";

/// The `extra_body` key of a `backends.options[]` entry: the request-body fields the backend adds to the top level of
/// every request it sends. The option schemas import this name instead of each spelling it.
pub const EXTRA_BODY_KEY: &str = "extra_body";

// The shared keys of a `backends.options[]` entry: every key each entry carries beside its backend type's own fields.
// The entry's writer and reader and the CLI's `config get backends` renderer import these names instead of each
// spelling them.

/// The `id` key of a `backends.options[]` entry: the name a `backends.calls` key and a pool member name the entry by.
pub const OPTION_ID_KEY: &str = "id";

/// The `label` key of a `backends.options[]` entry: the name a picker and a row show the entry under.
pub const OPTION_LABEL_KEY: &str = "label";

/// The `model` key of a `backends.options[]` entry: the model the entry runs.
pub const OPTION_MODEL_KEY: &str = "model";

/// The `type` key of a `backends.options[]` entry: the registered backend type that reads the entry's other keys.
pub const OPTION_TYPE_KEY: &str = "type";

/// The `prompt_overlay` key of a `backends.options[]` entry: the overlay text a run composes its prompt with.
pub const OPTION_PROMPT_OVERLAY_KEY: &str = "prompt_overlay";

/// Priority and ordered pools require `billing` on each member option.
pub const OPTION_BILLING_KEY: &str = "billing";

/// The `visible` key of a `backends.options[]` entry: whether the web pickers list the entry, true by default.
pub const OPTION_VISIBLE_KEY: &str = "visible";

/// The `rule` and `members` keys of a `backends.pools[]` entry.
pub const POOL_RULE_KEY: &str = "rule";
pub const POOL_MEMBERS_KEY: &str = "members";

/// The keys of the `backends:` mapping: `routing`, `options`, `pools`, `calls`.
pub const BACKENDS_ROUTING_KEY: &str = "routing";
pub const BACKENDS_OPTIONS_KEY: &str = "options";
pub const BACKENDS_POOLS_KEY: &str = "pools";
pub const BACKENDS_CALLS_KEY: &str = "calls";

/// Retired keys under `backends:`, replaced by `backends.pools` and `backends.calls`.
const RETIRED_BACKENDS_KEYS: &[&str] = &["preference", "worker_default", "auto", "pool"];

// The top-level field and section names `CharlieBotConfig` declares; `charliebot config get` matches on them too.
pub const CHARLIEBOT_HOME_KEY: &str = "charliebot_home";
pub const HEADLESS_CHROME_BIN_KEY: &str = "headless_chrome_bin";
pub const SERVER_KEY: &str = "server";
pub const PATHS_KEY: &str = "paths";
pub const BACKENDS_KEY: &str = "backends";
pub const UI_KEY: &str = "ui";
pub const TELEGRAM_KEY: &str = "telegram";
pub const GITHUB_KEY: &str = "github";

/// The top-level names `CharlieBotConfig` declares as fields.
pub const TOP_LEVEL_CONFIG_FIELD_NAMES: &[&str] = &[
  CHARLIEBOT_HOME_KEY,
  HEADLESS_CHROME_BIN_KEY,
  TIMEZONE_KEY,
  SERVER_KEY,
  PATHS_KEY,
  BACKENDS_KEY,
  UI_KEY,
  TELEGRAM_KEY,
  REMOTE_RUN_KEY,
  GITHUB_KEY,
  ACCOUNTS_SECTION_KEY,
  LINEAR_KEY,
];

/// `CORE_LEGACY_KEYS`: the retired top-level keys the core config names, each with its new location.
const CORE_LEGACY_KEYS: &[(&str, &str)] = &[
  ("server_host", "server.host"),
  ("server_port", SERVER_PORT_KEY),
  ("subprocess_buffer_limit_mb", "server.subprocess_buffer_limit_mb"),
  ("workspace_dirs", "paths.workspace_dirs"),
  ("project_dirs", "paths.workspace_dirs"),
  ("worktree_dir", "paths.worktree_dir"),
  ("backend_options", "backends.options"),
  ("model_preference", "backends.pools"),
  ("claude_accounts", "accounts.claude"),
  ("claude_compaction", "accounts.claude_compaction"),
  ("home_services", "ui.home_services"),
  ("telegram_chat_id", "telegram.chat_id"),
  ("credentials: telegram_bot_token", "telegram.bot_token"),
  ("credentials: charliebot_access_key", "charliebot.access_key"),
  ("credentials: moonshot_api_key", "moonshot.api_key"),
  ("credentials: aigw_api_key", "aigw.api_key"),
  ("credentials: linear_api_key", "linear.api_key"),
  ("credentials: feishu_app_id", "feishu.app_id"),
  ("credentials: feishu_app_secret", "feishu.app_secret"),
  ("credentials: feishu_refresh_token", "feishu.refresh_token"),
  ("credentials: feishu_user_access_token", "feishu.user_access_token"),
  ("credentials: google_client_id", "google.client_id"),
  ("credentials: google_client_secret", "google.client_secret"),
  ("credentials: google_refresh_token", "google.refresh_token"),
  ("credentials: google_docs_client_id", "google.client_id"),
  ("credentials: google_docs_client_secret", "google.client_secret"),
  ("credentials: google_docs_refresh_token", "google.refresh_token"),
  ("credentials: google_docs_default_folder_id", "google.docs_default_folder_id"),
  ("credentials: twitter_api_key", "twitter.api_key"),
  ("credentials: twitter_api_secret", "twitter.api_secret"),
  ("credentials: twitter_access_token", "twitter.access_token"),
  ("credentials: twitter_access_token_secret", "twitter.access_token_secret"),
];

/// A parsed package section: the value its parser returned. [`CharlieBotConfig::section`] downcasts it.
pub type SectionValue = Arc<dyn Any + Send + Sync>;

/// A top-level config key a package owns. The loader keeps the
/// key's raw YAML and calls `parse` on it; an omitted key arrives as an empty mapping, which yields the
/// model's defaults. A parse error fails the load.
#[derive(Clone, Copy)]
pub struct ConfigSection {
  pub key: &'static str,
  /// The retired top-level keys this section replaced, each with its new location.
  pub legacy_keys: &'static [(&'static str, &'static str)],
  pub parse: fn(&Value) -> Result<SectionValue, SectionError>,
  /// Renders the parsed section as the configuration model dumps it. `charliebot config get <key>`
  /// prints this, so a section's defaults appear the same as the server's own model holds them.
  pub dump: fn(&SectionValue) -> Result<serde_json::Value, String>,
}

/// A config model that owns its section: the key its YAML parses from, and the key every error about it names.
///
/// [`ConfigSection::of`] derives the section's parse and dump from this trait. A section that inspects its raw YAML
/// before the model sees it, or keeps the raw YAML as its value, declares its own `parse` and `dump` instead.
pub trait SectionModel: Serialize + DeserializeOwned + Send + Sync + 'static {
  const KEY: &'static str;
}

impl ConfigSection {
  /// The section that `T` models, replacing the retired top-level keys `legacy_keys` names.
  ///
  /// The parse error carries the path inside the section; the reader names [`SectionModel::KEY`] before it.
  pub fn of<T: SectionModel>(
    legacy_keys: &'static [(&'static str, &'static str)],
  ) -> ConfigSection {
    fn parse<T: SectionModel>(raw: &Value) -> Result<SectionValue, SectionError> {
      let model: T = parse_section_value(raw.clone())?;
      Ok(Arc::new(model))
    }
    fn dump<T: SectionModel>(value: &SectionValue) -> Result<serde_json::Value, String> {
      let model = value
        .downcast_ref::<T>()
        .ok_or_else(|| format!("the {} section holds an unexpected value", T::KEY))?;
      serde_json::to_value(model).map_err(|error| error.to_string())
    }
    ConfigSection { key: T::KEY, legacy_keys, parse: parse::<T>, dump: dump::<T> }
  }
}

/// The value a backend option's model holds for a type-specific field the entry omits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionFieldDefault {
  /// A required field: the loader has already refused an entry that omits it.
  Required,
  Null,
  Bool(bool),
  /// An empty mapping, the shape a default factory produces.
  EmptyMap,
}

impl OptionFieldDefault {
  /// The JSON value the model dumps for the absent field; `None` for a required field.
  pub fn json(self) -> Option<serde_json::Value> {
    match self {
      OptionFieldDefault::Required => None,
      OptionFieldDefault::Null => Some(serde_json::Value::Null),
      OptionFieldDefault::Bool(flag) => Some(serde_json::Value::Bool(flag)),
      OptionFieldDefault::EmptyMap => Some(serde_json::Value::Object(Map::new())),
    }
  }
}

/// How an option field's YAML value reaches JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionFieldKind {
  /// The value as YAML loads it.
  AsIs,
  /// A `float` field: an integer entry dumps as a float (`1` prints `1.0`).
  Float,
}

/// One type-specific field of a `backends.options[]` entry, in its model's declaration order. A
/// backend package owns its type's fields; `charliebot config get backends` reads them so an option's dump
/// carries the same fields and defaults as the type's model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OptionField {
  pub name: &'static str,
  pub default: OptionFieldDefault,
  pub kind: OptionFieldKind,
}

impl OptionField {
  /// A field whose YAML value is dumped as loaded.
  pub const fn field(name: &'static str, default: OptionFieldDefault) -> OptionField {
    OptionField { name, default, kind: OptionFieldKind::AsIs }
  }

  /// A `float` field; `default` is its default.
  pub const fn float_field(name: &'static str, default: OptionFieldDefault) -> OptionField {
    OptionField { name, default, kind: OptionFieldKind::Float }
  }
}

/// What the registered packages add to the config schema. `charliebot-services` builds it at startup.
#[derive(Clone, Default)]
pub struct ConfigSchema {
  pub sections: Vec<ConfigSection>,
  /// Retired top-level keys that no section owns.
  pub legacy_keys: Vec<(&'static str, &'static str)>,
  /// The registered backend type names.
  pub backend_types: Vec<&'static str>,
}

/// The parsed package sections of one loaded config, by key.
#[derive(Clone, Default)]
pub struct Sections(BTreeMap<&'static str, SectionValue>);

impl Debug for Sections {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    f.debug_list().entries(self.0.keys()).finish()
  }
}

/// `server:` section: the bind address and the per-session process limits.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
  /// The address the server listens on: an IPv4 address, an IPv6 address, or a host name that resolves to an IPv4
  /// address. The default `127.0.0.1` accepts connections from this host only. Another address accepts connections from
  /// the network that address belongs to. A value that cannot be bound stops the server at start with `bind_failed`.
  #[serde(default = "default_host")]
  pub host: String,
  /// The TCP port the server listens on. The chat page is at `http://<host>:<port>`, and the CLI calls the server on
  /// this port. A port that is already in use stops the server at start with `bind_failed`.
  #[serde(default = "default_port")]
  pub port: u16,
  /// The longest line, in MiB, that a raw streaming backend may write to its stdout. A longer line is skipped, so its
  /// event does not reach the chat page, and the debug log names it `backend_line_over_limit`. Captured final answers
  /// have no limit.
  #[serde(default = "default_subprocess_buffer_limit_mb")]
  pub subprocess_buffer_limit_mb: i64,
  /// The memory limit, in MiB, of each session's cgroup. At the limit, the kernel reclaims the session's memory, then
  /// kills its processes when reclaim fails. 0 turns session cgroups off, so no session limit or weight applies.
  #[serde(default = "default_session_memory_max_mb")]
  pub session_memory_max_mb: i64,
  /// The swap limit, in MiB, of each session's cgroup, written as `memory.swap.max`. 0 keeps a session's memory out of
  /// swap. Session cgroups exist only while `session_memory_max_mb` is above 0.
  #[serde(default)]
  pub session_swap_max_mb: i64,
  /// The most processes and threads that each session's cgroup may hold, written as `pids.max`. At the limit, a session
  /// cannot start another process or thread. 0 removes the limit.
  #[serde(default = "default_session_tasks_max")]
  pub session_tasks_max: i64,
  /// Session cgroups carry a cpu weight; false stops the cpu controller and weight writes.
  #[serde(default = "default_switch_on")]
  pub enable_session_cpu_weight: bool,
  /// Session cgroups carry an io weight once a host turns this on; the default false stops the io controller and
  /// weight writes. The io controller reaches the agents slice only after `scripts/systemd/setup-io-share.sh` has
  /// delegated io there: a host sets this true when io appears in the slice's `cgroup.controllers`.
  #[serde(default = "default_switch_off")]
  pub enable_session_io_weight: bool,
  /// Agent runs carry the local work guard when `remote_run.hosts` lists a build host: a compile or test run on this host
  /// is refused, and the refusal names those build hosts. With no build host listed, or false here, the guard sets none
  /// of its variables and agents compile and test locally.
  #[serde(default = "default_switch_on")]
  pub enable_local_work_guard: bool,
  /// Profile files, as paths under the profile home, that the backend check skips whole: the host's own scripts that
  /// carry a model or a command the check refuses. Empty, the check reads every profile file.
  #[serde(default)]
  pub backend_check_exempt_files: Vec<String>,
  /// A streak of foreground guard units that fail to start sends the host owner one Slack DM and writes one server log
  /// line. false keeps the refusals and drops the DM and the log line.
  #[serde(default = "default_switch_on")]
  pub enable_foreground_guard_alert: bool,
  /// The chat page's offline shell: a service worker stores the shell and the first screens of the sessions this
  /// browser opened, and answers them when the link is slow or gone. false serves the retired worker, which empties
  /// its stores and unregisters itself on the browser's next visit.
  #[serde(default = "default_switch_on")]
  pub enable_offline_shell: bool,
  /// The free space, in GiB, that the charliebot home and the worktree directory must keep before a worker run starts.
  /// A worker run that finds less stays queued and starts once the space is back: a Work, Review, improve iteration or
  /// cron step run alike. Its parent gets one wait report after 30 minutes, naming the free space, the limit and the
  /// path that is short. A loop or a cron round waits for its held run, and a stop still ends the run. Manager turns
  /// never check. A work run of a script-run task with no repository needs the smaller of
  /// `REPO_LESS_SCRIPT_RUN_MIN_FREE_GIB` and this floor instead. 0 turns the check off for every run.
  #[serde(default = "default_min_free_disk_gib")]
  pub min_free_disk_gib: i64,
  /// The address a person reaches this server at, e.g. `https://<host>.<tailnet>:18498`. It has no default: a guessed
  /// address would send links to the wrong place, so an unset value stays unset until the host sets it.
  #[serde(default)]
  pub public_url: Option<String>,
}

impl ServerConfig {
  /// Renders the server fields printed by `charliebot config get server`.
  pub fn dump_json(&self) -> serde_json::Value {
    serde_json::json!({
      "host": self.host,
      "port": self.port,
      "subprocess_buffer_limit_mb": self.subprocess_buffer_limit_mb,
      "session_memory_max_mb": self.session_memory_max_mb,
      "session_swap_max_mb": self.session_swap_max_mb,
      "session_tasks_max": self.session_tasks_max,
      "min_free_disk_gib": self.min_free_disk_gib,
      "public_url": self.public_url,
    })
  }
}

// The schema defaults of `ServerConfig`.
fn default_host() -> String {
  "127.0.0.1".to_string()
}
fn default_port() -> u16 {
  18498
}
fn default_subprocess_buffer_limit_mb() -> i64 {
  1024
}
fn default_session_memory_max_mb() -> i64 {
  12288
}
fn default_session_tasks_max() -> i64 {
  4096
}
fn default_switch_on() -> bool {
  true
}
fn default_switch_off() -> bool {
  false
}

/// The two session-weight switches of a parsed `config.yaml` as `(cpu, io)`. An absent switch reads as its
/// `ServerConfig` default, the value the server starts with, so every reader of a home's switches goes through here.
pub fn session_weight_switches(
  document: &serde_json::Value,
) -> Result<(bool, bool), serde_json::Error> {
  let server =
    document.get(SERVER_KEY).cloned().unwrap_or_else(|| serde_json::Value::Object(Map::new()));
  let server: ServerConfig = serde_json::from_value(server)?;
  Ok((server.enable_session_cpu_weight, server.enable_session_io_weight))
}

fn default_min_free_disk_gib() -> i64 {
  10
}

/// The free GiB below which a work run of a script-run task with no repository is held, when that is lower than
/// `min_free_disk_gib`. It is a constant, not a config key: every other worker run keeps `min_free_disk_gib`.
pub const REPO_LESS_SCRIPT_RUN_MIN_FREE_GIB: i64 = 2;

/// `paths:` section: the repos to scan and where worker worktrees live, `~` expanded.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PathsConfig {
  /// The directories that the diff page and the code page use. The diff page lists the git repositories one level below
  /// each directory, and it refuses a repository outside these directories and the registered package repositories.
  /// The code page opens folders under these directories and under the worktree directory.
  #[serde(default = "default_workspace_dirs")]
  pub workspace_dirs: Vec<String>,
  /// The directory where each task's git worktree is created. The code page opens folders under it, and worker runs
  /// check the free space of its filesystem against `min_free_disk_gib`.
  #[serde(default = "default_worktree_dir")]
  pub worktree_dir: String,
  /// The directory of scratch folders that the disk sweep reads. When a cron task runs the `disk_sweep` handler, it
  /// deletes each folder directly under this directory whose newest file is older than `SCRATCH_DAYS`, unless a keep
  /// rule holds that folder.
  #[serde(default = "default_scratch_dir")]
  pub scratch_dir: String,
}

impl SectionModel for PathsConfig {
  const KEY: &'static str = PATHS_KEY;
}

fn default_workspace_dirs() -> Vec<String> {
  vec!["~/workspace".to_string()]
}
fn default_worktree_dir() -> String {
  "~/worktrees".to_string()
}
fn default_scratch_dir() -> String {
  "~/scripts".to_string()
}

/// One `backends.options[]` entry: the fields every backend type shares, plus its type's own fields.
#[derive(Debug, Clone, PartialEq)]
pub struct BackendOption {
  /// The name that a `backends.calls` target, a pool member and a session's backend use for this entry. Options and
  /// pools share one id space, so a `backends.calls` target may name either.
  pub id: String,
  /// The name that the web pickers and the rows show for this entry. Changing it changes only that name. Calls and
  /// pools still name the entry by its id.
  pub label: String,
  /// The model that this entry's runs use. When it is empty, a run that needs a default model is refused with
  /// `<subject> '<id>' has no default model`.
  pub model: String,
  /// The name of the prompt overlay that this entry's runs compose their prompt with. `none` composes the prompt with
  /// no overlay.
  pub prompt_overlay: Option<String>,
  /// How this option is paid for, required in priority and ordered pools.
  pub billing: Option<PoolBilling>,
  /// The registered backend type, one of [`ConfigSchema::backend_types`].
  pub backend_type: String,
  /// The type-specific keys, raw until the backend package parses them.
  pub type_fields: Mapping,
  /// Whether the web pickers list the entry (`visible: true`, the default). A hidden entry keeps its
  /// label everywhere a label renders and still serves pool membership, `backends.calls` targets and
  /// the switch route; only what a picker offers changes.
  pub visible: bool,
}

impl BackendOption {
  /// The option's configured model, or the refusal for an option that leaves it empty.
  ///
  /// `subject` names what needs the model, and the refusal reads `<subject> '<id>' has no default model`.
  pub fn required_model(&self, subject: &str) -> Result<String, String> {
    if self.model.is_empty() {
      return Err(format!("{subject} '{}' has no default model", self.id));
    }
    Ok(self.model.clone())
  }

  /// The entry as `backends.options` writes it: the shared keys, then the type's own keys. The type's keys hold a
  /// credential's name, never its key, so the record can be printed. [`parse_backend_record`] reads it back.
  pub fn record(&self) -> Mapping {
    let mut record = Mapping::new();
    record.insert(OPTION_ID_KEY.into(), self.id.clone().into());
    record.insert(OPTION_LABEL_KEY.into(), self.label.clone().into());
    record.insert(OPTION_TYPE_KEY.into(), self.backend_type.clone().into());
    record.insert(OPTION_MODEL_KEY.into(), self.model.clone().into());
    if let Some(overlay) = &self.prompt_overlay {
      record.insert(OPTION_PROMPT_OVERLAY_KEY.into(), overlay.clone().into());
    }
    if let Some(billing) = self.billing {
      record.insert(OPTION_BILLING_KEY.into(), billing.key().into());
    }
    record.insert(OPTION_VISIBLE_KEY.into(), self.visible.into());
    for (key, value) in &self.type_fields {
      record.insert(key.clone(), value.clone());
    }
    record
  }
}

/// One backend entry given as a record, such as `charliebot backend resolve` prints. It is the loader's own option
/// parse, so a record refuses for the reasons a `backends.options` entry does.
pub fn parse_backend_record(
  record: &Value,
  backend_types: &[&str],
) -> Result<BackendOption, ConfigError> {
  parse_option("backend record", 0, record, backend_types)
}

/// `backends.routing:` section: the host command that orders unpinned backend candidates.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingConfig {
  /// The argv of the command that chooses the backend for implement, quick-edit, script-run and verify tasks that name
  /// none, and for chat-thread sessions. It reads a JSON request on stdin and prints its JSON answer on stdout. Unset,
  /// no router runs: those tasks take the pool path, and a chat thread takes `thread`, else `new_session`.
  pub command: Vec<String>,
}

/// The word a `backends.calls` key takes to mean the session that starts the call. It shares the id namespace with
/// `backends.options` and `backends.pools`, so neither may use it as an id.
pub const SESSION_CALL_TARGET: &str = "session";

mod pool;
pub use pool::{PoolConfig, PoolMember, PoolRule};

/// How a `backends.options` entry is paid for: `billing: subscription | payg`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PoolBilling {
  /// A subscription seat with quota windows.
  Subscription,
  /// Pay-as-you-go credit.
  Payg,
}

impl PoolBilling {
  /// The value the config writes for this billing.
  pub const fn key(self) -> &'static str {
    match self {
      PoolBilling::Subscription => "subscription",
      PoolBilling::Payg => "payg",
    }
  }
}

/// The form a session model label takes: see [`BackendsConfig::session_model_label`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelStyle {
  /// The whole label: `Pool → CC · Opus`, or `CC · Opus` for one option.
  Full,
  /// The label beside a timestamp or a status verdict: `Pool → Opus`, or `Opus` for one option.
  Compact,
}

/// One label as `style` writes it: the full form, or the compact one with the backend-family prefix dropped.
fn short_label(label: &str, compact: bool) -> String {
  if !compact {
    return label.to_string();
  }
  match label.split_once(" · ") {
    Some((_, rest)) => rest.to_string(),
    None => label.to_string(),
  }
}

impl PoolConfig {
  /// Renders the pool summary printed by `charliebot config get backends`.
  pub fn dump_json(&self) -> serde_json::Value {
    let members: Vec<serde_json::Value> =
      self.members.iter().map(|member| serde_json::Value::String(member.backend.clone())).collect();
    let mut object = Map::new();
    object.insert(OPTION_ID_KEY.to_string(), serde_json::Value::String(self.id.clone()));
    object.insert(OPTION_LABEL_KEY.to_string(), serde_json::Value::String(self.label.clone()));
    object
      .insert(POOL_RULE_KEY.to_string(), serde_json::Value::String(self.rule.key().to_string()));
    object.insert(POOL_MEMBERS_KEY.to_string(), serde_json::Value::Array(members));
    if !self.fallback.is_empty() {
      object.insert(
        "fallback".into(),
        serde_json::json!(self.fallback.iter().map(|m| &m.backend).collect::<Vec<_>>()),
      );
    }
    serde_json::Value::Object(object)
  }
}

/// One internal call class that `backends.calls` configures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CallClass {
  /// The model or pool that runs implement, quick-edit and script-run tasks. `session` runs each one on the backend of
  /// the session that starts it.
  Worker,
  /// The model or pool that runs an improve round when the round names no backend. Unset, or `session`, the round runs
  /// on its session's backend.
  Improve,
  /// The model or pool that runs verify tasks. `session` runs each one on the backend of the session that starts it.
  Verify,
  /// The model or pool that runs the reviewer of a worker's output.
  Review,
  /// The model or pool that runs cold-read tasks and every one-shot text check outside `Probe`'s. `session` runs each
  /// task on the backend of the session that starts it; a one-shot check names no `session`. Unset, a check fails with
  /// `no cold_read backend resolvable: backends.calls.cold_read is unset`.
  ColdRead,
  /// The model or pool that runs the checks of the Now line and the Remaining list, the server switch's check sessions
  /// and the improve launcher's serve trial. Unset, a check fails with
  /// `no probe backend resolvable: backends.calls.probe is unset`.
  Probe,
  /// The model or pool that names a manager session after its round finishes. Unset, the session keeps the name it was
  /// created with, and the log records `autonamer_skipped`.
  Autoname,
  /// The model or pool that the failure-triage judge runs on. Unset, failure triage refuses to run and names
  /// `backends.calls.triage`.
  Triage,
  /// The backend that a chat-thread session takes when the router does not route it. Unset, `new_session` applies.
  Thread,
  /// The backend that a new session takes when it names none. The server refuses to start without this key.
  NewSession,
  /// The improve round's review of its pull request.
  ImproveReview,
  /// Session compaction; one Claude Code option.
  Compaction,
  /// The web search tool; one option with an endpoint and a credential.
  WebSearch,
  /// The model or pool that week labelling and week review run on. A caller
  /// that reads a gateway call, such as `dev/week-review`, needs the resolved option's endpoint and credential.
  Judge,
}

impl CallClass {
  /// Every call class, in the order the `backends.calls` table lists them.
  pub const ALL: [CallClass; 14] = [
    CallClass::Worker,
    CallClass::Improve,
    CallClass::Verify,
    CallClass::Review,
    CallClass::ColdRead,
    CallClass::Probe,
    CallClass::Autoname,
    CallClass::Triage,
    CallClass::Thread,
    CallClass::NewSession,
    CallClass::ImproveReview,
    CallClass::Compaction,
    CallClass::WebSearch,
    CallClass::Judge,
  ];

  /// The `backends.calls` key that configures this class.
  pub const fn key(self) -> &'static str {
    match self {
      CallClass::Worker => "worker",
      CallClass::Improve => "improve",
      CallClass::Verify => "verify",
      CallClass::Review => "review",
      CallClass::ColdRead => "cold_read",
      CallClass::Probe => "probe",
      CallClass::Autoname => "autoname",
      CallClass::Triage => "triage",
      CallClass::Thread => "thread",
      CallClass::NewSession => "new_session",
      CallClass::ImproveReview => "improve_review",
      CallClass::Compaction => "compaction",
      CallClass::WebSearch => "web_search",
      CallClass::Judge => "judge",
    }
  }

  /// The class a `backends.calls` key names, or `None` when no class has that key.
  pub fn from_key(name: &str) -> Option<CallClass> {
    CallClass::ALL.into_iter().find(|class| class.key() == name)
  }

  /// Whether the key accepts `session`: the five classes a session starts and that therefore have one to name.
  pub const fn allows_session(self) -> bool {
    matches!(
      self,
      CallClass::Worker
        | CallClass::Improve
        | CallClass::Verify
        | CallClass::Review
        | CallClass::ColdRead
    )
  }
}

/// What one `backends.calls` key names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallTarget {
  /// `session`: the session that starts the call runs it on that session's own backend.
  Session,
  /// A `backends.options` id or a `backends.pools` id.
  Backend(String),
}

/// `backends.calls:` table: the model or pool each internal call class runs on. A class without a key keeps the
/// behavior that config without a pool for that class gives.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallsConfig {
  targets: HashMap<CallClass, CallTarget>,
}

impl CallsConfig {
  /// The target the config names for `class`, or `None` when the key is unset.
  pub fn get(&self, class: CallClass) -> Option<&CallTarget> {
    self.targets.get(&class)
  }
}

impl FromIterator<(CallClass, CallTarget)> for CallsConfig {
  fn from_iter<I: IntoIterator<Item = (CallClass, CallTarget)>>(targets: I) -> Self {
    Self { targets: targets.into_iter().collect() }
  }
}

/// `backends:` section: the router command, the model options, the named pools, and the call targets.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BackendsConfig {
  pub routing: Option<RoutingConfig>,
  pub options: Vec<BackendOption>,
  pub pools: Vec<PoolConfig>,
  pub calls: CallsConfig,
}

impl BackendsConfig {
  /// The pool named `id`, or `None` when no `backends.pools` entry has that id.
  pub fn pool(&self, id: &str) -> Option<&PoolConfig> {
    self.pools.iter().find(|pool| pool.id == id)
  }

  /// The member a pooled session shows for its recorded `member`: `Some(member)` when pool `session_backend` lists
  /// it. A single option, a removed pool, or a member the pool no longer lists gives `None`, and the caller shows
  /// the pool name alone. No error.
  pub fn display_pool_member<'a>(&self, session_backend: &str, member: &'a str) -> Option<&'a str> {
    let pool = self.pool(session_backend)?;
    pool.all_members().any(|candidate| candidate.backend == member).then_some(member)
  }

  /// The label a session's model renders with, in the one form every surface writes. A session on pool
  /// `session_backend` with a member the pool lists reads `Pool → Member`; a pool without such a member reads its
  /// label alone; one option reads its label; an id no entry holds reads itself. `Compact` drops the member's or the
  /// option's backend-family prefix, for a row beside a timestamp or a status verdict.
  pub fn session_model_label(
    &self,
    session_backend: &str,
    member: &str,
    style: LabelStyle,
  ) -> String {
    let compact = style == LabelStyle::Compact;
    if let Some(pool) = self.pool(session_backend) {
      let Some(member) = self.display_pool_member(session_backend, member) else {
        return pool.label.clone();
      };
      let member_label = self
        .option_label(member)
        .map_or_else(|| member.to_string(), |label| short_label(label, compact));
      return format!("{} → {member_label}", pool.label);
    }
    self
      .option_label(session_backend)
      .map_or_else(|| session_backend.to_string(), |label| short_label(label, compact))
  }

  /// The label pairs the page's `BACKEND_LABELS` table carries: for every pool, its `""` key and each member, then
  /// each option's `""` key. Each pair is the [`Self::session_model_label`] full and compact form.
  pub fn session_labels(&self) -> BTreeMap<String, BTreeMap<String, [String; 2]>> {
    let pair = |session_backend: &str, member: &str| {
      [
        self.session_model_label(session_backend, member, LabelStyle::Full),
        self.session_model_label(session_backend, member, LabelStyle::Compact),
      ]
    };
    let mut labels = BTreeMap::new();
    for pool in &self.pools {
      let mut members = BTreeMap::from([(String::new(), pair(&pool.id, ""))]);
      for member in pool.all_members() {
        members.insert(member.backend.clone(), pair(&pool.id, &member.backend));
      }
      labels.insert(pool.id.clone(), members);
    }
    for option in &self.options {
      labels.insert(option.id.clone(), BTreeMap::from([(String::new(), pair(&option.id, ""))]));
    }
    labels
  }

  /// The configured label of the option named `id`, or `None` for an id no option holds.
  fn option_label(&self, id: &str) -> Option<&str> {
    self.options.iter().find(|option| option.id == id).map(|option| option.label.as_str())
  }

  /// Check whether `id` names a configured model or pool; return the canonical refusal for an unknown id.
  pub fn check_backend_id(&self, id: &str) -> Result<(), String> {
    if self.options.iter().any(|option| option.id == id)
      || self.pools.iter().any(|pool| pool.id == id)
    {
      return Ok(());
    }
    let mut ids = self
      .options
      .iter()
      .map(|option| option.id.as_str())
      .chain(self.pools.iter().map(|pool| pool.id.as_str()))
      .collect::<Vec<_>>();
    ids.sort_unstable();
    let valid_ids = ids.iter().map(|id| text_repr::str_repr(id)).collect::<Vec<_>>().join(", ");
    Err(format!(
      "backend '{id}' is not a backends.options or backends.pools id; valid ids: [{valid_ids}]"
    ))
  }

  /// The entries every web picker lists, as `(id, label)` pairs: the visible `backends.options` in config order,
  /// then the visible `backends.pools` in config order.
  pub fn picker_entries(&self) -> Vec<(String, String)> {
    self
      .options
      .iter()
      .filter(|option| option.visible)
      .map(|option| (option.id.clone(), option.label.clone()))
      .chain(
        self
          .pools
          .iter()
          .filter(|pool| pool.visible)
          .map(|pool| (pool.id.clone(), pool.label.clone())),
      )
      .collect()
  }

  /// Whether the id names a `backends.options` or `backends.pools` entry a picker lists. A hidden entry
  /// answers false; a session's own active entry stays exempt, so the header menu still shows it.
  pub fn picker_visible(&self, id: &str) -> bool {
    self.options.iter().any(|option| option.id == id && option.visible)
      || self.pools.iter().any(|pool| pool.id == id && pool.visible)
  }

  /// The backend a new session takes when its request names none, the session the scheduler creates for a task
  /// included: the `backends.calls.new_session` target, or `None` when that key is unset.
  pub fn new_session_backend(&self) -> Option<String> {
    self.calls.get(CallClass::NewSession).map(|target| match target {
      CallTarget::Backend(backend_id) => backend_id.clone(),
      CallTarget::Session => {
        unreachable!("the config loader refuses session on backends.calls.new_session")
      }
    })
  }

  /// The option a single-option call class names (`web_search`, `compaction`), or `None` when its key is unset. The
  /// loader has refused a pool for these classes, so the target is always a `backends.options` id.
  pub fn call_option(&self, class: CallClass) -> Option<&BackendOption> {
    self.calls.get(class).map(|target| match target {
      CallTarget::Backend(option_id) => {
        self.options.iter().find(|option| &option.id == option_id).unwrap_or_else(|| {
          unreachable!("the config loader names an option for backends.calls.{}", class.key())
        })
      }
      CallTarget::Session => {
        unreachable!("the config loader refuses session on backends.calls.{}", class.key())
      }
    })
  }

  /// Renders `backends:` as `charliebot config get backends` prints it, given the schema-rendered options list.
  pub fn dump_json(
    &self,
    options: Vec<serde_json::Value>,
  ) -> Result<serde_json::Value, serde_json::Error> {
    let routing = serde_json::to_value(&self.routing)?;
    let pools: Vec<serde_json::Value> = self.pools.iter().map(PoolConfig::dump_json).collect();
    let calls: Map<String, serde_json::Value> = CallClass::ALL
      .iter()
      .map(|class| {
        let target = match self.calls.get(*class) {
          None => serde_json::Value::Null,
          Some(CallTarget::Session) => serde_json::Value::String(SESSION_CALL_TARGET.to_string()),
          Some(CallTarget::Backend(id)) => serde_json::Value::String(id.clone()),
        };
        (class.key().to_string(), target)
      })
      .collect();
    let mut object = Map::new();
    object.insert(BACKENDS_ROUTING_KEY.to_string(), routing);
    object.insert(BACKENDS_OPTIONS_KEY.to_string(), serde_json::Value::Array(options));
    object.insert(BACKENDS_POOLS_KEY.to_string(), serde_json::Value::Array(pools));
    object.insert(BACKENDS_CALLS_KEY.to_string(), serde_json::Value::Object(calls));
    Ok(serde_json::Value::Object(object))
  }
}

/// One `/home` page service card.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HomeService {
  /// The title of this service's card on the `/home` page.
  pub name: String,
  /// The text under the title of this service's card on the `/home` page. An empty one shows no line.
  pub description: String,
  /// The address that the card links to. Each `/home` load checks that a TCP connection to its host and port succeeds
  /// within 300 milliseconds, and the card shows `down` when that check fails.
  pub url: String,
}

/// `ui:` section: the `/home` page service cards.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UiConfig {
  /// The service cards on the `/home` page, in config order. An empty list shows no service card.
  #[serde(default)]
  pub home_services: Vec<HomeService>,
  /// The name the pages use for the user. The opening and reply checks count it as a term the reader knows
  /// (`skills/writing-style/genres/explaining.md`, Vocabulary); unset, no name is exempt.
  #[serde(default)]
  pub user_name: Option<String>,
  /// Terms the reader of this host knows, beside the user's name: project names, colleague names and the usual
  /// expressions of the user. The opening, reply, status and page checks count each as a term the reader knows, next to
  /// the list in `skills/writing-style/genres/explaining.md`, Vocabulary. A term that names an agent-work rule term is
  /// still refused as that term.
  #[serde(default)]
  pub known_terms: Vec<String>,
}

/// `telegram:` section. No code reads it since the cron Telegram alert was removed; it still parses so existing configs
/// load.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramConfig {
  /// Unread since the cron Telegram alert was removed.
  #[serde(default)]
  pub chat_id: Option<String>,
}

/// The `config.yaml` path of [`GithubConfig::user_token_command`], as the config check and the errors name it.
pub const GITHUB_USER_TOKEN_COMMAND_PATH: &str = "github.user_token_command";

/// The `config.yaml` path of [`GithubConfig::app_token_command`], as the config check and the errors name it.
pub const GITHUB_APP_TOKEN_COMMAND_PATH: &str = "github.app_token_command";

/// `github:` section: the operator's own GitHub token command and the agent `gh` wrapper's App token command, `~`
/// expanded.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GithubConfig {
  /// The command line whose standard output is the operator's own GitHub token. The draft sender runs it without a
  /// shell. A landing's status write takes this token on the CharlieBot repository where the App is not
  /// installed; absent, a GitHub draft cannot be sent from the operator's account, and such a landing stops.
  #[serde(default)]
  pub user_token_command: Option<String>,
  /// The executable the wrapper calls with `--write <owner>/<repo>`. Absent, the wrapper refuses every
  /// text-carrying write. A landing's status write on the CharlieBot repository calls it the same way.
  #[serde(default)]
  pub app_token_command: Option<String>,
  /// The GitHub login that the App of `app_token_command` posts as. The pull-request listener reads it as its own, so
  /// those posts wake no session.
  #[serde(default)]
  pub app_login: Option<String>,
  /// The `<owner>/<repo>` GitHub repositories whose base branch a task may land on. Absent, every repository lands as
  /// its task spec says; present, even empty, only the listed ones do, and every other delivery publishes the reviewed
  /// task branch. A release that predates the field refuses it as an unknown key, so add it only after the server
  /// runs a release that reads it.
  #[serde(
    default,
    skip_serializing_if = "Option::is_none",
    deserialize_with = "direct_land_repos::deserialize"
  )]
  pub direct_land_repos: Option<Vec<String>>,
  /// Per `<owner>/<repo>` GitHub repository, each retired branch and the branch that replaces it. Dispatch refuses a
  /// retired base branch. A release that predates the field refuses it as an unknown key, so add it only after the
  /// server runs a release that reads it.
  #[serde(
    default,
    skip_serializing_if = "BTreeMap::is_empty",
    deserialize_with = "retired_branches::deserialize"
  )]
  pub retired_branches: RetiredBranches,
}

/// One `host_auth.browser_logins` entry: a login that the host-auth page starts with one click. The model lives in
/// core so that the cron loader can name the hosts the logins renew without depending on the host-auth feature.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserLoginConfig {
  /// The URL segment of the start route, `/api/host-auth/logins/<name>/start`.
  pub name: String,
  /// The text the page shows for this login.
  pub label: String,
  /// The `/host-auth` row this login renews, named by its ssh alias. At most one login renews one row.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub host: Option<String>,
  /// The login command as argv. It runs without a shell.
  pub login_command: Vec<String>,
  /// A regex. Its first match in the login output is the approval link, kept as matched and then given the user code.
  pub approval_url_pattern: String,
  /// The argv of a check that exits 0 while the login is valid. Its output shows on the page.
  pub readback_command: Vec<String>,
  /// Whether `login_command` runs under a pseudo-terminal in a new session. When it does, ssh reads
  /// keyboard-interactive answers from `/dev/tty` on that terminal rather than on the server's own terminal.
  #[serde(default)]
  pub use_pty: bool,
  /// A regex. Its first match in the login output writes one Enter (`\r`) to the terminal. Requires `use_pty`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub enter_after_pattern: Option<String>,
  /// A regex whose first capture group is the user code. The code is appended to the approval link as the
  /// `user_code` query parameter, which the login card shows.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub user_code_pattern: Option<String>,
  /// The label of the row's input box, shown while the login waits for approval. Setting it turns on in-row input:
  /// the value goes to the login's stdin, or to its terminal when `use_pty` is set.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub input_prompt: Option<String>,
  /// How long one approval lasts, in seconds. The row shows the expiry as the last approval plus this. Without it the
  /// row shows only the last approval time.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub lifetime_sec: Option<u64>,
  /// The Claude config directory whose `.credentials.json` the row reads for its credential state. Only the logins
  /// `browser_logins` generates from `accounts.claude` carry it; a config entry cannot set it.
  #[serde(skip)]
  pub claude_config_dir: Option<PathBuf>,
}

/// The `config.yaml` key of the `host_auth:` section, which the host-auth feature and the cron loader both read.
pub const HOST_AUTH_SECTION_KEY: &str = "host_auth";

/// The config field that lists the browser logins. The config checks, the cron loader and the host-auth feature name
/// it in what they report.
pub const HOST_AUTH_BROWSER_LOGINS_PATH: &str = "host_auth.browser_logins";

/// The config field that names the code-server executable. The config check and the `code_server` section name it.
pub const CODE_SERVER_BIN_PATH: &str = "code_server.bin";

/// The config field whose argv publishes a page. The config check and the publish command name it.
pub const PUBLISH_COMMAND_PATH: &str = "publish.command";

/// The config field whose argv routes a delegation. The config check and the router name it.
pub const BACKENDS_ROUTING_COMMAND_PATH: &str = "backends.routing.command";

/// The config field whose command line lists the outside references. The config check and the disk sweep name it.
pub const DISK_SWEEP_REFERENCE_COMMAND_PATH: &str = "disk_sweep.reference_command";

/// The config path of the id of the transcription backend that serves a request naming none.
pub const VOICE_DEFAULT_BACKEND_PATH: &str = "voice.default_backend";

/// The config path of the transcription backend entries, one mapping key per backend id.
pub const VOICE_BACKENDS_PATH: &str = "voice.backends";

/// The config field that names the credential of the Talk voice model. The voice credential check reports it on a
/// `config.yaml` home, and the server's `--check-config` on a `config.star` home.
pub const VOICE_TALK_CREDENTIAL_PATH: &str = "voice.talk.credential";

/// The config field that names the credential of the Talk trial model, reported by the same checks.
pub const VOICE_TALK_TRIAL_CREDENTIAL_PATH: &str = "voice.talk.trial.credential";

/// The `host_auth:` section: the host-auth panel's browser logins and Slack DM notification settings.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostAuthConfig {
  /// The logins that the `/host-auth` page starts with one click each, in config order.
  #[serde(default)]
  pub browser_logins: Vec<BrowserLoginConfig>,
  /// When true, the server sends a Slack DM to `slack_dm_user` as a host's login starts to wait for approval. The
  /// config refuses to load while this is true and `slack_dm_user` is unset.
  #[serde(default)]
  pub enable_slack_dm: bool,
  /// The Slack user that receives the approval DMs. Required when `enable_slack_dm` is true.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub slack_dm_user: Option<String>,
  /// The hosts that accept a per-request `sudo` request from an agent. Empty rejects every request.
  #[serde(default)]
  pub sudo_hosts: Vec<String>,
  /// The production hosts whose `sudo` requests must name a change ticket.
  #[serde(default)]
  pub sudo_production_hosts: Vec<String>,
  /// The ssh aliases of hosts in Tailscale's check mode. A check of such a host never opens a connection: its row keeps
  /// its last poll, and a check of a login on it reuses only an ssh master that is already open.
  #[serde(default)]
  pub tailscale_check_hosts: Vec<String>,
}

/// One profile's parsed `config.yaml`.
#[derive(Debug, Clone)]
pub struct CharlieBotConfig {
  /// The profile home the file was read from (chosen by `CHARLIEBOT_HOME`, never by the file).
  pub charliebot_home: PathBuf,
  /// The headless Chrome binary that the artifact checks run. Empty, the page-height check reports
  /// `not measured: headless_chrome_bin is not configured`.
  pub headless_chrome_bin: String,
  /// The instance's IANA time zone, resolved at load: the usage page, the scheduled tasks, the weekly recycle and the
  /// thread dates read their days in it. Absent, `local` resolves to the zone of the host's `/etc/localtime` link.
  pub timezone: String,
  pub server: ServerConfig,
  pub paths: PathsConfig,
  pub backends: BackendsConfig,
  pub ui: UiConfig,
  pub telegram: TelegramConfig,
  pub remote_run: RemoteRunConfig,
  pub github: GithubConfig,
  /// The Linear write language the host sets: the `linear:` section.
  pub linear: LinearConfig,
  /// The personal-subscription logins the backends run under: `accounts.claude` and its pools and compaction.
  pub accounts: AccountsConfig,
  /// Every registered package section, parsed by its package's parser. An omitted section holds the
  /// parser's result for an empty mapping, which is the package's defaults.
  pub sections: Sections,
}

/// The sessions directory of a profile home.
pub fn sessions_dir_in(home: &Path) -> PathBuf {
  home.join(SESSIONS_DIR_NAME)
}

impl CharlieBotConfig {
  /// The `accounts.codex` login that `option` runs on. `None` for an option of another type, one with no `account`,
  /// and one whose label the list lacks (the config load refuses that).
  pub fn codex_option_account(&self, option: &BackendOption) -> Option<&CodexAccount> {
    if option.backend_type != backend_types::CODEX {
      return None;
    }
    let label = option.type_fields.get(ACCOUNT_KEY)?.as_str()?;
    self.accounts.codex.iter().find(|account| account.label == label)
  }

  pub fn sessions_dir(&self) -> PathBuf {
    sessions_dir_in(&self.charliebot_home)
  }

  /// The configuration file in use: `config.star` when the home has one, else `config.yaml`.
  pub fn config_file(&self) -> PathBuf {
    config_path(&self.charliebot_home)
  }

  /// The name of [`Self::config_file`], for a message that tells a person which file to edit.
  pub fn config_file_name(&self) -> &'static str {
    config_file_name(&self.charliebot_home)
  }

  pub fn credentials_file(&self) -> PathBuf {
    self.charliebot_home.join(CREDENTIALS_FILENAME)
  }

  pub fn config_d_dir(&self) -> PathBuf {
    self.charliebot_home.join(CONFIG_D_DIR_NAME)
  }

  /// The backend option with exactly this id, or `None`.
  pub fn get_backend_option(&self, backend_id: &str) -> Option<&BackendOption> {
    self.backends.options.iter().find(|option| option.id == backend_id)
  }

  /// The parsed value of the registered section `key`, as its package's parser returned it.
  ///
  /// Panics when no package registered `key` or `T` is not the parser's type: both are programming
  /// errors, so the failure names the key.
  pub fn section<T: Any + Send + Sync>(&self, key: &str) -> &T {
    let value = self
      .sections
      .0
      .get(key)
      .unwrap_or_else(|| panic!("config section {key:?} is not registered"));
    value
      .downcast_ref::<T>()
      .unwrap_or_else(|| panic!("config section {key:?} does not hold the requested type"))
  }

  /// The parsed value of the registered section `key`, or `None` when no package registered it. A reader that
  /// only renders the value (`charliebot config get`) uses this instead of [`Self::section`].
  pub fn section_value(&self, key: &str) -> Option<&SectionValue> {
    self.sections.0.get(key)
  }
}

/// The retired top-level key `key` moved to, as the loader prints it, or `None` for a live key.
///
/// A structure key maps to its dotted location; a secret maps to `credentials.yaml <key path>`. The schema's
/// legacy keys include every package section's keys.
fn legacy_destination(key: &str, schema: &ConfigSchema) -> Option<String> {
  let legacy: Vec<(&str, &str)> =
    CORE_LEGACY_KEYS.iter().copied().chain(schema.legacy_keys.iter().copied()).collect();
  let lookup =
    |name: &str| legacy.iter().find(|(old, _)| *old == name).map(|(_, new)| new.to_string());
  if let Some(new) = lookup(key) {
    return Some(new);
  }
  lookup(&format!("{CREDENTIALS_PREFIX}{key}")).map(|new| format!("credentials.yaml {new}"))
}

/// Load the home's configuration file against the registered packages' `schema`.
///
/// Before validation: any `*.yaml` file directly under `config.d/`, any retired top-level key (core or
/// package-registered), a retired `backends:` key, and a `charliebot_home` key each refuse the file. A
/// missing or empty file loads as the schema defaults. Each registered section is parsed; a parse error
/// fails the load.
pub fn load_config(home: &Path, schema: &ConfigSchema) -> Result<CharlieBotConfig, ConfigError> {
  load_config_file(home, &config_path(home), schema)
}

/// Load the config file at `config_path` as the config of the profile home `home`, against the registered packages'
/// `schema`. [`load_config`] reads the home's own file; a tool that reads a config file outside a profile home, such
/// as the repository's configuration example, loads it through this entry with the same checks.
pub fn load_config_file(
  home: &Path,
  config_path: &Path,
  schema: &ConfigSchema,
) -> Result<CharlieBotConfig, ConfigError> {
  load_document(home, config_path, || read_config_mapping(config_path), schema)
    .map_err(|error| ConfigError(name_config_file(error.0, config_path)))
}

/// Load `document`, the value of a `config.star` that is not in use, as the config of the profile home `home`, with
/// the checks of [`load_config`].
pub fn load_config_document(
  home: &Path,
  document: &Value,
  schema: &ConfigSchema,
) -> Result<CharlieBotConfig, ConfigError> {
  let config_path = home.join(source::CONFIG_STAR_FILENAME);
  load_document(home, &config_path, || mapping_of(&config_path, document.clone()), schema)
    .map_err(|error| ConfigError(name_config_file(error.0, &config_path)))
}

fn load_document(
  home: &Path,
  config_path: &Path,
  read: impl FnOnce() -> Result<Mapping, ConfigError>,
  schema: &ConfigSchema,
) -> Result<CharlieBotConfig, ConfigError> {
  let config_path_text = paths::display(config_path);

  let config_d = home.join(CONFIG_D_DIR_NAME);
  if config_d.is_dir() {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&config_d)
      .map_err(|error| ConfigError(format!("{}: {error}", paths::display(&config_d))))?
      .map(|entry| entry.map(|entry| entry.path()))
      .collect::<Result<_, _>>()
      .map_err(|error| ConfigError(format!("{}: {error}", paths::display(&config_d))))?;
    entries.sort();
    for entry in entries {
      if entry.file_name().is_some_and(|name| name.to_string_lossy().ends_with(".yaml"))
        && entry.is_file()
      {
        return Err(ConfigError(format!(
          "{} is not a config location: package fragment files live in config.d/ subdirectories; keys belong in \
           config.yaml (structure) or credentials.yaml (secrets)",
          paths::display(&entry)
        )));
      }
    }
  }

  let data = read()?;

  let legacy_hits: Vec<(String, String)> = data
    .keys()
    .filter_map(Value::as_str)
    .filter_map(|key| legacy_destination(key, schema).map(|new| (key.to_string(), new)))
    .collect();
  if !legacy_hits.is_empty() {
    let lines: Vec<String> =
      legacy_hits.iter().map(|(key, new)| format!("  {key} -> {new}")).collect();
    return Err(ConfigError(format!(
      "{config_path_text} still uses retired top-level keys; move each one:\n{}",
      lines.join("\n")
    )));
  }

  if let Some(Value::Mapping(backends)) = data.get(BACKENDS_KEY) {
    let retired: Vec<String> = RETIRED_BACKENDS_KEYS
      .iter()
      .filter(|key| backends.contains_key(**key))
      .map(|key| format!("{BACKENDS_KEY}.{key}"))
      .collect();
    if !retired.is_empty() {
      return Err(ConfigError(format!(
        "{config_path_text} still uses retired keys ({}); declare each set as a backends.pools entry (id, label, \
         rule, members) and name each call class in backends.calls",
        retired.join(", ")
      )));
    }
  }

  if data.contains_key(CHARLIEBOT_HOME_KEY) {
    return Err(ConfigError(format!(
      "{config_path_text} sets '{CHARLIEBOT_HOME_KEY}'; that path is chosen by the {} environment variable. Remove the key.",
      crate::home::CHARLIEBOT_HOME_ENV
    )));
  }

  let unknown: Vec<String> = data
    .keys()
    .filter(|key| {
      !key.as_str().is_some_and(|name| {
        TOP_LEVEL_CONFIG_FIELD_NAMES.contains(&name)
          || schema.sections.iter().any(|section| section.key == name)
      })
    })
    .map(yaml_key_repr)
    .collect();
  if !unknown.is_empty() {
    return Err(ConfigError(format!(
      "unknown config key(s) {}; declare the key(s) on CharlieBotConfig, register a config section for them, or \
       remove them",
      unknown.join(", ")
    )));
  }

  let section = |name: &str| data.get(name).cloned();
  let mut paths_config: PathsConfig =
    typed_section(&config_path_text, PATHS_KEY, section(PATHS_KEY), default_paths)?;
  paths_config.workspace_dirs =
    paths_config.workspace_dirs.iter().map(|dir| paths::expanduser(dir)).collect();
  paths_config.worktree_dir = paths::expanduser(&paths_config.worktree_dir);
  paths_config.scratch_dir = paths::expanduser(&paths_config.scratch_dir);

  let headless_chrome_bin = match data.get(HEADLESS_CHROME_BIN_KEY) {
    None => String::new(),
    Some(Value::String(text)) => text.clone(),
    Some(other) => {
      return Err(ConfigError(format!(
        "{config_path_text}: {HEADLESS_CHROME_BIN_KEY}: expected a string, got {}",
        yaml_value_kind(other)
      )));
    }
  };

  let timezone = match data.get(TIMEZONE_KEY) {
    None => LOCAL_ZONE.to_string(),
    Some(Value::String(text)) => text.clone(),
    Some(other) => {
      return Err(ConfigError(format!(
        "{config_path_text}: {TIMEZONE_KEY}: expected a time zone name, got {}",
        yaml_value_kind(other)
      )));
    }
  };
  let timezone = instance_zone::resolve(&timezone)
    .map_err(|error| ConfigError(format!("{config_path_text}: {TIMEZONE_KEY}: {error}")))?;

  let mut sections = BTreeMap::new();
  for package_section in &schema.sections {
    let raw =
      data.get(package_section.key).cloned().unwrap_or_else(|| Value::Mapping(Mapping::new()));
    let parsed = (package_section.parse)(&raw).map_err(|error| {
      ConfigError(format!("{config_path_text}: {}", error.at(package_section.key)))
    })?;
    sections.insert(package_section.key, parsed);
  }

  let mut github: GithubConfig =
    typed_section(&config_path_text, GITHUB_KEY, section(GITHUB_KEY), GithubConfig::default)?;
  github.user_token_command = github.user_token_command.as_deref().map(paths::expanduser);
  github.app_token_command = github.app_token_command.as_deref().map(paths::expanduser);

  let backends = parse_backends(&config_path_text, section(BACKENDS_KEY), &schema.backend_types)?;
  let accounts_raw =
    section(ACCOUNTS_SECTION_KEY).unwrap_or_else(|| Value::Mapping(Mapping::new()));
  let accounts = parse_accounts(&accounts_raw).map_err(|error| {
    ConfigError(format!("{config_path_text}: {}", error.at(ACCOUNTS_SECTION_KEY)))
  })?;
  check_accounts(&accounts).map_err(ConfigError)?;
  let ui = typed_section(&config_path_text, UI_KEY, section(UI_KEY), || UiConfig {
    home_services: Vec::new(),
    user_name: None,
    known_terms: Vec::new(),
  })?;
  check_ui(UI_KEY, ui.user_name.as_deref(), &ui.known_terms).map_err(ConfigError)?;

  Ok(CharlieBotConfig {
    charliebot_home: home.to_path_buf(),
    headless_chrome_bin,
    timezone,
    server: typed_section(&config_path_text, SERVER_KEY, section(SERVER_KEY), default_server)?,
    paths: paths_config,
    backends,
    ui,
    telegram: typed_section(&config_path_text, TELEGRAM_KEY, section(TELEGRAM_KEY), || {
      TelegramConfig { chat_id: None }
    })?,
    remote_run: typed_section(
      &config_path_text,
      REMOTE_RUN_KEY,
      section(REMOTE_RUN_KEY),
      RemoteRunConfig::default,
    )?,
    linear: typed_section(
      &config_path_text,
      LINEAR_KEY,
      section(LINEAR_KEY),
      LinearConfig::default,
    )?,
    github,
    accounts,
    sections: Sections(sections),
  })
}

/// Refuse a config the server cannot start on: no `backends.options` entry, or no `backends.calls.new_session` target.
/// A new session takes its backend from that target and from no other key, so the server names the key at start
/// rather than refusing each create. The optional call keys (`compaction`, `web_search`) stay optional: unset, the call
/// is off. The id and reference rules (`check_pools`, `parse_calls`) run at load, so a config that loads names only
/// options, pools and `session`.
pub fn require_backends(cfg: &CharlieBotConfig) -> Result<(), ConfigError> {
  if cfg.backends.options.is_empty() {
    return Err(ConfigError(format!(
      "{}: backends.options lists no backend; copy the starter entries from \
       {CONFIGS_DIR_NAME}/{CONFIG_EXAMPLE_FILE_NAME}",
      cfg.config_file_name()
    )));
  }
  if cfg.backends.new_session_backend().is_none() {
    return Err(ConfigError(format!(
      "{}: backends.calls.new_session is unset; name a backends.options id there for new sessions",
      cfg.config_file_name()
    )));
  }
  Ok(())
}

pub(crate) fn read_config_mapping(path: &Path) -> Result<Mapping, ConfigError> {
  mapping_of(path, read_config_document(path)?)
}

fn mapping_of(path: &Path, document: Value) -> Result<Mapping, ConfigError> {
  match document {
    Value::Null => Ok(Mapping::new()),
    Value::Mapping(mapping) => Ok(mapping),
    other => Err(ConfigError(format!(
      "{}: the document must be a mapping of sections, got {}",
      paths::display(path),
      yaml_value_kind(&other)
    ))),
  }
}

fn default_server() -> ServerConfig {
  ServerConfig {
    host: default_host(),
    port: default_port(),
    subprocess_buffer_limit_mb: default_subprocess_buffer_limit_mb(),
    session_memory_max_mb: default_session_memory_max_mb(),
    session_swap_max_mb: 0,
    session_tasks_max: default_session_tasks_max(),
    enable_session_cpu_weight: default_switch_on(),
    enable_session_io_weight: default_switch_off(),
    enable_local_work_guard: default_switch_on(),
    backend_check_exempt_files: Vec::new(),
    enable_foreground_guard_alert: default_switch_on(),
    enable_offline_shell: default_switch_on(),
    min_free_disk_gib: default_min_free_disk_gib(),
    public_url: None,
  }
}

fn default_paths() -> PathsConfig {
  PathsConfig {
    workspace_dirs: default_workspace_dirs(),
    worktree_dir: default_worktree_dir(),
    scratch_dir: default_scratch_dir(),
  }
}

/// Deserialize one core section; an absent section takes `absent()`, the model's defaults.
fn typed_section<T: DeserializeOwned>(
  config_path: &str,
  name: &str,
  value: Option<Value>,
  absent: impl FnOnce() -> T,
) -> Result<T, ConfigError> {
  match value {
    None => Ok(absent()),
    Some(value) => deserialize_at(config_path, name, value),
  }
}

/// Deserialize `value` as the config key `name`; a failure names the key and the path inside it.
fn deserialize_at<T: DeserializeOwned>(
  config_path: &str,
  name: &str,
  value: Value,
) -> Result<T, ConfigError> {
  parse_section_value(value)
    .map_err(|error| ConfigError(format!("{config_path}: {}", error.at(name))))
}

fn parse_backends(
  config_path: &str,
  value: Option<Value>,
  backend_types: &[&str],
) -> Result<BackendsConfig, ConfigError> {
  let mapping = match value {
    None => {
      return Ok(BackendsConfig {
        routing: None,
        options: Vec::new(),
        pools: Vec::new(),
        calls: CallsConfig::default(),
      });
    }
    Some(Value::Mapping(mapping)) => mapping,
    Some(other) => {
      return Err(ConfigError(format!(
        "{config_path}: invalid config key backends: expected a mapping, got {}",
        yaml_value_kind(&other)
      )));
    }
  };
  for key in mapping.keys() {
    if !matches!(
      key.as_str(),
      Some(k) if k == BACKENDS_ROUTING_KEY || k == BACKENDS_OPTIONS_KEY || k == BACKENDS_POOLS_KEY || k == BACKENDS_CALLS_KEY
    ) {
      let shown = key.as_str().map_or_else(|| yaml_key_repr(key), str::to_string);
      return Err(ConfigError(format!(
        "{config_path}: invalid config key {BACKENDS_KEY}.{shown}: unknown field"
      )));
    }
  }
  let routing: Option<RoutingConfig> = typed_section(
    config_path,
    &format!("{BACKENDS_KEY}.{BACKENDS_ROUTING_KEY}"),
    mapping.get(BACKENDS_ROUTING_KEY).cloned(),
    || None,
  )?;
  let options = match mapping.get(BACKENDS_OPTIONS_KEY) {
    None => Vec::new(),
    Some(Value::Sequence(entries)) => entries
      .iter()
      .enumerate()
      .map(|(index, entry)| parse_option(config_path, index, entry, backend_types))
      .collect::<Result<_, _>>()?,
    Some(other) => {
      return Err(ConfigError(format!(
        "{config_path}: invalid config key {BACKENDS_KEY}.{BACKENDS_OPTIONS_KEY}: expected a list, got {}",
        yaml_value_kind(other)
      )));
    }
  };
  let pools = parse_pools(config_path, mapping.get(BACKENDS_POOLS_KEY))?;
  check_pools(config_path, &pools, &options)?;
  let mut backends = BackendsConfig { routing, options, pools, calls: CallsConfig::default() };
  backends.calls = parse_calls(config_path, mapping.get(BACKENDS_CALLS_KEY), &backends)?;
  Ok(backends)
}

/// The `backends.pools` list. Each member is a `backends.options` id under either rule.
fn parse_pools(config_path: &str, value: Option<&Value>) -> Result<Vec<PoolConfig>, ConfigError> {
  let Some(value) = value else {
    return Ok(Vec::new());
  };
  let Value::Sequence(entries) = value else {
    return Err(ConfigError(format!(
      "{config_path}: invalid config key backends.pools: expected a list, got {}",
      yaml_value_kind(value)
    )));
  };
  entries.iter().enumerate().map(|(index, entry)| parse_pool(config_path, index, entry)).collect()
}

/// One `backends.pools[]` entry: its id, label and rule, and its members as option ids.
fn parse_pool(config_path: &str, index: usize, entry: &Value) -> Result<PoolConfig, ConfigError> {
  #[derive(Deserialize)]
  #[serde(deny_unknown_fields)]
  struct PoolEntry {
    id: String,
    label: String,
    rule: PoolRule,
    members: Vec<Value>,
    #[serde(default)]
    fallback: Vec<Value>,
    /// Left out: the pool lists in the web pickers. A non-boolean refuses through serde's type check.
    #[serde(default)]
    visible: Option<bool>,
  }

  let location = format!("backends.pools[{index}]");
  let PoolEntry { id, label, rule, members, fallback, visible } =
    deserialize_at(config_path, &location, entry.clone())?;
  let visible = visible.unwrap_or(true);
  let parse = |field: &str, members: &[Value]| {
    members
      .iter()
      .enumerate()
      .map(|(index, member)| {
        let backend = member.as_str().ok_or_else(|| {
          ConfigError(format!(
            "{config_path}: invalid config key {location}.{field}[{index}]: \
         a pool member is a backends.options id, got {}",
            yaml_value_kind(member)
          ))
        })?;
        Ok(PoolMember { backend: backend.to_string() })
      })
      .collect::<Result<Vec<_>, ConfigError>>()
  };
  let members = parse("members", &members)?;
  let fallback = parse("fallback", &fallback)?;
  Ok(PoolConfig { id, label, rule, members, fallback, visible })
}

/// Check the shared namespace of options, pools and `session`, then validate each member
/// against the pool's rule. Errors name the entry.
fn check_pools(
  config_path: &str,
  pools: &[PoolConfig],
  options: &[BackendOption],
) -> Result<(), ConfigError> {
  let mut names = HashSet::new();
  let indexed_options = options.iter().enumerate();
  for (index, option) in indexed_options {
    if option.id == SESSION_CALL_TARGET {
      return Err(ConfigError(format!(
        "{config_path}: backends.options[{index}] uses the reserved id '{SESSION_CALL_TARGET}'; it names the session \
         that starts a call, not a backend"
      )));
    }
    if !names.insert(option.id.as_str()) {
      return Err(ConfigError(format!(
        "{config_path}: backends.options[{index}] repeats id '{}'",
        option.id
      )));
    }
  }
  let indexed_pools = pools.iter().enumerate();
  for (index, pool) in indexed_pools {
    let location = format!("{config_path}: backends.pools[{index}]");
    if pool.id == SESSION_CALL_TARGET {
      return Err(ConfigError(format!(
        "{location}: id '{SESSION_CALL_TARGET}' is reserved for the session that starts a call"
      )));
    }
    if !names.insert(pool.id.as_str()) {
      let kind = if options.iter().any(|option| option.id == pool.id) {
        "a backends.options id"
      } else {
        "another pool id"
      };
      return Err(ConfigError(format!("{location}: id '{}' is already {kind}", pool.id)));
    }
    if pool.members.is_empty() {
      return Err(ConfigError(format!("{location}.members lists no member")));
    }
    let mut seen = HashSet::new();
    let indexed_members = pool.all_members().enumerate();
    for (member_index, member) in indexed_members {
      let fallback = member_index >= pool.members.len();
      let member_location = if fallback {
        format!("{location}.fallback[{}]", member_index - pool.members.len())
      } else {
        format!("{location}.members[{member_index}]")
      };
      if pools.iter().any(|other| other.id == member.backend) {
        return Err(ConfigError(format!(
          "{member_location}: '{}' is a pool; a pool member must be a backends.options id",
          member.backend
        )));
      }
      let Some(option) = options.iter().find(|option| option.id == member.backend) else {
        return Err(ConfigError(format!(
          "{member_location}: backend '{}' is not a backends.options id",
          member.backend
        )));
      };
      let billed = match pool.rule {
        PoolRule::Rotate => false,
        PoolRule::Priority | PoolRule::Ordered => true,
      };
      let rule = pool.rule.key();
      if billed && option.billing.is_none() {
        return Err(ConfigError(format!(
          "{member_location}: backend '{}' has no billing; {rule} pool '{}' needs billing: subscription or payg on \
           its backends.options entry",
          member.backend, pool.id
        )));
      }
      if !seen.insert(member.backend.as_str()) && (fallback || billed) {
        return Err(ConfigError(format!(
          "{member_location}: backend '{}' appears twice in {rule} pool '{}'",
          member.backend, pool.id
        )));
      }
    }
  }
  Ok(())
}

/// The `backends.calls` table: each key names a call class, and each value names a model or pool, or `session` on a
/// class that a session starts. An unknown key, an unknown value, or `session` on another class refuses the file.
fn parse_calls(
  config_path: &str,
  value: Option<&Value>,
  backends: &BackendsConfig,
) -> Result<CallsConfig, ConfigError> {
  let Some(value) = value else {
    return Ok(CallsConfig::default());
  };
  let Value::Mapping(mapping) = value else {
    return Err(ConfigError(format!(
      "{config_path}: invalid config key backends.calls: expected a mapping, got {}",
      yaml_value_kind(value)
    )));
  };
  let mut targets = HashMap::new();
  for (key, entry) in mapping {
    let name = key.as_str().map_or_else(|| yaml_key_repr(key), str::to_string);
    let class = CallClass::from_key(&name).ok_or_else(|| {
      let keys = CallClass::ALL.map(CallClass::key).join(", ");
      ConfigError(format!(
        "{config_path}: invalid config key backends.calls.{name}: unknown call class; the keys are {keys}"
      ))
    })?;
    let text = entry.as_str().ok_or_else(|| {
      ConfigError(format!(
        "{config_path}: invalid config key backends.calls.{name}: expected a model or pool id, got {}",
        yaml_value_kind(entry)
      ))
    })?;
    let target = if text == SESSION_CALL_TARGET {
      if !class.allows_session() {
        return Err(ConfigError(format!(
          "{config_path}: invalid config key backends.calls.{name}: '{SESSION_CALL_TARGET}' is allowed only on \
           worker, improve, verify, review and cold_read; name a model or pool id"
        )));
      }
      CallTarget::Session
    } else {
      backends.check_backend_id(text).map_err(|message| {
        // A config.star error states its field; the YAML text stays as it is.
        if is_star(Path::new(config_path)) {
          ConfigError(format!("{config_path}: invalid config key backends.calls.{name}: {message}"))
        } else {
          ConfigError(message)
        }
      })?;
      check_call_shape(config_path, class, text, backends)?;
      CallTarget::Backend(text.to_string())
    };
    targets.insert(class, target);
  }
  Ok(targets.into_iter().collect())
}

/// The shape each call class takes, checked where the key is read. `improve_review` and `judge` take an option or a
/// pool. `compaction` takes one `cc-claude` option and `web_search` one option with `api_base` and `credential`, so a
/// pool id or another option type refuses the file and names the key. A caller that reads a gateway call, such as
/// `dev/week-review`, still needs those fields on the option the call resolves to. `id` names a configured option or
/// pool: the caller has checked it.
fn check_call_shape(
  config_path: &str,
  class: CallClass,
  id: &str,
  backends: &BackendsConfig,
) -> Result<(), ConfigError> {
  let refuse = |reason: String| {
    ConfigError(format!(
      "{config_path}: invalid config key backends.calls.{}: {reason}",
      class.key()
    ))
  };
  let option = backends.options.iter().find(|option| option.id == id);
  match class {
    CallClass::Compaction => match option {
      Some(option) if option.backend_type == crate::backend_types::CC_CLAUDE => Ok(()),
      Some(option) => Err(refuse(format!(
        "'{id}' has type '{}'; compaction takes one {} option",
        option.backend_type,
        crate::backend_types::CC_CLAUDE
      ))),
      None => Err(refuse(format!(
        "'{id}' is a pool; compaction takes one {} option",
        crate::backend_types::CC_CLAUDE
      ))),
    },
    CallClass::WebSearch => match option {
      Some(option)
        if option.type_fields.contains_key("api_base")
          && option.type_fields.contains_key("credential") =>
      {
        Ok(())
      }
      Some(_) => Err(refuse(format!(
        "'{id}' has no api_base and credential; this call takes one option with both"
      ))),
      None => Err(refuse(format!("'{id}' is a pool; this call takes one option, not a pool"))),
    },
    _ => Ok(()),
  }
}

/// One backend entry, validated as the option model its `type` names would (`parse_option`).
fn parse_option(
  config_path: &str,
  index: usize,
  entry: &Value,
  backend_types: &[&str],
) -> Result<BackendOption, ConfigError> {
  let location = format!("{config_path}: backends.options[{index}]");
  let Value::Mapping(entry) = entry else {
    return Err(ConfigError(format!(
      "{location}: a backend entry must be a mapping, got {}",
      yaml_value_kind(entry)
    )));
  };
  let backend_type = match entry.get(OPTION_TYPE_KEY) {
    Some(Value::String(name)) if backend_types.contains(&name.as_str()) => name.clone(),
    other => {
      let shown = match other {
        Some(Value::String(name)) => text_repr::str_repr(name),
        Some(value) => yaml_key_repr(value),
        None => "None".to_string(),
      };
      return Err(ConfigError(format!(
        "{location}: backend type {shown} is not registered; registered types: {}",
        backend_types.join(", ")
      )));
    }
  };
  let required_text = |key: &str| -> Result<String, ConfigError> {
    match entry.get(key) {
      Some(Value::String(text)) => Ok(text.clone()),
      Some(other) => Err(ConfigError(format!(
        "{location}.{key}: expected a string, got {}",
        yaml_value_kind(other)
      ))),
      None => Err(ConfigError(format!("{location}.{key}: field required"))),
    }
  };
  let optional_text = |key: &str| -> Result<Option<String>, ConfigError> {
    match entry.get(key) {
      None | Some(Value::Null) => Ok(None),
      Some(Value::String(text)) => Ok(Some(text.clone())),
      Some(other) => Err(ConfigError(format!(
        "{location}.{key}: expected a string, got {}",
        yaml_value_kind(other)
      ))),
    }
  };
  let id = required_text(OPTION_ID_KEY)?;
  let label = required_text(OPTION_LABEL_KEY)?;
  let model = optional_text(OPTION_MODEL_KEY)?.ok_or_else(|| {
    ConfigError(format!(
      "{location}: backend '{id}' (type '{backend_type}') requires '{OPTION_MODEL_KEY}'"
    ))
  })?;
  let prompt_overlay = optional_text(OPTION_PROMPT_OVERLAY_KEY)?;
  let billing: Option<PoolBilling> = match entry.get(OPTION_BILLING_KEY) {
    None | Some(Value::Null) => None,
    Some(value) => Some(deserialize_at(
      config_path,
      &format!("backends.options[{index}].{OPTION_BILLING_KEY}"),
      value.clone(),
    )?),
  };
  let visible = match entry.get(OPTION_VISIBLE_KEY) {
    None | Some(Value::Null) => true,
    Some(Value::Bool(flag)) => *flag,
    Some(other) => {
      return Err(ConfigError(format!(
        "{location}.{OPTION_VISIBLE_KEY}: expected a boolean, got {}",
        yaml_value_kind(other)
      )));
    }
  };
  let type_fields: Mapping = entry
    .iter()
    .filter(|(key, _)| {
      !matches!(
        key.as_str(),
        Some(
          OPTION_ID_KEY
            | OPTION_LABEL_KEY
            | OPTION_MODEL_KEY
            | OPTION_TYPE_KEY
            | OPTION_PROMPT_OVERLAY_KEY
            | OPTION_BILLING_KEY
            | OPTION_VISIBLE_KEY
        )
      )
    })
    .map(|(key, value)| (key.clone(), value.clone()))
    .collect();
  Ok(BackendOption {
    id,
    label,
    model,
    prompt_overlay,
    billing,
    backend_type,
    type_fields,
    visible,
  })
}

/// A YAML mapping key as its repr prints the value loaded for it.
pub fn yaml_key_repr(key: &Value) -> String {
  match key {
    Value::String(text) => text_repr::str_repr(text),
    Value::Null => "None".to_string(),
    Value::Bool(true) => "True".to_string(),
    Value::Bool(false) => "False".to_string(),
    Value::Number(number) => number.to_string(),
    other => format!("{other:?}"),
  }
}

/// Convert a YAML mapping from an option's type fields to a JSON object. A JSON object key must be a string, and
/// YAML tags and non-finite floats have no JSON form.
pub fn yaml_mapping_to_json(mapping: &Mapping) -> Result<Map<String, serde_json::Value>, String> {
  let mut object = Map::new();
  for (key, value) in mapping {
    let Some(key) = key.as_str() else {
      return Err(format!("a JSON object key must be a string, not {}", yaml_key_repr(key)));
    };
    object.insert(key.to_string(), yaml_to_json(value)?);
  }
  Ok(object)
}

/// Convert one YAML value to its JSON form, under the same key and tag rules as [`yaml_mapping_to_json`].
pub fn yaml_to_json(value: &Value) -> Result<serde_json::Value, String> {
  match value {
    Value::Null => Ok(serde_json::Value::Null),
    Value::Bool(flag) => Ok(serde_json::Value::Bool(*flag)),
    Value::Number(number) => serde_json::to_value(number).map_err(|error| error.to_string()),
    Value::String(text) => Ok(serde_json::Value::String(text.clone())),
    Value::Sequence(items) => {
      items.iter().map(yaml_to_json).collect::<Result<Vec<_>, _>>().map(serde_json::Value::Array)
    }
    Value::Mapping(mapping) => yaml_mapping_to_json(mapping).map(serde_json::Value::Object),
    Value::Tagged(_) => Err("a tagged YAML value has no JSON form".to_string()),
  }
}

/// The kind of a YAML value, for messages that reject it.
pub fn yaml_value_kind(value: &Value) -> &'static str {
  match value {
    Value::Null => "null",
    Value::Bool(_) => "a boolean",
    Value::Number(_) => "a number",
    Value::String(_) => "a string",
    Value::Sequence(_) => "a list",
    Value::Mapping(_) => "a mapping",
    Value::Tagged(_) => "a tagged value",
  }
}

#[cfg(test)]
mod tests {
  use tempfile::TempDir;

  use super::*;

  fn home_with(config: &str) -> TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join(CONFIG_FILENAME), config).unwrap();
    home
  }

  /// The schema the tests load against: a `voice` section that keeps its raw YAML, and two backend types.
  fn test_schema() -> ConfigSchema {
    fn raw(value: &Value) -> Result<SectionValue, SectionError> {
      Ok(Arc::new(value.clone()))
    }
    fn dump(value: &SectionValue) -> Result<serde_json::Value, String> {
      let value =
        value.downcast_ref::<Value>().ok_or("the voice section holds a raw YAML value")?;
      yaml_to_json(value)
    }
    ConfigSchema {
      sections: vec![ConfigSection { key: "voice", legacy_keys: &[], parse: raw, dump }],
      legacy_keys: Vec::new(),
      backend_types: vec!["cc-claude", "codex"],
    }
  }

  fn load(home: &TempDir) -> Result<CharlieBotConfig, ConfigError> {
    load_config(home.path(), &test_schema())
  }

  #[test]
  fn an_unset_timezone_is_the_host_zone_and_a_set_one_is_the_instance_zone() {
    let unset = home_with(VALID);
    let host_zone = crate::instance_zone::resolve(crate::instance_zone::LOCAL_ZONE).unwrap();
    assert_eq!(load(&unset).unwrap().timezone, host_zone);

    let set = home_with(&format!("{VALID}timezone: America/Los_Angeles\n"));
    assert_eq!(load(&set).unwrap().timezone, "America/Los_Angeles");

    let unknown = home_with(&format!("{VALID}timezone: Mars/Olympus\n"));
    let error = load(&unknown).unwrap_err().to_string();
    assert!(error.contains("timezone") && error.contains("Mars/Olympus"), "{error}");
  }

  const VALID: &str = "server:\n  host: 127.0.0.1\n  port: 18650\nbackends:\n  pools:\n    - {id: pool, label: Pool, \
                       rule: rotate, members: [claude-fable]}\n  options:\n    - id: \
                       claude-fable\n      label: \"CC · Fable\"\n      type: cc-claude\n      model: claude-fable-5-1\n      \
                       effort: xhigh\n  calls:\n    new_session: claude-fable\nvoice: {}\n";

  #[test]
  fn a_valid_file_parses_into_typed_sections() {
    let home = home_with(VALID);
    let cfg = load(&home).unwrap();
    assert_eq!(cfg.server.port, 18650);
    assert_eq!(cfg.server.session_memory_max_mb, 12288);
    assert!(cfg.server.enable_session_cpu_weight);
    assert!(!cfg.server.enable_session_io_weight);
    assert!(cfg.server.enable_local_work_guard);
    assert!(cfg.server.enable_foreground_guard_alert);
    assert!(cfg.server.enable_offline_shell);
    assert_eq!(
      cfg.remote_run,
      RemoteRunConfig {
        hosts: Vec::new(),
        min_free_gib: 100,
        remote_base: "scripts/remote-run".to_string(),
      }
    );
    assert_eq!(member_ids(cfg.backends.pool("pool").unwrap()), ["claude-fable"]);
    let option = cfg.get_backend_option("claude-fable").unwrap();
    assert_eq!(
      (option.label.as_str(), option.backend_type.as_str(), option.model.as_str()),
      ("CC · Fable", "cc-claude", "claude-fable-5-1")
    );
    assert_eq!(option.type_fields.get("effort"), Some(&Value::String("xhigh".to_string())));
    assert!(cfg.section::<Value>("voice").is_mapping());
    assert_eq!(cfg.paths.worktree_dir, paths::expanduser("~/worktrees"));
    assert_eq!(cfg.paths.scratch_dir, paths::expanduser("~/scripts"));
    require_backends(&cfg).unwrap();
  }

  #[test]
  fn session_weight_switches_take_their_explicit_values() {
    let home = home_with(
      "server:\n  enable_session_cpu_weight: false\n  enable_session_io_weight: false\nvoice: {}\n",
    );
    let cfg = load(&home).unwrap();
    assert!(!cfg.server.enable_session_cpu_weight);
    assert!(!cfg.server.enable_session_io_weight);
    let home = home_with("server:\n  enable_session_io_weight: true\nvoice: {}\n");
    let cfg = load(&home).unwrap();
    assert!(cfg.server.enable_session_io_weight);
  }

  #[test]
  fn the_local_work_guard_switch_and_the_runner_section_parse() {
    let home = home_with(
      "server:\n  enable_local_work_guard: false\nremote_run:\n  hosts: [build-a, build-b]\n  remote_base: scripts/remote-run\n\
       voice: {}\n",
    );
    let cfg = load(&home).unwrap();
    assert!(!cfg.server.enable_local_work_guard);
    assert_eq!(cfg.remote_run.hosts, ["build-a", "build-b"]);
    assert_eq!(cfg.remote_run.remote_base, "scripts/remote-run");
  }

  #[test]
  fn a_backend_option_without_a_model_reports_its_subject_and_id() {
    let option = BackendOption {
      id: "opencode".to_string(),
      label: "OpenCode".to_string(),
      model: String::new(),
      prompt_overlay: None,
      billing: None,
      backend_type: "opencode".to_string(),
      type_fields: Mapping::new(),
      visible: true,
    };
    assert_eq!(
      option.required_model("backend").unwrap_err(),
      "backend 'opencode' has no default model"
    );
  }

  /// The VALID config with one option and one pool hidden from the pickers.
  const VISIBILITY: &str = "\
server:
  host: 127.0.0.1
  port: 18650
backends:
  pools:
    - {id: pool, label: Pool, rule: rotate, members: [claude-fable], visible: false}
    - {id: shown, label: Shown, rule: rotate, members: [claude-fable]}
  options:
    - id: claude-fable
      label: \"CC · Fable\"
      type: cc-claude
      model: claude-fable-5-1
      visible: false
    - id: codex-fake
      label: Codex
      type: codex
      model: codex-model
voice: {}
";

  #[test]
  fn visible_defaults_to_true_and_the_pickers_drop_the_hidden_entries() {
    let cfg = load(&home_with(VISIBILITY)).unwrap();
    assert!(!cfg.get_backend_option("claude-fable").unwrap().visible);
    assert!(cfg.get_backend_option("codex-fake").unwrap().visible);
    assert!(!cfg.backends.pool("pool").unwrap().visible);
    assert!(cfg.backends.pool("shown").unwrap().visible);
    assert_eq!(
      cfg.backends.picker_entries(),
      vec![
        ("codex-fake".to_string(), "Codex".to_string()),
        ("shown".to_string(), "Shown".to_string())
      ]
    );
    assert!(!cfg.backends.picker_visible("claude-fable"));
    assert!(!cfg.backends.picker_visible("pool"));
    assert!(cfg.backends.picker_visible("shown"));
    // The visibility switch stays a shared field: it never lands in the type's own fields.
    assert!(!cfg.get_backend_option("claude-fable").unwrap().type_fields.contains_key("visible"));
  }

  #[test]
  fn a_config_without_the_field_lists_every_entry_in_the_pickers() {
    let cfg = load(&home_with(VALID)).unwrap();
    assert!(cfg.get_backend_option("claude-fable").unwrap().visible);
    assert!(cfg.backends.pool("pool").unwrap().visible);
    assert_eq!(
      cfg.backends.picker_entries(),
      vec![
        ("claude-fable".to_string(), "CC · Fable".to_string()),
        ("pool".to_string(), "Pool".to_string())
      ]
    );
    assert!(cfg.backends.picker_visible("claude-fable") && cfg.backends.picker_visible("pool"));
  }

  #[test]
  fn a_visible_value_that_is_not_a_boolean_refuses_the_option_and_the_pool() {
    let home = home_with(&VISIBILITY.replace("      visible: false", "      visible: certainly"));
    let error = load(&home).unwrap_err().to_string();
    assert!(
      error.contains("backends.options[0].visible: expected a boolean, got a string"),
      "{error}"
    );

    let home = home_with(&VISIBILITY.replace(
      "members: [claude-fable], visible: false}",
      "members: [claude-fable], visible: [true]}",
    ));
    let error = load(&home).unwrap_err().to_string();
    assert!(
      error.contains("backends.pools[0].visible") && error.contains("expected a boolean"),
      "{error}"
    );
  }

  #[test]
  fn scratch_dir_uses_its_default_and_expands_a_configured_tilde() {
    let home = home_with(VALID);
    let cfg = load(&home).unwrap();
    assert_eq!(cfg.paths.scratch_dir, paths::expanduser("~/scripts"));

    let config_text = format!("{VALID}paths:\n  scratch_dir: ~/synthetic-scripts\n");
    let home = home_with(&config_text);
    let cfg = load(&home).unwrap();
    assert_eq!(cfg.paths.scratch_dir, paths::expanduser("~/synthetic-scripts"));
  }

  #[test]
  fn github_app_token_command_is_optional_and_expands_a_configured_tilde() {
    let cfg = load(&home_with(VALID)).unwrap();
    assert_eq!(cfg.github.app_token_command, None);

    let config_text =
      format!("{VALID}github:\n  app_token_command: ~/synthetic/app-token-command\n");
    let cfg = load(&home_with(&config_text)).unwrap();
    let expected = paths::expanduser("~/synthetic/app-token-command");
    assert_eq!(cfg.github.app_token_command.as_deref(), Some(expected.as_str()));

    let home = home_with(&format!("{VALID}github:\n  bogus: x\n"));
    let error = load(&home).unwrap_err().to_string();
    assert!(error.contains("invalid config key github.bogus"), "{error}");
  }

  #[test]
  fn github_user_token_command_is_optional_and_expands_a_configured_tilde() {
    let cfg = load(&home_with(VALID)).unwrap();
    assert_eq!(cfg.github.user_token_command, None);

    let config_text =
      format!("{VALID}github:\n  user_token_command: ~/synthetic/user-token-command\n");
    let cfg = load(&home_with(&config_text)).unwrap();
    let expected = paths::expanduser("~/synthetic/user-token-command");
    assert_eq!(cfg.github.user_token_command.as_deref(), Some(expected.as_str()));
  }

  #[test]
  fn an_unknown_top_level_key_is_named() {
    let home = home_with("bogus: 1\nserver: {}\nother_key: x\n");
    let error = load(&home).unwrap_err().to_string();
    assert!(error.starts_with("unknown config key(s) 'bogus', 'other_key';"), "{error}");
  }

  #[test]
  fn removed_voice_legacy_keys_are_unknown_top_level_keys() {
    for key in ["voice_engine", "voice_model_id"] {
      let home = home_with(&format!("{key}: synthetic\n"));
      let error = load(&home).unwrap_err().to_string();
      assert!(error.starts_with("unknown config key(s)"), "{error}");
      assert!(error.contains(key), "{error}");
    }
  }

  #[test]
  fn an_unknown_nested_key_and_a_wrong_type_name_the_key() {
    let home = home_with("server:\n  bogus: 1\n");
    let error = load(&home).unwrap_err().to_string();
    assert!(error.contains("invalid config key server") && error.contains("bogus"), "{error}");
    let home = home_with("server:\n  port: not-a-port\n");
    let error = load(&home).unwrap_err().to_string();
    assert!(error.contains("invalid config key server.port"), "{error}");
  }

  #[test]
  fn retired_keys_name_their_new_location() {
    let home = home_with("server_port: 1\ncharliebot_access_key: k\n");
    let error = load(&home).unwrap_err().to_string();
    assert!(
      error.ends_with("still uses retired top-level keys; move each one:\n  server_port -> server.port\n  charliebot_access_key -> credentials.yaml charliebot.access_key"),
      "{error}"
    );
  }

  #[test]
  fn backend_entries_need_a_registered_type_and_a_model() {
    let home = home_with("backends:\n  options:\n    - {id: x, label: X, type: nope, model: m}\n");
    let error = load(&home).unwrap_err().to_string();
    assert!(error.contains("backend type 'nope' is not registered"), "{error}");
    let home = home_with("backends:\n  options:\n    - {id: x, label: X, type: codex}\n");
    let error = load(&home).unwrap_err().to_string();
    assert!(error.ends_with("backend 'x' (type 'codex') requires 'model'"), "{error}");
  }

  #[test]
  fn routing_command_is_optional_and_rejects_extra_fields() {
    let home = home_with("backends:\n  routing:\n    command: [synthetic-router, --rank]\n");
    let cfg = load(&home).unwrap();
    assert_eq!(cfg.backends.routing.as_ref().unwrap().command, ["synthetic-router", "--rank"]);

    let absent = load(&home_with("backends: {}\n")).unwrap();
    assert!(absent.backends.routing.is_none());

    let home =
      home_with("backends:\n  routing:\n    command: [synthetic-router]\n    extra: refused\n");
    let error = load(&home).unwrap_err().to_string();
    assert!(error.contains("backends.routing.extra") && error.contains("unknown field"), "{error}");
  }

  #[test]
  fn a_leftover_strong_key_is_refused_by_name() {
    let home = home_with(
      "backends:\n  strong: synthetic-strong\n  options:\n    - {id: synthetic-strong, label: S, type: codex, model: m}\n",
    );
    let error = load(&home).unwrap_err().to_string();
    assert!(
      error.contains("invalid config key backends.strong") && error.contains("unknown field"),
      "{error}"
    );
  }

  #[test]
  fn a_recorded_member_is_shown_only_while_its_pool_lists_it() {
    let home = home_with(VALID);
    let cfg = load(&home).unwrap();
    assert_eq!(cfg.backends.display_pool_member("pool", "claude-fable"), Some("claude-fable"));
    // A member the pool no longer lists, a single option, and a removed pool each show no member, with no error.
    assert_eq!(cfg.backends.display_pool_member("pool", "retired"), None);
    assert_eq!(cfg.backends.display_pool_member("claude-fable", "claude-fable"), None);
    assert_eq!(cfg.backends.display_pool_member("removed", "claude-fable"), None);
  }

  fn member_ids(pool: &PoolConfig) -> Vec<&str> {
    pool.members.iter().map(|member| member.backend.as_str()).collect()
  }

  #[test]
  fn a_session_model_label_names_the_pool_and_the_member_it_lists() {
    let home = home_with(VALID);
    let cfg = load(&home).unwrap();
    assert_eq!(
      cfg.backends.session_model_label("pool", "claude-fable", LabelStyle::Full),
      "Pool → CC · Fable"
    );
    assert_eq!(
      cfg.backends.session_model_label("pool", "claude-fable", LabelStyle::Compact),
      "Pool → Fable"
    );
    // A member the pool no longer lists, and a pool with no member, read the pool label alone.
    assert_eq!(cfg.backends.session_model_label("pool", "retired", LabelStyle::Full), "Pool");
    assert_eq!(cfg.backends.session_model_label("pool", "", LabelStyle::Compact), "Pool");
    // One option reads its own label, and an id no entry holds reads itself.
    assert_eq!(
      cfg.backends.session_model_label("claude-fable", "", LabelStyle::Full),
      "CC · Fable"
    );
    assert_eq!(cfg.backends.session_model_label("claude-fable", "", LabelStyle::Compact), "Fable");
    assert_eq!(cfg.backends.session_model_label("removed", "", LabelStyle::Full), "removed");
  }

  #[test]
  fn the_label_table_holds_each_pool_member_and_each_option() {
    let home = home_with(VALID);
    let cfg = load(&home).unwrap();
    let labels = cfg.backends.session_labels();
    assert_eq!(labels["pool"][""], ["Pool".to_string(), "Pool".to_string()]);
    assert_eq!(
      labels["pool"]["claude-fable"],
      ["Pool → CC · Fable".to_string(), "Pool → Fable".to_string()]
    );
    assert_eq!(labels["claude-fable"][""], ["CC · Fable".to_string(), "Fable".to_string()]);
    assert_eq!(labels.len(), 2, "one entry per pool and per option");
  }

  const TWO_OPTIONS: &str = concat!(
    "backends:\n  options:\n",
    "    - {id: a, label: A, type: codex, model: m}\n",
    "    - {id: b, label: B, type: codex, model: m}\n",
  );

  #[test]
  fn fallback_only_accepts_distinct_options() {
    let config = |extra: &str| {
      load(&home_with(&format!(
        "{TWO_OPTIONS}  pools:\n    - {{id: p, label: P, rule: rotate, members: [a]{extra}}}\n"
      )))
    };
    let plain = config("").unwrap();
    for rule in ["priority", "ordered"] {
      let options = TWO_BILLED_OPTIONS.replace(", billing: payg", "");
      let home = home_with(&format!(
        "{options}  pools:\n    - {{id: p, label: P, rule: {rule}, members: [a], fallback: [b]}}\n"
      ));
      let error = load(&home).unwrap_err().to_string();
      assert!(error.contains("fallback[0]") && error.contains("no billing"), "{error}");
    }
    assert!(plain.backends.pools[0].fallback.is_empty());
    assert!(plain.backends.pools[0].dump_json().get("fallback").is_none());
    let cfg = config(", fallback: [b]").unwrap();
    assert_eq!(cfg.backends.pools[0].dump_json()["fallback"], serde_json::json!(["b"]));
    for invalid in ["missing", "p", "a", "b, b"] {
      assert!(
        config(&format!(", fallback: [{invalid}]")).unwrap_err().to_string().contains("fallback")
      );
    }
  }

  const TWO_BILLED_OPTIONS: &str = concat!(
    "backends:\n  options:\n",
    "    - {id: a, label: A, type: codex, model: m, billing: subscription}\n",
    "    - {id: b, label: B, type: codex, model: m, billing: payg}\n",
  );

  fn billing_of(cfg: &CharlieBotConfig, id: &str) -> Option<PoolBilling> {
    cfg.get_backend_option(id).and_then(|option| option.billing)
  }

  #[test]
  fn the_retired_keys_fail_loading_naming_the_pools_form() {
    let home = home_with(&format!("{TWO_OPTIONS}  pool: [a]\n"));
    let error = load(&home).unwrap_err().to_string();
    assert!(
      error.contains("backends.pool")
        && error.contains("backends.pools")
        && error.contains("backends.calls"),
      "{error}"
    );

    let home = home_with(&format!(
      "{TWO_OPTIONS}  auto:\n    label: Auto\n    members:\n      - {{backend: a, billing: subscription}}\n"
    ));
    let error = load(&home).unwrap_err().to_string();
    assert!(
      error.contains("backends.auto")
        && error.contains("backends.pools")
        && error.contains("backends.calls"),
      "{error}"
    );
  }

  #[test]
  fn the_named_form_parses_pools_rules_and_call_targets() {
    let home = home_with(
      &[
        TWO_BILLED_OPTIONS,
        concat!(
          "  pools:\n",
          "    - {id: auto, label: Auto, rule: priority, members: [a, b]}\n",
          "    - {id: light, label: Light, rule: rotate, members: [b, a, b]}\n",
          "  calls:\n",
          "    worker: session\n",
          "    verify: light\n",
          "    thread: auto\n",
          "    new_session: a\n",
        ),
      ]
      .concat(),
    );
    let cfg = load(&home).unwrap();
    assert_eq!(
      cfg.backends.pools.iter().map(|pool| pool.id.as_str()).collect::<Vec<_>>(),
      ["auto", "light"]
    );
    assert_eq!(member_ids(cfg.backends.pool("auto").unwrap()), ["a", "b"]);
    assert_eq!(member_ids(cfg.backends.pool("light").unwrap()), ["b", "a", "b"]);
    assert_eq!(billing_of(&cfg, "a"), Some(PoolBilling::Subscription));
    assert_eq!(billing_of(&cfg, "b"), Some(PoolBilling::Payg));
    assert_eq!(cfg.backends.calls.get(CallClass::Worker), Some(&CallTarget::Session));
    assert_eq!(
      cfg.backends.calls.get(CallClass::Verify),
      Some(&CallTarget::Backend("light".to_string()))
    );
    assert_eq!(
      cfg.backends.calls.get(CallClass::NewSession),
      Some(&CallTarget::Backend("a".to_string()))
    );
    assert_eq!(cfg.backends.calls.get(CallClass::Probe), None, "an unset key stays unset");
  }

  #[test]
  fn a_pool_member_that_is_a_pool_id_fails_loading() {
    let home = home_with(
      &[
        TWO_BILLED_OPTIONS,
        concat!(
          "  pools:\n",
          "    - {id: auto, label: Auto, rule: priority, members: [a]}\n",
          "    - {id: light, label: Light, rule: rotate, members: [auto]}\n",
        ),
      ]
      .concat(),
    );
    let error = load(&home).unwrap_err().to_string();
    assert!(
      error.contains("backends.pools[1].members[0]: 'auto' is a pool; a pool member must be a backends.options id"),
      "{error}"
    );
  }

  #[test]
  fn ordered_pools_require_distinct_billed_options() {
    let config = |options: &str, members: &str| {
      home_with(&format!(
        "{options}  pools:\n    - {{id: p, label: P, rule: ordered, members: [{members}]}}\n"
      ))
    };
    load(&config(TWO_BILLED_OPTIONS, "a, b")).unwrap();
    for (options, members, reason) in
      [(TWO_OPTIONS, "a", "no billing"), (TWO_BILLED_OPTIONS, "a, a", "appears twice")]
    {
      let error = load(&config(options, members)).unwrap_err().to_string();
      assert!(error.contains("ordered") && error.contains(reason), "{error}");
    }
  }

  #[test]
  fn a_priority_member_whose_option_has_no_billing_fails_naming_the_pool_and_option() {
    let home = home_with(&format!(
      "{TWO_OPTIONS}  pools:\n    - {{id: auto, label: Auto, rule: priority, members: [a]}}\n"
    ));
    let error = load(&home).unwrap_err().to_string();
    assert!(
      error.contains(
        "backends.pools[0].members[0]: backend 'a' has no billing; priority pool 'auto' needs billing: subscription or \
         payg"
      ),
      "{error}"
    );
  }

  #[test]
  fn each_call_key_refuses_an_unknown_value_an_unknown_key_and_a_session_it_does_not_allow() {
    for (fragment, expected) in [
      (
        "  calls:\n    worker: ghost\n",
        "backend 'ghost' is not a backends.options or backends.pools id; valid ids: ['a', 'b']",
      ),
      ("  calls:\n    speculate: a\n", "backends.calls.speculate: unknown call class"),
      ("  calls:\n    probe: session\n", "backends.calls.probe: 'session' is allowed only on"),
      (
        "  calls:\n    new_session: session\n",
        "backends.calls.new_session: 'session' is allowed only on",
      ),
      ("  calls:\n    worker:\n", "backends.calls.worker: expected a model or pool id, got null"),
    ] {
      let error = load(&home_with(&format!("{TWO_OPTIONS}{fragment}"))).unwrap_err().to_string();
      assert!(error.contains(expected), "{expected}: {error}");
    }
  }

  const CALL_SHAPES: &str = concat!(
    "backends:\n  options:\n",
    "    - {id: claude, label: C, type: cc-claude, model: claude-sonnet-5-5}\n",
    "    - {id: plain, label: P, type: codex, model: m}\n",
    "    - {id: gateway, label: G, type: codex, model: m, api_base: 'https://gateway.test', credential: gw}\n",
    "  pools:\n    - {id: pool, label: Pool, rule: rotate, members: [plain, gateway]}\n",
  );

  fn call_shape_refusal(class: &str, target: &str) -> Option<String> {
    let home = home_with(&format!("{CALL_SHAPES}  calls:\n    {class}: {target}\n"));
    load(&home).err().map(|error| error.to_string())
  }

  #[test]
  fn each_new_call_class_accepts_its_shape_and_refuses_the_others_naming_its_key() {
    for target in ["plain", "pool", "gateway"] {
      assert_eq!(
        call_shape_refusal("improve_review", target),
        None,
        "improve_review takes an option or a pool"
      );
    }
    assert_eq!(call_shape_refusal("compaction", "claude"), None);
    for target in ["plain", "pool"] {
      let error = call_shape_refusal("compaction", target)
        .expect("compaction refuses a non-cc-claude option or a pool");
      assert!(error.contains("backends.calls.compaction"), "{error}");
    }
    assert_eq!(
      call_shape_refusal("web_search", "gateway"),
      None,
      "web_search takes an option with api_base and credential"
    );
    for target in ["plain", "pool"] {
      let error = call_shape_refusal("web_search", target).expect("refused");
      assert!(error.contains("backends.calls.web_search"), "{error}");
    }
    for target in ["plain", "pool", "gateway"] {
      assert_eq!(call_shape_refusal("judge", target), None, "judge takes an option or a pool");
    }
    let error = call_shape_refusal("judge", "ghost").expect("judge refuses an unknown id");
    assert!(
      error.contains("backend 'ghost' is not a backends.options or backends.pools id"),
      "{error}"
    );
  }

  #[test]
  fn a_call_class_key_is_read_from_its_name_and_an_unset_one_stays_unset() {
    assert_eq!(CallClass::from_key("improve_review"), Some(CallClass::ImproveReview));
    assert_eq!(CallClass::from_key("judge"), Some(CallClass::Judge));
    assert_eq!(CallClass::from_key("speculate"), None);
    let cfg = load(&home_with(&format!("{CALL_SHAPES}  calls:\n    judge: gateway\n"))).unwrap();
    assert_eq!(
      cfg.backends.calls.get(CallClass::Judge),
      Some(&CallTarget::Backend("gateway".to_string()))
    );
    assert_eq!(cfg.backends.calls.get(CallClass::Compaction), None, "an unset key stays unset");
  }

  #[test]
  fn an_option_record_parses_back_to_the_same_option_and_holds_no_key() {
    let cfg = load(&home_with(CALL_SHAPES)).unwrap();
    for option in &cfg.backends.options {
      let record = Value::Mapping(option.record());
      let parsed = parse_backend_record(&record, &["cc-claude", "codex"]).unwrap();
      assert_eq!(&parsed, option, "{} round-trips through its record", option.id);
    }
    let gateway = cfg.get_backend_option("gateway").unwrap().record();
    assert_eq!(
      gateway.get("credential").and_then(Value::as_str),
      Some("gw"),
      "the record names the credential"
    );
  }

  #[test]
  fn backend_id_validity_accepts_models_and_pools_and_returns_one_sorted_error() {
    let cfg = load(&home_with(&format!(
      "{TWO_OPTIONS}  pools:\n    - {{id: auto, label: Auto, rule: rotate, members: [b]}}\n"
    )))
    .unwrap();

    assert_eq!(cfg.backends.check_backend_id("a"), Ok(()));
    assert_eq!(cfg.backends.check_backend_id("auto"), Ok(()));
    assert_eq!(
      cfg.backends.check_backend_id("missing"),
      Err(
        "backend 'missing' is not a backends.options or backends.pools id; valid ids: ['a', 'auto', 'b']".to_string()
      )
    );
  }

  #[test]
  fn each_malformed_pool_entry_refuses_by_name() {
    for (options, fragment, expected) in [
      (
        TWO_OPTIONS,
        "  pools:\n    - {id: p, label: P, rule: weekly, members: [a]}\n",
        "backends.pools[0].rule: unknown variant",
      ),
      (
        TWO_OPTIONS,
        "  pools:\n    - {id: p, label: P, rule: priority, members: [{backend: a, billing: payg}]}\n",
        "backends.pools[0].members[0]: a pool member is a backends.options id, got a mapping",
      ),
      (
        TWO_OPTIONS,
        "  pools:\n    - {id: p, label: P, rule: rotate, members: []}\n",
        "backends.pools[0].members lists no member",
      ),
      (
        TWO_BILLED_OPTIONS,
        "  pools:\n    - {id: p, label: P, rule: priority, members: [a, a]}\n",
        "backends.pools[0].members[1]: backend 'a' appears twice",
      ),
      (
        TWO_OPTIONS,
        "  pools:\n    - {id: p, label: P, rule: rotate, members: [ghost]}\n",
        "backends.pools[0].members[0]: backend 'ghost' is not a backends.options id",
      ),
      (
        TWO_OPTIONS,
        "  pools:\n    - {id: a, label: P, rule: rotate, members: [a]}\n",
        "id 'a' is already a backends.options id",
      ),
      (
        TWO_OPTIONS,
        "  pools:\n    - {id: session, label: P, rule: rotate, members: [a]}\n",
        "id 'session' is reserved",
      ),
      (
        TWO_OPTIONS,
        "  pools:\n    - {id: p, label: P, rule: rotate, members: [a]}\n    - {id: p, label: P, \
         rule: rotate, members: [a]}\n",
        "backends.pools[1]: id 'p' is already another pool id",
      ),
    ] {
      let error = load(&home_with(&format!("{options}{fragment}"))).unwrap_err().to_string();
      assert!(error.contains(expected), "{expected}: {error}");
    }
  }

  #[test]
  fn require_backends_refuses_a_config_with_no_option() {
    let empty = load(&home_with("")).unwrap();
    assert!(
      require_backends(&empty)
        .unwrap_err()
        .to_string()
        .starts_with("config.yaml: backends.options lists no backend")
    );
  }

  #[test]
  fn require_backends_refuses_a_config_without_a_new_session_target_and_names_the_key() {
    let options_only = "backends:\n  options:\n    - {id: claude-fable, label: F, type: cc-claude, model: claude-fable-5-1}\n";
    let cfg = load(&home_with(options_only)).unwrap();
    let error = require_backends(&cfg).unwrap_err().to_string();
    assert!(error.contains("backends.calls.new_session"), "{error}");
  }

  #[test]
  fn require_backends_keeps_compaction_and_web_search_optional() {
    let cfg =
      load(&home_with(&format!("{CALL_SHAPES}  calls:\n    new_session: claude\n"))).unwrap();
    require_backends(&cfg).unwrap();
    assert!(cfg.backends.call_option(CallClass::Compaction).is_none());
    assert!(cfg.backends.call_option(CallClass::WebSearch).is_none());
  }

  /// The option entries and `calls` keys that name the call targets of the live config: new sessions on the first
  /// option, compaction on the `claude-sonnet-5` model, web search on Google's REST base with the `gemini` credential,
  /// and the improve review on `claude-code-deepseek-flash`.
  #[test]
  fn the_call_entries_name_their_targets() {
    let home = home_with(concat!(
      "backends:\n  options:\n",
      "    - {id: claude-opus-5, label: O, type: cc-claude, model: claude-opus-5-5}\n",
      "    - {id: claude-sonnet-compaction, label: S, type: cc-claude, model: claude-sonnet-5}\n",
      "    - {id: claude-code-gemini-search, label: W, type: cc-openai-compatible, model: gemini-4-hydrogen, ",
      "api_base: 'https://generativelanguage.googleapis.com/v1beta', credential: gemini}\n",
      "    - {id: claude-code-deepseek-flash, label: Review, type: cc-anthropic-compatible, ",
      "model: deepseek-flash, api_base: 'https://gateway.test', credential: gw, effort: high}\n",
      "  calls:\n    new_session: claude-opus-5\n    compaction: claude-sonnet-compaction\n",
      "    web_search: claude-code-gemini-search\n    improve_review: claude-code-deepseek-flash\n",
    ));
    let schema = ConfigSchema {
      sections: Vec::new(),
      legacy_keys: Vec::new(),
      backend_types: vec!["cc-claude", "cc-openai-compatible", "cc-anthropic-compatible"],
    };
    let cfg = load_config(home.path(), &schema).unwrap();
    require_backends(&cfg).unwrap();
    assert_eq!(cfg.backends.new_session_backend().as_deref(), Some("claude-opus-5"));
    assert_eq!(
      cfg.backends.call_option(CallClass::Compaction).map(|option| option.model.as_str()),
      Some("claude-sonnet-5")
    );
    let search = cfg.backends.call_option(CallClass::WebSearch).expect("web search is on");
    assert_eq!(search.model, "gemini-4-hydrogen");
    assert_eq!(
      search.type_fields.get("api_base").and_then(|value| value.as_str()),
      Some("https://generativelanguage.googleapis.com/v1beta")
    );
    assert_eq!(
      search.type_fields.get("credential").and_then(|value| value.as_str()),
      Some("gemini")
    );
    assert_eq!(
      cfg.backends.calls.get(CallClass::ImproveReview),
      Some(&CallTarget::Backend("claude-code-deepseek-flash".to_string()))
    );
    let review = cfg.get_backend_option("claude-code-deepseek-flash").expect("the review option");
    assert_eq!(review.model, "deepseek-flash");
    assert_eq!(
      review.type_fields.get("api_base").and_then(|value| value.as_str()),
      Some("https://gateway.test")
    );
    assert_eq!(review.type_fields.get("credential").and_then(|value| value.as_str()), Some("gw"));
  }

  #[test]
  fn a_yaml_file_directly_under_config_d_is_refused() {
    let home = home_with(VALID);
    std::fs::create_dir(home.path().join("config.d")).unwrap();
    std::fs::write(home.path().join("config.d/stray.yaml"), "a: 1").unwrap();
    let error = load(&home).unwrap_err().to_string();
    assert!(error.contains("stray.yaml is not a config location"), "{error}");
  }

  #[test]
  fn a_config_yaml_that_sets_the_home_is_refused() {
    let home = home_with("charliebot_home: /tmp/elsewhere\n");
    let error = load(&home).unwrap_err().to_string();
    assert!(
      error.contains("sets 'charliebot_home'") && error.contains("CHARLIEBOT_HOME"),
      "{error}"
    );
  }

  #[test]
  fn a_config_loads_from_the_selected_home() {
    let home = home_with("server:\n  port: 19999\n");
    let selected = crate::home::resolve_home(home.path().to_str().unwrap()).unwrap();
    let cfg = load_config(&selected, &test_schema()).unwrap();
    assert_eq!(cfg.charliebot_home, selected);
    assert_eq!(cfg.server.port, 19999);
    assert_eq!(cfg.sessions_dir(), selected.join("sessions"));
  }
}
