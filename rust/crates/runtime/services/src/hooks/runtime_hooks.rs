//! The feature context and `RuntimeHooks`, the registration tables they own, and the hook-kind types whose signatures
//! take the feature context.

use super::contracts::{
  BackendFactory, BackendReadingLimitsRegistration, BackendTraits, CheckFn, ChildEnvFn,
  CompactionRunFn, DiffRootFn, EmitFn, EventRenderer, ForkAssertionsFn, HomeCard, HookError,
  HookTable, HostLogin, IdleStartGate, Launch, LaunchContext, LaunchRefused, LaunchWatch,
  ListenerPlatform, OpenWaitingRow, OptionModel, PageGenreFn, PathClaim, Phase, PlanAnswer,
  PlanRegistryFn, ReadingLimitsFn, RuleSegment, RunFilesRetentionFn, ScheduledBinding,
  ScheduledRoundStart, ServeTransport, SessionContextStateFn, SessionPathRemovalFn, SideFork,
  StatusHoldsFn, SudoIsPendingFn, TemplateGlobalScope, UsageResolverConstructor, WebSocketRequest,
  WorktreeRemovalFn,
};
use crate::account_usage::AccountProvider;
use crate::auto_reply::AutomaticState;
use crate::child_env::Env;
use crate::draft::{DraftPlatform, DraftPlatformFactory, NewDraft, Origin, SendOutcome};
use crate::held_run_hooks::HeldRunsReader;
use crate::host_row::{AttentionRow, Finding, HostLoginRow, LoginWait, RowState};
use crate::lost_turn::LostTurn;
use crate::memory_hooks::MemoryEntriesReader;
use crate::page_gate::PageGateFn;
use crate::runtime_services::RuntimeServices;
use crate::sequence::SequenceController;
use crate::session_news::SessionNews;
use crate::sidebar::SidebarContribution;
use crate::taste_hooks::{PageForksReader, TasteHooks};
use crate::turn::{CheckResult, TurnInput};
use crate::usage::UsageSource;
use axum::Router;
use axum::http::request::Parts;
use axum::response::Response;
use charliebot_core::RepoRoot;
use charliebot_core::config::source::name_config_file;
use charliebot_core::config::{
  BackendOption, CharlieBotConfig, ConfigError, ConfigSchema, ConfigSection, OptionField,
};
use charliebot_core::credentials::Credentials;
use charliebot_core::hot_reload::HotReload;
use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, MetadataSlotValidator};
use charliebot_core::paths;
use charliebot_store::Store;
use charliebot_store::metadata::{SessionMetadata, ThreadMetadata, UtcDateTime};
use charliebot_store::run_records::RunKind;
use futures_util::future::{BoxFuture, Shared};
use serde_json::{Map, Value};
use std::any::Any;
use std::collections::HashSet;
use std::fmt::{Display, Formatter};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The handles a feature uses at request time and in its services.
pub struct FeatureContext {
  /// The configuration read from `config.yaml`, reloaded when the file moves; a failed reload keeps the previous value.
  pub config: Arc<HotReload<CharlieBotConfig>>,
  /// The credentials read from `credentials.yaml`, reloaded when the file moves.
  pub credentials: Arc<HotReload<Credentials>>,
  /// The sole owner of session metadata and chat-event writes.
  pub store: Arc<Store>,
  /// The hook tables the static wiring filled, read-only.
  pub hooks: Arc<RuntimeHooks>,
  /// The runtime-layer services every feature reads.
  pub services: RuntimeServices,
}

impl FeatureContext {
  /// The feature context over the handles the server builds before its lifespan starts.
  pub fn new(
    config: Arc<HotReload<CharlieBotConfig>>,
    credentials: Arc<HotReload<Credentials>>,
    store: Arc<Store>,
    hooks: Arc<RuntimeHooks>,
    services: RuntimeServices,
  ) -> Self {
    Self { config, credentials, store, hooks, services }
  }
}

/// The turn rule: whether a run is read-only. It decides each run from the run's own inputs.
pub trait ColleagueGate: Send + Sync {
  /// Whether run `run_id` of `session_id` is read-only: its current inputs carry a chat message from a person other than
  /// the operator. A read-only run is refused no request; its prompt carries the read-only rule.
  fn run_read_only<'a>(
    &'a self,
    features: &'a FeatureContext,
    session_id: &'a str,
    run_id: &'a str,
  ) -> BoxFuture<'a, bool>;
}

/// The drafts service: the operations that other features call through the registry. `features/drafts` registers it.
pub trait DraftOps: Send + Sync {
  /// Validates the draft and appends its `draft_registered` event. Returns the new draft id.
  fn register<'a>(
    &'a self,
    features: &'a FeatureContext,
    draft: NewDraft,
  ) -> BoxFuture<'a, anyhow::Result<String>>;

  /// Sends one registered draft under its lock, after the check that `origin` requires.
  fn send<'a>(
    &'a self,
    features: &'a Arc<FeatureContext>,
    session_id: &'a str,
    draft_id: &'a str,
    origin: Origin<'a>,
  ) -> BoxFuture<'a, anyhow::Result<SendOutcome>>;

  /// Whether no draft card of the page file carries an unsent message: each card's draft, or the newest draft that
  /// replaced it, is sent or withdrawn. A page that is no file is not settled.
  fn page_is_settled<'a>(
    &'a self,
    features: &'a FeatureContext,
    page: &'a Path,
  ) -> BoxFuture<'a, anyhow::Result<bool>>;

  /// The platform that sends the drafts of one name, built from the feature context.
  fn platform(
    &self,
    features: &FeatureContext,
    name: &str,
  ) -> anyhow::Result<Arc<dyn DraftPlatform>>;
}

/// The reader of the Slack auto-reply's automatic-send state. `features/chat_threads` registers it; the list page reads
/// it on each load, so the header follows the cron task file and the config as they are now.
pub trait AutoReplyStatus: Send + Sync {
  fn automatic(&self, features: &FeatureContext, session: &str) -> anyhow::Result<AutomaticState>;
}

pub type StoredInputHook =
  Arc<dyn Fn(charliebot_store::ChatEvent) -> BoxFuture<'static, ()> + Send + Sync>;

/// The hooks the static wiring fills at startup. The server shares it read-only (`Arc<RuntimeHooks>`).
pub struct RuntimeHooks {
  pub stored_input_hooks: Vec<StoredInputHook>,
  /// Every registered package in registration order. Each package's static files and templates join the pages.
  pub(crate) page_packages: Vec<&'static str>,
  /// The one colleague gate, which a chat platform's crate registers through the wiring; absent means no gate.
  pub(crate) colleague_gate: Option<Arc<dyn ColleagueGate>>,
  pub(crate) routers: Vec<RouterRegistration>,
  pub(crate) websocket_routes: HookTable<(WebSocketHandler, WebSocketAdmission)>,
  pub(crate) services: HookTable<Arc<dyn Service>>,
  pub(crate) file_views: HookTable<Arc<dyn FileView>>,
  pub(crate) startup_checks: HookTable<StartupCheckFn>,
  /// The startup checks that only test credentials. On a `config.star` home the server's own credential check covers
  /// them, and a missing credential does not stop the start.
  pub(crate) credential_checks: HookTable<StartupCheckFn>,
  pub(crate) config_checks: HookTable<CheckFn>,
  pub(crate) config_notices: HookTable<ConfigNoticeFn>,
  pub(crate) config_sections: HookTable<ConfigSection>,
  pub(crate) diff_roots: HookTable<DiffRootFn>,
  pub(crate) template_globals: HookTable<TemplateGlobalRegistration>,
  pub(crate) home_cards: Vec<HomeCard>,
  pub(crate) scheduled_handlers: HookTable<ScheduledHandlerFn>,
  pub(crate) must_scheduled_handlers: HookTable<()>,
  pub(crate) metadata_slots: Vec<MetadataSlot>,
  pub(crate) metadata_slot_validators: Vec<(&'static str, MetadataFile, MetadataSlotValidator)>,
  pub(crate) turn_contributions: HookTable<Arc<dyn TurnContribution>>,
  pub(crate) sidebar_contributions: HookTable<Arc<dyn SidebarContribution>>,
  pub(crate) usage_sources: HookTable<UsageSource>,
  /// Backend type name to the usage source its usage is attributed to.
  pub(crate) usage_attributions: HookTable<&'static str>,
  /// Each chat platform's REST base override, keyed by the platform name. A test home sets it before its features
  /// are built; production never sets one, so each platform calls its production base.
  pub(crate) api_base_overrides: HookTable<String>,
  /// Each chat platform's listener hook, keyed by the platform name. A server's hooks hold one list, so each test
  /// home's hooks hold the list of the platforms that home registered, with the handles of that home.
  pub(crate) listener_platforms: HookTable<Arc<dyn ListenerPlatform>>,
  pub(crate) backend_types: HookTable<BackendTypeRegistration>,
  /// Each backend type's `backends.options[]` field schema, keyed by the type name: what
  /// `charliebot config get backends` renders beside the shared option fields.
  pub(crate) option_schemas: HookTable<&'static [OptionField]>,
  pub(crate) child_envs: HookTable<ChildEnvFn>,
  pub(crate) reading_limits: HookTable<ReadingLimitsFn>,
  pub(crate) backend_reading_limits: Vec<BackendReadingLimitsRegistration>,
  pub(crate) usage_resolvers: HookTable<UsageResolverConstructor>,
  /// Each backend type's quota reading, keyed by the type name: what the Auto set selects on.
  /// Each backend type's account provider, keyed by the type name: the logins, quota buckets and live usage of the
  /// type's personal-subscription accounts.
  pub(crate) account_providers: HookTable<Arc<dyn AccountProvider>>,
  pub(crate) sequence_controllers: HookTable<Arc<dyn SequenceController>>,
  /// Each platform's draft support, keyed by the platform name its drafts carry.
  pub(crate) draft_platforms: HookTable<DraftPlatformFactory>,
  /// The one reader of a session's plan registry, which `features/artifacts` registers.
  pub(crate) plan_registry: HookTable<PlanRegistryFn>,
  /// The one reader of a session's stored Waiting on you list, which `features/web_reply` registers.
  pub(crate) status_holds: HookTable<StatusHoldsFn>,
  /// The one reader of a session's `/plans` answer, which the bootstrap answer carries.
  /// `features/artifacts` registers it.
  pub(crate) plan_answer: HookTable<PlanAnswer>,
  /// The readers of the derived Waiting on you items. Their rows have the open items' shape, and
  /// `features/web_reply` reads them through the registry.
  pub(crate) derived_waiting_items: HookTable<OpenWaitingItemsFn>,
  /// The derived readers whose items are login asks, which light their holder's sidebar mark. `triggers` and
  /// `features/cron` register one each.
  pub(crate) login_waiting_items: HookTable<OpenWaitingItemsFn>,
  /// The one reader of the host login records, which `features/host_auth` registers.
  pub(crate) host_logins: HookTable<HostLoginsFn>,
  /// The one probe of a host, which `features/host_auth` registers.
  pub(crate) host_probes: HookTable<HostProbeFn>,
  /// The one set of host row readers, which `features/host_auth` registers.
  pub(crate) host_rows: HookTable<HostRowReaders>,
  /// The one reader of the login rows that open sessions watch, which the triggers package registers.
  pub(crate) login_waits: HookTable<LoginWaitsFn>,
  /// The one set of sudo request readers, which `features/host_auth` registers.
  pub(crate) sudo_requests: HookTable<SudoRequestReaders>,
  /// The one set of readers that a bound delegate reads a scheduled task through, which `features/cron` registers.
  pub(crate) bound_rounds: HookTable<BoundRoundReaders>,
  /// The one owner of a turn's lost scheduled-trigger inputs, which `features/cron` registers.
  pub(crate) lost_triggers: HookTable<LostTriggerFn>,
  /// The one reader of the sessions that an enabled scheduled task binds with a next fire, which `features/cron`
  /// registers and `features/web_reply` reads for the pending-wake check.
  pub(crate) bound_next_fire: HookTable<BoundNextFireFn>,
  /// The one reader of the sessions that enabled scheduled tasks bind to a named handler, which `features/cron`
  /// registers and each handler's feature reads for its own sessions.
  pub(crate) handler_sessions: HookTable<HandlerSessionsFn>,
  pub(crate) session_news: HookTable<SessionNewsFn>,
  /// The one reader of each enabled scheduled task's bound session, which `features/cron` registers and the archive
  /// of `runtime/tasks` reads.
  pub(crate) bound_tasks: HookTable<BoundTasksFn>,
  /// The one drafts service, which `features/drafts` registers and the features that draft call through.
  pub(crate) draft_ops: HookTable<Arc<dyn DraftOps>>,
  /// The one reader of the Slack auto-reply's automatic-send state, which `features/chat_threads` registers and the
  /// list page reads for its header.
  pub(crate) auto_reply_status: HookTable<Arc<dyn AutoReplyStatus>>,
  /// The one fork-assertion runner of a page, which `features/artifacts` registers.
  pub(crate) fork_assertions: HookTable<ForkAssertionsFn>,
  /// The one delivery gate of a page's markup and layout, which `features/artifacts` registers.
  pub(crate) page_gate: HookTable<PageGateFn>,
  /// The one memory-entry reader, which `app/wiring` registers for the on-demand context engine.
  pub(crate) memory_entries: HookTable<Arc<dyn MemoryEntriesReader>>,
  /// The one held-run reader, which `runtime/tasks` registers for the pending-wake check.
  pub(crate) held_runs: HookTable<Arc<dyn HeldRunsReader>>,
  /// The one set of taste hooks, which `features/taste` registers.
  pub(crate) taste_hooks: HookTable<Arc<dyn TasteHooks>>,
  /// The one page-forks reader, which `features/artifacts` registers.
  pub(crate) page_forks: HookTable<Arc<dyn PageForksReader>>,
  /// The one page-answer close, which `features/web_reply` registers.
  pub(crate) page_answer_close: HookTable<PageAnswerClose>,
  /// The one page-genre reader, which `features/artifacts` registers.
  pub(crate) page_genre: HookTable<PageGenreFn>,
  /// The one runner that DMs a user, which `features/chat_threads` (the Slack platform) registers.
  pub(crate) user_dm: HookTable<UserDmFn>,
  /// The one runner that DMs the host owner, which `features/chat_threads` (the Slack platform) registers.
  pub(crate) owner_dm: HookTable<OwnerDmFn>,
  /// The one worktree remover, which `runtime.tasks` registers.
  pub(crate) worktree_removals: HookTable<WorktreeRemovalFn>,
  /// The one reader of the run files' retention, which `features/disk_sweep` registers.
  pub(crate) run_files_retentions: HookTable<RunFilesRetentionFn>,
  /// The one session-path remover, which the session runtime registers when it exists.
  pub(crate) session_path_removals: HookTable<SessionPathRemovalFn>,
  /// The lifecycle of a backend type that registered none: one process per run.
  pub(crate) default_lifecycle: Arc<dyn BackendLifecycle>,
  pub(crate) pre_recovery_steps: HookTable<StepFn>,
  pub(crate) recovery_steps: HookTable<StepFn>,
  pub(crate) trigger_step: HookTable<StepFn>,
  pub(crate) arm_idle: HookTable<ArmIdleFn>,
  pub(crate) idle_due: HookTable<IdleDueFn>,
  pub(crate) let_go_steps: HookTable<StepFn>,
}

impl RuntimeHooks {
  /// The colleague gate the wiring installs. A second installation fails.
  pub fn set_colleague_gate(&mut self, gate: Arc<dyn ColleagueGate>) -> Result<(), HookError> {
    if self.colleague_gate.is_some() {
      return Err(HookError("the colleague gate is already installed".to_string()));
    }
    self.colleague_gate = Some(gate);
    Ok(())
  }

  /// The REST base a platform's clients call in place of its production base. A second value for one platform fails.
  pub fn set_api_base_override(
    &mut self,
    platform: &'static str,
    base: String,
  ) -> Result<(), HookError> {
    self.api_base_overrides.insert(platform, base)
  }

  /// The REST base override for a platform, if one is set.
  pub fn api_base_override(&self, platform: &str) -> Option<&str> {
    self.api_base_overrides.get(platform).map(String::as_str)
  }

  /// The installed colleague gate, if any.
  pub fn colleague_gate(&self) -> Option<Arc<dyn ColleagueGate>> {
    self.colleague_gate.clone()
  }

  /// Runs one package's registration, then lists the package's page part after the earlier packages'. The wiring runs
  /// every package this way, in its order.
  pub fn install_package(
    &mut self,
    package: &'static str,
    register: impl FnOnce(&mut RuntimeHooks) -> Result<(), HookError>,
  ) -> Result<(), HookError> {
    register(self)?;
    self.add_page_package(package)
  }

  /// The page package the wiring lists, in list order. Each package's static files and templates join the pages.
  pub fn add_page_package(&mut self, package: &'static str) -> Result<(), HookError> {
    if self.page_packages.contains(&package) {
      return Err(HookError(format!("page package {package:?} is listed more than once")));
    }
    self.page_packages.push(package);
    Ok(())
  }

  /// The config schema the registered packages declare, for `charliebot_core::config::load_config`.
  pub fn config_schema(&self) -> ConfigSchema {
    ConfigSchema {
      sections: self.config_sections.values().copied().collect(),
      backend_types: self
        .backend_types
        .values()
        .map(|registration| registration.type_name)
        .collect(),
    }
  }

  /// The load of `<home>/config.yaml` with the registered schema, run through each backend type's option model and
  /// each config check on it. A failure fails the load, so a hot reload keeps the previous config.
  pub fn load_config(&self, home: &Path) -> Result<CharlieBotConfig, ConfigError> {
    let cfg = charliebot_core::config::load_config(home, &self.config_schema())?;
    let config_file = cfg.config_file();
    self.check_loaded(cfg, &config_file)
  }

  pub(super) fn check_loaded(
    &self,
    cfg: CharlieBotConfig,
    config_path: &Path,
  ) -> Result<CharlieBotConfig, ConfigError> {
    let config_file = paths::display(config_path);
    for option in &cfg.backends.options {
      let registration = self
        .backend_types
        .get(&option.backend_type)
        .expect("the loader accepts only registered backend types");
      (registration.option_model)(&option.type_fields).map_err(|message| {
        let entry = cfg
          .backends
          .entries
          .location(&option.id)
          .unwrap_or_else(|| format!("backends.options: backend {:?}", option.id));
        ConfigError(format!("{config_file}: {entry}: {message}"))
      })?;
    }
    for (_, check) in self.config_checks.pairs() {
      check(&cfg).map_err(|message| ConfigError(name_config_file(message, config_path)))?;
    }
    Ok(cfg)
  }

  /// The top-level config keys that packages own, with their parsers.
  pub fn config_sections(&self) -> impl Iterator<Item = &ConfigSection> {
    self.config_sections.values()
  }

  /// The registration of the top-level metadata keys one package owns in one file, in registration order. A second
  /// owner registration on one file fails (`metadata_slot_registration.register_metadata_fields`).
  pub fn metadata_slot(&mut self, slot: MetadataSlot) -> Result<(), HookError> {
    if self
      .metadata_slots
      .iter()
      .any(|registered| registered.owner == slot.owner && registered.on == slot.on)
    {
      return Err(HookError(format!(
        "metadata owner {:?} is already registered for {:?}",
        slot.owner, slot.on
      )));
    }
    self.metadata_slots.push(slot);
    Ok(())
  }

  /// The registration of one metadata slot with the validation the owner's Pydantic model applies to its values.
  pub fn metadata_slot_with_validator(
    &mut self,
    slot: MetadataSlot,
    validator: MetadataSlotValidator,
  ) -> Result<(), HookError> {
    let owner = slot.owner;
    let on = slot.on;
    self.metadata_slot(slot)?;
    self.metadata_slot_validators.push((owner, on, validator));
    Ok(())
  }

  /// The validator registered for one slot, if that package supplied one.
  pub fn metadata_slot_validator(
    &self,
    owner: &str,
    on: MetadataFile,
  ) -> Option<MetadataSlotValidator> {
    self
      .metadata_slot_validators
      .iter()
      .find(|(registered_owner, registered_on, _)| {
        *registered_owner == owner && *registered_on == on
      })
      .map(|(_, _, validator)| *validator)
  }

  /// The metadata slots in registration order. The store serializes the owners' keys in this order.
  pub fn metadata_slots(&self) -> Vec<MetadataSlot> {
    self.metadata_slots.clone()
  }

  /// The registration of the field that a chat platform's metadata slot holds as its thread origin, with the platform's
  /// name (`slack`, `discord`, `feishu`). The field must name a field of a metadata slot already registered, so a
  /// platform cannot name an origin it does not store.
  pub fn thread_origin_field(
    &mut self,
    platform: &'static str,
    field: &'static str,
  ) -> Result<(), HookError> {
    let stored = self
      .metadata_slots
      .iter()
      .any(|slot| slot.fields.iter().any(|slot_field| slot_field.name == field));
    if !stored {
      return Err(HookError(format!(
        "thread origin field {field:?} is not a field of a registered metadata slot"
      )));
    }
    crate::thread_origin::register_origin_field(platform, field);
    Ok(())
  }

  /// The registration of a config section's parser (`config_registry.register_config_section`).
  pub fn config_section(&mut self, section: ConfigSection) -> Result<(), HookError> {
    self.config_sections.insert(section.key, section)
  }

  /// The registration of a backend type's `backends.options[]` field schema: its type-specific fields in declaration
  /// order, with the value each holds when the entry omits it.
  ///
  /// `charliebot config get backends` renders an option from this schema. A backend package registers its own
  /// schema next to its [`RuntimeHooks::backend_type`] registration.
  pub fn option_schema(
    &mut self,
    backend_type: &'static str,
    schema: &'static [OptionField],
  ) -> Result<(), HookError> {
    self.option_schemas.insert(backend_type, schema)
  }

  /// The option schema `backend_type` registered, or `None` when the type registered none.
  pub fn registered_option_schema(&self, backend_type: &str) -> Option<&'static [OptionField]> {
    self.option_schemas.get(backend_type).copied()
  }

  /// The registration of a backend type's traits, option model, factory and lifecycle (`register_backend_type`).
  pub fn backend_type(&mut self, registration: BackendTypeRegistration) -> Result<(), HookError> {
    if registration.translate_fallback
      && self.backend_types.values().any(|known| known.translate_fallback)
    {
      return Err(HookError(format!(
        "backend type {:?} cannot serve the translate fallback: another type does",
        registration.type_name
      )));
    }
    self.backend_types.insert(registration.type_name, registration)
  }
}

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

/// The reader of the derived Waiting on you items, the whole home's list (`derived_waiting_items`).
pub type OpenWaitingItemsFn =
  for<'a> fn(&'a FeatureContext) -> BoxFuture<'a, anyhow::Result<Vec<OpenWaitingRow>>>;

/// The reader of the login rows that open sessions watch, one per row (`login_waits`).
pub type LoginWaitsFn =
  for<'a> fn(&'a FeatureContext) -> BoxFuture<'a, anyhow::Result<Vec<LoginWait>>>;

/// The reader of the sessions that an enabled scheduled task binds with a valid cron, at the given time
/// (`bound_next_fire`). It reads no session history, so the caller checks that a named session is open.
pub type BoundNextFireFn = fn(&Arc<FeatureContext>, UtcDateTime) -> anyhow::Result<HashSet<String>>;

pub type ArmIdleFn = Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
pub type IdleDueFn = fn(&Arc<FeatureContext>, &str, UtcDateTime) -> anyhow::Result<bool>;

/// The reader of the sessions' news (`session_news`): the features, the session that reads, and the time its replies
/// start after. A derived source that fails gives one item held by the reading session. The reader keeps what it has
/// read, so a caller asks with a time that never goes back.
pub type SessionNewsFn = Arc<
  dyn Fn(Arc<FeatureContext>, String, UtcDateTime) -> BoxFuture<'static, anyhow::Result<SessionNews>>
    + Send
    + Sync,
>;

/// The reader of the sessions that enabled scheduled tasks bind to one named handler (`handler_sessions`). A feature
/// reads each such session's log without reading the cron files itself.
pub type HandlerSessionsFn = fn(&FeatureContext, &str) -> anyhow::Result<Vec<String>>;

/// One enabled scheduled task and the session it binds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundTask {
  pub task: String,
  pub session_id: String,
}

/// The reader of every enabled scheduled task that binds a session (`bound_tasks`). A task whose file is broken is
/// left out.
pub type BoundTasksFn = fn(&FeatureContext) -> anyhow::Result<Vec<BoundTask>>;

/// The reader of the login record of every probed host (`host_auth.host_logins`). An unreadable state file is an error.
pub type HostLoginsFn = fn(&FeatureContext) -> anyhow::Result<Vec<HostLogin>>;

/// Probe one host now over a new connection, write the result back, and return the host's record
/// (`host_auth.probe_alias_now`).
pub type HostProbeFn =
  for<'a> fn(&'a FeatureContext, &'a str) -> BoxFuture<'a, anyhow::Result<HostLogin>>;

/// The reader of the configured login rows and their cached state (`host_auth.host_login_rows`).
pub type HostLoginRowsFn = fn(&FeatureContext) -> anyhow::Result<Vec<HostLoginRow>>;

/// The reader of the `/host-auth` rows that need the user or are broken (`host_auth.host_attention_rows`).
pub type HostAttentionRowsFn = fn(&FeatureContext) -> anyhow::Result<Vec<AttentionRow>>;

/// The row check that `/host-auth` and the write-time gate both run (`host_auth.host_row_check`).
pub type HostRowCheckFn = for<'a> fn(
  &'a FeatureContext,
  &'a str,
) -> BoxFuture<'a, anyhow::Result<Option<(RowState, Finding)>>>;

/// The readers that `features/host_auth` registers as one set: the login catalog, the rows that need attention, the row
/// check, and the check that a
/// `login` watch registration runs.
#[derive(Clone, Copy)]
pub struct HostRowReaders {
  pub rows: HostLoginRowsFn,
  pub attention: HostAttentionRowsFn,
  pub check: HostRowCheckFn,
  /// As `check`, except that a registration may open one connection to a Tailscale check-mode host
  /// (`host_auth.host_watch_check`).
  pub watch_check: HostRowCheckFn,
}

/// The readers that `features/host_auth` registers as one set for the sudo requests.
#[derive(Clone, Copy)]
pub struct SudoRequestReaders {
  pub is_pending: SudoIsPendingFn,
}

/// The page-answer close's item-id read: the ids of the session's stored Waiting on you items that a complete page
/// answer of `content` closes; empty for every other input, and for every failure of the page check.
pub type AnsweredItemsFn =
  for<'a> fn(&'a FeatureContext, &'a str, &'a str) -> BoxFuture<'a, anyhow::Result<Vec<String>>>;

/// The page-answer close's notice send: the `web_status_subtree` notice to the session's own page and its ancestors'
/// pages, sent after the event that carries the close is stored.
pub type NotifyAnsweredFn =
  for<'a> fn(&'a FeatureContext, &'a str) -> BoxFuture<'a, anyhow::Result<()>>;

/// The session's own stored `takeoff` Waiting on you items that link a host file: each item's id with that file.
pub type TakeoffPagesFn =
  for<'a> fn(&'a FeatureContext, &'a str) -> BoxFuture<'a, anyhow::Result<Vec<(String, PathBuf)>>>;

/// The page-answer close of `features/web_reply`, which `runtime/tasks` calls at the admission of a user message and
/// `features/drafts` at an operator's send.
#[derive(Clone, Copy)]
pub struct PageAnswerClose {
  pub answered_items: AnsweredItemsFn,
  pub notify_answered: NotifyAnsweredFn,
  pub takeoff_pages: TakeoffPagesFn,
}

/// The reader of a scheduled task's binding by name, or `None` when no valid task has that name.
pub type ScheduledBindingFn = for<'a> fn(
  &'a FeatureContext,
  &'a str,
)
  -> BoxFuture<'a, anyhow::Result<Option<ScheduledBinding>>>;

/// The starter of a scheduled task's round for a note (`None` for no note): the round's request id, arrival time, task
/// spec and backends. A task named by no valid file is an error. The owner implements it over the backend pool that
/// picks the round's member.
pub trait ScheduledRoundStarter: Send + Sync {
  fn start<'a>(
    &'a self,
    features: &'a FeatureContext,
    task: &'a str,
    note: Option<&'a str>,
  ) -> BoxFuture<'a, anyhow::Result<ScheduledRoundStart>>;
}

/// The first phase of the bound delegate's round check (`features/cron`), as `(features, task, session)`: the full
/// look at the task's children before the control lock. `InFlight` answers the worker session directly; `Clear`
/// hands back the recheck the caller runs while it holds the control lock, which looks again only at what can have
/// changed the answer since.
pub type ScheduledRoundScanFn =
  fn(&FeatureContext, &str, &str) -> anyhow::Result<ScheduledRoundLook>;

/// The bound delegate's look at a task's rounds, taken before the control lock.
pub enum ScheduledRoundLook {
  /// A round of the task is in flight in the named worker session.
  InFlight(String),
  /// No round was in flight at the look; the recheck compares what changed by the time the lock is held.
  Clear(Box<dyn ScheduledRoundRecheck>),
}

/// The under-lock half of the bound delegate's round check: it answers the worker session a round of the task is in
/// flight in now. A child that is new, or whose run records, facts or finishing state changed since the scan, is
/// looked at again; every other child answers from what the scan read.
pub trait ScheduledRoundRecheck: Send + Sync {
  fn recheck(&self, features: &FeatureContext) -> anyhow::Result<Option<String>>;
}

/// The three readers a bound delegate reads a scheduled task through, registered together by `features/cron`.
#[derive(Clone)]
pub struct BoundRoundReaders {
  pub binding: ScheduledBindingFn,
  pub round: Arc<dyn ScheduledRoundStarter>,
  pub round_in_flight: ScheduledRoundScanFn,
}

/// The owner's reaction to a turn that ended on a quota error with scheduled-trigger inputs, `features/cron`'s.
pub type LostTriggerFn =
  for<'a> fn(&'a FeatureContext, LostTurn) -> BoxFuture<'a, anyhow::Result<()>>;

/// The sender of a DM to a user (`slack.user_dm`).
pub type UserDmFn =
  for<'a> fn(&'a FeatureContext, &'a str, &'a str) -> BoxFuture<'a, anyhow::Result<String>>;

/// The sender of a DM to the host owner (`slack.owner_dm`).
pub type OwnerDmFn =
  for<'a> fn(&'a FeatureContext, &'a str) -> BoxFuture<'a, anyhow::Result<String>>;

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

/// The instructions file an agent backend auto-detects in its session cwd. Codex, OpenCode and Charlie Code share
/// this name.
pub const AGENTS_INSTRUCTIONS_FILE_NAME: &str = "AGENTS.md";

/// The instructions file Claude Code auto-detects. Codex reads it as its project-doc fallback when a worktree holds
/// no `AGENTS.md`.
pub const CLAUDE_INSTRUCTIONS_FILE_NAME: &str = "CLAUDE.md";

impl Display for LaunchRefused {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    f.write_str(&self.message)
  }
}

impl std::error::Error for LaunchRefused {}

/// What the runtime gives a backend's idle-compaction hook after a round (`claude_idle_compaction.arm`).
pub struct IdleArmContext<'a> {
  /// The server handles: the config, the session store, the registry and the typed startup state.
  pub features: &'a Arc<FeatureContext>,
  pub option: &'a BackendOption,
  pub session_id: &'a str,
  /// The session's backend id when its round started. The queue keeps it in the round's in-memory metadata, so a
  /// backend switch that lands on disk during the round does not change it.
  pub session_backend: &'a str,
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

/// What the runtime gives a backend's idle-compaction hook for a worker session whose turn ended with a pending trigger
/// (`BackendLifecycle::arm_worker_idle_compaction`).
pub struct WorkerIdleArmContext<'a> {
  pub features: &'a Arc<FeatureContext>,
  /// The backend option the worker's latest run names.
  pub option: &'a BackendOption,
  pub session_id: &'a str,
  /// The backend session id the latest run resumes (`RunRecord.native_session_id`).
  pub resume_id: &'a str,
  /// The kind of the latest run, which the compaction process is built for.
  pub run_kind: RunKind,
  /// The worktree or repo-less run directory the compaction process runs in.
  pub cwd: PathBuf,
  /// The base agent environment of the compaction process.
  pub base_env: Env,
  /// The writer of one event for the user.
  pub emit: EmitFn,
  /// The queue's compaction runner; `None` runs the hook's own.
  pub compaction: Option<CompactionRunFn>,
  /// The worker's start reservation.
  pub gate: Arc<dyn IdleStartGate>,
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

/// The detector of one backend process's stream: it reads the process's events as they arrive and returns each
/// `model_fallback_notice` event they call for, so a run writes the notice while the process still runs.
pub trait FallbackDetector: Send {
  /// The notice `event` calls for, or `None` when it calls for none.
  fn observe(&mut self, event: &Value) -> Option<Value>;
}

/// A backend type's lifecycle (`backend_lifecycle.BackendLifecycle`). The defaults serve a type with no login pool:
/// one process per run, its conversation resumed as held.
pub trait BackendLifecycle: Send + Sync {
  /// The side question fork of `option`'s conversations, or `None` when they cannot be forked.
  fn side_fork(&self, _option: &BackendOption) -> anyhow::Result<Option<Arc<dyn SideFork>>> {
    Ok(None)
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
    Box::pin(async {
      panic!("next_launch is called only for a lifecycle whose watch asks for a relay")
    })
  }

  /// The hold the login that a recovered run's process already uses takes for that run, read from
  /// the process's environment (`/proc/<pid>/environ`). `keyed` names a keyed round. The startup
  /// recovery takes it before it starts the run's follow, so the next placement's selection sees
  /// the reattached run; the follow holds it until the run's follow ends. The default takes none.
  fn reattach_hold(
    &self,
    _cfg: &CharlieBotConfig,
    _pid: u32,
    _run_id: &str,
    _keyed: bool,
  ) -> ReattachHold {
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

  /// The launch arguments that turn on this backend's mid-turn input path for a Run of `run_kind`, or an empty map when
  /// the backend keeps stdin closed or the Run takes no live input (`midturn_delivery.launch_kwargs`).
  fn midturn_launch_kwargs(
    &self,
    _meta: &SessionMetadata,
    _run_kind: RunKind,
    _run_id: Option<&str>,
  ) -> anyhow::Result<Map<String, Value>> {
    Ok(Map::new())
  }

  /// Whether this type's sessions get an idle compaction: `arm_idle_compaction` arms a timer for them. The server start
  /// arms only the sessions of a type that answers true. The default answers false.
  fn supports_idle_compaction(&self) -> bool {
    false
  }

  /// Arms the session's idle compaction after a round (`claude_idle_compaction.arm`). The default arms none.
  fn arm_idle_compaction<'a>(
    &'a self,
    _ctx: IdleArmContext<'a>,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  /// Arms a worker session's idle compaction for its latest run's transcript, once its turn ended with a pending
  /// trigger (`claude_idle_worker.arm`). The default arms none.
  fn arm_worker_idle_compaction<'a>(
    &'a self,
    _ctx: WorkerIdleArmContext<'a>,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  /// Drops the session's pending idle timer, when this backend keeps one.
  fn disarm_idle_compaction(&self, _session_id: &str) {}

  /// The wait for the session's running idle compaction before a turn starts
  /// (`claude_idle_compaction.settle_for_turn`). The default has none to wait for.
  fn settle_idle_compaction<'a>(
    &'a self,
    _session_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  /// The detector of the next process's events, or `None` when this backend's events call for no
  /// `model_fallback_notice`. Each process gets a fresh detector, so a re-attached run may announce a fallback the
  /// dead process already announced.
  fn fallback_detector(&self, _option: &BackendOption) -> Option<Box<dyn FallbackDetector>> {
    None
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

  /// Whether the backend still holds the native conversation `native_id` on this host. A run that resumes a
  /// conversation asks first, so a conversation that is gone starts fresh with its handoff. The default holds every
  /// conversation.
  fn holds_native_conversation(
    &self,
    _cfg: &CharlieBotConfig,
    _option: &BackendOption,
    _native_id: &str,
  ) -> anyhow::Result<bool> {
    Ok(true)
  }

  /// Whether `option`'s model takes the refusal-retry loop: its turn and worker processes carry
  /// [`BackendLifecycle::refusal_retry_env`], and a refusal in their event stream drives the retry and the
  /// category fallback. One-shots, lookups and idle compactions of the same type keep the backend's own behavior.
  fn supports_refusal_retry(&self, _option: &BackendOption) -> bool {
    false
  }

  /// The environment pair a refusal-retry process carries, set only while [`BackendLifecycle::supports_refusal_retry`]
  /// answers true. `None` for a type with no such mode.
  fn refusal_retry_env(&self) -> Option<(&'static str, &'static str)> {
    None
  }

  /// The model a refusal of `category` continues on. `event_model` is the substitute the refusal event itself
  /// names and wins when present; `None` when neither the event nor the category names a target.
  fn refusal_fallback_model(
    &self,
    _option: &BackendOption,
    _event_model: Option<&str>,
    _category: Option<&str>,
  ) -> Option<String> {
    None
  }

  /// The session id of a transcript fork that keeps the conversation before `refused_user_uuid` under a fresh id,
  /// or `None` when the transcript has no clean predecessor to keep. `backend_kwargs` are the refused launch's own,
  /// so a pooled login's config dir resolves the same way the launch did.
  fn refusal_fork<'a>(
    &'a self,
    _cfg: &'a CharlieBotConfig,
    _option: &'a BackendOption,
    _backend_kwargs: &'a Map<String, Value>,
    _session_id: &'a str,
    _refused_user_uuid: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
    Box::pin(async { Ok(None) })
  }

  /// The serve transport of this type's processes, when they answer each turn over a local protocol
  /// (`TransportKind::Serve`). The default is `None`: the processes write a raw log or their final stdout.
  fn serve_transport(&self) -> Option<Arc<dyn ServeTransport>> {
    None
  }
}

/// A package's routes with their full paths, with the feature context applied as the router's state. The
/// server merges the routers in registration order.
/// Builds one router over the feature context. A builder captures the handles its routes need, so the static wiring
/// passes a closure as well as a function item.
pub type RouterBuilder = Arc<dyn Fn(&Arc<FeatureContext>) -> Router + Send + Sync>;

/// One WebSocket handler. The gate supplies the same feature context used to build package routers.
pub type WebSocketHandler =
  fn(Arc<FeatureContext>, WebSocketRequest) -> BoxFuture<'static, Response>;

/// What the server checks before it calls a WebSocket handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebSocketAdmission {
  /// The server's own `Origin`, when sent, and the access key as the `token` query parameter.
  AccessKey,
  /// A browser extension's `Origin` alone. The handler admits the peer by the first message, so no credential is part
  /// of the URL.
  Extension,
}

/// One registered router.
pub struct RouterRegistration {
  pub build: RouterBuilder,
  pub claim: PathClaim,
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

/// A startup check (`wiring.register_startup_check`) runs once before the server serves. It reads the registry, so it
/// can resolve the usage sources and backend attributions the packages registered. It fails with its message.
pub type StartupCheckFn = fn(&RuntimeHooks, &CharlieBotConfig) -> Result<(), String>;

/// A config notice: one line for the operator about a config that loads and needs an edit, or `None`. The server
/// start and `--check-config` print it.
pub type ConfigNoticeFn = fn(&CharlieBotConfig) -> Option<String>;

/// A scheduled handler (`scheduled_handlers.register_handler`): a cron task with `handler: <name>` awaits it with the
/// task's `handler_args` (an empty map when the task sets none). The `Ok` string is the fire's summary; an empty summary
/// posts nothing to the task's bound session, and an `Err` posts its message there as a failure. A handler may capture
/// the runtime it reads through a `Late`, as the cron rounds do.
pub type ScheduledHandlerFn = Arc<
  dyn Fn(Arc<FeatureContext>, Map<String, Value>) -> BoxFuture<'static, anyhow::Result<String>>
    + Send
    + Sync,
>;

/// A zero-argument callable a template calls at render (`page_render.register_template_global`). The function sees
/// the live config and credentials through the feature context. An `Err` fails the render with its message.
pub type TemplateGlobalFn = fn(&FeatureContext) -> Result<minijinja::Value, String>;

/// One registered template global: the function and how long its value holds.
#[derive(Clone, Copy)]
pub struct TemplateGlobalRegistration {
  pub function: TemplateGlobalFn,
  pub scope: TemplateGlobalScope,
}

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

  /// The names of the contributions whose instruction segments and turn-end checks do not apply to `meta`'s session,
  /// since this contribution serves that session in their place.
  fn replaces(&self, _cfg: &CharlieBotConfig, _meta: &SessionMetadata) -> &'static [&'static str] {
    &[]
  }

  /// Whether this contribution's turn-end checks and failed-turn handling apply to a turn of `meta`'s session. Several
  /// contributions can apply to one session (a Manager bound to a thread gets the web checks and the thread's reply
  /// check); each check runs on the applicable contribution that names it. The answer reads the stored metadata and the
  /// session's listener files.
  fn applies_to_turn(
    &self,
    _features: &FeatureContext,
    _meta: &SessionMetadata,
  ) -> anyhow::Result<bool> {
    Ok(false)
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
    _exit_code: i64,
    _message: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async { Err(anyhow::anyhow!("this contribution owns no turn-end notices")) })
  }

  /// Settles the session's turn that is ending, on every turn of the session, before the run's master_done is written:
  /// the run is still running, so `session_turn::current_turn` still stamps its inputs. A failed turn gets it too.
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

  /// The text that opens an agent message input's bracketed framing in the turn prompt, in place of `Message from
  /// session <name>`. None when the contribution names no writer for the input.
  fn agent_message_source(&self, _meta: &SessionMetadata, _input_event: &Value) -> Option<String> {
    None
  }

  /// The status Goal text `meta` stores, or `None` when it stores none. An unreadable status fails the launch.
  fn status_goal(&self, _meta: &SessionMetadata) -> anyhow::Result<Option<String>> {
    Ok(None)
  }

  /// Writes the session's provisional Goal before its first instruction snapshot assembles, when it stores none. A
  /// contribution that owns a session status seeds its value; the others add nothing.
  fn seed_session_goal<'a>(
    &'a self,
    _meta: &'a SessionMetadata,
    _features: &'a Arc<FeatureContext>,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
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

/// One lifespan step: it runs with the feature context and resolves when the step is done. A failure stops startup or
/// is returned by the step runner.
pub type StepFn =
  Arc<dyn Fn(Arc<FeatureContext>) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
