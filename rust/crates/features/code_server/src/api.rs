//! The `/api/code-server` route: open a folder in code-server, starting it when
//! nothing listens on its port, and the template global that shows the diff page's open button.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Query, State};
use axum::response::Response;
use charliebot_compat::routing::post_only;
use charliebot_compat::{extract, responses};
use charliebot_core::config::{CharlieBotConfig, PathsConfig, SectionModel};
use charliebot_core::inherited_listener::USE_INHERITED_LISTENER_ENV;
use charliebot_core::paths;
use charliebot_core::proc_status;
use charliebot_services::FeatureContext;
use http::StatusCode;
use minijinja::Value as TemplateValue;
use serde_json::json;
use tokio::net::TcpStream;
use tokio::process::{Child, Command};

use crate::config::{self, CodeServerConfig};
use crate::which::which;

const ROUTE: &str = "/api/code-server/open";
const CONNECT_TIMEOUT: Duration = Duration::from_millis(200);
const POLL_INTERVAL: Duration = Duration::from_millis(200);
/// `CODE_SERVER_START_TIMEOUT`: how long a spawned code-server has to start listening.
const START_TIMEOUT: Duration = Duration::from_secs(5);
const NOT_AVAILABLE_DETAIL: &str = "code-server not available on this host";
/// One client-visible spelling for both 503 raisers.
const START_FAILURE_DETAIL: &str = "failed to start code-server";

/// The `/api/code-server` router, with the feature context as its state.
pub(crate) fn routes(features: &Arc<FeatureContext>) -> Router {
  Router::new().route(ROUTE, post_only(open)).with_state(Arc::clone(features))
}

pub(crate) fn matches(path: &str) -> bool {
  path == ROUTE
}

/// The template global `code_server_enabled()`: whether the current config resolves an executable.
pub(crate) fn code_server_enabled(features: &FeatureContext) -> Result<TemplateValue, String> {
  let cfg = features.config.get().map_err(|error| error.to_string())?;
  let section = cfg.section::<CodeServerConfig>(CodeServerConfig::KEY);
  let executable = executable(section).map_err(|error| error.to_string())?;
  Ok(TemplateValue::from(executable.is_some()))
}

/// `open_code_server`: the port and the resolved folder, after the code-server on that port is listening.
async fn open(
  State(features): State<Arc<FeatureContext>>,
  Query(query): Query<HashMap<String, String>>,
) -> Response {
  let Some(folder) = query.get("folder") else {
    return *extract::missing_query("folder");
  };
  let cfg = match features.config.get() {
    Ok(cfg) => cfg,
    Err(error) => {
      return responses::internal_error(responses::CONFIG_ERROR_CLASS, error.to_string());
    }
  };
  let repo_root = Arc::clone(&features.services.repo_root);
  open_code_server(&cfg, repo_root.path(), folder).await
}

/// The answer of `open` for `folder`, under the config `cfg` and the repository `repo_root`.
pub(crate) async fn open_code_server(
  cfg: &CharlieBotConfig,
  repo_root: &Path,
  folder: &str,
) -> Response {
  open_code_server_with_listener(cfg, repo_root, folder, None).await
}

/// Test entry point that starts a stand-in with a bound, not-yet-listening socket on stdin.
#[cfg(test)]
pub(crate) async fn open_code_server_on_listener(
  cfg: &CharlieBotConfig,
  repo_root: &Path,
  folder: &str,
  listener: OwnedFd,
) -> Response {
  open_code_server_with_listener(cfg, repo_root, folder, Some(listener)).await
}

async fn open_code_server_with_listener(
  cfg: &CharlieBotConfig,
  repo_root: &Path,
  folder: &str,
  listener: Option<OwnedFd>,
) -> Response {
  let section = cfg.section::<CodeServerConfig>(CodeServerConfig::KEY).clone();
  let paths = cfg.paths.clone();
  let repo_root = repo_root.to_path_buf();
  let folder = folder.to_owned();
  let setup =
    tokio::task::spawn_blocking(move || prepare_open(&section, &paths, &repo_root, &folder)).await;
  let setup = match setup {
    Ok(Ok(setup)) => setup,
    Ok(Err(response)) => return response,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };

  if !is_listening(setup.port).await {
    let mut child = match spawn(&setup.binary, &setup.config_path, listener) {
      Ok(child) => child,
      Err(error) => {
        tracing::error!(error = %error, "code_server_start_failed");
        return responses::http_exception_with_detail(
          StatusCode::SERVICE_UNAVAILABLE,
          START_FAILURE_DETAIL,
        );
      }
    };
    if let Err(response) = wait_for_listener(&mut child, setup.port).await {
      return response;
    }
    if !is_listening(setup.port).await {
      return responses::http_exception_with_detail(
        StatusCode::SERVICE_UNAVAILABLE,
        START_FAILURE_DETAIL,
      );
    }
  }

  responses::json(
    StatusCode::OK,
    &json!({"port": setup.port, "folder": paths::display(&setup.folder_path)}),
  )
}

struct OpenSetup {
  binary: String,
  folder_path: PathBuf,
  config_path: PathBuf,
  port: u16,
}

/// `executable`, `resolve_folder` and config-file reads all run on the
/// blocking pool (`tokio::task::spawn_blocking` at the caller).
fn prepare_open(
  section: &CodeServerConfig,
  paths: &PathsConfig,
  repo_root: &Path,
  folder: &str,
) -> Result<OpenSetup, Response> {
  let Some(binary) =
    executable(section).map_err(|error| responses::internal_error("OSError", error.to_string()))?
  else {
    return Err(responses::http_exception_with_detail(StatusCode::NOT_FOUND, NOT_AVAILABLE_DETAIL));
  };
  let folder_path = resolve_folder(folder, paths)?;
  let config_path = config::config_path(section, repo_root);
  let port = match config::listen_port(&config_path) {
    Ok(port) => port,
    Err(detail) => {
      tracing::error!(error = %detail, "code_server_config_invalid");
      return Err(responses::http_exception_with_detail(
        StatusCode::INTERNAL_SERVER_ERROR,
        &detail,
      ));
    }
  };
  // The listener check takes a socket port: a value beyond 0-65535 fails inside the socket call, unhandled.
  let Ok(port) = u16::try_from(port) else {
    return Err(responses::internal_error("OverflowError", "port must be 0-65535.".to_string()));
  };
  Ok(OpenSetup { binary, folder_path, config_path, port })
}

/// The poll loop after a spawn: every 0.2 s for up to 5 s, stopping early when the process exits.
async fn wait_for_listener(child: &mut Child, port: u16) -> Result<(), Response> {
  let deadline = Instant::now() + START_TIMEOUT;
  while Instant::now() < deadline {
    if is_listening(port).await {
      break;
    }
    match child.try_wait() {
      Ok(Some(status)) => {
        let returncode =
          proc_status::code_of(status).expect("an exit status has a code or a signal");
        tracing::warn!(returncode, "code_server_exited_before_listening");
        break;
      }
      Ok(None) => {}
      Err(error) => return Err(responses::internal_error("OSError", error.to_string())),
    }
    tokio::time::sleep(POLL_INTERVAL).await;
  }
  Ok(())
}

/// A connect to `127.0.0.1:<port>` within 0.2 s succeeds.
async fn is_listening(port: u16) -> bool {
  matches!(
    tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(("127.0.0.1", port))).await,
    Ok(Ok(_))
  )
}

/// `<binary> --config <path>` in a new session, with stdin, stdout and stderr closed. The child
/// outlives the request.
fn spawn(binary: &str, config_path: &Path, listener: Option<OwnedFd>) -> io::Result<Child> {
  let mut command = Command::new(binary);
  command.arg("--config").arg(config_path).stdout(Stdio::null()).stderr(Stdio::null());
  match listener {
    Some(listener) => {
      command.env(USE_INHERITED_LISTENER_ENV, "1").stdin(Stdio::from(listener));
    }
    None => {
      command.stdin(Stdio::null());
    }
  }
  // SAFETY: `setsid` is async-signal-safe, and the closure runs between fork and exec with nothing else to touch.
  unsafe {
    command.as_std_mut().pre_exec(|| {
      if libc::setsid() == -1 {
        return Err(io::Error::last_os_error());
      }
      Ok(())
    });
  }
  command.spawn()
}

/// `code_server.bin` (with `~` expanded) when set, else `code-server`, resolved from [`EXECUTABLE_MEMO`].
pub(crate) fn executable(section: &CodeServerConfig) -> anyhow::Result<Option<String>> {
  let setting = section
    .bin
    .as_deref()
    .filter(|bin| !bin.is_empty())
    .map(|bin| paths::expanduser(&config::pathlib_text(bin)));
  resolve_executable(setting.as_deref(), paths::process_path().as_deref())
}

/// How long a resolved executable answers the next caller.
///
/// The `code_server_enabled` template global is evaluated at every page render, and the search of `PATH` costs a
/// metadata read per directory. The answer follows the setting and `PATH`. An install or removal under a `PATH`
/// directory is the one change neither names, so the entry expires and the next caller searches again.
const EXECUTABLE_TTL: Duration = Duration::from_secs(5);

/// One resolution of the executable, with the inputs that produced it.
struct ExecutableMemo {
  setting: Option<String>,
  search_path: Option<String>,
  executable: Option<String>,
  resolved_at: Instant,
}

static EXECUTABLE_MEMO: LazyLock<Mutex<Option<ExecutableMemo>>> =
  LazyLock::new(|| Mutex::new(None));

/// The executable `setting` names, from the memo while the setting and `search_path` still hold and the entry is
/// younger than [`EXECUTABLE_TTL`]. A bare name searches `search_path`. A `~` in a name with a directory part is
/// already expanded by the caller.
///
/// A resolution that reads the working directory is not memoized. The search joins a relative `bin` and a relative
/// `PATH` entry onto it, and the memo names neither, so those callers search every time as they did before.
pub(crate) fn resolve_executable(
  setting: Option<&str>,
  search_path: Option<&OsStr>,
) -> anyhow::Result<Option<String>> {
  let search_path = search_path.map(|path| path.to_string_lossy().into_owned());
  if reads_working_directory(setting, search_path.as_deref()) {
    return which(setting.unwrap_or("code-server"), search_path.as_deref());
  }
  {
    let memo = EXECUTABLE_MEMO.lock().expect("the executable memo mutex is not poisoned");
    if let Some(memo) = memo.as_ref()
      && memo.setting.as_deref() == setting
      && memo.search_path == search_path
      && memo.resolved_at.elapsed() < EXECUTABLE_TTL
    {
      return Ok(memo.executable.clone());
    }
  }
  let executable = which(setting.unwrap_or("code-server"), search_path.as_deref())?;
  *EXECUTABLE_MEMO.lock().expect("the executable memo mutex is not poisoned") =
    Some(ExecutableMemo {
      setting: setting.map(str::to_string),
      search_path,
      executable: executable.clone(),
      resolved_at: Instant::now(),
    });
  Ok(executable)
}

/// Whether the search for `setting` under `search_path` resolves through the working directory. It does so for a
/// `bin` that names a relative path, or a `PATH` with a relative entry (an empty one names the working directory).
pub(crate) fn reads_working_directory(setting: Option<&str>, search_path: Option<&str>) -> bool {
  if let Some(bin) = setting
    && Path::new(bin).is_relative()
    && bin.contains(std::path::MAIN_SEPARATOR)
  {
    return true;
  }
  search_path.is_some_and(|path| path.split(':').any(|entry| Path::new(entry).is_relative()))
}

/// The folder, resolved, when it is a directory under a workspace directory or
/// the worktree directory.
fn resolve_folder(folder: &str, paths: &PathsConfig) -> Result<PathBuf, Response> {
  let folder_path =
    paths::realpath(&PathBuf::from(paths::expanduser(&config::pathlib_text(folder))));
  if !folder_path.is_dir() {
    return Err(responses::http_exception_with_detail(
      StatusCode::BAD_REQUEST,
      &format!("Not a directory: {folder}"),
    ));
  }
  let mut roots: Vec<PathBuf> = paths
    .workspace_dirs
    .iter()
    .map(|dir| paths::realpath(&PathBuf::from(paths::expanduser(dir))))
    .collect();
  roots.push(paths::realpath(&PathBuf::from(paths::expanduser(&paths.worktree_dir))));
  if !roots.iter().any(|root| folder_path.starts_with(root)) {
    return Err(responses::http_exception_with_detail(
      StatusCode::BAD_REQUEST,
      "folder must be under configured paths.workspace_dirs or paths.worktree_dir",
    ));
  }
  Ok(folder_path)
}
