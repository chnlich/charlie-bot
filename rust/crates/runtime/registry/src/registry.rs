//! The registry value and the typed contracts whose registrations it owns.

use std::any::{Any, TypeId, type_name};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::Duration;

use anyhow::bail;
use axum::Router;
use axum::extract::ws::WebSocketUpgrade;
use axum::http::request::Parts;
use axum::response::Response;
use charliebot_core::RepoRoot;
use charliebot_core::config::{BackendOption, CharlieBotConfig, ConfigError, ConfigSchema, ConfigSection, OptionField};
use charliebot_core::credentials::Credentials;
use charliebot_core::hot_reload::HotReload;
use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, MetadataSlotValidator};
use charliebot_core::paths;
use charliebot_store::metadata::{SessionMetadata, TaskSpec, ThreadMetadata, UtcDateTime};
use charliebot_store::run_records::RunKind;
use charliebot_store::{SharedChatEvent, Store};
use futures_util::future::{BoxFuture, Shared};
use serde_json::{Map, Value};
use tokio::io::AsyncWrite;
use tokio::sync::watch;

use crate::account_usage::AccountProvider;
pub use crate::child_env::Env;
use crate::draft::DraftPlatformFactory;
use crate::host_row::{Finding, HostLoginRow, RowState};
use crate::lost_turn::LostTurn;
use crate::member_failure::MemberFailure;
use crate::route_claims::RouteClaims;
use crate::sequence::{SequenceBinding, SequenceController};
use crate::sidebar::SidebarContribution;
use crate::startup_stop::StartupStop;
use crate::taste_hooks::{PageForksReader, TasteHooks};
use crate::turn::{CheckResult, TurnInput};
use crate::usage::{QuotaAccount, SourceSweep, SweepScope, UsageSource};
/// A package's `register` function: the package's contributions, made through the registry's typed methods.
pub type RegisterFn = fn(&mut Registry) -> Result<(), RegistryError>;

/// A registration that fails startup. The message names the
/// package whose `register` made the registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryError {
  pub package: &'static str,
  pub message: String,
}

impl fmt::Display for RegistryError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "registering {}: {}", self.package, self.message)
  }
}

impl std::error::Error for RegistryError {}

/// One `register` step's result, a failure reported as `package`'s with the whole anyhow chain as the message. A step
/// that fails outside the registry — reading the host, opening a database — reaches the startup error this way.
pub fn registration_step<T>(package: &'static str, step: anyhow::Result<T>) -> Result<T, RegistryError> {
  step.map_err(|error| RegistryError { package, message: format!("{error:#}") })
}

/// One registration and the package that made it.
struct Entry<T> {
  key: &'static str,
  package: &'static str,
  value: T,
}

/// The registrations of one hook kind, in registration order. A name is unique within its kind.
pub(crate) struct Ledger<T> {
  /// The hook kind as an error message names it.
  kind: &'static str,
  entries: Vec<Entry<T>>,
}

impl<T> Ledger<T> {
  pub(crate) fn new(kind: &'static str) -> Ledger<T> {
    Ledger { kind, entries: Vec::new() }
  }

  /// The addition of a registration; a name that another registration of this kind holds fails with that package named.
  pub(crate) fn insert(&mut self, package: &'static str, key: &'static str, value: T) -> Result<(), RegistryError> {
    if let Some(existing) = self.entries.iter().find(|entry| entry.key == key) {
      return Err(RegistryError {
        package,
        message: format!("{} {key:?} is already registered by {}", self.kind, existing.package),
      });
    }
    self.entries.push(Entry { key, package, value });
    Ok(())
  }

  /// The addition of the one registration this kind allows; a second one fails with the first one's package named.
  pub(crate) fn insert_single(
    &mut self,
    package: &'static str,
    key: &'static str,
    value: T,
  ) -> Result<(), RegistryError> {
    if let Some(existing) = self.entries.first() {
      return Err(RegistryError {
        package,
        message: format!("the {} is already registered by {}", self.kind, existing.package),
      });
    }
    self.insert(package, key, value)
  }

  pub(crate) fn get(&self, key: &str) -> Option<&T> {
    self.entries.iter().find(|entry| entry.key == key).map(|entry| &entry.value)
  }

  /// Every value with its name, in registration order.
  pub(crate) fn pairs(&self) -> impl Iterator<Item = (&'static str, &T)> {
    self.entries.iter().map(|entry| (entry.key, &entry.value))
  }

  pub(crate) fn values(&self) -> impl Iterator<Item = &T> {
    self.entries.iter().map(|entry| &entry.value)
  }
}

fn append_ledger_inventory<T>(inventory: &mut Vec<String>, ledger: &Ledger<T>) {
  for entry in &ledger.entries {
    inventory.push(format!("{}\t{}\t{}", ledger.kind, entry.package, entry.key));
  }
}

/// What the registered packages contribute. Built at startup by [`Registry::register_package`] calls, then
/// shared read-only (`Arc<Registry>`); nothing registers after startup.
pub struct Registry {
  /// The package whose `register` is running. A registration outside one fails.
  pub(crate) current: Option<&'static str>,
  /// Every registered package in registration order. Each package's static files and templates join the pages.
  pub(crate) page_packages: Vec<&'static str>,
  pub(crate) routers: Vec<RouterRegistration>,
  pub(crate) websocket_routes: Ledger<WebSocketHandler>,
  pub(crate) services: Ledger<Arc<dyn Service>>,
  pub(crate) file_views: Ledger<Arc<dyn FileView>>,
  pub(crate) startup_checks: Ledger<StartupCheckFn>,
  pub(crate) config_checks: Ledger<CheckFn>,
  pub(crate) config_sections: Ledger<ConfigSection>,
  /// Every retired top-level key that packages registered, keyed by the retired name: the keys of
  /// registered sections and the keys registered on their own.
  pub(crate) config_legacy_keys: Ledger<&'static str>,
  pub(crate) diff_roots: Ledger<DiffRootFn>,
  pub(crate) template_globals: Ledger<TemplateGlobalRegistration>,
  pub(crate) home_cards: Vec<HomeCard>,
  pub(crate) scheduled_handlers: Ledger<ScheduledHandlerFn>,
  pub(crate) must_scheduled_handlers: Ledger<()>,
  pub(crate) metadata_slots: Vec<MetadataSlot>,
  pub(crate) metadata_slot_validators: Vec<(&'static str, MetadataFile, MetadataSlotValidator)>,
  pub(crate) turn_contributions: Ledger<Arc<dyn TurnContribution>>,
  pub(crate) sidebar_contributions: Ledger<Arc<dyn SidebarContribution>>,
  pub(crate) usage_sources: Ledger<UsageSource>,
  /// Backend type name to the usage source its usage is attributed to.
  pub(crate) usage_attributions: Ledger<&'static str>,
  pub(crate) backend_types: Ledger<BackendTypeRegistration>,
  /// Each backend type's `backends.options[]` field schema, keyed by the type name: what
  /// `charliebot config get backends` renders beside the shared option fields.
  pub(crate) option_schemas: Ledger<&'static [OptionField]>,
  pub(crate) child_envs: Ledger<ChildEnvFn>,
  pub(crate) reading_limits: Ledger<ReadingLimitsFn>,
  pub(crate) backend_reading_limits: Vec<BackendReadingLimitsRegistration>,
  pub(crate) usage_resolvers: Ledger<UsageResolverConstructor>,
  /// Each backend type's quota reading, keyed by the type name: what the Auto set selects on.
  /// Each backend type's account provider, keyed by the type name: the logins, quota buckets and live usage of the
  /// type's personal-subscription accounts.
  pub(crate) account_providers: Ledger<Arc<dyn AccountProvider>>,
  pub(crate) sequence_controllers: Ledger<Arc<dyn SequenceController>>,
  /// Each platform's draft support, keyed by the platform name its drafts carry.
  pub(crate) draft_platforms: Ledger<DraftPlatformFactory>,
  /// The one reader of a session's plan registry, which `features/artifacts` registers.
  pub(crate) plan_registry: Ledger<PlanRegistryFn>,
  /// The one reader of the derived Waiting on you items, which `features/cron` registers. Its rows have the open
  /// items' shape, and `features/web_reply` reads them through the registry.
  pub(crate) derived_waiting_items: Ledger<OpenWaitingItemsFn>,
  /// The one reader of the host login records, which `features/host_auth` registers.
  pub(crate) host_logins: Ledger<HostLoginsFn>,
  /// The one probe of a host, which `features/host_auth` registers.
  pub(crate) host_probes: Ledger<HostProbeFn>,
  /// The one set of host row readers, which `features/host_auth` registers.
  pub(crate) host_rows: Ledger<HostRowReaders>,
  /// The one set of sudo request readers, which `features/host_auth` registers.
  pub(crate) sudo_requests: Ledger<SudoRequestReaders>,
  /// The one set of readers that a bound delegate reads a scheduled task through, which `features/cron` registers.
  pub(crate) bound_rounds: Ledger<BoundRoundReaders>,
  /// The one owner of a turn's lost scheduled-trigger inputs, which `features/cron` registers.
  pub(crate) lost_triggers: Ledger<LostTriggerFn>,
  /// The one reader of the sessions that hold a next fire through a bound scheduled task, which `features/cron`
  /// registers and `features/web_reply` reads for the pending-wake check.
  pub(crate) bound_next_fire: Ledger<BoundNextFireFn>,
  /// The one fork-assertion runner of a page, which `features/artifacts` registers.
  pub(crate) fork_assertions: Ledger<ForkAssertionsFn>,
  /// The one set of taste hooks, which `features/taste` registers.
  pub(crate) taste_hooks: Ledger<Arc<dyn TasteHooks>>,
  /// The one page-forks reader, which `features/artifacts` registers.
  pub(crate) page_forks: Ledger<Arc<dyn PageForksReader>>,
  /// The one page-genre reader, which `features/artifacts` registers.
  pub(crate) page_genre: Ledger<PageGenreFn>,
  /// The one runner that DMs a user, which `features/chat_threads` (the Slack platform) registers.
  pub(crate) user_dm: Ledger<UserDmFn>,
  /// The one runner that DMs the host owner, which `features/chat_threads` (the Slack platform) registers.
  pub(crate) owner_dm: Ledger<OwnerDmFn>,
  /// The one worktree remover, which `runtime.tasks` registers.
  pub(crate) worktree_removals: Ledger<WorktreeRemovalFn>,
  /// The lifecycle of a backend type that registered none: one process per run.
  pub(crate) default_lifecycle: Arc<dyn BackendLifecycle>,
  pub(crate) default_lifecycle_name: &'static str,
  pub(crate) pre_recovery_steps: Ledger<StepFn>,
  pub(crate) recovery_steps: Ledger<StepFn>,
  pub(crate) trigger_step: Ledger<StepFn>,
  pub(crate) let_go_steps: Ledger<StepFn>,
  /// The server's feature context, bound before the lifespan starts. Cron sequence controllers read it through this
  /// `Weak` link, so the registry and store do not form a strong cycle that keeps the context alive.
  pub(crate) feature_context: OnceLock<Weak<FeatureContext>>,
}

impl Registry {
  /// Each registration as `<kind>\t<package>\t<key>`, in table and registration order.
  pub fn inventory(&self) -> Vec<String> {
    let Registry {
      current: _,
      page_packages,
      routers,
      websocket_routes,
      services,
      file_views,
      startup_checks,
      config_checks,
      config_sections,
      config_legacy_keys,
      diff_roots,
      template_globals,
      home_cards,
      scheduled_handlers,
      must_scheduled_handlers,
      metadata_slots,
      metadata_slot_validators,
      turn_contributions,
      sidebar_contributions,
      usage_sources,
      usage_attributions,
      backend_types,
      option_schemas,
      child_envs,
      reading_limits,
      backend_reading_limits,
      usage_resolvers,
      account_providers,
      sequence_controllers,
      draft_platforms,
      plan_registry,
      derived_waiting_items,
      host_logins,
      host_probes,
      host_rows,
      sudo_requests,
      bound_rounds,
      lost_triggers,
      bound_next_fire,
      fork_assertions,
      taste_hooks,
      page_forks,
      page_genre,
      user_dm,
      owner_dm,
      worktree_removals,
      default_lifecycle: _,
      default_lifecycle_name,
      pre_recovery_steps,
      recovery_steps,
      trigger_step,
      let_go_steps,
      feature_context: _,
    } = self;

    let mut inventory = Vec::new();
    for &package in page_packages {
      inventory.push(format!("page_packages\t{package}\t{package}"));
    }
    for router in routers {
      inventory.push(format!("routers\t{}\t{}", router.package, router.package));
    }
    append_ledger_inventory(&mut inventory, websocket_routes);
    append_ledger_inventory(&mut inventory, services);
    append_ledger_inventory(&mut inventory, file_views);
    append_ledger_inventory(&mut inventory, startup_checks);
    append_ledger_inventory(&mut inventory, config_checks);
    append_ledger_inventory(&mut inventory, config_sections);
    append_ledger_inventory(&mut inventory, config_legacy_keys);
    append_ledger_inventory(&mut inventory, diff_roots);
    append_ledger_inventory(&mut inventory, template_globals);
    for card in home_cards {
      inventory.push(format!("home_cards\t-\t{}", card.name));
    }
    append_ledger_inventory(&mut inventory, scheduled_handlers);
    append_ledger_inventory(&mut inventory, must_scheduled_handlers);
    for slot in metadata_slots {
      inventory.push(format!("metadata_slots\t-\t{}:{:?}", slot.owner, slot.on));
    }
    for &(owner, on, _) in metadata_slot_validators {
      inventory.push(format!("metadata_slot_validators\t-\t{owner}:{on:?}"));
    }
    append_ledger_inventory(&mut inventory, turn_contributions);
    append_ledger_inventory(&mut inventory, sidebar_contributions);
    append_ledger_inventory(&mut inventory, usage_sources);
    append_ledger_inventory(&mut inventory, usage_attributions);
    append_ledger_inventory(&mut inventory, backend_types);
    append_ledger_inventory(&mut inventory, option_schemas);
    append_ledger_inventory(&mut inventory, child_envs);
    append_ledger_inventory(&mut inventory, reading_limits);
    for registration in backend_reading_limits {
      inventory.push(format!(
        "backend_reading_limits\t{}\t{}:{}",
        registration.package, registration.backend_type, registration.reading_kind
      ));
    }
    append_ledger_inventory(&mut inventory, usage_resolvers);
    append_ledger_inventory(&mut inventory, account_providers);
    append_ledger_inventory(&mut inventory, sequence_controllers);
    append_ledger_inventory(&mut inventory, draft_platforms);
    append_ledger_inventory(&mut inventory, plan_registry);
    append_ledger_inventory(&mut inventory, derived_waiting_items);
    append_ledger_inventory(&mut inventory, host_logins);
    append_ledger_inventory(&mut inventory, host_probes);
    append_ledger_inventory(&mut inventory, host_rows);
    append_ledger_inventory(&mut inventory, sudo_requests);
    append_ledger_inventory(&mut inventory, bound_rounds);
    append_ledger_inventory(&mut inventory, lost_triggers);
    append_ledger_inventory(&mut inventory, bound_next_fire);
    append_ledger_inventory(&mut inventory, fork_assertions);
    append_ledger_inventory(&mut inventory, taste_hooks);
    append_ledger_inventory(&mut inventory, page_forks);
    append_ledger_inventory(&mut inventory, page_genre);
    append_ledger_inventory(&mut inventory, user_dm);
    append_ledger_inventory(&mut inventory, owner_dm);
    append_ledger_inventory(&mut inventory, worktree_removals);
    inventory.push(format!("default_lifecycle\t-\t{default_lifecycle_name}"));
    append_ledger_inventory(&mut inventory, pre_recovery_steps);
    append_ledger_inventory(&mut inventory, recovery_steps);
    append_ledger_inventory(&mut inventory, trigger_step);
    append_ledger_inventory(&mut inventory, let_go_steps);
    inventory
  }

  /// The run of one package's `register`, which lists the package's page parts after those of the earlier packages.
  /// The composition root calls this for each package in order (`page_render.register_page_package`).
  pub fn register_package(
    &mut self,
    package: &'static str,
    register: impl FnOnce(&mut Self) -> Result<(), RegistryError>,
  ) -> Result<(), RegistryError> {
    if self.page_packages.contains(&package) {
      return Err(RegistryError { package, message: "is listed more than once in the package list".to_string() });
    }
    self.current = Some(package);
    let result = register(self);
    self.current = None;
    result?;
    self.page_packages.push(package);
    Ok(())
  }

  /// The package whose registration is running. A registration outside `register_package` is a bug, so it fails.
  pub(crate) fn owner(&self) -> Result<&'static str, RegistryError> {
    self.current.ok_or(RegistryError {
      package: "(no package)",
      message: "a registration ran outside register_package".to_string(),
    })
  }

  /// The binding of the server's feature context. The server calls this once, right after it builds the context; a
  /// second call
  /// fails and keeps the first binding.
  pub fn bind_feature_context(&self, features: &Arc<FeatureContext>) -> Result<(), StateError> {
    self
      .feature_context
      .set(Arc::downgrade(features))
      .map_err(|_| StateError("the registry already holds a FeatureContext".to_string()))
  }

  /// The bound feature context, or `None` when none is bound or the bound one was dropped.
  pub fn feature_context(&self) -> Option<Arc<FeatureContext>> {
    self.feature_context.get()?.upgrade()
  }

  /// The config schema the registered packages declare, for `charliebot_core::config::load_config`.
  pub fn config_schema(&self) -> ConfigSchema {
    ConfigSchema {
      sections: self.config_sections.values().copied().collect(),
      legacy_keys: self.config_legacy_keys.pairs().map(|(old, new)| (old, *new)).collect(),
      backend_types: self.backend_types.values().map(|registration| registration.type_name).collect(),
    }
  }

  /// The load of `<home>/config.yaml` with the registered schema, run through each backend type's option model and
  /// each config check on it. A failure fails the load, so a hot reload keeps the previous config.
  pub fn load_config(&self, home: &Path) -> Result<CharlieBotConfig, ConfigError> {
    let cfg = charliebot_core::config::load_config(home, &self.config_schema())?;
    let config_file = paths::display(&cfg.config_file());
    for option in &cfg.backends.options {
      let registration =
        self.backend_types.get(&option.backend_type).expect("the loader accepts only registered backend types");
      (registration.option_model)(&option.type_fields).map_err(|message| {
        ConfigError(format!("{config_file}: backends.options: backend {:?}: {message}", option.id))
      })?;
    }
    for (_, check) in self.config_checks.pairs() {
      check(&cfg).map_err(ConfigError)?;
    }
    Ok(cfg)
  }

  /// The top-level config keys that packages own, with their parsers.
  pub fn config_sections(&self) -> impl Iterator<Item = &ConfigSection> {
    self.config_sections.values()
  }

  /// The registration of the top-level metadata keys one package owns in one file, in registration order. A second
  /// owner registration on one file fails (`metadata_slot_registration.register_metadata_fields`).
  pub fn metadata_slot(&mut self, slot: MetadataSlot) -> Result<(), RegistryError> {
    let package = self.owner()?;
    if self.metadata_slots.iter().any(|registered| registered.owner == slot.owner && registered.on == slot.on) {
      return Err(RegistryError {
        package,
        message: format!("metadata owner {:?} is already registered for {:?}", slot.owner, slot.on),
      });
    }
    self.metadata_slots.push(slot);
    Ok(())
  }

  /// The registration of one metadata slot with the validation the owner's Pydantic model applies to its values.
  pub fn metadata_slot_with_validator(
    &mut self,
    slot: MetadataSlot,
    validator: MetadataSlotValidator,
  ) -> Result<(), RegistryError> {
    let owner = slot.owner;
    let on = slot.on;
    self.metadata_slot(slot)?;
    self.metadata_slot_validators.push((owner, on, validator));
    Ok(())
  }

  /// The validator registered for one slot, if that package supplied one.
  pub fn metadata_slot_validator(&self, owner: &str, on: MetadataFile) -> Option<MetadataSlotValidator> {
    self
      .metadata_slot_validators
      .iter()
      .find(|(registered_owner, registered_on, _)| *registered_owner == owner && *registered_on == on)
      .map(|(_, _, validator)| *validator)
  }

  /// The metadata slots in registration order. The store serializes the owners' keys in this order.
  pub fn metadata_slots(&self) -> Vec<MetadataSlot> {
    self.metadata_slots.clone()
  }

  /// The registration of the field that a chat platform's metadata slot holds as its thread origin, with the platform's
  /// name (`slack`, `discord`, `feishu`). The field must name a field of a metadata slot already registered, so a
  /// platform cannot name an origin it does not store.
  pub fn thread_origin_field(&mut self, platform: &'static str, field: &'static str) -> Result<(), RegistryError> {
    let package = self.owner()?;
    let stored = self.metadata_slots.iter().any(|slot| slot.fields.iter().any(|slot_field| slot_field.name == field));
    if !stored {
      return Err(RegistryError {
        package,
        message: format!("thread origin field {field:?} is not a field of a registered metadata slot"),
      });
    }
    crate::thread_origin::register_origin_field(platform, field);
    Ok(())
  }

  /// The registration of a config section's parser and its legacy keys (`config_registry.register_config_section`).
  pub fn config_section(&mut self, section: ConfigSection) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.config_sections.insert(package, section.key, section)?;
    self.legacy_keys(section.legacy_keys)
  }

  /// The registration of retired top-level keys that no section owns (`config_registry.register_legacy_keys`).
  pub fn legacy_keys(&mut self, legacy_keys: &[(&'static str, &'static str)]) -> Result<(), RegistryError> {
    let package = self.owner()?;
    for &(old, new) in legacy_keys {
      self.config_legacy_keys.insert(package, old, new)?;
    }
    Ok(())
  }

  /// The registration of a backend type's `backends.options[]` field schema: its type-specific fields in declaration
  /// order, with the value each holds when the entry omits it.
  ///
  /// `charliebot config get backends` renders an option from this schema. A backend package registers its own
  /// schema next to its [`Registry::backend_type`] registration.
  pub fn option_schema(
    &mut self,
    backend_type: &'static str,
    schema: &'static [OptionField],
  ) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.option_schemas.insert(package, backend_type, schema)
  }

  /// The option schema `backend_type` registered, or `None` when the type registered none.
  pub fn registered_option_schema(&self, backend_type: &str) -> Option<&'static [OptionField]> {
    self.option_schemas.get(backend_type).copied()
  }

  /// The registration of a backend type's traits, option model, factory and lifecycle (`register_backend_type`).
  pub fn backend_type(&mut self, registration: BackendTypeRegistration) -> Result<(), RegistryError> {
    let package = self.owner()?;
    if registration.translate_fallback && self.backend_types.values().any(|known| known.translate_fallback) {
      return Err(RegistryError {
        package,
        message: format!(
          "backend type {:?} cannot serve the translate fallback: another type does",
          registration.type_name
        ),
      });
    }
    self.backend_types.insert(package, registration.type_name, registration)
  }
}

/// How a backend type resumes its conversation: a CLI flag, the backend's own session id in its constructor, or no way
/// to resume at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeStyle {
  CliFlag,
  NativeId,
  Unsupported,
}

/// The behaviors that runtime code reads by backend type (`backend_type_registration.BackendTraits`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackendTraits {
  pub resume: ResumeStyle,
  /// True when a restarted server can follow the process of an interrupted run.
  pub restart_reattach: bool,
  /// True when the runtime chooses the session id of a task run before the process starts.
  pub preassigned_session_id: bool,
  /// The id prefix that names the type's family of backend ids; `None` when the type has no family.
  pub family_prefix: Option<&'static str>,
  /// True when the backend runs a `/compact` chat message as a manual compaction.
  pub manual_compact: bool,
  /// The compact button's title on a backend without manual compaction; `None` takes the page's generic title.
  pub compact_hint: Option<&'static str>,
  /// True when a resumed manager conversation receives the instruction text of the launch that resumes it. A type
  /// whose resumed conversation holds the text of its first launch sets this false, and a manager turn whose
  /// instruction text changed then starts a fresh conversation on that type.
  pub resume_reloads_instructions: bool,
}

/// Validates one `backends.options[]` entry's type-specific keys.
pub type OptionModel = fn(&serde_yaml::Mapping) -> Result<(), String>;

/// One backend type (`backend_type_registration.register_backend_type`). `translate_fallback` marks the one type that
/// serves the binary-free translate fallback; its factory then also accepts no option.
pub struct BackendTypeRegistration {
  pub type_name: &'static str,
  pub traits: BackendTraits,
  pub option_model: OptionModel,
  pub factory: Arc<dyn BackendFactory>,
  /// The type's lifecycle override; `None` gives the default of one process per run.
  pub lifecycle: Option<Arc<dyn BackendLifecycle>>,
  pub translate_fallback: bool,
}

/// Edits one agent child process's environment in place (`backend_lifecycle_registration.register_child_env`).
pub type ChildEnvFn = fn(&mut Env);

/// The reader of one session directory's plan registry: the `plans` list of its `plans.json`, or `None` when it
/// has none.
pub type PlanRegistryFn = fn(&Path) -> anyhow::Result<Option<Vec<Value>>>;

/// The genre name of a page, from its file name's `<genre>_` prefix, or `None` when the name carries no genre.
pub type PageGenreFn = fn(page: &Path) -> Option<&'static str>;

/// One derived Waiting on you item of an open session, as `features/cron` reports it and `features/web_reply` lists
/// it beside the stored items. The registry carries the row between the two features.
#[derive(Clone, Debug)]
pub struct OpenWaitingRow {
  pub session_id: String,
  pub text: String,
  pub context: Option<String>,
  pub link: Option<String>,
  pub since: UtcDateTime,
  /// The scheduled task whose fire derives the row, when a task holds it.
  pub task: Option<String>,
}

/// The reader of the derived Waiting on you items, the whole home's list (`derived_waiting_items`).
pub type OpenWaitingItemsFn = for<'a> fn(&'a FeatureContext) -> BoxFuture<'a, anyhow::Result<Vec<OpenWaitingRow>>>;

/// The reader of the open sessions that hold a next fire through a bound scheduled task, at the given time
/// (`bound_next_fire`). A session holds one when an enabled task binds it and the scheduler gives that task a next fire.
pub type BoundNextFireFn = fn(&Arc<FeatureContext>, UtcDateTime) -> anyhow::Result<HashSet<String>>;

/// One probed host's login record as `features/host_auth` keeps it in `host_auth.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct HostLogin {
  pub alias: String,
  /// The last probe's verdict: `ok`, `needs-okta`, `needs-interactive-auth` or `unreachable`.
  pub status: String,
  /// The probe output's first line, with the first URL line after it.
  pub detail: String,
  /// When the verdict last changed, as an ISO timestamp.
  pub last_change_at: String,
  /// True when the verdict waits for the user to approve the host's login.
  pub awaits_approval: bool,
}

/// The reader of the login record of every probed host (`host_auth.host_logins`). An unreadable state file is an error.
pub type HostLoginsFn = fn(&FeatureContext) -> anyhow::Result<Vec<HostLogin>>;

/// Probe one host now over a new connection, write the result back, and return the host's record
/// (`host_auth.probe_alias_now`).
pub type HostProbeFn = for<'a> fn(&'a FeatureContext, &'a str) -> BoxFuture<'a, anyhow::Result<HostLogin>>;

/// The reader of the configured login rows and their cached state (`host_auth.host_login_rows`).
pub type HostLoginRowsFn = fn(&FeatureContext) -> anyhow::Result<Vec<HostLoginRow>>;
/// The row check that `/host-auth` and the write-time gate both run (`host_auth.host_row_check`).
pub type HostRowCheckFn =
  for<'a> fn(&'a FeatureContext, &'a str) -> BoxFuture<'a, anyhow::Result<Option<(RowState, Finding)>>>;
/// The readers that `features/host_auth` registers as one set: the login catalog and the row check.
#[derive(Clone, Copy)]
pub struct HostRowReaders {
  pub rows: HostLoginRowsFn,
  pub check: HostRowCheckFn,
}

/// The open-decision test of one sudo request, by its id: whether it is pending and its TTL has not run out.
pub type SudoIsPendingFn = fn(&str) -> anyhow::Result<bool>;
/// The count on the `/home` host-auth card: the cached rows that need the user and the open sudo requests.
pub type SudoPendingCountFn = fn(&FeatureContext) -> anyhow::Result<usize>;
/// The readers that `features/host_auth` registers as one set for the sudo requests.
#[derive(Clone, Copy)]
pub struct SudoRequestReaders {
  pub is_pending: SudoIsPendingFn,
  pub home_pending_count: SudoPendingCountFn,
}

/// The kind of a scheduled task, as a bound delegate reads it: a prompt task (its round runs a worker), a `mode: master`
/// prompt task (its input is its own prompt), a steps task, or a handler task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduledKind {
  Prompt,
  Master,
  Steps,
  Handler,
}

/// What a bound delegate reads of a scheduled task before it starts a round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduledBinding {
  /// The session the task's file binds, or `None` when the file names none.
  pub session_id: Option<String>,
  pub kind: ScheduledKind,
  /// Whether the task names a repo. A session note needs one.
  pub has_repo: bool,
  /// The reason the task's host awaits login approval. Only a prompt task on a host can hold.
  pub host_hold: Option<String>,
}

/// The round a bound delegate starts for a scheduled task: the worker's request id, its task spec, and the backends
/// the worker's session and run keep.
#[derive(Clone, Debug)]
pub struct ScheduledRound {
  pub request_id: String,
  pub task_spec: TaskSpec,
  /// The pool id the worker's session keeps, or `None` when the task names an options id.
  pub session_backend: Option<String>,
  /// The options id the work run launches on.
  pub run_backend: String,
  pub model: Option<String>,
}

/// The outcome of starting a scheduled task's round: the round, or the reason it cannot start now, carried as its text.
#[derive(Clone, Debug)]
pub enum ScheduledRoundStart {
  Ready(Box<ScheduledRound>),
  /// The reason this round cannot start now.
  Refused(String),
}

/// The reader of a scheduled task's binding by name, or `None` when no valid task has that name.
pub type ScheduledBindingFn =
  for<'a> fn(&'a FeatureContext, &'a str) -> BoxFuture<'a, anyhow::Result<Option<ScheduledBinding>>>;

/// The starter of a scheduled task's round for a note (`None` for no note): the round's request id, arrival time, task
/// spec and backends. A task named by no valid file is an error.
pub type ScheduledRoundFn =
  for<'a> fn(&'a FeatureContext, &'a str, Option<&'a str>) -> BoxFuture<'a, anyhow::Result<ScheduledRoundStart>>;

/// The reader of the round of `task` that a session's bound node holds in flight, as `(features, task, session)`: the
/// worker session's id, or `None` when no round of the task runs there.
pub type ScheduledRoundInFlightFn = fn(&FeatureContext, &str, &str) -> anyhow::Result<Option<String>>;

/// The three readers a bound delegate reads a scheduled task through, registered together by `features/cron`.
#[derive(Clone, Copy)]
pub struct BoundRoundReaders {
  pub binding: ScheduledBindingFn,
  pub round: ScheduledRoundFn,
  pub round_in_flight: ScheduledRoundInFlightFn,
}

/// The owner's reaction to a turn that ended on a quota error with scheduled-trigger inputs, `features/cron`'s.
pub type LostTriggerFn = for<'a> fn(&'a FeatureContext, LostTurn) -> BoxFuture<'a, anyhow::Result<()>>;

/// The runner of one page's fork assertions, each failure as `(assertion name, detail)`. `None` means the page's file
/// name carries no genre prefix, so no assertion set applies to it.
pub type ForkAssertionsFn = fn(page: &Path, home: &Path) -> anyhow::Result<Option<Vec<(String, String)>>>;

/// The sender of a DM to a user (`slack.user_dm`).
pub type UserDmFn = for<'a> fn(&'a FeatureContext, &'a str, &'a str) -> BoxFuture<'a, anyhow::Result<String>>;

/// The sender of a DM to the host owner (`slack.owner_dm`).
pub type OwnerDmFn = for<'a> fn(&'a FeatureContext, &'a str) -> BoxFuture<'a, anyhow::Result<String>>;

/// The removal of one finished run's worktree, which `runtime.tasks` registers.
pub type WorktreeRemovalFn = crate::worktree_removal::WorktreeRemovalFn;

/// The context limits of one reading kind. `declared_window` is `None` when the reading carries the window itself;
/// `compact_reserve` is `None` when the compaction point is unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextLimits {
  pub declared_window: Option<u64>,
  pub compact_reserve: Option<u64>,
}

/// The limits of one reading kind (`backend_lifecycle_registration.register_reading_limits`).
pub type ReadingLimitsFn = fn(RunKind) -> ContextLimits;

/// A reading kind's limits from one backend option (`register_backend_reading_limits`).
pub type BackendReadingLimitsFn = fn(&BackendOption, RunKind) -> ContextLimits;

/// One context-limits provider registered for a backend type and reading kind.
pub(crate) struct BackendReadingLimitsRegistration {
  pub backend_type: &'static str,
  pub reading_kind: &'static str,
  pub package: &'static str,
  pub limits: BackendReadingLimitsFn,
}

/// The reader of one backend type's usage from its session events (`register_usage_resolver`). A resolver returns the
/// usage object for the session, or `None`.
pub trait UsageResolver: Send + Sync {
  fn resolve(
    &self,
    session_id: &str,
    meta: &SessionMetadata,
    events: &[SharedChatEvent],
  ) -> anyhow::Result<Option<Map<String, Value>>>;
}

/// The server values a backend usage-resolver constructor can retain.
pub struct UsageResolverHost {
  pub config: Arc<HotReload<CharlieBotConfig>>,
  pub store: Arc<Store>,
}

/// Constructs a backend type's usage resolver for one usage owner.
pub type UsageResolverConstructor = Arc<dyn Fn(&UsageResolverHost) -> Arc<dyn UsageResolver> + Send + Sync>;

/// The `backend_kwargs` key that carries a lifecycle's extra CLI flags. The Claude lifecycle writes it, and the task
/// layer and the Claude factory read it, so they match this name instead of spelling it.
pub const EXTRA_FLAGS_BACKEND_KWARG: &str = "extra_flags";

/// The `backend_kwargs` key that carries a Claude account's launch object, with its label and config directory. The
/// Claude lifecycle and the idle-compaction build write it, and the Claude factory reads the directory from it. The
/// session-metadata field that keeps the account label is `CLAUDE_ACCOUNT_FIELD`, a separate key with the same spelling.
pub const CLAUDE_ACCOUNT_KWARG: &str = "claude_account";

/// The least access-token life, in seconds, that a keyed round's login must have to start. The server selects the
/// Claude login with it, and the launcher reads it from `IMPROVE_TOKEN_MIN_SECONDS` for its own check. A round that
/// outlives its token, or whose token the login loses mid-round, ends as a token shortage: the pool's next member runs
/// the round, and no member is recorded out.
pub const IMPROVE_TOKEN_MIN_SECONDS: u64 = 14_400;

/// The exit code of the improve launcher when the round's login has less access-token life than
/// [`IMPROVE_TOKEN_MIN_SECONDS`]. The round starts nothing, and the run moves to another member.
pub const IMPROVE_TOKEN_SHORT_EXIT: i32 = 8;

/// Where a round's agent process starts: the improve launcher of the served checkout, which carries the process to
/// `host` and runs it there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteLaunch {
  /// The launcher, `dev/improve/remote-launch.sh` under the checkout the server serves.
  pub launcher: PathBuf,
  /// The ssh alias of the host the round runs on. The launcher reads it as `IMPROVE_REMOTE_HOST`.
  pub host: String,
}

/// The keyword arguments the runtime passes to a backend factory: the shared launch arguments and the per-type ones.
#[derive(Clone, Debug, Default)]
pub struct LaunchArgs {
  pub extra_flags: Vec<String>,
  pub buffer_limit: Option<usize>,
  pub instructions_content: Option<String>,
  pub instructions_file: Option<PathBuf>,
  pub resume_session_id: Option<String>,
  pub log_dir: Option<PathBuf>,
  pub cgroup_session_id: Option<String>,
  /// The launcher and host of a round that runs on another host. `None` runs the process on this host.
  pub remote_launch: Option<RemoteLaunch>,
  /// The per-process arguments of the launch plan, such as `claude_session_id` or the account directory.
  pub backend_kwargs: Map<String, Value>,
  /// Whether this launch is a manager turn. The manager path sets it; a worker run and a one-shot call leave it false.
  pub manager_turn: bool,
}

/// The factory of the per-process backend of one launch (`factory(option, cfg, **launch_kwargs)`).
pub trait BackendFactory: Send + Sync {
  /// The build of one process's backend for a launch. `option` is `None` only for the translate-fallback type.
  fn build(
    &self,
    option: Option<&BackendOption>,
    cfg: &CharlieBotConfig,
    launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>>;

  /// Whether this backend type has a native one-shot that runs without tools. The CLI checks this before building the
  /// backend, so an unsupported type is refused even when its executable is unavailable.
  fn one_shot_is_tool_less(&self) -> bool {
    false
  }
}

/// How the runner reads a process's output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
  /// The process writes a raw event log.
  RawLog,
  /// The process writes its answer to stdout and exits; the runner reads the whole output after the exit.
  FinalStdout,
  /// The process serves over a local protocol (opencode).
  Serve,
}

/// What a final-stdout backend makes of its finished process. The runner emits `events`, records `exit_code`, and
/// then fails the run with `guard_error` when it is set.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct FinalStdoutOutcome {
  pub events: Vec<Value>,
  pub exit_code: i32,
  pub guard_error: Option<String>,
}

/// The mapping of one raw event of a backend's output to the runtime's events.
pub trait Translate: Send {
  fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>>;
}

/// Whether the spawned child has exited, read by the mid-turn delivery path before it writes.
pub use crate::midturn_delivery::ExitedProbe;

/// The instructions file an agent backend auto-detects in its session cwd. Codex, OpenCode and Charlie Code share
/// this name.
pub const AGENTS_INSTRUCTIONS_FILE_NAME: &str = "AGENTS.md";

/// The instructions file Claude Code auto-detects. Codex reads it as its project-doc fallback when a worktree holds
/// no `AGENTS.md`.
pub const CLAUDE_INSTRUCTIONS_FILE_NAME: &str = "CLAUDE.md";

/// The per-process pieces of the backend template method. The runner in `charliebot-agents` drives them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryAfter {
  /// The minimum duration before a retry may start.
  pub after: Duration,
  /// The absolute reset stated by the backend, or calculated from its relative reset text.
  pub resets_at: time::OffsetDateTime,
}

pub trait AgentBackend: Send {
  /// The reset stated by a retryable backend error, or `None` when it has no supported reset form.
  fn retry_after(&self, _error_text: &str) -> Option<RetryAfter> {
    None
  }

  /// The instructions file name and the log event that reports writing it, or `None` when the backend takes none.
  fn instructions_target(&self) -> Option<(&'static str, &'static str)>;
  fn prepare_transport(&mut self, log_dir: &Path) -> anyhow::Result<()>;
  fn build_command(&self, prompt: &str) -> anyhow::Result<Vec<String>>;
  fn prepare_env(&self, env: Env) -> anyhow::Result<Env>;
  fn stdin_prompt(&self, prompt: &str) -> Option<String>;
  /// The run id whose stdin this backend keeps open for mid-turn delivery (`midturn_delivery`), or `None` for the
  /// plain-text path.
  fn midturn_run_id(&self) -> Option<String> {
    None
  }
  /// The live-input state of this process, when the turn takes live user input (`midturn_delivery`). The runner
  /// sets its run directory and resumes it before the initial prompt is written.
  fn midturn_state(&self) -> Option<Arc<crate::midturn_delivery::DeliveryState>> {
    None
  }
  /// Whether the process reads its input from the named pipe the runner creates in the run directory, rather than from
  /// an anonymous pipe. Only a backend with live input takes it.
  fn input_is_fifo(&self) -> bool {
    false
  }
  /// The write of the run's first stdin payload, with its stdin left open for mid-turn writes. `exited` reports the
  /// child's exit and `cwd` is the directory the process runs in. The runner writes `stdin_prompt` and closes stdin
  /// when this returns `None`.
  fn write_stdin_prompt(
    &self,
    _stdin: Box<dyn AsyncWrite + Send + Unpin>,
    _exited: ExitedProbe,
    _prompt: &str,
    _cwd: &Path,
  ) -> Option<BoxFuture<'static, anyhow::Result<()>>> {
    None
  }
  /// The handling of one translated event before the run's consumer sees it, or `None`.
  fn on_event<'a>(&'a self, _event: &'a Value) -> Option<BoxFuture<'a, anyhow::Result<()>>> {
    None
  }
  fn translator(&self) -> Box<dyn Translate>;
  fn transport(&self) -> TransportKind;
  /// The local session store whose rows show a `FinalStdout` turn's progress, as its database path. The silence rule
  /// opens it read-only. The default is `None`: the backend keeps no such store.
  fn session_store(&self) -> anyhow::Result<Option<PathBuf>> {
    Ok(None)
  }
  /// The model string written in a new session-store row, used to identify a first `FinalStdout` session before its
  /// native id is available. The default is `None`: the backend does not create rows in such a store.
  fn session_store_model(&self) -> Option<&str> {
    None
  }
  /// The check of the run's uploaded files before any process starts. The default ignores them. `Err` ends the run with
  /// exactly one error event and no process.
  fn accept_uploads(&mut self, _uploaded_files: &[Value]) -> Result<(), String> {
    Ok(())
  }
  /// The reader of the output of a `FinalStdout` process once it has exited. Only a backend whose transport is
  /// `FinalStdout` implements it; the runner calls it for no other.
  fn finish_final_stdout(&mut self, _stdout: &str, _stderr: &str, _exit_code: i32) -> FinalStdoutOutcome {
    panic!("finish_final_stdout is called only for a FinalStdout transport")
  }
  /// The CLI-native one-shot, or `None` when the backend has none. The dispatcher
  /// `charliebot_agents::one_shot_text` runs the tool-capable one-shot for `None`.
  fn one_shot_text<'a>(
    &'a mut self,
    _base_env: &'a Env,
    _prompt: &'a str,
    _system: &'a str,
    _timeout: Option<Duration>,
  ) -> Option<BoxFuture<'a, anyhow::Result<String>>> {
    None
  }
}

/// A launch refused by the backend: the run ends with `message`. `failure` is the shared sort of the member
/// failure, and `resets_at` names when the member runs again, when the backend says.
#[derive(Clone, Debug)]
pub struct LaunchRefused {
  pub message: String,
  pub failure: MemberFailure,
  pub resets_at: Option<UtcDateTime>,
}

impl std::fmt::Display for LaunchRefused {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(&self.message)
  }
}

impl std::error::Error for LaunchRefused {}

/// Which run a launch belongs to: a master turn or a task run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchKind {
  Turn,
  Task,
}

/// The writer of one event for the user. On a turn it persists and broadcasts the event; on a task it writes the
/// run's log.
pub type EmitFn = Arc<dyn Fn(Value) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// Persists the account label on the session.
pub type RecordAccountFn = Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// The reader of the metadata of every other session with a running manager turn.
pub type RunningTurnsFn = Arc<dyn Fn() -> Vec<SessionMetadata> + Send + Sync>;
/// The session's context tokens and the time of its last request.
pub type ContextStateFn =
  Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<(Option<i64>, Option<UtcDateTime>)>> + Send + Sync>;

/// One compaction process a backend runs (`claude_compaction.CompactionRun`): its command line, the account
/// directory it reads and the chat event triggers of its outcome.
pub struct CompactionRun<'a> {
  pub argv: Vec<String>,
  pub env: Env,
  pub cwd: &'a Path,
  pub config_dir: &'a Path,
  /// The Claude session id: the transcript file name under `config_dir` and the `--resume` value.
  pub session_id: &'a str,
  pub family: &'a str,
  pub model: &'a str,
  pub trigger: &'a str,
  pub failure_trigger: Option<&'a str>,
  pub pre_tokens: Option<i64>,
  pub emit: &'a EmitFn,
  pub cfg: &'a CharlieBotConfig,
  /// The CharlieBot session id, naming the compaction process's cgroup and its per-session hooks.
  pub session_cgroup_id: Option<&'a str>,
  pub account_label: &'a str,
  pub timeout_duration: Duration,
}

/// What one compaction process did (`claude_compaction.CompactionOutcome`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionOutcome {
  pub ok: bool,
  pub error: Option<String>,
  pub models: Vec<String>,
  pub post_tokens: Option<i64>,
  pub cache_read_tokens: Option<i64>,
}

/// The run of one compaction process (`claude_compaction.run_compaction` in the Claude Code backend).
pub type CompactionRunFn =
  Arc<dyn for<'a> Fn(CompactionRun<'a>) -> BoxFuture<'a, anyhow::Result<CompactionOutcome>> + Send + Sync>;

/// A session's context tokens and the time of its last request, as the usage owner reads them.
pub type SessionContextStateFn =
  Arc<dyn Fn(&SessionMetadata) -> anyhow::Result<(Option<i64>, Option<UtcDateTime>)> + Send + Sync>;

/// The queue's control over one session's idle-compaction start.
pub trait IdleStartGate: Send + Sync {
  /// The session's start reservation, taken only while no turn is running or queued. `true` means it was taken.
  fn reserve(&self, session_id: &str) -> anyhow::Result<bool>;
  /// The release of the reservation a started compaction took.
  fn release(&self, session_id: &str) -> anyhow::Result<()>;
}

/// What the runtime gives a backend's idle-compaction hook after a round (`claude_idle_compaction.arm`).
pub struct IdleArmContext<'a> {
  /// The server handles: the config, the session store, the registry and the typed startup state.
  pub features: &'a Arc<FeatureContext>,
  pub option: &'a BackendOption,
  pub session_id: &'a str,
  /// The session's context tokens and last request time. The trigger path reads it again on each inspection.
  pub context_state: SessionContextStateFn,
  /// The session directory the compaction process runs in.
  pub cwd: PathBuf,
  /// The base agent environment of the compaction process.
  pub base_env: Env,
  /// The writer of one event for the user.
  pub emit: EmitFn,
  /// The queue's compaction runner; `None` runs the hook's own.
  pub compaction: Option<CompactionRunFn>,
  /// The queue's start reservation.
  pub gate: Arc<dyn IdleStartGate>,
}

/// What the runtime gives a lifecycle for one run.
pub struct LaunchContext {
  pub cfg: Arc<CharlieBotConfig>,
  pub option: BackendOption,
  /// Shared turn metadata, updated when the run records a new Claude account label.
  pub session_meta: Arc<Mutex<SessionMetadata>>,
  pub kind: LaunchKind,
  pub run_kind: RunKind,
  pub cwd: PathBuf,
  /// The base agent environment owned by the startup state.
  pub base_env: Arc<Env>,
  /// The conversation this run may resume. `None` starts fresh.
  pub held_native_id: Option<String>,
  /// For a task run, the conversation id the runtime chose for its first process.
  pub preassigned_native_id: Option<String>,
  pub emit: EmitFn,
  pub record_account: RecordAccountFn,
  pub context_state: ContextStateFn,
  /// Present for manager turns; task launches carry `None`.
  pub running_turns: Option<RunningTurnsFn>,
  /// The task-tree Run id, when the turn belongs to a Run (`backend_lifecycle.LaunchContext.run_id`).
  pub run_id: Option<String>,
  /// Whether the delegation gate allows task delegation on this turn.
  pub can_delegate: bool,
  /// Whether the launch resumes a manager turn whose process already ran to its end, the survivor of a restart. Such a
  /// launch continues on the login that process ran on, so the lifecycle does not choose a login for it.
  pub resumed: bool,
}

/// The login facts that a lead turn's launch record names beyond the login's label.
#[derive(Clone, Debug, PartialEq)]
pub struct LoginRecord {
  /// The login's latest utilization reading, `None` when no reading is held.
  pub utilization: Option<f64>,
  /// The other sessions whose running turns run on the login at the launch, sorted by session id. Empty when none.
  pub holders: Vec<String>,
}

/// The plan for one process of a run: the factory arguments, the conversation to resume, and after a relay the
/// prompt to send.
pub struct Launch {
  pub backend_kwargs: Map<String, Value>,
  pub resume_id: Option<String>,
  /// Replaces the run's prompt when set. A relay sets the continuation prompt.
  pub prompt: Option<String>,
  /// The login that the run's log lines name.
  pub account_label: Option<String>,
  /// The login facts of a lead turn's launch on a pooled login. `None` for every other launch.
  pub login_record: Option<LoginRecord>,
  /// Lifecycle-private state, such as a relay count. The runtime does not read it.
  pub private: Option<Arc<dyn Any + Send + Sync>>,
}

/// Folds one process's events and exit into the decision to start a next process.
pub trait LaunchWatch: Send {
  /// The record of one event. `true` stops the process now, at a safe relay point.
  fn observe(&mut self, event: &Value) -> bool;
  /// Whether the run continues in a next process, which `next_launch` plans; `true` continues.
  fn wants_next(&self, exit_code: i32, stderr: &str) -> bool;
  /// Whether the watch has already decided that the run moves on: a rejection, a warning at the line, or a lost login.
  /// The process's own error for the same quota then belongs to the watch, which relays when the process exits.
  fn decided_relay(&self) -> bool {
    false
  }
}

/// The hold a backend's login reservation took for a recovered run (`BackendLifecycle::reattach_hold`). The
/// recovered run's follow keeps it alive, so the hold ends when the follow ends or the pool's own hold passes.
pub struct ReattachHold {
  /// The lifecycle's own reservation state, opaque to the runtime. `None` for a backend type that takes none.
  pub private: Option<Arc<dyn Any + Send + Sync>>,
}

impl ReattachHold {
  /// The hold of a backend type with no login pool.
  pub fn none() -> Self {
    Self { private: None }
  }
}

/// A backend type's lifecycle (`backend_lifecycle.BackendLifecycle`). The defaults serve a type with no login pool:
/// one process per run, its conversation resumed as held.
pub trait BackendLifecycle: Send + Sync {
  /// Binds the lifecycle to the owners the startup state holds, once those owners exist. The default binds nothing.
  fn bind_startup(&self, _startup: &StartupState) -> anyhow::Result<()> {
    Ok(())
  }

  /// Plans the first process of the run, or refuses it.
  fn place<'a>(&'a self, ctx: &'a LaunchContext) -> BoxFuture<'a, Result<Launch, LaunchRefused>> {
    Box::pin(async move {
      Ok(Launch {
        backend_kwargs: Map::new(),
        resume_id: ctx.held_native_id.clone(),
        prompt: None,
        account_label: None,
        login_record: None,
        private: None,
      })
    })
  }

  /// The watch of the process that `launch` plans, or `None` for no relay.
  fn watch(&self, _ctx: &LaunchContext, _launch: &Launch) -> Option<Box<dyn LaunchWatch>> {
    None
  }

  /// Plans the next process after `launch`, or refuses the relay. Only a lifecycle whose watch asks for relays
  /// implements it; the default is never called, because its watch is `None`.
  fn next_launch<'a>(
    &'a self,
    _ctx: &'a LaunchContext,
    _launch: &'a Launch,
    _native_id: Option<&'a str>,
  ) -> BoxFuture<'a, Result<Launch, LaunchRefused>> {
    Box::pin(async { panic!("next_launch is called only for a lifecycle whose watch asks for a relay") })
  }

  /// The hold the login that a recovered run's process already uses takes for that run, read from the process's
  /// environment (`/proc/<pid>/environ`). The startup recovery takes it before it starts the run's follow, so the
  /// next placement's selection sees the reattached run; the follow holds it until the run's follow ends. The
  /// default takes none.
  fn reattach_hold(&self, _cfg: &CharlieBotConfig, _pid: u32, _run_id: &str) -> ReattachHold {
    ReattachHold::none()
  }

  /// Cleans up after the last process of a round, whether the round succeeded or not.
  fn after_round<'a>(
    &'a self,
    _ctx: &'a LaunchContext,
    _native_id: Option<&'a str>,
    _succeeded: bool,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  /// The launch arguments that turn on this backend's mid-turn input path for the turn, or an empty map when the
  /// backend keeps stdin closed (`midturn_delivery.launch_kwargs`).
  fn midturn_launch_kwargs(
    &self,
    _meta: &SessionMetadata,
    _turn: bool,
    _run_kind: RunKind,
    _run_id: Option<&str>,
  ) -> anyhow::Result<Map<String, Value>> {
    Ok(Map::new())
  }

  /// Arms the session's idle compaction after a round (`claude_idle_compaction.arm`). The default arms none.
  fn arm_idle_compaction<'a>(&'a self, _ctx: IdleArmContext<'a>) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  /// Drops the session's pending idle timer, when this backend keeps one.
  fn disarm_idle_compaction(&self, _session_id: &str) {}

  /// The wait for the session's running idle compaction before a turn starts
  /// (`claude_idle_compaction.settle_for_turn`). The default has none to wait for.
  fn settle_idle_compaction<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  /// The notice events for the user that a finished round's events call for.
  fn round_notices(&self, _option: &BackendOption, _events: &[Value]) -> Vec<Value> {
    Vec::new()
  }

  /// True when `round_notices` can return notices.
  fn has_round_notices(&self) -> bool {
    false
  }

  /// The name that logs and error events give the account label; empty when the backend keeps none.
  fn account_source(&self) -> &'static str {
    ""
  }

  /// The login whose transcript store holds the session's conversation; `None` when unrecorded.
  fn account_label(&self, _meta: &SessionMetadata) -> Option<String> {
    None
  }

  /// The record of `label` on `meta` in memory. Returns `true` when the recorded label changed.
  fn record_account_label(&self, _meta: &mut SessionMetadata, _label: Option<&str>) -> bool {
    false
  }

  /// The conversation id the runtime chose for the task before its first process started.
  fn thread_native_id(&self, _thread: &ThreadMetadata) -> Option<String> {
    None
  }

  /// The record on `thread` of the conversation id the runtime chose for the task.
  fn assign_thread_native_id(&self, _thread: &mut ThreadMetadata, _native_id: Option<&str>) {}

  /// The serve transport of this type's processes, when they answer each turn over a local protocol
  /// (`TransportKind::Serve`). The default is `None`: the processes write a raw log or their final stdout.
  fn serve_transport(&self) -> Option<Arc<dyn ServeTransport>> {
    None
  }
}

/// How the runner runs a turn of a serve backend type. The runner takes the turn's run plan before it spawns the
/// process, then runs the turn in that process.
pub trait ServeTransport: Send + Sync {
  /// The run plan that the backend registered for the process `command` starts. An error ends the run before
  /// any process starts.
  fn take_turn(&self, command: &[String]) -> anyhow::Result<Box<dyn ServeTurn>>;
  /// Finishes the turn whose process is `pid`, when that turn has registered its session.
  fn finish_active_turn(&self, pid: u32) -> BoxFuture<'static, anyhow::Result<()>>;
  /// The rejection of a raw event this backend cannot answer headless, ending the run. Called for every followed event
  /// of a
  /// recovered turn.
  fn reject_event(&self, event: &Value) -> anyhow::Result<()>;
}

/// One turn of a serve transport, run in the process that the runner spawned for it.
pub trait ServeTurn: Send {
  /// The detached identity process that owns this turn. `None` uses the backend command as the identity process.
  fn identity_process(&self, _command: &[String], _run_directory: &Path) -> anyhow::Result<Option<ServeProcessSpec>> {
    Ok(None)
  }

  /// The turn run to its end in the process that `args` describes.
  fn run(self: Box<Self>, args: ServeTurnArgs) -> BoxFuture<'static, anyhow::Result<ServeTurnResult>>;
}

/// A process command chosen by a serve backend to carry one run's identity.
pub struct ServeProcessSpec {
  pub program: OsString,
  pub args: Vec<OsString>,
  pub env: Env,
}

/// What the runner gives a serve turn once its process has spawned.
pub struct ServeTurnArgs {
  pub prompt: String,
  pub cwd: PathBuf,
  pub run_directory: PathBuf,
  pub raw_log: PathBuf,
  pub raw_cursor: PathBuf,
  pub buffer_limit: usize,
  pub post_result_timeout: Duration,
  pub env: Env,
  pub uploaded_files: Vec<Value>,
  /// The turn process's pid. `ServeTransport::finish_active_turn` finds the turn by it.
  pub process_id: u32,
  /// The directory of the session cgroup that the process runs in, when it runs in one.
  pub cgroup_path: Option<PathBuf>,
  /// The turn process's exit: `None` while it runs, then its exit code or the error that ended it.
  pub exit: watch::Receiver<Option<Result<i32, String>>>,
  pub on_event: EmitFn,
}

/// The exit code that a serve turn chose, when it chose one.
pub struct ServeTurnResult {
  pub exit_code: Option<i32>,
}

impl Registry {
  /// The registration of a child-process environment edit (`backend_lifecycle_registration.register_child_env`). The
  /// edits apply
  /// in registration order to every agent child process.
  pub fn child_env(&mut self, name: &'static str, edit: ChildEnvFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.child_envs.insert(package, name, edit)
  }

  /// The registration of the context limits of a reading kind (`register_reading_limits`).
  pub fn reading_limits(&mut self, kind: &'static str, limits: ReadingLimitsFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.reading_limits.insert(package, kind, limits)
  }

  /// The registration of context limits selected by backend type and reading kind.
  pub fn backend_reading_limits(
    &mut self,
    backend_type: &'static str,
    kind: &'static str,
    limits: BackendReadingLimitsFn,
  ) -> Result<(), RegistryError> {
    let package = self.owner()?;
    if let Some(existing) = self
      .backend_reading_limits
      .iter()
      .find(|registration| registration.backend_type == backend_type && registration.reading_kind == kind)
    {
      return Err(RegistryError {
        package,
        message: format!(
          "backend reading limits for ({backend_type:?}, {kind:?}) are already registered by {}",
          existing.package
        ),
      });
    }
    self.backend_reading_limits.push(BackendReadingLimitsRegistration {
      backend_type,
      reading_kind: kind,
      package,
      limits,
    });
    Ok(())
  }

  /// The registration of the usage resolver of a backend type (`register_usage_resolver`).
  pub fn usage_resolver(
    &mut self,
    backend_type: &'static str,
    constructor: UsageResolverConstructor,
  ) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.usage_resolvers.insert(package, backend_type, constructor)
  }

  /// The registration of `backend_type`, or `None` when no package registered it.
  pub fn backend_type_of(&self, backend_type: &str) -> Option<&BackendTypeRegistration> {
    self.backend_types.get(backend_type)
  }

  /// The launch parts that resuming `session_id` takes on `backend_type`: the flags that go before the launch's own
  /// flags, and the native id the launch carries. A type whose style has no resume path, or an unregistered type,
  /// fails and names the type.
  pub fn resume_parts(&self, backend_type: &str, session_id: &str) -> anyhow::Result<(Vec<String>, Option<String>)> {
    let Some(registration) = self.backend_types.get(backend_type) else {
      bail!("Unknown backend type: {backend_type}");
    };
    match registration.traits.resume {
      ResumeStyle::CliFlag => Ok((vec!["--resume".to_string(), session_id.to_string()], None)),
      ResumeStyle::NativeId => Ok((Vec::new(), Some(session_id.to_string()))),
      ResumeStyle::Unsupported => {
        bail!("backend type {backend_type} has no resume path, so it cannot continue session {session_id}")
      }
    }
  }

  /// True when a registered backend type has a native one-shot that runs without tools.
  pub fn backend_type_has_tool_less_one_shot(&self, backend_type: &str) -> bool {
    self.backend_types.get(backend_type).is_some_and(|registration| registration.factory.one_shot_is_tool_less())
  }

  /// The lifecycle of `backend_type`: its registered lifecycle, or the default one. An unregistered type fails.
  pub fn lifecycle_for(&self, backend_type: &str) -> anyhow::Result<Arc<dyn BackendLifecycle>> {
    match self.backend_types.get(backend_type) {
      Some(registration) => Ok(registration.lifecycle.clone().unwrap_or_else(|| Arc::clone(&self.default_lifecycle))),
      None => bail!("Unknown backend type: {backend_type}"),
    }
  }

  /// The serve transport of `backend_type`, or `None` when the type registered none.
  pub fn serve_transport(&self, backend_type: &str) -> Option<Arc<dyn ServeTransport>> {
    self.backend_types.get(backend_type)?.lifecycle.as_ref()?.serve_transport()
  }

  /// Every registered lifecycle, each once, in registration order. Types without one are left out.
  /// Binds every registered lifecycle to the owners the startup state holds. A lifecycle that needs an owner the state
  /// does not hold fails here.
  pub fn bind_lifecycles(&self, startup: &StartupState) -> anyhow::Result<()> {
    for lifecycle in self.lifecycles() {
      lifecycle.bind_startup(startup)?;
    }
    Ok(())
  }

  pub fn lifecycles(&self) -> Vec<Arc<dyn BackendLifecycle>> {
    let mut found: Vec<Arc<dyn BackendLifecycle>> = Vec::new();
    for registration in self.backend_types.values() {
      if let Some(lifecycle) = &registration.lifecycle
        && !found.iter().any(|known| Arc::ptr_eq(known, lifecycle))
      {
        found.push(Arc::clone(lifecycle));
      }
    }
    found
  }

  /// Drops the session's pending idle timer on every backend that keeps one: a session that changes backend keeps
  /// none.
  pub fn disarm_idle_compaction(&self, session_id: &str) {
    for lifecycle in self.lifecycles() {
      lifecycle.disarm_idle_compaction(session_id);
    }
  }

  /// The wait for the session's running idle compaction on every backend that keeps one.
  pub async fn settle_idle_compaction(&self, session_id: &str) -> anyhow::Result<()> {
    for lifecycle in self.lifecycles() {
      lifecycle.settle_idle_compaction(session_id).await?;
    }
    Ok(())
  }

  /// The type whose family prefix starts `backend_id`, or `None`. It names the type of a backend id that config no
  /// longer defines.
  pub fn type_for_family_prefix(&self, backend_id: &str) -> Option<&'static str> {
    self.backend_types.values().find_map(|registration| {
      let prefix = registration.traits.family_prefix?;
      backend_id.starts_with(prefix).then_some(registration.type_name)
    })
  }

  /// The one type that serves the translate fallback. None registered is an error.
  pub fn translate_fallback(&self) -> anyhow::Result<&BackendTypeRegistration> {
    match self.backend_types.values().find(|registration| registration.translate_fallback) {
      Some(registration) => Ok(registration),
      None => bail!("no backend type serves the translate fallback"),
    }
  }

  /// The backend of `option`'s type, built with its factory.
  pub fn build_backend(
    &self,
    option: &BackendOption,
    cfg: &CharlieBotConfig,
    launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let Some(registration) = self.backend_types.get(&option.backend_type) else {
      bail!("Unknown backend type: {}", option.backend_type);
    };
    registration.factory.build(Some(option), cfg, launch)
  }

  /// The application of every child-environment edit to `env`, in registration order.
  pub fn apply_child_env(&self, env: &mut Env) {
    for edit in self.child_envs.values() {
      edit(env);
    }
  }

  /// The context limits of `kind`, or `None` when no package registered the kind.
  /// A matching backend provider takes precedence when `option` names its type.
  pub fn reading_limits_for(
    &self,
    kind: &str,
    run_kind: RunKind,
    option: Option<&BackendOption>,
  ) -> Option<ContextLimits> {
    self
      .backend_reading_limits_for(kind, run_kind, option)
      .or_else(|| self.reading_limits.get(kind).map(|limits| limits(run_kind)))
  }

  /// The context limits that the option's own type registered for `kind`, or `None` when its type registered none.
  /// Only these limits read the option's configured fields; the kind's shared limits are not a fact of the option.
  pub fn backend_reading_limits_for(
    &self,
    kind: &str,
    run_kind: RunKind,
    option: Option<&BackendOption>,
  ) -> Option<ContextLimits> {
    let option = option?;
    self
      .backend_reading_limits
      .iter()
      .find(|registration| registration.backend_type == option.backend_type && registration.reading_kind == kind)
      .map(|registration| (registration.limits)(option, run_kind))
  }

  /// The usage-resolver constructor of `backend_type`, or `None` when the type has none.
  pub fn usage_resolver_for(&self, backend_type: &str) -> Option<UsageResolverConstructor> {
    self.usage_resolvers.get(backend_type).cloned()
  }
}

/// A package's routes with their full paths, with the feature context applied as the router's state. The
/// server merges the routers in registration order.
pub type RouterBuilder = fn(&Arc<FeatureContext>) -> Router;

/// Whether a request path falls under one of a router's routes, whatever the method. The trailing-slash redirect
/// asks it of every router, as it asks the server's own route families.
pub type PathMatch = fn(&str) -> bool;

/// The request data a registered WebSocket route receives after the gate authorizes its upgrade.
pub struct WebSocketRequest {
  /// The decoded request path.
  pub path: String,
  /// The decoded path segments captured by `*`, in pattern order.
  pub segments: Vec<String>,
  /// The raw query string, or an empty string when the request has no query.
  pub query: String,
  /// The upgrade that the route accepts to start its WebSocket connection.
  pub upgrade: WebSocketUpgrade,
}

/// One WebSocket handler. The gate supplies the same feature context used to build package routers.
pub type WebSocketHandler = fn(Arc<FeatureContext>, WebSocketRequest) -> BoxFuture<'static, Response>;

/// A matching WebSocket registration and the path segments captured by its `*` wildcards.
pub struct WebSocketMatch {
  /// The registered handler.
  pub handler: WebSocketHandler,
  /// The decoded segments captured by `*`, in pattern order.
  pub segments: Vec<String>,
}

/// Which request paths a router claims, whatever the method. The trailing-slash redirect asks every router.
pub enum PathClaim {
  /// The route patterns the router mounts.
  Patterns(RouteClaims),
  /// A predicate over the decoded path, for a router whose claims are not route patterns.
  Predicate(PathMatch),
}

/// One registered router.
pub struct RouterRegistration {
  pub package: &'static str,
  pub build: RouterBuilder,
  pub claim: PathClaim,
}

impl RouterRegistration {
  /// Whether the router claims a decoded request path.
  pub fn claims(&self, path: &str) -> bool {
    match &self.claim {
      PathClaim::Patterns(routes) => routes.claims(path),
      PathClaim::Predicate(matches) => matches(path),
    }
  }
}

/// When a service starts: `Early` right after the crash-recovery step starts, `Ready` after the trigger step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
  Early,
  Ready,
}

/// What the lifespan hands each service's `start`.
pub struct ServiceContext {
  pub features: Arc<FeatureContext>,
  /// The resolution of the crash-recovery step's end. A service that reads recovered state awaits it.
  pub recovery_done: Shared<BoxFuture<'static, ()>>,
}

/// A background service (`wiring.register_service`). A service stops in reverse registration order, ready
/// services first. `stop` returns at once when `start` never ran.
pub trait Service: Send + Sync {
  fn name(&self) -> &'static str;
  fn phase(&self) -> Phase;
  fn start<'a>(&'a self, ctx: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>>;
  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>>;
}

/// A file view (`wiring.register_file_view`). The file server asks each view, in registration order, before it
/// serves a path; `path` is the absolute path without its leading "/". `Ok(Some)` answers the request, `Ok(None)`
/// passes it on, and `Err` is the error response.
pub trait FileView: Send + Sync {
  fn view<'a>(
    &'a self,
    features: &'a FeatureContext,
    request: &'a Parts,
    path: &'a str,
  ) -> BoxFuture<'a, Result<Option<Response>, Response>>;
}

/// A config check (`config_registry.register_config_check`) runs after every config load. It fails with its message.
pub type CheckFn = fn(&CharlieBotConfig) -> Result<(), String>;

/// A startup check (`wiring.register_startup_check`) runs once before the server serves. It reads the registry, so it
/// can resolve the usage sources and backend attributions the packages registered. It fails with its message.
pub type StartupCheckFn = fn(&Registry, &CharlieBotConfig) -> Result<(), String>;

/// A diff root (`wiring.register_diff_root`): the diff view also accepts repositories under the path it returns.
pub type DiffRootFn = fn(&CharlieBotConfig) -> PathBuf;

/// A scheduled handler (`scheduled_handlers.register_handler`): a cron task with `handler: <name>` awaits it, and
/// the `Ok` string is the fire's summary.
pub type ScheduledHandlerFn = fn(Arc<FeatureContext>) -> BoxFuture<'static, anyhow::Result<String>>;

impl Registry {
  /// The registration of a router (`wiring.register_router`). Routers merge in registration order.
  pub fn router(&mut self, build: RouterBuilder, matches: PathMatch) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.routers.push(RouterRegistration { package, build, claim: PathClaim::Predicate(matches) });
    Ok(())
  }

  /// The registration of a router by the route patterns it mounts, in axum's syntax (`wiring.register_router`). Routers
  /// merge in registration order.
  pub fn router_patterns(&mut self, build: RouterBuilder, patterns: &[&str]) -> Result<(), RegistryError> {
    let package = self.owner()?;
    let claims = RouteClaims::new(patterns).map_err(|error| RegistryError { package, message: error.to_string() })?;
    self.routers.push(RouterRegistration { package, build, claim: PathClaim::Patterns(claims) });
    Ok(())
  }

  /// The registration of an authenticated WebSocket route. Each `*` matches one non-empty path segment.
  pub fn websocket(&mut self, pattern: &'static str, handler: WebSocketHandler) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.websocket_routes.insert(package, pattern, handler)
  }

  /// The first registered handler whose pattern matches `path`, with captured segments in pattern order.
  pub fn websocket_match(&self, path: &str) -> Option<WebSocketMatch> {
    let path_segments: Vec<&str> = path.split('/').collect();
    self.websocket_routes.pairs().find_map(|(pattern, handler)| {
      let pattern_segments: Vec<&str> = pattern.split('/').collect();
      if pattern_segments.len() != path_segments.len() {
        return None;
      }
      let mut segments = Vec::new();
      let segment_pairs = pattern_segments.iter().zip(&path_segments);
      for (expected, actual) in segment_pairs {
        if *expected == "*" {
          if actual.is_empty() {
            return None;
          }
          segments.push((*actual).to_string());
        } else if expected != actual {
          return None;
        }
      }
      Some(WebSocketMatch { handler: *handler, segments })
    })
  }

  /// The registration of a service under its own name (`wiring.register_service`).
  pub fn service(&mut self, service: Arc<dyn Service>) -> Result<(), RegistryError> {
    let package = self.owner()?;
    let name = service.name();
    self.services.insert(package, name, service)
  }

  /// The registration of the plan-registry reader. `web_reply` reads a session's plan links through it.
  pub fn plan_registry(&mut self, read: PlanRegistryFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.plan_registry.insert_single(package, "plan_registry", read)
  }

  /// The registered plan-registry reader; a server with none fails rather than reading plan links without it.
  pub fn plan_registry_reader(&self) -> anyhow::Result<PlanRegistryFn> {
    self.plan_registry.values().next().copied().ok_or_else(|| anyhow::anyhow!("no package registers the plan registry"))
  }

  /// The registration of the reader of the derived Waiting on you items. `web_reply` lists them beside the
  /// stored items.
  pub fn derived_waiting_items(&mut self, read: OpenWaitingItemsFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.derived_waiting_items.insert_single(package, "derived_waiting_items", read)
  }

  /// The registered derived Waiting on you reader; a server with none fails rather than hiding the host waits.
  pub fn derived_waiting_items_reader(&self) -> anyhow::Result<OpenWaitingItemsFn> {
    self
      .derived_waiting_items
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("no package registers the derived Waiting on you reader"))
  }

  /// The registration of the reader of the host login records.
  pub fn host_logins(&mut self, read: HostLoginsFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.host_logins.insert_single(package, "host_logins", read)
  }

  /// The registered host login reader; a server with none fails rather than gating a fire without host state.
  pub fn host_logins_reader(&self) -> anyhow::Result<HostLoginsFn> {
    self
      .host_logins
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("no package registers the host login reader"))
  }

  /// The registration of the bound-round readers of scheduled tasks.
  pub fn bound_round(&mut self, readers: BoundRoundReaders) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.bound_rounds.insert_single(package, "bound_round", readers)
  }

  /// The registered bound-round readers; a server with none fails rather than starting a bound round it cannot check.
  pub fn bound_round_readers(&self) -> anyhow::Result<BoundRoundReaders> {
    self
      .bound_rounds
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("no package registers the bound round readers"))
  }

  /// The registration of the owner of lost turns' scheduled-trigger inputs.
  pub fn lost_trigger(&mut self, on_lost: LostTriggerFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.lost_triggers.insert_single(package, "lost_trigger", on_lost)
  }

  /// The registered owner of lost turns' trigger inputs, or `None` when no package registers one.
  pub fn lost_trigger_observer(&self) -> Option<LostTriggerFn> {
    self.lost_triggers.values().next().copied()
  }

  /// The registration of the reader of the sessions that hold a next fire through a bound scheduled task.
  pub fn bound_next_fire(&mut self, read: BoundNextFireFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.bound_next_fire.insert_single(package, "bound_next_fire", read)
  }

  /// The registered bound-next-fire reader; a server with none fails rather than answering a turn's wake check without
  /// the scheduled tasks.
  pub fn bound_next_fire_reader(&self) -> anyhow::Result<BoundNextFireFn> {
    self
      .bound_next_fire
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("no package registers the bound next fire reader"))
  }

  /// The registration of the probe of one host.
  pub fn host_probe(&mut self, probe: HostProbeFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.host_probes.insert_single(package, "host_probe", probe)
  }

  /// The registered host probe; a server with none fails rather than starting a fire that it cannot check.
  pub fn host_probe_reader(&self) -> anyhow::Result<HostProbeFn> {
    self.host_probes.values().next().copied().ok_or_else(|| anyhow::anyhow!("no package registers the host probe"))
  }

  /// The registration of the fork-assertion runner. `web_reply`'s status gate runs a linked page through it.
  pub fn fork_assertions(&mut self, run: ForkAssertionsFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.fork_assertions.insert_single(package, "fork_assertions", run)
  }

  /// The registered fork-assertion runner; a host with none fails rather than gating a page without it.
  pub fn fork_assertions_runner(&self) -> anyhow::Result<ForkAssertionsFn> {
    self
      .fork_assertions
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("no package registers the fork assertions"))
  }

  /// The registration of the user DM hook.
  pub fn user_dm(&mut self, dm: UserDmFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.user_dm.insert_single(package, "user_dm", dm)
  }

  /// The registered user DM sender; fails when no package registers one.
  pub fn user_dm_sender(&self) -> anyhow::Result<UserDmFn> {
    self.user_dm.values().next().copied().ok_or_else(|| anyhow::anyhow!("no package registers the user DM sender"))
  }

  /// The registration of the host-owner DM hook.
  pub fn owner_dm(&mut self, dm: OwnerDmFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.owner_dm.insert_single(package, "owner_dm", dm)
  }

  /// The registered host-owner DM sender; fails when no package registers one.
  pub fn owner_dm_sender(&self) -> anyhow::Result<OwnerDmFn> {
    self.owner_dm.values().next().copied().ok_or_else(|| anyhow::anyhow!("no package registers the owner DM sender"))
  }

  /// The registration of the worktree remover (`runtime.tasks`).
  pub fn worktree_removal(&mut self, remove: WorktreeRemovalFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.worktree_removals.insert_single(package, "worktree_removal", remove)
  }

  /// The registered worktree remover; a server with none fails rather than sweeping a worktree it cannot remove.
  pub fn worktree_remover(&self) -> anyhow::Result<WorktreeRemovalFn> {
    self
      .worktree_removals
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("no package registers the worktree remover"))
  }

  /// The registration of a file view (`wiring.register_file_view`).
  pub fn file_view(&mut self, name: &'static str, view: Arc<dyn FileView>) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.file_views.insert(package, name, view)
  }

  /// The registration of a startup check (`wiring.register_startup_check`).
  pub fn startup_check(&mut self, name: &'static str, check: StartupCheckFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.startup_checks.insert(package, name, check)
  }

  /// The registration of a config check (`config_registry.register_config_check`).
  pub fn config_check(&mut self, name: &'static str, check: CheckFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.config_checks.insert(package, name, check)
  }

  /// The registration of a diff root (`wiring.register_diff_root`).
  pub fn diff_root(&mut self, name: &'static str, root: DiffRootFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.diff_roots.insert(package, name, root)
  }

  /// The registration of a scheduled handler under its task name (`scheduled_handlers.register_handler`).
  pub fn scheduled_handler(&mut self, name: &'static str, handler: ScheduledHandlerFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.scheduled_handlers.insert(package, name, handler)
  }

  /// The routers in registration order.
  pub fn routers(&self) -> &[RouterRegistration] {
    &self.routers
  }

  /// The services that start in `phase`, in registration order.
  pub fn services_in(&self, phase: Phase) -> Vec<Arc<dyn Service>> {
    self.services.values().filter(|service| service.phase() == phase).cloned().collect()
  }

  /// The file views in registration order.
  pub fn file_views(&self) -> impl Iterator<Item = (&'static str, &Arc<dyn FileView>)> {
    self.file_views.pairs()
  }

  /// The startup checks in registration order.
  pub fn startup_checks(&self) -> impl Iterator<Item = (&'static str, StartupCheckFn)> + '_ {
    self.startup_checks.pairs().map(|(name, check)| (name, *check))
  }

  /// The diff roots in registration order.
  pub fn diff_roots(&self) -> impl Iterator<Item = (&'static str, DiffRootFn)> + '_ {
    self.diff_roots.pairs().map(|(name, root)| (name, *root))
  }

  /// The scheduled handler registered under `name`, or `None` when no package registered it.
  pub fn scheduled_handler_named(&self, name: &str) -> Option<ScheduledHandlerFn> {
    self.scheduled_handlers.get(name).copied()
  }
}

/// A zero-argument callable a template calls at render (`page_render.register_template_global`). The function sees
/// the live config and credentials through the feature context. An `Err` fails the render with its message.
pub type TemplateGlobalFn = fn(&FeatureContext) -> Result<minijinja::Value, String>;

/// How long a template global's value holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemplateGlobalScope {
  /// The value reads other live state, such as the search path or the checkout, so the engine evaluates it at every
  /// render.
  Live,
  /// The value depends only on the config and the credentials, so the engine reuses it until either file moves.
  Stable,
}

/// One registered template global: the function and how long its value holds.
#[derive(Clone, Copy)]
pub struct TemplateGlobalRegistration {
  pub function: TemplateGlobalFn,
  pub scope: TemplateGlobalScope,
}

/// One `/home` page card (`page_render.register_home_card`). Cards list in registration order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HomeCard {
  pub name: &'static str,
  pub url: &'static str,
  pub description: &'static str,
}

impl Registry {
  /// The registration of a template global whose value depends only on the config and the credentials
  /// (`page_render.register_template_global` with `stable=True`). The engine evaluates it at the next render and
  /// reuses that value until either file moves.
  pub fn template_global_stable(&mut self, name: &'static str, global: TemplateGlobalFn) -> Result<(), RegistryError> {
    self.register_global(name, global, TemplateGlobalScope::Stable)
  }

  /// The registration of a template global (`page_render.register_template_global`). The engine evaluates it at
  /// every render, so its value may follow any live state the feature context reaches.
  pub fn template_global(&mut self, name: &'static str, global: TemplateGlobalFn) -> Result<(), RegistryError> {
    self.register_global(name, global, TemplateGlobalScope::Live)
  }

  fn register_global(
    &mut self,
    name: &'static str,
    global: TemplateGlobalFn,
    scope: TemplateGlobalScope,
  ) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.template_globals.insert(package, name, TemplateGlobalRegistration { function: global, scope })
  }

  /// The registration of a home-page card (`page_render.register_home_card`).
  pub fn home_card(&mut self, card: HomeCard) -> Result<(), RegistryError> {
    self.owner()?;
    self.home_cards.push(card);
    Ok(())
  }

  /// The registered packages in registration order: the template search path and the static mounts follow it.
  pub fn page_packages(&self) -> &[&'static str] {
    &self.page_packages
  }

  /// The template globals with their names, in registration order.
  pub fn template_globals(&self) -> impl Iterator<Item = (&'static str, TemplateGlobalRegistration)> + '_ {
    self.template_globals.pairs().map(|(name, global)| (name, *global))
  }

  /// The home-page cards in registration order.
  pub fn home_cards(&self) -> &[HomeCard] {
    &self.home_cards
  }
}

/// Where an instruction segment's text came from, as the runtime's prompt assembly records it (`PromptSource`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptSource {
  pub scope: String,
  pub source_ref: String,
  pub source_session_id: Option<String>,
}

/// One ordered instruction unit (`task_prompts.RuleSegment`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleSegment {
  pub text: String,
  pub sources: Vec<PromptSource>,
  pub delivery: String,
}

/// A [`PromptSource::scope`] value: the shared base rules.
pub const SCOPE_BASE: &str = "base";
/// A [`PromptSource::scope`] value: a memory selection.
pub const SCOPE_MEMORY: &str = "memory";
/// A [`PromptSource::scope`] value: a subtree rule.
pub const SCOPE_SUBTREE: &str = "subtree";
/// A [`PromptSource::scope`] value: a node rule.
pub const SCOPE_NODE: &str = "node";
/// A [`PromptSource::scope`] value: a taste index segment.
pub const SCOPE_TASTE: &str = "taste";
/// A [`PromptSource::scope`] value: a session's status Goal, read into the goal block of a manager or worker prompt.
pub const SCOPE_GOAL: &str = "goal";

/// A [`RuleSegment::delivery`] value: the block's full text.
pub const DELIVERY_FULL: &str = "full";
/// A [`RuleSegment::delivery`] value: an index listing of the material.
pub const DELIVERY_INDEX: &str = "index";

/// The renderer of one persisted event type for the chat: the event in, the message out.
pub type EventRenderer = fn(&Value) -> Value;

/// One package's part in a master turn. Every step defaults to adding nothing.
pub trait TurnContribution: Send + Sync {
  /// Segments for the managed instructions of a run of `kind`. They follow the model overlay segments and precede
  /// the local rule segments, in registration order. A contribution reads its prompt docs through `repo`.
  fn instruction_segments(
    &self,
    _meta: &SessionMetadata,
    _kind: &str,
    _cfg: &CharlieBotConfig,
    _repo: &RepoRoot,
  ) -> anyhow::Result<Vec<RuleSegment>> {
    Ok(Vec::new())
  }

  /// The contribution's work when a turn's input is queued, before the user event is appended.
  fn before_turn<'a>(
    &'a self,
    _meta: &'a SessionMetadata,
    _cfg: &'a CharlieBotConfig,
    _features: &'a Arc<FeatureContext>,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  /// Whether this contribution's turn-end checks and failed-turn handling apply to a turn of `meta`'s session. Several
  /// contributions can apply to one session (a Manager bound to a thread gets the web checks and the thread's reply
  /// check); each check runs on the applicable contribution that names it. The answer reads only the stored metadata.
  fn applies_to_turn(&self, _meta: &SessionMetadata) -> bool {
    false
  }

  /// Attaches a turn-end check's notice, which the check passed with, to a message of the turn `turn` in the session
  /// `session_id`. `turn` is the turn's events as the check read them. Resolves to `true` once the notice is attached,
  /// and to `false` when the turn has no message to attach it to; the runner then records the notice in the session
  /// without an input and forwards it to the parent. A failed delivery returns its error, and the check records that
  /// error.
  fn show_turn_notice<'a>(
    &'a self,
    _features: &'a Arc<FeatureContext>,
    _session_id: &'a str,
    _turn: &'a [Value],
    _message: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async { Err(anyhow::anyhow!("this contribution owns no turn-end notices")) })
  }

  /// Settles the session's turn that is ending, on every turn of the session, before the run's master_done is written:
  /// the turn's inputs are still the events after the last master_done. A failed turn gets it too.
  fn after_turn_end<'a>(
    &'a self,
    _features: &'a Arc<FeatureContext>,
    _session_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  /// Handles the contribution's existing errored-turn behavior after the run's master_done is persisted.
  fn after_failed_turn<'a>(
    &'a self,
    _features: &'a Arc<FeatureContext>,
    _session_id: &'a str,
    _done_event: &'a Value,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  /// The line that opens a user input in the turn prompt. Several contributions' lines join in registration order.
  fn input_preamble(&self, _meta: &SessionMetadata, _input_event: &Value) -> Option<String> {
    None
  }

  /// The status Goal text `meta` stores, or `None` when it stores none. An unreadable status fails the launch.
  fn status_goal(&self, _meta: &SessionMetadata) -> anyhow::Result<Option<String>> {
    Ok(None)
  }

  /// Chat renderers by event type. A type that two contributions render fails the registration.
  fn event_renderers(&self) -> Vec<(&'static str, EventRenderer)> {
    Vec::new()
  }

  /// True when this contribution marks the session unread itself after a clean turn, so the runtime skips its mark.
  fn claims_turn_end_unread(&self, _meta: &SessionMetadata) -> bool {
    false
  }

  /// The names of the turn-end checks this contribution answers. Each name in the hook list runs on the applicable
  /// contribution that names it; a name that no registered contribution answers fails the checkpoint.
  fn turn_end_check_names(&self) -> &'static [&'static str] {
    &[]
  }

  /// Answers the turn-end check `name` for the turn `input`. Called only for a name that `turn_end_check_names` lists.
  fn run_turn_end_check<'a>(
    &'a self,
    _name: &'a str,
    _features: &'a Arc<FeatureContext>,
    _input: &'a TurnInput,
  ) -> BoxFuture<'a, anyhow::Result<CheckResult>> {
    Box::pin(async { Err(anyhow::anyhow!("this contribution owns no turn-end checks")) })
  }
}

impl Registry {
  /// The contributions whose turn-end checks apply to a turn of `meta`'s session, in registration order.
  pub fn turn_contributions_for(&self, meta: &SessionMetadata) -> Vec<Arc<dyn TurnContribution>> {
    self.turn_contributions.values().filter(|contribution| contribution.applies_to_turn(meta)).map(Arc::clone).collect()
  }

  /// Whether some registered contribution answers the turn-end check `name`.
  pub fn answers_turn_end_check(&self, name: &str) -> bool {
    self.turn_contributions.values().any(|contribution| contribution.turn_end_check_names().contains(&name))
  }

  /// The registration of a turn contribution. A chat renderer type that an
  /// earlier contribution, or this one, already renders fails here, at the aggregator's build.
  pub fn turn_contribution(
    &mut self,
    name: &'static str,
    contribution: Arc<dyn TurnContribution>,
  ) -> Result<(), RegistryError> {
    let package = self.owner()?;
    let mut rendered: Vec<&'static str> = self
      .turn_contributions
      .values()
      .flat_map(|known| known.event_renderers().into_iter().map(|(event_type, _)| event_type))
      .collect();
    for (event_type, _) in contribution.event_renderers() {
      if rendered.contains(&event_type) {
        return Err(RegistryError {
          package,
          message: format!("event type {event_type:?} is rendered by more than one turn contribution"),
        });
      }
      rendered.push(event_type);
    }
    self.turn_contributions.insert(package, name, contribution)
  }

  /// The instruction segments of every contribution, in registration order.
  pub fn instruction_segments(
    &self,
    meta: &SessionMetadata,
    kind: &str,
    cfg: &CharlieBotConfig,
    repo: &RepoRoot,
  ) -> anyhow::Result<Vec<RuleSegment>> {
    let mut segments = Vec::new();
    for contribution in self.turn_contributions.values() {
      segments.extend(contribution.instruction_segments(meta, kind, cfg, repo)?);
    }
    Ok(segments)
  }

  /// The input preamble of `input_event`: the preambles that the contributions give, one line each, in registration
  /// order; `None` when no contribution gives one.
  pub fn input_preamble(&self, meta: &SessionMetadata, input_event: &Value) -> Option<String> {
    let preambles: Vec<String> = self
      .turn_contributions
      .values()
      .filter_map(|contribution| contribution.input_preamble(meta, input_event))
      .collect();
    (!preambles.is_empty()).then(|| preambles.join("\n"))
  }

  /// The status Goal text of `meta`, or `None` when it stores none. One contribution owns the status, so two that
  /// answer fail the call. A contribution that cannot read the status fails the call too.
  pub fn status_goal(&self, meta: &SessionMetadata) -> anyhow::Result<Option<String>> {
    let mut answers = Vec::new();
    for contribution in self.turn_contributions.values() {
      if let Some(goal) = contribution.status_goal(meta)? {
        answers.push(goal);
      }
    }
    match answers.len() {
      0 => Ok(None),
      1 => Ok(answers.pop()),
      _ => bail!("status Goal: more than one turn contribution answers for session {}", meta.id),
    }
  }

  /// True when a registered contribution marks the turn-end unread flag for `meta` itself.
  pub fn turn_end_unread_claimed(&self, meta: &SessionMetadata) -> bool {
    self.turn_contributions.values().any(|contribution| contribution.claims_turn_end_unread(meta))
  }

  /// The run of every contribution's `before_turn` in registration order.
  pub async fn before_turn(
    &self,
    meta: &SessionMetadata,
    cfg: &CharlieBotConfig,
    features: &Arc<FeatureContext>,
  ) -> anyhow::Result<()> {
    for contribution in self.turn_contributions.values() {
      contribution.before_turn(meta, cfg, features).await?;
    }
    Ok(())
  }
}

impl Registry {
  /// The registration of a sequence controller (`sequence_controllers.register_sequence_controller`). A repeated
  /// name fails.
  pub fn sequence_controller(
    &mut self,
    name: &'static str,
    controller: Arc<dyn SequenceController>,
  ) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.sequence_controllers.insert(package, name, controller)
  }

  /// The registered controllers in registration order.
  pub fn sequence_controllers(&self) -> impl Iterator<Item = &Arc<dyn SequenceController>> {
    self.sequence_controllers.values()
  }

  /// The registration of one platform's draft support. A repeated platform name fails.
  pub fn draft_platform(&mut self, name: &'static str, factory: DraftPlatformFactory) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.draft_platforms.insert(package, name, factory)
  }

  /// The constructor of the platform registered under `name`, or `None` when no package registered it.
  pub fn draft_platform_factory(&self, name: &str) -> Option<DraftPlatformFactory> {
    self.draft_platforms.get(name).cloned()
  }

  /// Whether a registered controller owns `meta`.
  pub fn sequence_owns_session(&self, meta: &SessionMetadata) -> bool {
    self.sequence_controllers().any(|controller| controller.owns_session(meta))
  }

  /// The binding of `session_id`. Two controllers that both bind one session fail.
  pub fn binding_for(&self, session_id: &str) -> anyhow::Result<Option<Arc<dyn SequenceBinding>>> {
    let mut found: Option<Arc<dyn SequenceBinding>> = None;
    for controller in self.sequence_controllers() {
      let Some(binding) = controller.binding(session_id) else {
        continue;
      };
      if found.is_some() {
        anyhow::bail!("multiple sequence controllers bind session {session_id:?}");
      }
      found = Some(binding);
    }
    Ok(found)
  }

  /// Merges every controller's listing fields into one row map. Every requested id has an entry, possibly empty.
  pub fn sequence_listing_fields(
    &self,
    session_ids: &[String],
    now: UtcDateTime,
  ) -> HashMap<String, Map<String, Value>> {
    let mut ids = session_ids.to_vec();
    ids.sort();
    ids.dedup();
    let mut fields: HashMap<String, Map<String, Value>> = ids.iter().map(|id| (id.clone(), Map::new())).collect();
    for controller in self.sequence_controllers() {
      for (session_id, controller_fields) in controller.listing_fields(&ids, now) {
        fields.entry(session_id).or_default().extend(controller_fields);
      }
    }
    fields
  }
}

impl Registry {
  /// The registration of a sidebar contribution (`sidebar_contributions.register_sidebar_contribution`).
  pub fn sidebar_contribution(
    &mut self,
    name: &'static str,
    contribution: Arc<dyn SidebarContribution>,
  ) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.sidebar_contributions.insert(package, name, contribution)
  }

  /// The sidebar contributions in registration order.
  pub fn sidebar_contributions(&self) -> impl Iterator<Item = &Arc<dyn SidebarContribution>> {
    self.sidebar_contributions.values()
  }
}

impl Registry {
  /// The registration of a usage source (`usage_source_registration.register_source`). A repeated name, or an id prefix
  /// that an
  /// earlier source holds, fails.
  pub fn usage_source(&mut self, source: UsageSource) -> Result<(), RegistryError> {
    let package = self.owner()?;
    for prefix in source.id_prefixes {
      if let Some(owner) = self.usage_sources.values().find(|known| known.id_prefixes.contains(prefix)) {
        return Err(RegistryError {
          package,
          message: format!("usage source {:?}: id prefix {prefix:?} already belongs to {:?}", source.name, owner.name),
        });
      }
    }
    self.usage_sources.insert(package, source.name, source)
  }

  /// Attribute the usage of backends of `backend_type` to the source named `source`
  /// (`usage_source_registration.attribute_backend_type`). The source may register after the attribution.
  pub fn attribute_backend_type(
    &mut self,
    backend_type: &'static str,
    source: &'static str,
  ) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.usage_attributions.insert(package, backend_type, source)
  }

  /// The usage sources in registration order.
  pub fn usage_sources(&self) -> impl Iterator<Item = &UsageSource> {
    self.usage_sources.values()
  }

  /// The source `backend_type` is attributed to, or `None` for a type with no usage source. An attribution to an
  /// unregistered source fails.
  pub fn usage_source_for(&self, backend_type: &str) -> anyhow::Result<Option<&UsageSource>> {
    let Some(name) = self.usage_attributions.get(backend_type) else {
      return Ok(None);
    };
    match self.usage_sources.get(name) {
      Some(source) => Ok(Some(source)),
      None => bail!("backend type {backend_type:?} is attributed to usage source {name:?}, which is not registered"),
    }
  }

  /// The quota accounts of every source that declares `quota_accounts` and that a configured backend option draws on,
  /// in source registration order. Every option counts, hidden or not, since a hidden option still runs through its
  /// pool. The first source error stops the call.
  pub fn quota_accounts(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> {
    let mut drawn = BTreeSet::new();
    for option in &cfg.backends.options {
      if let Some(source) = self.usage_source_for(&option.backend_type)? {
        drawn.insert(source.name);
      }
    }
    let mut accounts = Vec::new();
    for source in self.usage_sources.values() {
      if !drawn.contains(source.name) {
        continue;
      }
      let Some(implementation) = source.implementation.as_ref() else {
        continue;
      };
      if implementation.ops().quota_accounts {
        accounts.extend(implementation.quota_accounts(cfg)?);
      }
    }
    Ok(accounts)
  }

  /// The sweep of every source that declares `sweep`, in source registration order.
  pub fn sweep_all(&self, scope: &SweepScope) -> anyhow::Result<Vec<SourceSweep>> {
    self
      .usage_sources
      .values()
      .filter_map(|source| source.implementation.as_ref())
      .filter(|implementation| implementation.ops().sweep)
      .map(|implementation| implementation.sweep(scope))
      .collect()
  }
}

/// One lifespan step: it runs with the feature context and resolves when the step is done. A failure stops startup or
/// is returned by the step runner.
pub type StepFn = fn(Arc<FeatureContext>) -> BoxFuture<'static, anyhow::Result<()>>;

impl Registry {
  /// The registration of a pre-recovery step (for example the session cgroup sweep). Steps run in registration order.
  pub fn pre_recovery_step(&mut self, name: &'static str, step: StepFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.pre_recovery_steps.insert(package, name, step)
  }

  /// The registration of a recovery step. Steps run in registration order, each in its own task.
  pub fn recovery_step(&mut self, name: &'static str, step: StepFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.recovery_steps.insert(package, name, step)
  }

  /// The registration of the trigger step, which runs after recovery and before the ready services. At most one
  /// registers it.
  pub fn trigger_step(&mut self, name: &'static str, step: StepFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.trigger_step.insert_single(package, name, step)
  }

  /// The registration of a let-go step. Normal stops run it after the shutdown log; failed startup runs it
  /// during cleanup.
  pub fn let_go_step(&mut self, name: &'static str, step: StepFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.let_go_steps.insert(package, name, step)
  }
}

impl Registry {
  /// The pre-recovery steps in registration order.
  pub(crate) fn pre_recovery_steps(&self) -> Vec<(&'static str, StepFn)> {
    self.pre_recovery_steps.pairs().map(|(name, step)| (name, *step)).collect()
  }

  /// The recovery steps in registration order.
  pub(crate) fn recovery_steps(&self) -> Vec<(&'static str, StepFn)> {
    self.recovery_steps.pairs().map(|(name, step)| (name, *step)).collect()
  }

  /// The trigger step, if one is registered.
  pub(crate) fn trigger_entry(&self) -> Option<(&'static str, StepFn)> {
    self.trigger_step.pairs().next().map(|(name, step)| (name, *step))
  }

  /// The let-go steps in registration order.
  pub(crate) fn let_go_steps(&self) -> Vec<(&'static str, StepFn)> {
    self.let_go_steps.pairs().map(|(name, step)| (name, *step)).collect()
  }
}

/// The handles a feature uses at request time and in its services.
pub struct FeatureContext {
  /// The configuration read from `config.yaml`, reloaded when the file moves; a failed reload keeps the previous value.
  pub config: Arc<HotReload<CharlieBotConfig>>,
  /// The credentials read from `credentials.yaml`, reloaded when the file moves.
  pub credentials: Arc<HotReload<Credentials>>,
  /// The sole owner of session metadata and chat-event writes.
  pub store: Arc<Store>,
  /// The finished registry, read-only.
  pub registry: Arc<Registry>,
  /// The typed startup state that lifespan steps and services fill and route handlers read.
  pub startup: Arc<StartupState>,
}

/// The typed startup state: one value per Rust type. Lifespan steps and services insert the values they own, and
/// route handlers read them. A second value of one type is an error.
pub struct StartupState {
  values: RwLock<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
  stop: StartupStop,
}

impl Default for StartupState {
  fn default() -> Self {
    Self { values: RwLock::new(HashMap::new()), stop: StartupStop::default() }
  }
}

/// A state value inserted twice, or required before any step inserted it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateError(pub String);

impl fmt::Display for StateError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&self.0)
  }
}

impl std::error::Error for StateError {}

impl StartupState {
  /// Startup state that shares the process's stop request.
  pub fn with_stop(stop: StartupStop) -> Self {
    Self { values: RwLock::new(HashMap::new()), stop }
  }

  /// The stop request shared by startup steps.
  pub fn stop(&self) -> StartupStop {
    self.stop.clone()
  }

  /// The storage of `value` as the one value of its type.
  pub fn insert<T: Any + Send + Sync>(&self, value: T) -> Result<(), StateError> {
    let mut values = self.values.write().expect("the startup state lock is never poisoned");
    if values.contains_key(&TypeId::of::<T>()) {
      return Err(StateError(format!("the startup state already holds {}", type_name::<T>())));
    }
    values.insert(TypeId::of::<T>(), Arc::new(value));
    Ok(())
  }

  /// The value of type `T`, or `None` when no step inserted one.
  pub fn get<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
    let values = self.values.read().expect("the startup state lock is never poisoned");
    values.get(&TypeId::of::<T>()).map(|value| {
      Arc::clone(value).downcast::<T>().unwrap_or_else(|_| unreachable!("the entry is keyed by its own type"))
    })
  }

  /// The value of type `T`; a missing value fails with the type's name.
  pub fn require<T: Any + Send + Sync>(&self) -> Result<Arc<T>, StateError> {
    self.get::<T>().ok_or_else(|| StateError(format!("the startup state holds no {}", type_name::<T>())))
  }
}

#[cfg(test)]
mod usage_tests {
  use std::sync::atomic::{AtomicUsize, Ordering};

  use super::*;
  use crate::usage::{NativeCacheRead, QuotaAccount, UsageOps, UsageSourceImpl};

  struct QuotaSource {
    error: Option<&'static str>,
    calls: Arc<AtomicUsize>,
  }

  impl UsageSourceImpl for QuotaSource {
    fn ops(&self) -> UsageOps {
      UsageOps { quota_accounts: true, ..UsageOps::default() }
    }

    fn quota_accounts(&self, _cfg: &CharlieBotConfig) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> {
      self.calls.fetch_add(1, Ordering::SeqCst);
      if let Some(error) = self.error {
        anyhow::bail!("{error}");
      }
      Ok(Vec::new())
    }
  }

  fn source(name: &'static str, error: Option<&'static str>, calls: Arc<AtomicUsize>) -> UsageSource {
    UsageSource {
      name,
      id_prefixes: &[],
      run_logs_only: false,
      native_input: crate::usage::NativeInput::Inclusive,
      native_scope: crate::usage::NativeScope::PerRun,
      native_cache_read: NativeCacheRead::CachedTokens,
      implementation: Some(Arc::new(QuotaSource { error, calls })),
    }
  }

  /// A configured option of `backend_type`. The gate reads only its type, so the other fields stay empty.
  fn option_of_type(backend_type: &str) -> BackendOption {
    BackendOption {
      id: backend_type.to_string(),
      label: backend_type.to_string(),
      model: String::new(),
      prompt_overlay: None,
      billing: None,
      backend_type: backend_type.to_string(),
      type_fields: serde_yaml::Mapping::new(),
      visible: true,
    }
  }

  #[test]
  fn quota_accounts_returns_the_first_source_error() {
    let first_calls = Arc::new(AtomicUsize::new(0));
    let second_calls = Arc::new(AtomicUsize::new(0));
    let mut registry = Registry::new();
    registry
      .usage_sources
      .insert("first-package", "first", source("first", Some("first source failed"), first_calls.clone()))
      .unwrap();
    registry.usage_sources.insert("second-package", "second", source("second", None, second_calls.clone())).unwrap();
    registry.usage_attributions.insert("first-package", "first-type", "first").unwrap();
    registry.usage_attributions.insert("second-package", "second-type", "second").unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut cfg = registry.load_config(home.path()).unwrap();
    cfg.backends.options = vec![option_of_type("first-type"), option_of_type("second-type")];

    let error = registry.quota_accounts(&cfg).err().unwrap();

    assert_eq!(error.to_string(), "first source failed");
    assert_eq!(first_calls.load(Ordering::SeqCst), 1);
    assert_eq!(second_calls.load(Ordering::SeqCst), 0);
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};

  use super::*;
  use axum::body::Body;
  use axum::response::Response;
  use futures_util::future::BoxFuture;

  struct NoBuild;

  impl BackendFactory for NoBuild {
    fn build(
      &self,
      _option: Option<&BackendOption>,
      _cfg: &CharlieBotConfig,
      _launch: LaunchArgs,
    ) -> anyhow::Result<Box<dyn AgentBackend>> {
      bail!("the resume routing tests build no backend")
    }
  }

  fn register_resume_styles(registry: &mut Registry) -> Result<(), RegistryError> {
    for (type_name, resume) in [
      ("synthetic-cli-flag", ResumeStyle::CliFlag),
      ("synthetic-native-id", ResumeStyle::NativeId),
      ("synthetic-no-resume", ResumeStyle::Unsupported),
    ] {
      registry.backend_type(BackendTypeRegistration {
        type_name,
        traits: BackendTraits {
          resume,
          restart_reattach: false,
          preassigned_session_id: false,
          family_prefix: None,
          manual_compact: false,
          compact_hint: None,
          resume_reloads_instructions: true,
        },
        option_model: |_| Ok(()),
        factory: Arc::new(NoBuild),
        lifecycle: None,
        translate_fallback: false,
      })?;
    }
    Ok(())
  }

  /// A resume continues the session through the type's style: a CLI flag, or the native id; a type without a resume
  /// path refuses by name, and an unregistered type fails.
  #[test]
  fn resume_parts_follow_the_registered_style() {
    let mut registry = Registry::new();
    registry.register_package("synthetic.resume", register_resume_styles).unwrap();

    assert_eq!(
      registry.resume_parts("synthetic-cli-flag", "session-1").unwrap(),
      (vec!["--resume".to_string(), "session-1".to_string()], None)
    );
    assert_eq!(
      registry.resume_parts("synthetic-native-id", "session-1").unwrap(),
      (Vec::new(), Some("session-1".to_string()))
    );
    let refusal = registry.resume_parts("synthetic-no-resume", "session-1").unwrap_err().to_string();
    assert!(refusal.contains("synthetic-no-resume"), "{refusal}");
    let unknown = registry.resume_parts("synthetic-unregistered", "session-1").unwrap_err().to_string();
    assert!(unknown.contains("synthetic-unregistered"), "{unknown}");
  }

  fn no_routes(_features: &Arc<FeatureContext>) -> axum::Router {
    axum::Router::new()
  }

  fn no_path(_path: &str) -> bool {
    false
  }

  fn global(_features: &FeatureContext) -> Result<minijinja::Value, String> {
    Ok(minijinja::Value::from(true))
  }

  fn session_slot(owner: &'static str) -> MetadataSlot {
    MetadataSlot {
      owner,
      on: MetadataFile::Session,
      after: None,
      fields: vec![SlotField { name: owner, default: serde_json::Value::Null }],
    }
  }

  /// A test package registered under the name `zeta`, which sorts after `alpha`: the tests check that the registration
  /// order, not the name order, drives the outputs.
  fn zeta(registry: &mut Registry) -> Result<(), RegistryError> {
    registry.router(no_routes, no_path)?;
    registry.metadata_slot(session_slot("zeta"))?;
    registry.template_global("zeta_global", global)
  }

  fn alpha(registry: &mut Registry) -> Result<(), RegistryError> {
    registry.router(no_routes, no_path)?;
    registry.metadata_slot(session_slot("alpha"))?;
    registry.template_global("alpha_global", global)
  }

  fn shared_global(registry: &mut Registry) -> Result<(), RegistryError> {
    registry.template_global("shared", global)
  }

  fn websocket_handler(_features: Arc<FeatureContext>, _request: WebSocketRequest) -> BoxFuture<'static, Response> {
    Box::pin(async { Response::new(Body::empty()) })
  }

  fn websocket_alpha(registry: &mut Registry) -> Result<(), RegistryError> {
    registry.websocket("/ws/test/*", websocket_handler)
  }

  fn websocket_zeta(registry: &mut Registry) -> Result<(), RegistryError> {
    registry.websocket("/ws/test/*", websocket_handler)
  }

  /// A failed step reads as the package's failure, with every context frame of the chain in the message.
  #[test]
  fn a_failed_step_names_the_package_and_the_whole_chain() {
    use anyhow::Context;

    let step: anyhow::Result<()> = Err(anyhow::anyhow!("HOME must be set")).context("reading the host");
    let error = registration_step("backends.example", step).unwrap_err();
    assert_eq!(error.package, "backends.example");
    assert_eq!(error.message, "reading the host: HOME must be set");
  }

  #[test]
  fn registration_order_drives_routes_and_metadata_keys() {
    let mut registry = Registry::new();
    registry.register_package("features.zeta", zeta).unwrap();
    registry.register_package("features.alpha", alpha).unwrap();

    let routers: Vec<&str> = registry.routers().iter().map(|route| route.package).collect();
    assert_eq!(routers, ["features.zeta", "features.alpha"]);
    assert_eq!(registry.page_packages(), ["features.zeta", "features.alpha"]);
    let owners: Vec<&str> = registry.metadata_slots().iter().map(|slot| slot.owner).collect();
    assert_eq!(owners, ["zeta", "alpha"]);
    let globals: Vec<&str> = registry.template_globals().map(|(name, _)| name).collect();
    assert_eq!(globals, ["zeta_global", "alpha_global"]);
  }

  #[test]
  fn duplicate_registration_fails_and_names_both_packages() {
    let mut registry = Registry::new();
    registry.register_package("features.alpha", shared_global).unwrap();
    let error = registry.register_package("features.zeta", shared_global).unwrap_err();
    assert_eq!(error.package, "features.zeta");
    assert!(error.message.contains("features.alpha"), "{error}");
  }

  #[test]
  fn duplicate_websocket_pattern_fails_and_names_both_packages() {
    let mut registry = Registry::new();
    registry.register_package("features.alpha", websocket_alpha).unwrap();
    let error = registry.register_package("features.zeta", websocket_zeta).unwrap_err();
    assert_eq!(error.package, "features.zeta");
    assert!(error.to_string().contains("features.alpha"), "{error}");
    assert!(error.to_string().contains("features.zeta"), "{error}");
  }

  #[test]
  fn a_package_listed_twice_fails() {
    let mut registry = Registry::new();
    registry.register_package("features.alpha", alpha).unwrap();
    let error = registry.register_package("features.alpha", alpha).unwrap_err();
    assert_eq!(error.package, "features.alpha");
  }

  #[test]
  fn a_registration_outside_a_package_fails() {
    let mut registry = Registry::new();
    assert!(registry.template_global("loose", global).is_err());
  }
}
