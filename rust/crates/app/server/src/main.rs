//! `charliebot-server`: the CharlieBot HTTP server.
//!
//! Startup: replace the process environment with the agent environment before any thread starts,
//! build the registry from the composition root, load and check the config, take the home writer
//! fence (another holder exits 3 after logging `server_startup_refused_home_writer_fence`), capture
//! the build identity, initialize the home, log `charliebot_home_ready`, run the lifespan's startup
//! steps, bind the configured host and port (port 0 lets the kernel choose one), then log
//! `server_ready`; from then on `config_watch` takes a changed `config.star` once it passes that check.
//! SIGINT and SIGTERM are installed before startup. A boot stop waits for the
//! current safe point, stops started services, closes shared clients, releases the fence and logs
//! `charliebot_shutdown` with `boot=true`. After `server_ready`, a stop signal takes a 9 second
//! deadline (`stop_budget`): it closes the WebSockets, drains requests for up to 2 seconds, stops
//! services within what is left of the deadline, closes shared clients, releases the fence and logs
//! `charliebot_shutdown`. SIGTERM then restores its default disposition and raises SIGTERM without
//! let-go steps. SIGINT runs let-go steps after the log and returns 0. A failed bind logs
//! `bind_failed` with no `server_ready`, runs let-go steps after its shutdown line and returns 1.
//!
//! Each startup phase ends one `startup_segment` line (`charliebot_services::startup_timing`), and
//! the segments of one start sum to its `server_ready` `ready_in_ms`.
//!
//! The repo root variable (`charliebot_core::repo_root::REPO_ROOT_ENV`) names the charlie-bot
//! checkout whose page packages and `configs/` the server serves. Its `web/`, `prompts/` and
//! `skills/` trees are the ones beside the server binary when that release directory holds each
//! tree, and the checkout's otherwise (`RepoRoot::served_root`).

mod allocator;
mod app;
mod auth;
mod buildinfo;
mod composition;
mod config_watch;
mod connection;
mod connection_drain;
mod cookies;
mod driver_handover;
mod etag;
mod gzip;
mod inline_js;
mod lazy_highlight;
mod listener;
mod login_cookie;
mod memory_accounting;
mod request_log;
mod request_path;
mod routes;
mod runtime_lag_probe;
#[cfg(test)]
mod startup_listener_tests;
mod state;
mod state_sync;
mod stop_budget;
mod store_setup;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use axum::ServiceExt;
use axum::extract::Request;
use charliebot_agents::agent_environment;
use charliebot_agents::gh_wrapper;
use charliebot_agents::local_work_guard;
use charliebot_agents::ssh_guard;
use charliebot_compat::mimetypes::MimeTypes;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::credentials::Credentials;
use charliebot_core::home_fence::{self, FenceError, HomeWriterFence};
use charliebot_core::hot_reload::HotReload;
use charliebot_core::repo_root::{REPO_ROOT_ENV, RepoRoot};
use charliebot_core::server_flags::{CHECK_CONFIG_FLAG, CHECK_CONFIG_LACKING_EXIT};
use charliebot_core::timefmt::duration_millis;
use charliebot_core::{event_types, home, logging, paths};
use charliebot_services::child_env::AgentBaseEnvironment;
use charliebot_services::lifespan::{
  CloseTimings, Lifespan, STOP_BUDGET, StartupOutcome, StepTiming,
};
use charliebot_services::pages::web_templates_directory;
use charliebot_services::service_names::{
  DISCORD, EXT_USAGE, FEISHU, HOST_AUTH, MERGE_POOL, SCHEDULER, SLACK,
};
use charliebot_services::startup_timing::StartupClock;
use charliebot_services::templating::Templating;
use charliebot_services::{FeatureContext, RuntimeHooks, RuntimeServices, StartupStop};
use charliebot_store::Store;
use nix::sys::signal::{SigHandler, Signal};
use tokio::runtime::Builder;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::oneshot::Receiver;

use crate::buildinfo::BuildInfo;
use crate::config_watch::Refusal;
use crate::connection::ConnectionInfo;
use crate::connection_drain::DrainingListener;
use crate::state::AppState;
use crate::state::StaticMount;
use crate::stop_budget::StopRequest;

/// A config or environment error.
const EXIT_CONFIG: u8 = 1;
/// An unsupported command-line argument.
const EXIT_USAGE: u8 = 2;
/// A lifespan startup failure.
const EXIT_STARTUP: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopReason {
  Signal(Signal),
  BindFailure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopAction {
  /// Stops services and closes the shared clients.
  Shutdown,
  ReleaseWriterFence,
  LogShutdown,
  RunLetGo,
  RaiseSignal(Signal),
  ReturnStatus(u8),
}

fn stop_sequence(reason: StopReason) -> Vec<StopAction> {
  match reason {
    StopReason::Signal(Signal::SIGTERM) => vec![
      StopAction::Shutdown,
      StopAction::ReleaseWriterFence,
      StopAction::LogShutdown,
      StopAction::RaiseSignal(Signal::SIGTERM),
    ],
    StopReason::Signal(Signal::SIGINT) => vec![
      StopAction::Shutdown,
      StopAction::ReleaseWriterFence,
      StopAction::LogShutdown,
      StopAction::RunLetGo,
      StopAction::ReturnStatus(0),
    ],
    StopReason::Signal(signal) => {
      unreachable!("the stop handler only receives SIGTERM or SIGINT, got {signal}")
    }
    StopReason::BindFailure => vec![
      StopAction::Shutdown,
      StopAction::ReleaseWriterFence,
      StopAction::LogShutdown,
      StopAction::RunLetGo,
      StopAction::ReturnStatus(EXIT_CONFIG),
    ],
  }
}

fn main() -> ExitCode {
  charliebot_core::config::source::set_config_star_evaluator(charliebot_config_star::evaluate);
  allocator::configure();
  let args: Vec<_> = std::env::args_os().skip(1).collect();
  if let Some(code) = charliebot_wiring::helper_entry::run(&args) {
    return ExitCode::from(code);
  }
  if args
    .first()
    .is_some_and(|arg| arg == charliebot_agents::transport::final_stdout::SUPERVISOR_ARG)
  {
    return match charliebot_agents::transport::final_stdout::supervise(&args[1..]) {
      Ok(()) => ExitCode::SUCCESS,
      Err(error) => {
        eprintln!("final-stdout supervisor: {error:#}");
        ExitCode::FAILURE
      }
    };
  }
  let mut arguments = std::env::args_os().skip(1);
  match (arguments.next(), arguments.next()) {
    (None, None) => run_server(),
    (Some(argument), None) if argument == OsStr::new(CHECK_CONFIG_FLAG) => check_config(),
    _ => {
      eprintln!("Usage: charliebot-server [{CHECK_CONFIG_FLAG}]");
      ExitCode::from(EXIT_USAGE)
    }
  }
}

fn check_config() -> ExitCode {
  let (repo_root, web_root, _) = match replace_environment() {
    Ok(inputs) => inputs,
    Err(message) => {
      eprintln!("charliebot-server: {message}");
      return ExitCode::from(EXIT_CONFIG);
    }
  };
  let registry = match charliebot_wiring::hooks() {
    Ok(registry) => registry,
    Err(error) => {
      eprintln!("charliebot-server: {error}");
      return ExitCode::from(EXIT_CONFIG);
    }
  };
  let checked = load_inputs(&registry, &repo_root, &web_root)
    .and_then(|parts| parts.config.get().map_err(|error| error.to_string()))
    .map_err(Refusal::Invalid)
    .and_then(|cfg| config_watch::preflight_checks(&registry, &cfg));
  let (message, code) = match checked {
    Ok(()) => {
      println!("config ok");
      return ExitCode::SUCCESS;
    }
    Err(Refusal::Lacking(message)) => (message, CHECK_CONFIG_LACKING_EXIT),
    Err(Refusal::Invalid(message)) => (message, EXIT_CONFIG),
  };
  eprintln!("charliebot-server: {}", config_watch::mask_for_star_home(message));
  ExitCode::from(code)
}

fn run_server() -> ExitCode {
  let use_inherited_listener = match listener::prepare() {
    Ok(use_inherited_listener) => use_inherited_listener,
    Err(message) => {
      eprintln!("charliebot-server: {message}");
      return ExitCode::from(EXIT_CONFIG);
    }
  };
  // Before the logger and the runtime start, so the environment changes while this is the only
  // thread.
  let (repo_root, web_root, agent_base) = match replace_environment() {
    Ok(inputs) => inputs,
    Err(message) => {
      eprintln!("charliebot-server: {message}");
      return ExitCode::from(EXIT_CONFIG);
    }
  };
  let memory_accounting_log = match memory_accounting::enabled_from_env() {
    Ok(enabled) => enabled,
    Err(message) => {
      eprintln!("charliebot-server: {message}");
      return ExitCode::from(EXIT_CONFIG);
    }
  };
  let runtime_lag_probe_log = match runtime_lag_probe::enabled_from_env() {
    Ok(enabled) => enabled,
    Err(message) => {
      eprintln!("charliebot-server: {message}");
      return ExitCode::from(EXIT_CONFIG);
    }
  };
  let lazy_highlight = match lazy_highlight::enabled_from_env() {
    Ok(enabled) => enabled,
    Err(message) => {
      eprintln!("charliebot-server: {message}");
      return ExitCode::from(EXIT_CONFIG);
    }
  };
  logging::init();
  let runtime = Builder::new_multi_thread().enable_all().build().expect("the tokio runtime builds");
  driver_handover::start(runtime.handle(), driver_handover::INTERVAL);
  stop_budget::block_on_to_exit(
    runtime,
    run(
      repo_root,
      web_root,
      agent_base,
      use_inherited_listener,
      memory_accounting_log,
      runtime_lag_probe_log,
      lazy_highlight,
    ),
  )
}

async fn run(
  repo_root: RepoRoot,
  web_root: PathBuf,
  agent_base: AgentBaseEnvironment,
  use_inherited_listener: bool,
  memory_accounting_log: bool,
  runtime_lag_probe_log: bool,
  lazy_highlight: bool,
) -> ExitCode {
  let mut stop = match StopSignal::install() {
    Ok(stop) => stop,
    Err(error) => {
      tracing::error!(error = %error, "signal_handlers_install_failed");
      return ExitCode::from(EXIT_STARTUP);
    }
  };
  let startup_stop = StartupStop::default();
  let monitor_stop = startup_stop.clone();
  let (signal_sender, signal_receiver) = tokio::sync::oneshot::channel();
  tokio::spawn(async move {
    let received = stop.wait().await;
    let request = StopRequest::arrived(received);
    monitor_stop.cancel();
    let _ = signal_sender.send(request);
  });
  let mut clock = StartupClock::new(Instant::now());
  let wired = match charliebot_wiring::register_all() {
    Ok(wired) => wired,
    Err(error) => {
      tracing::error!(error = %error, "packages_registry_failed");
      return ExitCode::from(EXIT_CONFIG);
    }
  };
  clock.segment("registry");
  if startup_stop.is_cancelled() {
    return finish_boot_stop(None, None, signal_receiver).await;
  }
  let registry = Arc::clone(&wired.hooks);
  let loaded = config_watch::load_held(|| load_inputs(&registry, &repo_root, &web_root));
  let (state_parts, taken_config) = match loaded {
    Ok(loaded) => loaded,
    Err(message) => {
      tracing::error!(error = %message, "load_inputs_failed");
      return ExitCode::from(EXIT_CONFIG);
    }
  };
  tracing::info!(path = %paths::display(&web_root), "web_root_served");
  clock.segment("load_inputs");
  if startup_stop.is_cancelled() {
    return finish_boot_stop(None, None, signal_receiver).await;
  }
  let cfg = state_parts.config.get().expect("load_inputs loaded the config");

  if startup_stop.is_cancelled() {
    return finish_boot_stop(None, None, signal_receiver).await;
  }
  let mut writer_fence =
    match home_fence::acquire_home_writer_fence(&cfg.charliebot_home, "server startup") {
      Ok(writer_fence) => writer_fence,
      Err(error @ FenceError::Active { .. }) => {
        tracing::error!(
          home = %paths::display(&cfg.charliebot_home),
          error = %error,
          "server_startup_refused_home_writer_fence"
        );
        return ExitCode::from(EXIT_STARTUP);
      }
      Err(error) => {
        tracing::error!(error = %error, "home_writer_fence_failed");
        return ExitCode::from(EXIT_STARTUP);
      }
    };
  clock.segment("writer_fence");
  if startup_stop.is_cancelled() {
    return finish_boot_stop(None, Some(&mut writer_fence), signal_receiver).await;
  }

  let build_info = BuildInfo::capture(repo_root.path());
  if let Err(error) = charliebot_core::home_init::init_charliebot_home(&cfg, repo_root.path()) {
    writer_fence.release();
    tracing::error!(
      home = %paths::display(&cfg.charliebot_home),
      error = %error,
      "home_init_failed"
    );
    return ExitCode::from(EXIT_STARTUP);
  }
  clock.segment("home_init");
  // Before anything reads a secret, and before ready: each reference has its value or its reason from here on.
  let served_home = cfg.charliebot_home.clone();
  let served =
    tokio::task::spawn_blocking(move || charliebot_core::credentials::serve(&served_home))
      .await
      .expect("the credential fetch does not panic");
  if let Err(error) = served {
    writer_fence.release();
    tracing::error!(error = %error, "credential_store_failed");
    return ExitCode::from(EXIT_STARTUP);
  }
  clock.segment("credential_fetch");
  match charliebot_wiring::seed_default_cron_tasks(&cfg, &repo_root) {
    Ok(seeded) => {
      let created_seeds =
        seeded.iter().filter(|item| item.status == charliebot_core::home_init::SEED_CREATED);
      for item in created_seeds {
        tracing::info!(task = %item.name, "cron_default_task_seeded");
      }
    }
    Err(error) => {
      writer_fence.release();
      tracing::error!(error = %error, "cron_default_seed_failed");
      return ExitCode::from(EXIT_STARTUP);
    }
  }
  clock.segment("cron_seed");
  if let Err(error) = charliebot_wiring::seed_memory_store(&cfg.charliebot_home) {
    writer_fence.release();
    tracing::error!(error = %error, "memory_store_seed_failed");
    return ExitCode::from(EXIT_STARTUP);
  }
  if startup_stop.is_cancelled() {
    return finish_boot_stop(None, Some(&mut writer_fence), signal_receiver).await;
  }
  let store = match store_setup::create((*cfg).clone(), Arc::clone(&registry)) {
    Ok(store) => store,
    Err(error) => {
      writer_fence.release();
      tracing::error!(error = %error, "session_store_create_failed");
      return ExitCode::from(EXIT_STARTUP);
    }
  };
  clock.segment("store");
  // Beside the steps below: the first index build takes the task states from these rows.
  store.start_state_seed();
  // Before anything reads or appends a history. No request is served yet, so nothing waits on the repair's reads.
  store.repair_cut_recycles().await;
  clock.segment("recycle_repair");
  // While the database decides, the session files come to what it committed before anything reads them.
  if let Err(error) = store.repair_state_at_start() {
    writer_fence.release();
    tracing::error!(error = %format!("{error:#}"), "state_repair_failed");
    return ExitCode::from(EXIT_STARTUP);
  }
  clock.segment("state_repair");
  if startup_stop.is_cancelled() {
    return finish_boot_stop(None, Some(&mut writer_fence), signal_receiver).await;
  }
  tracing::info!(path = %paths::display(&cfg.charliebot_home), "charliebot_home_ready");
  let templating = Arc::new(Templating::new(
    repo_root.path(),
    &web_root,
    registry.page_packages(),
    Some(inline_js::row),
  ));
  let services = RuntimeServices::new(
    Arc::new(repo_root.clone()),
    templating,
    Arc::new(agent_base),
    startup_stop.clone(),
  );
  let features = Arc::new(FeatureContext::new(
    state_parts.config,
    state_parts.credentials,
    Arc::new(store),
    Arc::clone(&registry),
    services,
  ));
  // The task objects, the trigger manager and the session handles are built over the features, then
  // the late cells the registrations captured are filled. The lifespan's steps and the routes read
  // them from those cells.
  if let Err(error) = charliebot_wiring::build_objects(Arc::clone(&features), &wired.late) {
    writer_fence.release();
    tracing::error!(error = %format!("{error:#}"), "boot_objects_failed");
    return ExitCode::from(EXIT_STARTUP);
  }
  clock.segment("features");
  let mut lifespan = match Lifespan::start(Arc::clone(&features), &mut clock).await {
    Ok(StartupOutcome::Ready(lifespan)) => lifespan,
    Ok(StartupOutcome::Stopped(mut lifespan)) => {
      return finish_boot_stop(Some(&mut lifespan), Some(&mut writer_fence), signal_receiver).await;
    }
    Err(error) => {
      writer_fence.release();
      tracing::error!(error = %format!("{error:#}"), "lifespan_startup_failed");
      return ExitCode::from(EXIT_STARTUP);
    }
  };
  if startup_stop.is_cancelled() {
    return finish_boot_stop(Some(&mut lifespan), Some(&mut writer_fence), signal_receiver).await;
  }
  // A page read that finds the task-tree index past its TTL rebuilds it on a background thread
  // instead of stalling for the walk over the home. The store needs its own handle for that, so it
  // is installed once the boot's recovery has finished.
  features.store.enable_background_refresh();
  // The checkpoint refresh folds each session's due tail on a timer, so a boot after long uptime
  // folds a short tail.
  charliebot_store::checkpoint_refresh::spawn(Arc::clone(&features.store))
    .expect("the checkpoint refresh thread starts");
  let state = Arc::new(AppState {
    features,
    handles: wired.late.handles.clone(),
    build_info,
    static_mounts: StaticMount::app_mounts(&web_root, registry.page_packages()),
    mime_types: MimeTypes::load(),
    lazy_highlight,
  });
  if !startup_stop.mark_ready() {
    return finish_boot_stop(Some(&mut lifespan), Some(&mut writer_fence), signal_receiver).await;
  }
  // The listener is bound, or the one handed over on stdin is taken, before `server_ready` is
  // logged, so the line means the server's port answers. A failed bind logs `bind_failed` and stops
  // without `server_ready`.
  let listener =
    match listener::listen(&cfg.server.host, cfg.server.port, use_inherited_listener).await {
      Ok(listener) => listener,
      Err(message) => {
        tracing::error!(error = %message, "bind_failed");
        let deadline = tokio::time::Instant::now() + STOP_BUDGET;
        return finish_stop(
          &mut lifespan,
          &mut writer_fence,
          &state.features.store,
          Instant::now(),
          deadline,
          StopReason::BindFailure,
        )
        .await;
      }
    };
  // The socket handshake reports its uptime from this instant, so a watched restart's return point
  // is the readiness.
  state
    .features
    .services
    .ready_at
    .set(Instant::now())
    .expect("the ready clock is set once, at readiness");
  // Work that waits for the port (the trigger walk, the deferred launches of the boot pass) starts
  // after this line.
  state.features.services.open_port();
  routes::pages::spawn_chat_page_tail(Arc::clone(&state));
  // The checkpoint files of superseded versions go once the port is open and the first list is served. The server
  // that wrote them has stopped.
  let features = Arc::clone(&state.features);
  tokio::spawn(async move {
    if features.services.wait_deferred_reads().await {
      charliebot_store::checkpoint_versions::spawn_remove_superseded(Arc::clone(&features.store))
        .expect("the superseded checkpoint cleanup thread starts");
    }
  });
  let features = Arc::clone(&state.features);
  tokio::spawn(async move {
    if features.services.wait_first_list().await {
      use charliebot_core::io_ledger::{self, Totals};
      io_ledger::totals().log("startup_blocking_reads", &Totals::default());
    }
  });
  // `server_ready` is logged after the ready-phase services start and after the bind. The host_auth
  // poller's 300 ms startup tail keeps its first state read after this line while preserving the
  // stop check: a boot stopped before readiness does not emit `server_ready`. The boot's storage
  // reads ride on the same line, so a slow boot states in one place what its disk wait cost.
  let storage_reads = charliebot_core::proc_identity::read_self_storage_reads();
  let ready_in_ms = clock.segment("ready");
  match storage_reads {
    Some((read_bytes, read_ops)) => {
      tracing::info!(ready_in_ms, read_bytes, read_ops, "{}", event_types::SERVER_READY_EVENT)
    }
    None => tracing::info!(ready_in_ms, "{}", event_types::SERVER_READY_EVENT),
  }
  config_watch::start(&cfg, &repo_root, &state, taken_config);
  // The loop's first reading is the ready reading. The loop starts after the bind, so a failed bind
  // logs no reading.
  memory_accounting::start(Arc::clone(&state.features.store), memory_accounting_log);
  runtime_lag_probe::start(runtime_lag_probe_log);

  let state_features = Arc::clone(&state.features);
  let store = Arc::clone(&state.features.store);
  let service =
    ServiceExt::<Request>::into_make_service_with_connect_info::<ConnectionInfo>(app::build(state));
  let (stop_sender, stop_receiver) = tokio::sync::oneshot::channel::<()>();
  let (listener, drained) = DrainingListener::new(listener, stop_receiver);
  let (drain_sender, listener_drained) = tokio::sync::oneshot::channel::<()>();
  let shutdown = async move {
    drained.await;
    // The receiver is gone only when the server ends anyway.
    let _ = drain_sender.send(());
  };
  let mut server =
    tokio::spawn(
      async move { axum::serve(listener, service).with_graceful_shutdown(shutdown).await },
    );
  state_sync::start(state_features, startup_stop);
  let request = signal_receiver.await.expect("the signal monitor sends the first stop signal");
  // The receiver lives until the server task ends; a send to an ended server has nothing to stop.
  let _ = stop_sender.send(());
  lifespan.close_sockets(request.deadline).await;
  stop_budget::drain_http(&mut server, listener_drained, request.deadline).await;
  finish_stop(
    &mut lifespan,
    &mut writer_fence,
    &store,
    Instant::now(),
    request.deadline,
    StopReason::Signal(request.signal),
  )
  .await
}

async fn finish_stop(
  lifespan: &mut Lifespan,
  writer_fence: &mut HomeWriterFence,
  store: &Arc<Store>,
  shutdown_started: Instant,
  deadline: tokio::time::Instant,
  reason: StopReason,
) -> ExitCode {
  let mut closes = None;
  for action in stop_sequence(reason) {
    match action {
      StopAction::Shutdown => {
        closes = Some(stop_lifespan(lifespan, deadline).await);
        // After the services, which can still write records while they stop.
        let store = Arc::clone(store);
        if let Err(error) = tokio::task::spawn_blocking(move || store.stop_state_live()).await {
          tracing::error!(%error, "state_live_stop_failed");
        }
      }
      StopAction::ReleaseWriterFence => writer_fence.release(),
      StopAction::LogShutdown => {
        log_shutdown(
          shutdown_started,
          closes.take().expect("shutdown runs before its log line"),
          false,
        );
      }
      StopAction::RunLetGo => {
        if let Err(error) = lifespan.run_let_go_steps().await {
          tracing::error!(error = format!("{error:#}"), "lifespan_shutdown_failed");
        }
      }
      StopAction::RaiseSignal(signal) => return exit_by_signal(signal),
      StopAction::ReturnStatus(status) => return ExitCode::from(status),
    }
  }
  unreachable!("every stop sequence ends by raising a signal or returning an exit status")
}

async fn finish_boot_stop(
  lifespan: Option<&mut Lifespan>,
  writer_fence: Option<&mut HomeWriterFence>,
  signal_receiver: Receiver<StopRequest>,
) -> ExitCode {
  let request = signal_receiver.await.expect("the signal monitor sends the first stop signal");
  let shutdown_started = Instant::now();
  let mut lifespan = lifespan;
  let mut writer_fence = writer_fence;
  let mut closes = None;
  for action in stop_sequence(StopReason::Signal(request.signal)) {
    match action {
      StopAction::Shutdown => {
        closes = Some(match lifespan.as_deref_mut() {
          Some(lifespan) => stop_lifespan(lifespan, request.deadline).await,
          None => CloseTimings::default(),
        });
      }
      StopAction::ReleaseWriterFence => {
        if let Some(writer_fence) = writer_fence.as_deref_mut() {
          writer_fence.release();
        }
      }
      StopAction::LogShutdown => {
        log_shutdown(
          shutdown_started,
          closes.take().expect("shutdown runs before its log line"),
          true,
        );
      }
      StopAction::RunLetGo => {
        if let Some(lifespan) = lifespan.as_deref_mut()
          && let Err(error) = lifespan.run_let_go_steps().await
        {
          tracing::error!(error = format!("{error:#}"), "lifespan_shutdown_failed");
        }
      }
      StopAction::RaiseSignal(signal) => return exit_by_signal(signal),
      StopAction::ReturnStatus(status) => return ExitCode::from(status),
    }
  }
  unreachable!("every boot stop sequence ends by raising a signal or returning an exit status")
}

/// The lifespan's shutdown. A failed stop is logged, and the caller still releases the home fence.
async fn stop_lifespan(lifespan: &mut Lifespan, deadline: tokio::time::Instant) -> CloseTimings {
  let shutdown = lifespan.shutdown(deadline).await;
  if let Some(error) = shutdown.error {
    tracing::error!(error = format!("{error:#}"), "lifespan_shutdown_failed");
  }
  shutdown.closes
}

/// The services whose shutdown time the `charliebot_shutdown` line reports.
const REPORTED_STEPS: [&str; 7] =
  [DISCORD, EXT_USAGE, FEISHU, HOST_AUTH, MERGE_POOL, SCHEDULER, SLACK];

/// The `charliebot_shutdown` line: the total shutdown time, the reported services' shutdown times
/// and the shared-client timings. A reported service with no record has no `_ms` field and is named
/// in `missing_steps`, so the line never shows a zero for a service it did not time.
///
/// `ws_close_ms` covers each open session WebSocket's close request and its reply, one socket after
/// another. `http_client_ms` times the synchronous drop of the shared client; its connections close
/// when the last clone drops. A service's time covers only its `stop` call; a task that `stop` does
/// not await runs until the process exits.
fn log_shutdown(shutdown_started: Instant, closes: CloseTimings, during_boot: bool) {
  let missing: Vec<&str> = REPORTED_STEPS
    .into_iter()
    .filter(|name| step_ms(&closes.step_closes, name).is_none())
    .collect();
  let missing_steps = (!missing.is_empty()).then(|| missing.join(","));
  tracing::info!(
    boot = during_boot.then_some(true),
    shutdown_ms = duration_millis(shutdown_started.elapsed()),
    discord_ms = step_ms(&closes.step_closes, DISCORD),
    ext_usage_ms = step_ms(&closes.step_closes, EXT_USAGE),
    feishu_ms = step_ms(&closes.step_closes, FEISHU),
    host_auth_ms = step_ms(&closes.step_closes, HOST_AUTH),
    merge_pool_ms = step_ms(&closes.step_closes, MERGE_POOL),
    scheduler_ms = step_ms(&closes.step_closes, SCHEDULER),
    slack_ms = step_ms(&closes.step_closes, SLACK),
    http_client_ms = duration_millis(closes.http_client),
    ws_close_ms = duration_millis(closes.ws_close),
    missing_steps = missing_steps.as_deref(),
    "charliebot_shutdown"
  );
}

/// One service's shutdown time in milliseconds, or `None` when no record names the service.
fn step_ms(step_closes: &[StepTiming], name: &str) -> Option<u64> {
  step_closes.iter().find(|step| step.name == name).map(|step| duration_millis(step.elapsed))
}

/// The signal exit: restore the default disposition and raise the stop signal again.
fn exit_by_signal(received: Signal) -> ExitCode {
  // SAFETY: SIG_DFL installs no handler code, so no handler can run concurrently with the change.
  unsafe { nix::sys::signal::signal(received, SigHandler::SigDfl) }
    .expect("restoring a default disposition succeeds");
  nix::sys::signal::raise(received).expect("raising a signal at this process succeeds");
  unreachable!("the default {received} disposition terminates the process")
}

/// The two hot-reloaded files, loaded once at startup.
struct StateParts {
  config: Arc<HotReload<CharlieBotConfig>>,
  credentials: Arc<HotReload<Credentials>>,
}

/// The checkout and the web root that the server serves, read once, and the agent environment built
/// from the process environment. The process environment itself keeps the operator's values. The
/// agent PATH's server entry is the launch directory: the path through which the launcher started
/// the server, so after a release switch the entry still resolves to the release that serves. Any
/// error names the input it concerns.
fn replace_environment() -> Result<(RepoRoot, PathBuf, AgentBaseEnvironment), String> {
  let repo_root =
    RepoRoot::new(std::env::var_os(REPO_ROOT_ENV)).map_err(|error| error.to_string())?;
  let server_bin_dir = launch_bin_dir()?;
  let mut agent_base = agent_environment::agent_base_environment(
    &server_bin_dir,
    &gh_wrapper::dir_under(repo_root.path()),
    &ssh_guard::dir_under(repo_root.path()),
  )
  .map_err(|error| format!("{error:#}"))?;
  agent_environment::add_repo_root(&mut agent_base, &repo_root);
  let web_root = repo_root.served_root("web");
  Ok((repo_root, web_root, agent_base))
}

/// The directory of the path through which the server binary was launched, from `argv[0]`. Linux
/// resolves `current_exe()` through symlinks, so a server started through
/// `~/tools/charliebot-releases/current` would pin the agent PATH to one release directory, and a
/// run the server reattaches after a switch would keep calling the old release's CLI. `argv[0]`
/// keeps the launch path, so the entry follows the `current` link across switches.
fn launch_bin_dir() -> Result<PathBuf, String> {
  let argv0 = std::env::args_os()
    .next()
    .ok_or("cannot determine the server launch path: the process has no argv[0]")?;
  let cwd = std::env::current_dir()
    .map_err(|error| format!("cannot read the current directory: {error}"))?;
  launch_bin_dir_from(&argv0, &cwd)
}

/// The launch directory from one `argv[0]` against one current directory. A path with a directory
/// part names the launch; a bare command name does not, and resolving it another way would fall
/// back to the symlink-resolved executable path, so it stops the start with the named input. A
/// relative launch path joins the current directory without resolving links, and `components` drops
/// its `.` entries, so the directory reads as the launch directory.
fn launch_bin_dir_from(argv0: &OsStr, cwd: &Path) -> Result<PathBuf, String> {
  let launch_path = Path::new(argv0);
  let joined = if launch_path.is_absolute() {
    launch_path.to_path_buf()
  } else if launch_path.components().count() > 1 {
    cwd.join(launch_path)
  } else {
    return Err(format!(
      "cannot determine the server launch path: argv[0] {argv0:?} names no directory; start charliebot-server by its path"
    ));
  };
  let absolute: PathBuf = joined.components().map(|component| component.as_os_str()).collect();
  absolute
    .parent()
    .map(Path::to_path_buf)
    .ok_or_else(|| format!("the server launch path {argv0:?} names no parent directory"))
}

/// The home's loaded files, checked against the checkout and the web root; any error names the
/// input it concerns.
fn load_inputs(
  registry: &Arc<RuntimeHooks>,
  repo_root: &RepoRoot,
  web_root: &Path,
) -> Result<StateParts, String> {
  if !web_templates_directory(web_root).is_dir() {
    return Err(format!(
      "the served web root {} holds no web/templates directory; a release directory holds its web tree beside the \
       binary, and {REPO_ROOT_ENV} must name a charlie-bot checkout otherwise",
      web_root.display()
    ));
  }
  let home = home::charliebot_home_dir().map_err(|error| error.to_string())?;
  let parts = StateParts {
    config: state::config_cache(&home, Arc::clone(registry)),
    credentials: state::credentials_cache(&home),
  };
  let cfg = parts.config.get().map_err(|error| error.to_string())?;
  for line in registry.config_notice_lines(&cfg) {
    eprintln!("charliebot-server: {line}");
  }
  config_watch::checks_at_start(registry, repo_root.path(), &cfg)?;
  local_work_guard::configure(repo_root.path(), &cfg.server, &cfg.remote_run)?;
  // The form alone: the server fetches later, and a config check runs no `op`.
  charliebot_core::credentials::load_credentials_form(&home).map_err(|error| error.to_string())?;
  Ok(parts)
}

/// SIGTERM and SIGINT, installed before startup. A signal during startup stops startup at the next
/// safe point, before `server_ready` is logged.
struct StopSignal {
  terminate: tokio::signal::unix::Signal,
  interrupt: tokio::signal::unix::Signal,
}

impl StopSignal {
  fn install() -> std::io::Result<StopSignal> {
    Ok(StopSignal {
      terminate: signal(SignalKind::terminate())?,
      interrupt: signal(SignalKind::interrupt())?,
    })
  }

  /// The first stop signal to arrive.
  async fn wait(&mut self) -> Signal {
    tokio::select! {
      _ = self.terminate.recv() => Signal::SIGTERM,
      _ = self.interrupt.recv() => Signal::SIGINT,
    }
  }
}

#[cfg(test)]
mod tests {
  use std::fmt::Debug;
  use std::fs;
  use std::os::unix::fs::PermissionsExt;
  use std::path::{Path, PathBuf};
  use std::sync::{Arc, Mutex};
  use std::time::Duration;

  use charliebot_core::test_support::EventSink;
  use charliebot_services::HookError;
  use charliebot_services::backend::Env;
  use charliebot_services::hooks::{Phase, Service, ServiceContext};
  use futures_util::future::BoxFuture;
  use tracing::Event;
  use tracing::field::{Field, Visit};

  use super::*;

  /// The `(name, value)` pairs of one event, in the order the event records them.
  type Recorded = Vec<(String, String)>;

  #[derive(Default)]
  struct Visitor(Recorded);

  impl Visit for Visitor {
    fn record_u64(&mut self, field: &Field, value: u64) {
      self.0.push((field.name().to_string(), value.to_string()));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
      self.0.push((field.name().to_string(), value.to_string()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
      self.0.push((field.name().to_string(), format!("{value:?}")));
    }
  }

  struct Capture(Arc<Mutex<Vec<Recorded>>>);

  impl EventSink for Capture {
    fn event(&self, event: &Event<'_>) {
      let mut visitor = Visitor::default();
      event.record(&mut visitor);
      self.0.lock().unwrap().push(visitor.0);
    }
  }

  #[test]
  fn shutdown_line_has_fields_and_each_close_is_numeric() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let _capture =
      charliebot_core::test_support::install_events(Arc::new(Capture(Arc::clone(&events))));
    let step_closes =
      REPORTED_STEPS.map(|name| StepTiming { name, elapsed: Duration::ZERO }).into();
    let closes = CloseTimings {
      step_closes,
      http_client: Duration::from_millis(3),
      ws_close: Duration::from_millis(5),
    };
    log_shutdown(Instant::now(), closes, false);

    let events = events.lock().unwrap();
    assert_eq!(events.len(), 1);
    let mut names: Vec<&str> = events[0].iter().map(|(name, _)| name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(events[0][0].1, "charliebot_shutdown");
    assert_eq!(
      names,
      [
        "discord_ms",
        "ext_usage_ms",
        "feishu_ms",
        "host_auth_ms",
        "http_client_ms",
        "merge_pool_ms",
        "message",
        "scheduler_ms",
        "shutdown_ms",
        "slack_ms",
        "ws_close_ms",
      ]
    );
    for name in [
      "shutdown_ms",
      "discord_ms",
      "ext_usage_ms",
      "feishu_ms",
      "host_auth_ms",
      "merge_pool_ms",
      "scheduler_ms",
      "slack_ms",
      "http_client_ms",
      "ws_close_ms",
    ] {
      let value = events[0]
        .iter()
        .find_map(|(field, value)| (field == name).then_some(value))
        .unwrap_or_else(|| panic!("the shutdown line has no {name} field; fields: {names:?}"));
      assert!(value.parse::<u64>().is_ok(), "{name}={value} is not a non-negative integer");
    }
    assert_eq!(events[0].iter().find(|(name, _)| name == "http_client_ms").unwrap().1, "3");
    assert_eq!(events[0].iter().find(|(name, _)| name == "ws_close_ms").unwrap().1, "5");
  }

  #[test]
  fn shutdown_line_omits_a_reported_step_with_no_record_and_names_it() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let _capture =
      charliebot_core::test_support::install_events(Arc::new(Capture(Arc::clone(&events))));
    let step_closes = REPORTED_STEPS
      .into_iter()
      .filter(|name| *name != DISCORD)
      .map(|name| StepTiming { name, elapsed: Duration::from_millis(4) })
      .collect();
    let closes = CloseTimings {
      step_closes,
      http_client: Duration::from_millis(3),
      ws_close: Duration::from_millis(5),
    };
    log_shutdown(Instant::now(), closes, false);

    let events = events.lock().unwrap();
    let fields = &events[0];
    assert!(
      fields.iter().all(|(name, _)| name != "discord_ms"),
      "a step with no record must not show a zero field: {fields:?}"
    );
    let missing =
      fields.iter().find(|(name, _)| name == "missing_steps").map(|(_, value)| value.as_str());
    assert_eq!(missing, Some("discord"), "the line names the step with no record: {fields:?}");
    assert_eq!(fields.iter().find(|(name, _)| name == "slack_ms").unwrap().1, "4");
  }

  #[test]
  fn sigterm_stop_skips_let_go_and_raises_sigterm_after_shutdown_logging() {
    assert_eq!(
      stop_sequence(StopReason::Signal(Signal::SIGTERM)),
      vec![
        StopAction::Shutdown,
        StopAction::ReleaseWriterFence,
        StopAction::LogShutdown,
        StopAction::RaiseSignal(Signal::SIGTERM),
      ]
    );
  }

  #[test]
  fn sigint_stop_runs_let_go_after_shutdown_logging_and_returns_zero() {
    assert_eq!(
      stop_sequence(StopReason::Signal(Signal::SIGINT)),
      vec![
        StopAction::Shutdown,
        StopAction::ReleaseWriterFence,
        StopAction::LogShutdown,
        StopAction::RunLetGo,
        StopAction::ReturnStatus(0),
      ]
    );
  }

  #[test]
  fn failed_bind_runs_let_go_after_shutdown_logging_and_returns_one() {
    assert_eq!(
      stop_sequence(StopReason::BindFailure),
      vec![
        StopAction::Shutdown,
        StopAction::ReleaseWriterFence,
        StopAction::LogShutdown,
        StopAction::RunLetGo,
        StopAction::ReturnStatus(1),
      ]
    );
  }

  fn write_executable(path: &Path) {
    fs::write(path, "test fixture; this file is not run\n").unwrap();
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
  }

  /// The release layout the launcher starts: one release directory with the two binaries, and the
  /// `current` link a switch moves. Returns the release directory the link resolves to and the link
  /// itself.
  fn release_layout(root: &Path) -> (PathBuf, PathBuf) {
    let release = root.join("releases/0e876cb17");
    fs::create_dir_all(&release).unwrap();
    write_executable(&release.join("charliebot-server"));
    write_executable(&release.join("charliebot"));
    let current = root.join("releases/current");
    std::os::unix::fs::symlink(&release, &current).unwrap();
    (release, current)
  }

  /// An ssh guard directory with an executable stub script, as `require_installed` expects it.
  fn ssh_guard_dir_under(root: &Path) -> PathBuf {
    let directory = root.join("ssh-guard");
    fs::create_dir_all(&directory).unwrap();
    write_executable(&directory.join("ssh"));
    directory
  }

  /// A wrapper directory with an executable stub script, as `require_installed` expects it.
  fn gh_wrapper_dir_under(root: &Path) -> PathBuf {
    let directory = root.join("gh-wrapper");
    fs::create_dir_all(&directory).unwrap();
    write_executable(&directory.join("gh"));
    directory
  }

  /// The server started through the `current` link gives agents the link's directory on PATH, so a
  /// later switch moves the entry to the release that serves. The resolved release directory stays
  /// off PATH.
  #[test]
  fn a_launch_through_the_release_link_gives_agents_the_link_directory_on_path() {
    let root = tempfile::tempdir().unwrap();
    let (release, current) = release_layout(root.path());
    let gh_wrapper_dir = gh_wrapper_dir_under(root.path());
    let ssh_guard_dir = ssh_guard_dir_under(root.path());
    let cwd = root.path().join("cwd");
    fs::create_dir_all(&cwd).unwrap();

    let launch_dir =
      launch_bin_dir_from(OsStr::new(current.join("charliebot-server").to_str().unwrap()), &cwd)
        .unwrap();
    assert_eq!(launch_dir, current);

    let inherited = Env::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]);
    let rewritten = charliebot_agents::agent_environment::agent_environment(
      &inherited,
      &launch_dir,
      &gh_wrapper_dir,
      &ssh_guard_dir,
    )
    .unwrap();
    let entries: Vec<_> = std::env::split_paths(OsStr::new(&rewritten.values["PATH"])).collect();
    assert_eq!(entries[0], gh_wrapper_dir);
    assert_eq!(entries[1], ssh_guard_dir);
    assert_eq!(entries[2], current);
    assert!(
      !entries.contains(&release),
      "the resolved release directory must not reach agent PATH"
    );
  }

  /// A relative launch path with a directory part joins the current directory, and the link
  /// survives the join.
  #[test]
  fn a_relative_launch_path_joins_the_current_directory_without_resolving_links() {
    let root = tempfile::tempdir().unwrap();
    let (_, current) = release_layout(root.path());
    let cwd = root.path().join("cwd");
    fs::create_dir_all(&cwd).unwrap();

    let from_cwd = launch_bin_dir_from(
      OsStr::new(
        current.strip_prefix(root.path()).unwrap().join("charliebot-server").to_str().unwrap(),
      ),
      &cwd,
    )
    .unwrap();
    assert_eq!(from_cwd, cwd.join("releases/current"));

    let in_cwd = launch_bin_dir_from(OsStr::new("./charliebot-server"), &cwd).unwrap();
    assert_eq!(in_cwd, cwd);
  }

  /// A bare command name determines no launch path: the error names the input instead of falling
  /// back to the symlink-resolved executable path.
  #[test]
  fn a_bare_command_name_is_an_error_that_names_the_input() {
    let root = tempfile::tempdir().unwrap();
    for bare in ["charliebot-server", ""] {
      let error = launch_bin_dir_from(OsStr::new(bare), root.path()).unwrap_err();
      assert!(error.contains("argv[0]") && error.contains(bare), "{error}");
    }
  }

  /// How long the test service's stop takes, in milliseconds.
  const SLOW_STOP_MS: u64 = 30;

  /// A service whose stop takes `SLOW_STOP_MS`, so the shutdown line has a known delay to cover.
  struct SlowStop;

  impl Service for SlowStop {
    fn name(&self) -> &'static str {
      "slow_stop"
    }

    fn phase(&self) -> Phase {
      Phase::Early
    }

    fn start<'a>(&'a self, _ctx: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
      Box::pin(async { Ok(()) })
    }

    fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
      Box::pin(async {
        tokio::time::sleep(Duration::from_millis(SLOW_STOP_MS)).await;
        Ok(())
      })
    }
  }

  fn slow_stop_package(registry: &mut RuntimeHooks) -> Result<(), HookError> {
    registry.service(Arc::new(SlowStop))
  }

  /// The feature context over the synthetic home `home`, assembled as `run` assembles it.
  fn features_over(home: &Path, registry: Arc<RuntimeHooks>) -> Arc<FeatureContext> {
    charliebot_services::test_home::features_over(home, registry)
  }

  #[tokio::test]
  async fn boot_stop_shutdown_line_covers_a_slow_service_stop() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let _capture =
      charliebot_core::test_support::install_events(Arc::new(Capture(Arc::clone(&events))));
    let home = tempfile::tempdir().expect("the synthetic home is created");
    std::fs::write(home.path().join("config.yaml"), "").expect("the synthetic config is written");
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("features.slow_stop", slow_stop_package)
      .expect("the test service registers");
    let features = features_over(home.path(), Arc::new(registry));
    let mut lifespan = match Lifespan::start(features, &mut StartupClock::new(Instant::now()))
      .await
      .expect("the lifespan starts")
    {
      StartupOutcome::Ready(lifespan) => lifespan,
      StartupOutcome::Stopped(_) => panic!("startup stopped without a stop signal"),
    };

    let (sender, receiver) = tokio::sync::oneshot::channel();
    sender.send(StopRequest::arrived(Signal::SIGINT)).expect("the boot stop receives the signal");
    finish_boot_stop(Some(&mut lifespan), None, receiver).await;

    let events = events.lock().unwrap();
    let shutdown = events
      .iter()
      .find(|event| {
        event.iter().any(|(name, value)| name == "message" && value == "charliebot_shutdown")
      })
      .expect("the boot stop logs its shutdown line");
    let shutdown_ms = shutdown
      .iter()
      .find_map(|(name, value)| (name == "shutdown_ms").then_some(value))
      .expect("the shutdown line has a shutdown_ms field");
    let shutdown_ms: u64 =
      shutdown_ms.parse().expect("shutdown_ms is a whole number of milliseconds");
    assert!(
      shutdown_ms >= SLOW_STOP_MS,
      "shutdown_ms {shutdown_ms} does not cover the {SLOW_STOP_MS} ms stop"
    );
  }
}
