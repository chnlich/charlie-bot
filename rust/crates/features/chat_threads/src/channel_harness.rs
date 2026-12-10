//! The test home every chat-platform test runs in. A platform's test support builds its home from a `HomeSpec`: the
//! synthetic config and credentials, the registration of the platform's package, and whether the case dispatches tasks.
//! The harness owns the store, the feature context, the recording executor and the owner-DM log, and the listener,
//! session, run and chat-log helpers that the platforms' suites share. Nothing here names a platform: each helper takes
//! the platform's descriptor.

use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Mutex};

use charliebot_core::config::{BackendOption, CallClass, CallTarget, CharlieBotConfig};
use charliebot_core::credentials::load_credentials;
use charliebot_core::hot_reload::HotReload;
use charliebot_registry::store_hooks::store_hooks;
use charliebot_registry::{FeatureContext, Registry, RegistryError, StartupState};
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::trigger_files::TriggerStatus;
use charliebot_store::{ChatEvent, CreateTask, Store, StoreResult, TaskCaller};
use charliebot_tasks::completion::TaskCompletion;
use charliebot_tasks::dispatch::{DispatchExecutor, Dispatcher};
use charliebot_triggers::triggers::TriggerManager;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tempfile::TempDir;

use crate::listener::arrival;
use crate::thread_base::ThreadPlatform;

/// What a platform's test home is built from.
pub(crate) struct HomeSpec {
  /// The `config.yaml` body.
  pub(crate) config: String,
  /// The `credentials.yaml` body, when the case has credentials.
  pub(crate) credentials: Option<String>,
  /// The platform package's name and its registration body.
  pub(crate) package: &'static str,
  /// The registration the package runs under `package`: it registers the package's routes, sidebar and services.
  pub(crate) register: fn(&mut Registry) -> Result<(), RegistryError>,
  /// The synthetic backend the home's config defines, and which new sessions run on when `route_sessions` is set.
  pub(crate) backend: &'static str,
  pub(crate) route_sessions: bool,
  /// Whether the case runs task dispatch and triggers. A case with no followed sessions runs neither.
  pub(crate) dispatch: bool,
  /// The caller the platform's fixture sessions are created under: the production path that creates them names it.
  pub(crate) caller: TaskCaller,
}

/// The executor every test home dispatches through. It records each launch and starts no agent process.
#[derive(Default)]
pub(crate) struct RecordingExecutor {
  pub(crate) launches: Mutex<Vec<(String, Vec<Value>)>>,
}

impl DispatchExecutor for RecordingExecutor {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    pending_inputs: &'a [ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async move {
      self
        .launches
        .lock()
        .expect("the test launch log is never poisoned")
        .push((session_id.to_string(), pending_inputs.iter().map(ChatEvent::to_value).collect()));
      Ok(None)
    })
  }
}

/// The owner DMs a home's platform sent, in order.
struct RecordedOwnerDms(Arc<Mutex<Vec<String>>>);

/// The owner-DM sender every platform test home registers: it records the text and answers a synthetic timestamp.
pub(crate) fn record_owner_dm<'a>(
  features: &'a FeatureContext,
  text: &'a str,
) -> BoxFuture<'a, anyhow::Result<String>> {
  Box::pin(async move {
    features
      .startup
      .require::<RecordedOwnerDms>()?
      .0
      .lock()
      .expect("the owner DM recorder is never poisoned")
      .push(text.to_string());
    Ok("synthetic-owner-dm-ts".to_string())
  })
}

/// A store, the feature context over it, the recording executor and the owner-DM log, in a temporary synthetic home.
pub struct ChannelHome {
  _dir: TempDir,
  pub(crate) features: Arc<FeatureContext>,
  pub(crate) executor: Arc<RecordingExecutor>,
  owner_dms: Arc<Mutex<Vec<String>>>,
  backend: &'static str,
  caller: TaskCaller,
}

/// The fixture backend the config defines, routed for new sessions when `route` is set.
fn fixture_backend(config: &mut CharlieBotConfig, backend: &'static str, route: bool) {
  config.backends.options.push(BackendOption {
    id: backend.to_string(),
    label: "Synthetic fixture".to_string(),
    model: "synthetic-model".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "synthetic".to_string(),
    type_fields: Default::default(),
    visible: true,
  });
  if route {
    config.backends.calls = [(CallClass::NewSession, CallTarget::Backend(backend.to_string()))].into_iter().collect();
  }
}

impl ChannelHome {
  pub(crate) fn new(spec: HomeSpec) -> Self {
    let dir = tempfile::tempdir().expect("the synthetic home exists");
    fs::write(dir.path().join("config.yaml"), &spec.config).expect("the synthetic config writes");
    if let Some(credentials) = &spec.credentials {
      fs::write(dir.path().join("credentials.yaml"), credentials).expect("the synthetic credentials write");
    }

    let mut registry = Registry::new();
    registry.register_package("runtime.tasks", charliebot_tasks::register).expect("the task slots register");
    registry.register_package("features.chat_threads", crate::register).expect("the thread archive config registers");
    registry.register_package("features.taste", charliebot_taste::register).expect("the taste package registers");
    registry.register_package(spec.package, spec.register).expect("the platform package registers");
    let registry = Arc::new(registry);

    // The config is reloaded from the home on each read, and every load carries the fixture backend.
    let mut loaded = registry.load_config(dir.path()).expect("the synthetic config loads");
    fixture_backend(&mut loaded, spec.backend, spec.route_sessions);
    fs::create_dir_all(loaded.sessions_dir()).expect("the synthetic sessions directory exists");
    let (reload_home, reload_registry) = (dir.path().to_path_buf(), Arc::clone(&registry));
    let (backend, route) = (spec.backend, spec.route_sessions);
    let config = Arc::new(HotReload::new(
      loaded.config_file(),
      "channel_test_config_reload_failed",
      Box::new(move || {
        let mut config = reload_registry.load_config(&reload_home)?;
        fixture_backend(&mut config, backend, route);
        Ok(config)
      }),
    ));
    let store = Arc::new(
      Store::new(loaded, registry.metadata_slots(), store_hooks(Arc::clone(&registry))).expect("the store opens"),
    );
    let credential_home = dir.path().to_path_buf();
    let credentials = Arc::new(HotReload::new(
      dir.path().join("credentials.yaml"),
      "channel_test_credentials_reload_failed",
      Box::new(move || load_credentials(&credential_home)),
    ));
    let owner_dms = Arc::new(Mutex::new(Vec::new()));
    let startup = StartupState::default();
    startup.insert(RecordedOwnerDms(Arc::clone(&owner_dms))).expect("the owner DM recorder inserts once");
    let features = Arc::new(FeatureContext { config, credentials, store, registry, startup: Arc::new(startup) });
    features.registry.bind_feature_context(&features).expect("the registry binds its feature context once");

    let executor = Arc::new(RecordingExecutor::default());
    if spec.dispatch {
      features.startup.insert(TaskCompletion::new(Arc::clone(&features))).expect("task completion inserts once");
      let completion = features.startup.require::<TaskCompletion>().expect("task completion is present");
      let sequence: Arc<dyn charliebot_registry::sequence::SequenceCompletion> = completion.clone();
      let run: Arc<dyn charliebot_tasks::dispatch::RunFinishedCompletion> = completion;
      let dispatcher = Dispatcher::new(Arc::clone(&features.store), Arc::clone(&features), sequence, run);
      let dyn_executor: Arc<dyn DispatchExecutor> = executor.clone();
      dispatcher.set_executor(Some(dyn_executor));
      features.startup.insert(dispatcher).expect("the task dispatcher inserts once");
      features
        .startup
        .insert(Arc::new(TriggerManager::new(Arc::clone(&features))))
        .expect("trigger manager inserts once");
    }
    Self { _dir: dir, features, executor, owner_dms, backend: spec.backend, caller: spec.caller }
  }

  pub(crate) fn launches(&self) -> Vec<(String, Vec<Value>)> {
    self.executor.launches.lock().expect("the test launch log is never poisoned").clone()
  }

  pub(crate) fn owner_dms(&self) -> Vec<String> {
    self.owner_dms.lock().expect("the owner DM recorder is never poisoned").clone()
  }

  /// A manager session created in the home, carrying `slots`.
  pub(crate) async fn create_session(
    &self,
    session_id: &str,
    name: &str,
    slots: Map<String, Value>,
  ) -> SessionMetadata {
    let request = CreateTask {
      request_id: format!("session-{session_id}"),
      task_parent_id: None,
      profile: TaskProfile::Manager,
      task: None,
      name: Some(name.to_string()),
      backend: Some(self.backend.to_string()),
      group: None,
      session_id: Some(session_id.to_string()),
    };
    self.features.store.create_task(request, self.caller.clone(), slots).await.expect("the session is created")
  }

  /// A manager session with no chat origin.
  pub(crate) async fn plain_session(&self, session_id: &str) -> SessionMetadata {
    self.create_session(session_id, &format!("session {session_id}"), Map::new()).await
  }

  /// A manager session whose origin slot holds `origin` in `platform`'s stored shape.
  pub(crate) async fn origin_session(
    &self,
    platform: &ThreadPlatform,
    session_id: &str,
    origin: Value,
  ) -> SessionMetadata {
    let slots = Map::from_iter([(platform.origin_field.to_string(), origin)]);
    self.create_session(session_id, &format!("{} session {session_id}", platform.display_name), slots).await
  }

  /// Writes the listener file `key` of `platform` for `session_id`, with the read points it is given.
  pub(crate) async fn listen(
    &self,
    platform: &ThreadPlatform,
    key: &str,
    session_id: &str,
    label: &str,
    read_points: BTreeMap<String, String>,
  ) {
    let home = arrival::home_of(&self.features).expect("the home resolves");
    let file = ListenerFile { session_id: session_id.to_string(), label: label.to_string(), read_points };
    let guard = self.features.store.control_lock().await;
    listener_files::write_listener(&home, platform.name, key, &file, &guard).expect("the listener file writes");
  }

  /// The listener file `key` of `platform` as it is stored, or None when it is absent.
  pub(crate) fn listener(&self, platform: &ThreadPlatform, key: &str) -> Option<ListenerFile> {
    let home = arrival::home_of(&self.features).expect("the home resolves");
    listener_files::read_listener(&home, platform.name, key).expect("the listener file reads")
  }

  /// Removes the listener file `key` of `platform`.
  pub(crate) async fn unlisten(&self, platform: &ThreadPlatform, key: &str) {
    let home = arrival::home_of(&self.features).expect("the home resolves");
    let guard = self.features.store.control_lock().await;
    listener_files::remove_listener(&home, platform.name, key, &guard).expect("the listener file removes");
  }

  /// The read point that `session_id`'s origin keys, as its listener file holds it; None when either is absent.
  pub(crate) async fn origin_read_point(&self, platform: &ThreadPlatform, session_id: &str) -> Option<String> {
    let meta = self.meta(session_id).await;
    let origin = meta.extra(platform.origin_field).filter(|origin| !origin.is_null())?.clone();
    arrival::read_point(&self.features, platform, &origin).expect("the read point reads")
  }

  /// The session's metadata as the store reads it.
  pub(crate) async fn meta(&self, session_id: &str) -> SessionMetadata {
    self
      .features
      .store
      .get_session(session_id)
      .await
      .expect("the test metadata reads")
      .expect("the test session exists")
  }

  /// One chat event appended to the session, returned with its stamped id.
  pub(crate) async fn append(&self, session_id: &str, event: Value) -> Value {
    self.features.store.persist_and_broadcast(session_id, event).await.expect("the chat event appends").to_value()
  }

  /// The session's chat events in log order.
  pub(crate) fn events(&self, session_id: &str) -> Vec<Value> {
    self
      .features
      .store
      .load_chat_events_sync(session_id)
      .expect("the chat log reads")
      .iter()
      .map(ChatEvent::to_value)
      .collect()
  }

  /// The session's chat log, every event's JSON in order, as one string.
  pub(crate) fn stored(&self, session_id: &str) -> String {
    self.events(session_id).iter().map(Value::to_string).collect()
  }

  /// The stored event whose content ends with `text`: an arrival's content is its author's id, then the text.
  pub(crate) fn stored_event(&self, session_id: &str, text: &str) -> Value {
    self
      .events(session_id)
      .into_iter()
      .find(|value| value.get("content").and_then(Value::as_str).is_some_and(|content| content.ends_with(text)))
      .unwrap_or_else(|| panic!("{text:?} is stored for {session_id}: {}", self.stored(session_id)))
  }

  /// The manager run record of a turn that started at `started_at` and received `input_event_ids`.
  pub(crate) fn launch_run(&self, session_id: &str, run_id: &str, input_event_ids: &[&str], started_at: &str) {
    let path = self.features.store.run_metadata_path(session_id, run_id);
    fs::create_dir_all(path.parent().expect("the run record has a parent")).expect("the run directory");
    let run = json!({
      "id": run_id,
      "session_id": session_id,
      "kind": "manager_turn",
      "input_event_ids": input_event_ids,
      "started_at": started_at,
    });
    fs::write(&path, run.to_string()).expect("the run record writes");
  }

  /// The run record of a turn that received `input_id` now: the input is claimed, as a round claims it.
  pub(crate) fn receive_input(&self, session_id: &str, run_id: &str, input_id: &str) {
    self.launch_run(session_id, run_id, &[input_id], &UtcDateTime::now().to_str());
  }

  /// The pending thread-follow wakes of `session_id` for `platform`.
  pub(crate) async fn pending_follow_wakes(&self, platform: &ThreadPlatform, session_id: &str) -> usize {
    let manager = self.features.startup.require::<Arc<TriggerManager>>().expect("the trigger manager is registered");
    manager
      .list_triggers(session_id)
      .await
      .expect("the triggers list")
      .iter()
      .filter(|trigger| trigger.status == TriggerStatus::Pending && trigger.message == platform.follow_trigger_prefix)
      .count()
  }
}

/// The read points a listener file holds: the one `key` names, when a point is given.
pub(crate) fn read_points(key: &str, point: Option<&str>) -> BTreeMap<String, String> {
  point.map(|point| BTreeMap::from([(key.to_string(), point.to_string())])).unwrap_or_default()
}
