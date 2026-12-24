//! The open route's answers: no executable, a folder outside the roots, an invalid `bind-addr`, an existing listener,
//! and a stub executable that exits before it listens.

use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::Response;
use charliebot_core::config::CharlieBotConfig;
use charliebot_services::RuntimeHooks;
use charliebot_shell_harness::write_executable;
use serde_json::{Value, json};

use crate::api::{
  executable, open_code_server, open_code_server_on_listener, reads_working_directory,
  resolve_executable,
};
use crate::config::CodeServerConfig;
use crate::register;

/// Loads a home whose config holds `code_server` and names `workspace` as the workspace directory and `home/worktrees`
/// as the worktree directory.
fn load_config(home: &Path, code_server: Value, workspace: &Path) -> CharlieBotConfig {
  let mut registry = RuntimeHooks::new();
  registry.install_package("features.code_server", register).expect("the package registers");
  fs::create_dir_all(home).expect("the home exists");
  let config = json!({
    "code_server": code_server,
    "paths": {
      "workspace_dirs": [workspace.to_str().expect("UTF-8")],
      "worktree_dir": home.join("worktrees").to_str().expect("UTF-8"),
    },
  });
  fs::write(home.join("config.yaml"), config.to_string()).expect("the config writes");
  registry.load_config(home).expect("the config loads")
}

/// A `bind-addr` config file under the repository, naming `bind_addr`.
fn write_code_server_config(repo_root: &Path, bind_addr: &str) {
  fs::create_dir_all(repo_root.join("configs")).expect("the configs directory exists");
  fs::write(repo_root.join("configs/code-server.yaml"), format!("bind-addr: {bind_addr}\n"))
    .expect("the code-server config writes");
}

/// A bound socket the stub can start listening on after it is spawned, so the port remains reserved across startup.
fn bound_socket() -> (OwnedFd, u16) {
  // SAFETY: socket creates an owned stream socket; SOCK_CLOEXEC keeps it in this process until Stdio hands it over.
  let raw_fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
  assert_ne!(
    raw_fd,
    -1,
    "create the bound code-server test socket: {}",
    std::io::Error::last_os_error()
  );
  // SAFETY: socket returned a new descriptor and ownership transfers to OwnedFd.
  let listener = unsafe { OwnedFd::from_raw_fd(raw_fd) };
  // SAFETY: `sockaddr_in` holds only integers and a byte array, so its all-zero bit pattern is a valid value.
  let mut address: libc::sockaddr_in = unsafe { std::mem::zeroed() };
  address.sin_family = libc::AF_INET as libc::sa_family_t;
  address.sin_addr.s_addr = u32::from_ne_bytes([127, 0, 0, 1]);
  // SAFETY: address has the IPv4 layout and stays live for bind.
  let bound = unsafe {
    libc::bind(
      listener.as_raw_fd(),
      (&address as *const libc::sockaddr_in).cast::<libc::sockaddr>(),
      std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
    )
  };
  assert_ne!(bound, -1, "bind the code-server test socket: {}", std::io::Error::last_os_error());
  let mut address_length = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
  // SAFETY: address is writable and its length describes the IPv4 layout.
  let named = unsafe {
    libc::getsockname(
      listener.as_raw_fd(),
      (&mut address as *mut libc::sockaddr_in).cast::<libc::sockaddr>(),
      &mut address_length,
    )
  };
  assert_ne!(
    named,
    -1,
    "read the code-server test socket address: {}",
    std::io::Error::last_os_error()
  );
  (listener, u16::from_be(address.sin_port))
}

/// The executable stub that listens on the socket handed over on stdin.
fn listening_stub(path: &Path) {
  let binary = built_example("listening_stub");
  write_executable(path, format!("#!/bin/sh\nexec '{}'\n", binary.display()));
}

/// The example `name`, which `cargo test` builds beside the test binary's profile.
fn built_example(name: &str) -> PathBuf {
  let test_binary = std::env::current_exe().expect("the test binary path reads");
  let profile = test_binary
    .parent()
    .and_then(Path::parent)
    .expect("the test binary sits in a profile directory");
  let binary = profile.join("examples").join(name);
  assert!(binary.is_file(), "cargo test builds the example at {}", binary.display());
  binary
}

async fn body_of(response: Response) -> (StatusCode, Value) {
  let status = response.status();
  let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// The folder under the workspace the open route is asked for.
fn project_under(workspace: &Path) -> PathBuf {
  let project = workspace.join("project");
  fs::create_dir_all(&project).expect("the project directory exists");
  project
}

#[tokio::test]
async fn a_missing_executable_answers_404() {
  let dir = tempfile::tempdir().expect("a temp dir");
  let workspace = dir.path().join("workspace");
  let cfg = load_config(
    &dir.path().join("home"),
    json!({"bin": dir.path().join("no-such-code-server").to_str().unwrap()}),
    &workspace,
  );
  let folder = project_under(&workspace);

  let (status, body) =
    body_of(open_code_server(&cfg, dir.path(), folder.to_str().unwrap()).await).await;
  assert_eq!(status, StatusCode::NOT_FOUND);
  assert_eq!(body, json!({"detail": "code-server not available on this host"}));
}

#[tokio::test]
async fn a_folder_outside_the_workspace_and_the_worktrees_answers_400() {
  let dir = tempfile::tempdir().expect("a temp dir");
  let bin = dir.path().join("code-server");
  write_executable(&bin, "#!/bin/sh\nexit 0\n");
  let workspace = dir.path().join("workspace");
  let cfg =
    load_config(&dir.path().join("home"), json!({"bin": bin.to_str().unwrap()}), &workspace);
  let outside = dir.path().join("outside");
  fs::create_dir(&outside).expect("the folder exists");

  let (status, body) =
    body_of(open_code_server(&cfg, dir.path(), outside.to_str().unwrap()).await).await;
  assert_eq!(status, StatusCode::BAD_REQUEST);
  assert_eq!(
    body,
    json!({"detail": "folder must be under configured paths.workspace_dirs or paths.worktree_dir"})
  );
}

#[tokio::test]
async fn a_bind_addr_without_a_port_answers_500_with_the_config_error() {
  let dir = tempfile::tempdir().expect("a temp dir");
  let bin = dir.path().join("code-server");
  write_executable(&bin, "#!/bin/sh\nexit 0\n");
  let workspace = dir.path().join("workspace");
  let cfg =
    load_config(&dir.path().join("home"), json!({"bin": bin.to_str().unwrap()}), &workspace);
  write_code_server_config(dir.path(), "127.0.0.1");
  let folder = project_under(&workspace);

  let (status, body) =
    body_of(open_code_server(&cfg, dir.path(), folder.to_str().unwrap()).await).await;
  assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
  let config_file = dir.path().join("configs/code-server.yaml");
  assert_eq!(
    body,
    json!({"detail": format!("code-server config must define bind-addr: {}", config_file.display())})
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_stub_that_listens_on_the_configured_port_answers_200_with_the_port_and_the_folder() {
  let dir = tempfile::tempdir().expect("a temp dir");
  let (listener, port) = bound_socket();
  let bin = dir.path().join("code-server");
  listening_stub(&bin);
  let workspace = dir.path().join("workspace");
  let cfg =
    load_config(&dir.path().join("home"), json!({"bin": bin.to_str().unwrap()}), &workspace);
  write_code_server_config(dir.path(), &format!("127.0.0.1:{port}"));
  let folder = project_under(&workspace);

  let (status, body) = body_of(
    open_code_server_on_listener(&cfg, dir.path(), folder.to_str().unwrap(), listener).await,
  )
  .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(
    body,
    json!({"port": port, "folder": fs::canonicalize(&folder).unwrap().to_str().unwrap()})
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_stub_that_exits_before_listening_answers_503() {
  let dir = tempfile::tempdir().expect("a temp dir");
  let bin = dir.path().join("code-server");
  write_executable(&bin, "#!/bin/sh\nexit 3\n");
  let workspace = dir.path().join("workspace");
  let cfg =
    load_config(&dir.path().join("home"), json!({"bin": bin.to_str().unwrap()}), &workspace);
  write_code_server_config(dir.path(), "127.0.0.1:0");
  let folder = project_under(&workspace);

  let (status, body) =
    body_of(open_code_server(&cfg, dir.path(), folder.to_str().unwrap()).await).await;
  assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
  assert_eq!(body, json!({"detail": "failed to start code-server"}));
}

#[test]
fn the_bin_setting_names_the_executable_and_an_unset_one_searches_the_path() {
  let dir = tempfile::tempdir().expect("a temp dir");
  let bin = dir.path().join("code-server");
  write_executable(&bin, "#!/bin/sh\nexit 0\n");
  let cfg =
    load_config(&dir.path().join("home"), json!({"bin": bin.to_str().unwrap()}), dir.path());
  let section = cfg.section::<CodeServerConfig>("code_server");
  assert_eq!(executable(section).unwrap(), Some(bin.to_str().unwrap().to_string()));

  let missing = load_config(
    &dir.path().join("other-home"),
    json!({"bin": dir.path().join("absent").to_str().unwrap()}),
    dir.path(),
  );
  assert_eq!(executable(missing.section::<CodeServerConfig>("code_server")).unwrap(), None);
}

/// A resolution that joins onto the working directory is not memoized, so it must never take the memo's key.
#[test]
fn only_a_resolution_free_of_the_working_directory_is_memoized() {
  assert!(!reads_working_directory(None, Some("/usr/local/bin:/usr/bin:/bin")));
  assert!(!reads_working_directory(Some("code-server"), Some("/usr/bin")));
  assert!(!reads_working_directory(Some("/opt/code-server/bin/code-server"), Some("/usr/bin")));
  assert!(reads_working_directory(Some("tools/code-server"), Some("/usr/bin")));
  assert!(reads_working_directory(None, Some("/usr/bin:tools")));
  assert!(reads_working_directory(None, Some("/usr/bin:")));
}

/// A bare name's answer follows the search path it is resolved against, so a memo keyed on the setting alone would
/// answer the wrong host's resolution.
#[test]
fn a_bare_name_is_resolved_against_the_search_path_it_names() {
  let dir = tempfile::tempdir().expect("a temp dir");
  let found = dir.path().join("found");
  let absent = dir.path().join("absent");
  fs::create_dir(&found).expect("the directory exists");
  fs::create_dir(&absent).expect("the directory exists");
  let binary = found.join("code-server");
  write_executable(&binary, "#!/bin/sh\nexit 0\n");

  let found_path = found.as_os_str();
  let absent_path = absent.as_os_str();
  assert_eq!(
    resolve_executable(Some("code-server"), Some(found_path)).unwrap(),
    Some(binary.to_str().unwrap().to_string())
  );
  assert_eq!(resolve_executable(Some("code-server"), Some(absent_path)).unwrap(), None);
  assert_eq!(
    resolve_executable(None, Some(found_path)).unwrap(),
    Some(binary.to_str().unwrap().to_string())
  );
}
