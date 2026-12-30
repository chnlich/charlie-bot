//! Publish an artifact through the configured program or directory lane.

mod credentials;
use std::ffi::OsString;
use std::fs::{File, Permissions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use charliebot_agents::cli_host::{CliHost, LazyHost};
use charliebot_cli_common::args::with_infer_long_args;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::headers::caller_session;
use charliebot_core::config::{
  PUBLISH_COMMAND_PATH, SectionError, SectionValue, parse_section_value,
};
use charliebot_core::paths;
use charliebot_core::proc_status;
use charliebot_core::str_methods;
use charliebot_core::text_repr;
use charliebot_services::page_gate;
use charliebot_store::metadata::TaskProfile;
use clap::{CommandFactory, FromArgMatches, Parser};
use serde::Deserialize;
use serde_json::Map;
use serde_yaml::Value;

const URL_PREFIXES: [&str; 2] = ["http://", "https://"];

#[derive(Parser)]
#[command(
  name = "publish",
  about = "Publish an artifact and print the URL readers outside use",
  after_help = "With publish.command set, arguments after -- go unchanged to its program; the directory lane takes none."
)]
struct PublishCli {
  /// Path of the artifact file to publish; it must be a durable file inside the session directory or elsewhere in
  /// the profile home — a path on shared tmpfs scratch outside the profile home is refused
  artifact: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishConfig {
  #[serde(default)]
  command: Option<Vec<String>>,
  #[serde(default)]
  dir: Option<PathBuf>,
  #[serde(default)]
  public_base_url: Option<String>,
}

struct PublishArgs {
  artifact: PathBuf,
  lane_options: Vec<OsString>,
}

/// The `charliebot publish` entry point: parse the arguments and print the resulting reader URL.
pub fn main(args: &[OsString], host: &LazyHost) -> Result<(), CliExit> {
  let args = parse_args(args)?;
  let host = host.get().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let url = publish_parsed(&args, host)?;
  println!("{url}");
  Ok(())
}

fn parse_args(args: &[OsString]) -> Result<PublishArgs, CliExit> {
  let separator = args.iter().position(|argument| argument == "--").unwrap_or(args.len());
  let lane_options =
    if separator == args.len() { Vec::new() } else { args[separator + 1..].to_vec() };
  let command = with_infer_long_args(PublishCli::command());
  let argv =
    std::iter::once(OsString::from("charliebot publish")).chain(args[..separator].iter().cloned());
  let matches = match command.try_get_matches_from(argv) {
    Ok(matches) => matches,
    Err(error) => error.exit(),
  };
  let cli =
    PublishCli::from_arg_matches(&matches).expect("try_get_matches_from validated the arguments");
  Ok(PublishArgs { artifact: PathBuf::from(cli.artifact), lane_options })
}

fn publish_parsed(args: &PublishArgs, host: &CliHost) -> Result<String, CliExit> {
  let session_id = caller_session();
  publish_parsed_for_session(args, host, session_id.as_deref())
}

fn publish_parsed_for_session(
  args: &PublishArgs,
  host: &CliHost,
  session_id: Option<&str>,
) -> Result<String, CliExit> {
  let cwd = std::env::current_dir().ok();
  super::tmpfs::refuse(
    &[("artifact", args.artifact.as_path())],
    &host.cfg.charliebot_home,
    session_id,
    cwd.as_deref(),
  )?;
  check_artifact(host, &args.artifact, session_id)?;
  let config_path = host.cfg.config_file();
  let config = parse_config(&config_path, host.cfg.section::<Value>("publish"))?;
  publish_artifact(&args.artifact, &config, &args.lane_options)
}

/// The pre-delivery gate of a page, before anything is copied or the publish command runs. The `shorthand-glossed`
/// check applies to every caller. A page of the calling manager session also passes the taste gate. A path that is not
/// a regular file passes here: each lane refuses it with its own message before it copies or runs anything.
fn check_artifact(
  host: &CliHost,
  artifact: &Path,
  session_id: Option<&str>,
) -> Result<(), CliExit> {
  if !artifact.is_file() {
    return Ok(());
  }
  let page = std::fs::canonicalize(artifact)
    .map_err(|error| CliExit::error(format!("{}: {error}", artifact.display())))?;
  credentials::check(&host.cfg.charliebot_home, artifact, &page)?;
  let taste = host.registry.taste_hooks().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let gloss = taste
    .check_shorthand_page(&page, &host.cfg.charliebot_home)
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  if let Some(reason) = gloss {
    return Err(CliExit::error(reason));
  }
  let gate =
    host.registry.page_gate_runner().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let broken =
    page_gate::refusal(gate, &host.cfg.headless_chrome_bin, false, std::slice::from_ref(&page))
      .map_err(|error| CliExit::error(format!("{error:#}")))?;
  if let Some(reason) = broken {
    return Err(CliExit::error(reason));
  }
  let home = &host.cfg.charliebot_home;
  let refusal = match session_id {
    Some(id)
      if super::artifact::session_profile(&host.cfg, id)? == TaskProfile::Manager.as_str() =>
    {
      taste.check_delivery_page(&*host.registry, None, home, id, &page)
    }
    _ => taste.check_unread_page(None, home, session_id, &page),
  }
  .map_err(|error| CliExit::error(format!("{error:#}")))?;
  match refusal {
    Some(reason) => Err(CliExit::error(reason)),
    None => Ok(()),
  }
}

/// A config section kept as its YAML value until the owning package's reader types it.
pub(crate) fn raw_section(value: &Value) -> Result<SectionValue, SectionError> {
  Ok(Arc::new(value.clone()))
}

/// The raw section rendered the way `charliebot config get publish` prints it: the entry's
/// keys plus the model's three defaults, with `dir`'s `~` expanded as its validator does.
pub(crate) fn dump_section(value: &SectionValue) -> Result<serde_json::Value, String> {
  let raw = value.downcast_ref::<Value>().ok_or("the publish section holds an unexpected value")?;
  let mut object = match charliebot_core::config::yaml_to_json(raw)? {
    serde_json::Value::Object(object) => object,
    serde_json::Value::Null => Map::new(),
    other => return Err(format!("publish must be a mapping, got {other}")),
  };
  for key in ["command", "dir", "public_base_url"] {
    object.entry(key.to_string()).or_insert(serde_json::Value::Null);
  }
  if let Some(serde_json::Value::String(dir)) = object.get("dir").cloned() {
    object.insert("dir".to_string(), serde_json::Value::String(paths::expanduser(&dir)));
  }
  Ok(serde_json::Value::Object(object))
}

/// Whether `charliebot publish` accepts `raw` as the `publish` section, which stays raw at config load.
pub fn check_publish_config(config_path: &Path, raw: &Value) -> Result<(), CliExit> {
  parse_config(config_path, raw).map(drop)
}

fn parse_config(config_path: &Path, raw: &Value) -> Result<PublishConfig, CliExit> {
  let mut config: PublishConfig = parse_section_value(raw.clone()).map_err(|error| {
    CliExit::error(format!("{}: {}", paths::display(config_path), error.at("publish")))
  })?;
  if let Some(dir) = &config.dir {
    let value =
      if dir.as_os_str().is_empty() { ".".to_string() } else { dir.to_string_lossy().into_owned() };
    config.dir = Some(PathBuf::from(paths::expanduser(&value)));
  }
  if config.command.as_ref().is_some_and(Vec::is_empty) {
    return Err(CliExit::error(format!(
      "{PUBLISH_COMMAND_PATH} is an empty list; name the program and its arguments, or leave the key unset"
    )));
  }
  if config.command.is_some() && (config.dir.is_some() || config.public_base_url.is_some()) {
    return Err(CliExit::error(format!(
      "{PUBLISH_COMMAND_PATH} cannot be set together with publish.dir or publish.public_base_url; a host configures one \
         publish lane"
    )));
  }
  Ok(config)
}

fn publish_artifact(
  artifact: &Path,
  config: &PublishConfig,
  lane_options: &[OsString],
) -> Result<String, CliExit> {
  if let Some(command) = &config.command {
    return publish_through_command(artifact, command, lane_options);
  }
  if !lane_options.is_empty() {
    return Err(CliExit::error(format!(
      "the directory lane takes no lane options; set {PUBLISH_COMMAND_PATH} to publish through an external program"
    )));
  }
  let dir = config.dir.as_ref().ok_or_else(|| {
    CliExit::error("publish.dir is not configured; the publish lane is unavailable")
  })?;
  let public_base_url =
    config.public_base_url.as_deref().filter(|url| !url.is_empty()).ok_or_else(|| {
      CliExit::error("publish.public_base_url is not configured; the publish lane is unavailable")
    })?;
  if !dir.is_dir() {
    return Err(CliExit::error(format!("publish directory does not exist: {}", dir.display())));
  }
  let index = dir.join("index.html");
  if !index.is_file() {
    return Err(CliExit::error(format!(
      "publish directory has no index.html, so its listing would expose every link: {}",
      index.display()
    )));
  }
  if !artifact.is_file() {
    return Err(CliExit::error(format!(
      "artifact is not an existing regular file: {}",
      artifact.display()
    )));
  }
  let token = new_token()?;
  let token_dir = dir.join(&token);
  std::fs::create_dir(&token_dir).map_err(|error| CliExit::error(error.to_string()))?;
  std::fs::set_permissions(&token_dir, Permissions::from_mode(0o755))
    .map_err(|error| CliExit::error(error.to_string()))?;
  let basename = artifact.file_name().expect("an existing regular file has a basename");
  let destination = token_dir.join(basename);
  std::fs::copy(artifact, &destination).map_err(|error| CliExit::error(error.to_string()))?;
  std::fs::set_permissions(&destination, Permissions::from_mode(0o644))
    .map_err(|error| CliExit::error(error.to_string()))?;
  Ok(format!("{}/{}/{}", public_base_url.trim_end_matches('/'), token, basename.to_string_lossy()))
}

fn new_token() -> Result<String, CliExit> {
  let mut bytes = [0_u8; 16];
  File::open("/dev/urandom")
    .and_then(|mut random| random.read_exact(&mut bytes))
    .map_err(|error| CliExit::error(error.to_string()))?;
  Ok(encode_token(&bytes))
}

fn encode_token(bytes: &[u8; 16]) -> String {
  let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
  let mut encoded = Vec::with_capacity(22);
  for chunk in bytes.chunks(3) {
    match chunk {
      [first] => {
        encoded.push(alphabet[(first >> 2) as usize]);
        encoded.push(alphabet[((first & 0x03) << 4) as usize]);
      }
      [first, second] => {
        encoded.push(alphabet[(first >> 2) as usize]);
        encoded.push(alphabet[(((first & 0x03) << 4) | (second >> 4)) as usize]);
        encoded.push(alphabet[((second & 0x0f) << 2) as usize]);
      }
      [first, second, third] => {
        encoded.push(alphabet[(first >> 2) as usize]);
        encoded.push(alphabet[(((first & 0x03) << 4) | (second >> 4)) as usize]);
        encoded.push(alphabet[(((second & 0x0f) << 2) | (third >> 6)) as usize]);
        encoded.push(alphabet[(third & 0x3f) as usize]);
      }
      _ => unreachable!("chunks(3) yields groups of one to three bytes"),
    }
  }
  String::from_utf8(encoded).expect("the base64url alphabet is ASCII")
}

fn publish_through_command(
  artifact: &Path,
  command: &[String],
  lane_options: &[OsString],
) -> Result<String, CliExit> {
  if !artifact.is_file() {
    return Err(CliExit::error(format!(
      "artifact is not an existing regular file: {}",
      artifact.display()
    )));
  }
  let artifact_absolute =
    std::path::absolute(artifact).map_err(|error| CliExit::error(error.to_string()))?;
  let done = Command::new(&command[0])
    .args(&command[1..])
    .arg(artifact_absolute)
    .args(lane_options)
    .output()
    .map_err(|error| {
      let failure = charliebot_core::os_error::text(&error, &text_repr::str_repr(&command[0]));
      CliExit::error(format!("{PUBLISH_COMMAND_PATH} could not start {}: {failure}", command[0]))
    })?;
  let stdout = String::from_utf8(done.stdout).map_err(|error| {
    CliExit::error(format!("{PUBLISH_COMMAND_PATH} stdout is not UTF-8: {error}"))
  })?;
  let stderr = String::from_utf8(done.stderr).map_err(|error| {
    CliExit::error(format!("{PUBLISH_COMMAND_PATH} stderr is not UTF-8: {error}"))
  })?;
  let stderr = stderr.trim();
  if !done.status.success() {
    let code = proc_status::code_of(done.status).unwrap_or(-1);
    return Err(CliExit::error(format!("{PUBLISH_COMMAND_PATH} exited {code}; stderr: {stderr}")));
  }
  let lines = str_methods::splitlines(&stdout);
  if lines.len() != 1 || !URL_PREFIXES.iter().any(|prefix| lines[0].starts_with(prefix)) {
    return Err(CliExit::error(format!(
      "{PUBLISH_COMMAND_PATH} exited 0 without exactly one http(s) URL line on stdout; stderr: {stderr}"
    )));
  }
  Ok(lines[0].to_string())
}

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[cfg(test)]
#[path = "publish_tmpfs_tests.rs"]
mod publish_tmpfs_tests;

#[cfg(test)]
#[path = "publish_unread_tests.rs"]
mod publish_unread_tests;

#[cfg(test)]
mod tests {
  use std::fs;
  use std::os::unix::fs::PermissionsExt;
  use std::path::{Path, PathBuf};
  use std::sync::{Arc, Mutex};

  use charliebot_agents::backend_pool::BackendPool;
  use charliebot_core::config::CONFIG_FILENAME;
  use charliebot_core::repo_root::RepoRoot;
  use charliebot_services::RuntimeHooks;
  use charliebot_services::child_env::AgentBaseEnvironment;
  use charliebot_services::taste_hooks::{PageForksSource, TasteHooks};
  use charliebot_shell_harness::write_executable;
  use charliebot_store::layout;
  use serde_yaml::Value;

  use super::*;
  use crate::test_support::StubTasteHooks;
  use charliebot_agents::quota_ledger::QuotaLedger;
  use charliebot_agents::slot_reservation::ReservationTable;
  use charliebot_services::{HookError, StartupStop};
  use charliebot_store::Store;
  use serde_yaml::Mapping;
  use std::collections::BTreeSet;
  use std::fmt::Debug;

  static UMASK_LOCK: Mutex<()> = Mutex::new(());

  struct RefusingTasteHooks;

  impl TasteHooks for RefusingTasteHooks {
    fn check_citations(&self, _html: &str, _home: &Path) -> anyhow::Result<(bool, String)> {
      Ok((true, "no citations".to_owned()))
    }

    fn precedent_ids_in(&self, text: &str) -> BTreeSet<String> {
      StubTasteHooks.precedent_ids_in(text)
    }

    fn spawn_taste_check(
      &self,
      _source: &dyn PageForksSource,
      _repo_root: &RepoRoot,
      _home: &Path,
      _session_id: &str,
      _page: &Path,
    ) -> anyhow::Result<String> {
      anyhow::bail!("the publish test starts no taste check")
    }

    fn check_delivery_page(
      &self,
      _source: &dyn PageForksSource,
      _store: Option<&Store>,
      _home: &Path,
      _session_id: &str,
      _page: &Path,
    ) -> anyhow::Result<Option<String>> {
      Ok(Some("unchecked taste-match page".to_owned()))
    }

    fn check_unread_page(
      &self,
      _store: Option<&Store>,
      _home: &Path,
      _session_id: Option<&str>,
      page: &Path,
    ) -> anyhow::Result<Option<String>> {
      Ok(page.ends_with("plan_choices_v1.html").then(|| "unread page".to_owned()))
    }

    fn check_delivery_text(
      &self,
      _source: &dyn PageForksSource,
      _store: Option<&Store>,
      _home: &Path,
      _session_id: &str,
      _text: &str,
    ) -> anyhow::Result<Option<String>> {
      anyhow::bail!("the publish test checks a page directly")
    }

    fn check_shorthand_texts(&self, _texts: &[&str], _home: &Path) -> anyhow::Result<Vec<String>> {
      anyhow::bail!("the publish test checks a page only")
    }

    fn check_shorthand_page(&self, page: &Path, _home: &Path) -> anyhow::Result<Option<String>> {
      let bare = page.file_name().is_some_and(|name| name == "bare_taste_id.html");
      Ok(bare.then(|| "shorthand-glossed: T978 has no gloss".to_owned()))
    }

    fn library_ids_in(&self, _texts: &[&str], _home: &Path) -> anyhow::Result<BTreeSet<String>> {
      Ok(BTreeSet::new())
    }
  }

  fn register_taste_hooks(registry: &mut RuntimeHooks) -> Result<(), HookError> {
    registry.register_taste_hooks(Arc::new(RefusingTasteHooks))
  }

  struct UmaskReset(libc::mode_t);

  impl UmaskReset {
    fn restrictive() -> UmaskReset {
      // SAFETY: `umask` takes a mode integer and no pointer, and returns the previous mask, so it reads no memory.
      UmaskReset(unsafe { libc::umask(0o077) })
    }
  }

  impl Drop for UmaskReset {
    fn drop(&mut self) {
      // SAFETY: `umask` takes a mode integer and no pointer, so it reads no memory.
      unsafe {
        libc::umask(self.0);
      }
    }
  }

  /// The agent base environment the CLI's composition root builds, so a spawn from this host resolves `gh` to the
  /// wrapper.
  fn agent_base(home: &Path) -> AgentBaseEnvironment {
    let server_bin_dir = home.join("release");
    fs::create_dir_all(&server_bin_dir).unwrap();
    write_executable(&server_bin_dir.join("charliebot"), "test fixture; this file is not run\n");
    charliebot_agents::agent_environment::agent_base_environment(
      &server_bin_dir,
      &charliebot_agents::gh_wrapper::dir_under(&crate::test_support::repo_root()),
      &charliebot_agents::ssh_guard::dir_under(&crate::test_support::repo_root()),
    )
    .unwrap()
  }

  pub(super) fn test_host(home: &Path) -> CliHost {
    let mut registry = RuntimeHooks::new();
    registry.install_package("tests.taste", register_taste_hooks).unwrap();
    registry.install_package(crate::PACKAGE, crate::register).unwrap();
    let registry = Arc::new(registry);
    let cfg = registry.load_config(home).unwrap();
    CliHost {
      cfg,
      registry: Arc::clone(&registry),
      repo_root: RepoRoot::new(Some("/synthetic/checkout".into()))
        .expect("the checkout is a valid repo root"),
      base_env: agent_base(home),
      pool: Arc::new(BackendPool::new(
        Arc::clone(&registry),
        Arc::new(QuotaLedger::open(home)),
        Arc::new(ReservationTable::new(true)),
      )),
      startup_stop: StartupStop::default(),
    }
  }

  pub(super) fn setup_directory_lane(home: &Path, lane: &Path) {
    fs::create_dir_all(lane).unwrap();
    fs::write(lane.join("index.html"), "index").unwrap();
    fs::write(
      home.join("config.yaml"),
      format!(
        "publish:\n  dir: \"{}\"\n  public_base_url: https://publish.example///\n",
        lane.display()
      ),
    )
    .unwrap();
  }

  fn artifact(home: &Path) -> PathBuf {
    let path = home.join("artifacts").join("page.html");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "<p>hello</p>").unwrap();
    path
  }

  pub(super) fn manager_page(home: &Path, session_id: &str) -> PathBuf {
    let session = home.join("sessions").join(session_id);
    fs::create_dir_all(&session).unwrap();
    fs::write(
      layout::metadata_path(&session),
      serde_json::json!({ "id": session_id, "profile": "manager" }).to_string(),
    )
    .unwrap();
    let page = session.join("plan_choices_v1.html");
    fs::write(&page, "<p>Choose.</p>").unwrap();
    page
  }

  fn directory_config(dir: Option<PathBuf>, public_base_url: Option<&str>) -> PublishConfig {
    PublishConfig { command: None, dir, public_base_url: public_base_url.map(str::to_string) }
  }

  fn command_config(command: Vec<String>) -> PublishConfig {
    PublishConfig { command: Some(command), dir: None, public_base_url: None }
  }

  pub(super) fn publish_error_message<T: Debug>(result: Result<T, CliExit>) -> String {
    let error = result.unwrap_err();
    assert_eq!(error.code, 1);
    error
      .body
      .get("error")
      .and_then(serde_json::Value::as_str)
      .expect("CLI error has a message")
      .to_string()
  }

  fn write_publish_program(home: &Path, body: &str) -> PathBuf {
    let path = home.join("publish-program");
    write_executable(&path, format!("#!/bin/sh\nset -eu\n{body}"));
    path
  }

  /// The argv that runs `program` directly, with `arguments` after it.
  fn command_for(program: &Path, arguments: &[&str]) -> Vec<String> {
    std::iter::once(program.to_string_lossy().into_owned())
      .chain(arguments.iter().map(|argument| (*argument).to_string()))
      .collect()
  }

  fn assert_token_url(url: &str, lane: &Path, artifact: &Path) {
    let token = url
      .strip_prefix("https://publish.example/")
      .expect("the configured base URL is used")
      .strip_suffix("/page.html")
      .expect("the artifact basename is in the URL");
    assert_eq!(token.len(), 22);
    assert!(token.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'));
    let token_dir = lane.join(token);
    let destination = token_dir.join("page.html");
    assert_eq!(fs::read(&destination).unwrap(), fs::read(artifact).unwrap());
    assert_eq!(fs::metadata(&token_dir).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(fs::metadata(&destination).unwrap().permissions().mode() & 0o777, 0o644);
  }

  #[test]
  fn token_encoding_matches_urlsafe_base64_without_padding() {
    assert_eq!(
      encode_token(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]),
      "AAECAwQFBgcICQoLDA0ODw"
    );
  }

  #[test]
  fn test_publish_prints_the_url_on_stdout_and_exits_zero() {
    let home = tempfile::tempdir().unwrap();
    let lane = home.path().join("publish");
    setup_directory_lane(home.path(), &lane);
    let artifact = artifact(home.path());
    let host = test_host(home.path());
    let args = [OsString::from(artifact.display().to_string())];

    let parsed = parse_args(&args).unwrap();
    let url = publish_parsed_for_session(&parsed, &host, None).unwrap();

    assert_token_url(&url, &lane, &artifact);
  }

  #[test]
  fn test_directory_lane_from_a_yaml_config_without_command_publishes_as_before() {
    let home = tempfile::tempdir().unwrap();
    let lane = home.path().join("lane");
    setup_directory_lane(home.path(), &lane);
    let artifact = artifact(home.path());
    let host = test_host(home.path());
    // The page holds a short secret and a long ordinary value; neither one identifies a secret.
    fs::write(
      home.path().join(charliebot_core::config::CREDENTIALS_FILENAME),
      "service:\n  password: hello\n  folder_id: synthetic-folder-0123456789\n  token: synthetic-unrelated-0123456789\n",
    )
    .unwrap();
    fs::write(&artifact, "hello synthetic-folder-0123456789").unwrap();
    let raw = host.cfg.section::<Value>("publish");
    assert!(raw.get("command").is_none());
    let args = [OsString::from(artifact.display().to_string())];

    let parsed = parse_args(&args).unwrap();
    let url = publish_parsed_for_session(&parsed, &host, None).unwrap();

    assert_token_url(&url, &lane, &artifact);
  }

  #[test]
  fn credentials_stop_both_lanes_before_delivery() {
    use charliebot_core::config::CREDENTIALS_FILENAME;
    use std::os::unix::fs::symlink;

    const SECRET: &str = "synthetic-token-0123456789";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let lane = home.join("publish");
    setup_directory_lane(home, &lane);
    let directory = test_host(home);
    let marker = lane.join("command-ran");
    let program = write_publish_program(home, &format!("touch '{}'\n", marker.display()));
    fs::write(
      home.join("config.yaml"),
      format!("publish:\n  command: ['{}']\n", program.display()),
    )
    .unwrap();
    let command = test_host(home);
    let refused = |path: &Path, reason: &str| {
      let args = PublishArgs { artifact: path.to_owned(), lane_options: vec![] };
      for host in [&directory, &command] {
        let message = publish_error_message(publish_parsed_for_session(&args, host, None));
        assert!(message.contains(reason));
        assert!(message.contains(path.file_name().unwrap().to_str().unwrap()));
        assert!(!message.contains("synthetic-token"));
        assert!(!message.contains("0123456789"));
        assert_eq!(fs::read_dir(&lane).unwrap().count(), 1);
        assert!(lane.join("index.html").is_file());
      }
    };

    let page = artifact(home);
    for label in ["PRIVATE KEY", "RSA PRIVATE KEY", "OPENSSH PRIVATE KEY"] {
      fs::write(&page, format!("-----BEGIN {label}-----\n{SECRET}")).unwrap();
      refused(&page, "PEM");
    }
    let nested = home.join("credentials/service/key");
    fs::create_dir_all(nested.parent().unwrap()).unwrap();
    fs::write(&nested, "short").unwrap();
    refused(&nested, "protected");
    let file = home.join(CREDENTIALS_FILENAME);
    fs::write(&file, format!("service:\n  api_key: {SECRET}\n")).unwrap();
    refused(&file, "protected");
    let link = home.join("alias");
    symlink(&file, &link).unwrap();
    refused(&link, "protected");
    fs::write(&page, [b"\xff\0".as_slice(), SECRET.as_bytes(), b"\xfe"].concat()).unwrap();
    refused(&page, "service.api_key");
    fs::write(&page, "<p>clean</p>").unwrap();
    // A referenced value that cannot be read here could be anywhere in the page, so the page is not published.
    fs::write(&file, "service:\n  api_key: op://Vault/Item/field\n").unwrap();
    refused(&page, "needs the CharlieBot server");
    fs::write(&file, format!("{SECRET}: [")).unwrap();
    refused(&page, "malformed");
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    refused(&page, "unreadable");
  }

  #[test]
  fn a_page_the_gloss_check_refuses_is_refused_for_every_caller() {
    let home = tempfile::tempdir().unwrap();
    let lane = home.path().join("publish");
    setup_directory_lane(home.path(), &lane);
    let page = home.path().join("artifacts").join("bare_taste_id.html");
    fs::create_dir_all(page.parent().unwrap()).unwrap();
    fs::write(&page, "<p>T978</p>").unwrap();
    let host = test_host(home.path());
    let args = PublishArgs { artifact: page, lane_options: Vec::new() };

    let no_session = publish_error_message(publish_parsed_for_session(&args, &host, None));
    let other_session =
      publish_error_message(publish_parsed_for_session(&args, &host, Some("worker-session")));

    assert!(no_session.contains("shorthand-glossed: T978"), "{no_session}");
    assert!(other_session.contains("shorthand-glossed: T978"), "{other_session}");
    assert_eq!(fs::read_dir(&lane).unwrap().count(), 1);
  }

  #[test]
  fn a_manager_page_refused_by_the_gate_is_not_copied() {
    let home = tempfile::tempdir().unwrap();
    let lane = home.path().join("publish");
    setup_directory_lane(home.path(), &lane);
    let page = manager_page(home.path(), "manager-session");
    let host = test_host(home.path());
    let args = PublishArgs { artifact: page, lane_options: Vec::new() };

    let message =
      publish_error_message(publish_parsed_for_session(&args, &host, Some("manager-session")));

    assert!(message.contains("unchecked taste-match page"));
    assert_eq!(fs::read_dir(&lane).unwrap().count(), 1);
  }

  #[test]
  fn a_manager_page_refused_by_the_gate_does_not_run_the_publish_command() {
    let home = tempfile::tempdir().unwrap();
    let page = manager_page(home.path(), "manager-session");
    let marker = home.path().join("command-ran");
    let program = write_publish_program(home.path(), &format!("touch '{}'\n", marker.display()));
    let mut publish = Mapping::new();
    let mut publish_config = Mapping::new();
    publish_config.insert(
      Value::String("command".to_owned()),
      Value::Sequence(vec![Value::String(program.display().to_string())]),
    );
    publish.insert(Value::String("publish".to_owned()), Value::Mapping(publish_config));
    fs::write(home.path().join("config.yaml"), serde_yaml::to_string(&publish).unwrap()).unwrap();
    let host = test_host(home.path());
    let args = PublishArgs { artifact: page, lane_options: Vec::new() };

    let message =
      publish_error_message(publish_parsed_for_session(&args, &host, Some("manager-session")));

    assert!(message.contains("unchecked taste-match page"));
    assert!(!marker.exists());
  }

  #[test]
  fn test_publish_twice_lands_two_token_copies_with_fixed_modes() {
    let _lock = UMASK_LOCK.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().join("home");
    fs::create_dir_all(&home_path).unwrap();
    let lane = home_path.join("publish");
    fs::create_dir_all(&lane).unwrap();
    fs::write(lane.join("index.html"), "index").unwrap();
    let artifact = artifact(&home_path);
    let base_urls = [
      "https://pub.example.test/charliebot_pub",
      "https://pub.example.test/charliebot_pub/",
      "https://pub.example.test/charliebot_pub//",
    ];

    let _umask = UmaskReset::restrictive();
    for base_url in base_urls {
      let config = directory_config(Some(lane.clone()), Some(base_url));
      let first = publish_artifact(&artifact, &config, &[]).unwrap();
      let second = publish_artifact(&artifact, &config, &[]).unwrap();
      let tokens = [first, second].map(|url| {
        let suffix = url
          .strip_prefix("https://pub.example.test/charliebot_pub/")
          .expect("the base URL has trailing slashes removed");
        let (token, basename) = suffix.split_once('/').expect("the URL has a token directory");
        assert_eq!(basename, "page.html");
        assert_eq!(token.len(), 22);
        assert!(
          token.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        );
        let token_dir = lane.join(token);
        let destination = token_dir.join("page.html");
        assert_eq!(fs::read(&destination).unwrap(), b"<p>hello</p>");
        assert_eq!(fs::metadata(&token_dir).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::metadata(&destination).unwrap().permissions().mode() & 0o777, 0o644);
        token.to_string()
      });
      assert_ne!(tokens[0], tokens[1]);
    }
  }

  #[test]
  fn test_publish_without_index_html_refuses_and_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().join("home");
    fs::create_dir_all(&home_path).unwrap();
    let lane = home_path.join("publish");
    fs::create_dir_all(&lane).unwrap();
    fs::write(lane.join("index.html"), "index").unwrap();
    let artifact = artifact(&home_path);
    fs::remove_file(lane.join("index.html")).unwrap();
    let config =
      directory_config(Some(lane.clone()), Some("https://pub.example.test/charliebot_pub"));

    let message = publish_error_message(publish_artifact(&artifact, &config, &[]));

    assert!(message.contains(lane.join("index.html").to_str().unwrap()));
    assert_eq!(fs::read_dir(&lane).unwrap().count(), 0);
  }

  #[test]
  fn test_missing_artifact_raises_naming_the_path() {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().join("home");
    fs::create_dir_all(&home_path).unwrap();
    let lane = home_path.join("publish");
    fs::create_dir_all(&lane).unwrap();
    fs::write(lane.join("index.html"), "index").unwrap();
    let absent = home_path.join("artifacts").join("gone.html");
    let config = directory_config(Some(lane), Some("https://pub.example.test/charliebot_pub"));

    let message = publish_error_message(publish_artifact(&absent, &config, &[]));

    assert!(message.contains(absent.to_str().unwrap()));
  }

  #[test]
  fn test_directory_lane_preflight_messages_stay_word_for_word() {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().join("home");
    fs::create_dir_all(&home_path).unwrap();
    let artifact = artifact(&home_path);
    let no_index = home_path.join("no-index");
    fs::create_dir_all(&no_index).unwrap();
    let missing = home_path.join("missing");
    let cases = [
      (
        directory_config(None, None),
        "publish.dir is not configured; the publish lane is unavailable".to_string(),
      ),
      (
        directory_config(Some(no_index.clone()), None),
        "publish.public_base_url is not configured; the publish lane is unavailable".to_string(),
      ),
      (
        directory_config(Some(missing.clone()), Some("https://pub.example.test/charliebot_pub")),
        format!("publish directory does not exist: {}", missing.display()),
      ),
      (
        directory_config(Some(no_index.clone()), Some("https://pub.example.test/charliebot_pub")),
        format!(
          "publish directory has no index.html, so its listing would expose every link: {}",
          no_index.join("index.html").display()
        ),
      ),
    ];
    for (config, expected) in cases {
      let message = publish_error_message(publish_artifact(&artifact, &config, &[]));
      assert_eq!(message, expected);
    }

    let absent = home_path.join("artifacts").join("gone.html");
    let lane = home_path.join("publish");
    fs::create_dir_all(&lane).unwrap();
    fs::write(lane.join("index.html"), "index").unwrap();
    let config = directory_config(Some(lane), Some("https://pub.example.test/charliebot_pub"));
    let message = publish_error_message(publish_artifact(&absent, &config, &[]));
    assert_eq!(message, format!("artifact is not an existing regular file: {}", absent.display()));
  }

  #[test]
  #[ignore = "integration"]
  fn test_command_lane_returns_the_url_the_program_prints() {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().join("home");
    fs::create_dir_all(&home_path).unwrap();
    let artifact = artifact(&home_path);
    for url in ["https://reader.example/page.html", "http://reader.example/page.html"] {
      let program = write_publish_program(&home_path, &format!("printf '%s\\n' '{url}'\n"));
      let config = command_config(command_for(&program, &[]));

      let result = publish_artifact(&artifact, &config, &[]).unwrap();

      assert_eq!(result, url);
      assert!(!home_path.join("publish").exists());
      fs::remove_file(program).unwrap();
    }
  }

  #[test]
  #[ignore = "integration"]
  fn test_command_lane_runs_the_command_on_the_absolute_artifact_path_then_the_lane_options() {
    let current_dir = std::env::current_dir().unwrap();
    let home = tempfile::tempdir_in(&current_dir).unwrap();
    let home_path = home.path().join("home");
    fs::create_dir_all(&home_path).unwrap();
    let artifact = artifact(&home_path);
    let body = format!(
      "[ \"$#\" -eq 5 ] || exit 9\n\
       [ \"$1\" = \"--site\" ] || exit 9\n\
       [ \"$2\" = \"main\" ] || exit 9\n\
       [ \"$3\" = \"{}\" ] || exit 9\n\
       [ \"$4\" = \"--reader\" ] || exit 9\n\
       [ \"$5\" = \"reader@example.com\" ] || exit 9\n\
       printf '%s\\n' 'https://reader.example/page.html'\n",
      artifact.display()
    );
    let program = write_publish_program(&home_path, &body);
    let config = command_config(command_for(&program, &["--site", "main"]));
    let lane_options = [OsString::from("--reader"), OsString::from("reader@example.com")];
    let relative_artifact = artifact.strip_prefix(&current_dir).unwrap();

    let result = publish_artifact(relative_artifact, &config, &lane_options).unwrap();

    assert_eq!(result, "https://reader.example/page.html");
  }

  #[test]
  #[ignore = "integration"]
  fn test_command_lane_nonzero_exit_raises_with_the_exit_code_and_stderr() {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().join("home");
    fs::create_dir_all(&home_path).unwrap();
    let artifact = artifact(&home_path);
    let program = write_publish_program(
      &home_path,
      "printf '%s\\n' 'https://reader.example/page.html'\nprintf '%s\\n' 'reader list is locked' >&2\nexit 4\n",
    );
    let config = command_config(command_for(&program, &[]));

    let message = publish_error_message(publish_artifact(&artifact, &config, &[]));

    assert!(message.contains("exited 4"));
    assert!(message.contains("reader list is locked"));
    assert!(!message.contains("https://reader.example/page.html"));
  }

  #[test]
  #[ignore = "integration"]
  fn test_command_lane_refuses_stdout_that_is_not_exactly_one_url() {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().join("home");
    fs::create_dir_all(&home_path).unwrap();
    let artifact = artifact(&home_path);
    let outputs = [
      "printf ''\n",
      "printf '%s\\n' 'https://reader.example/page.html' 'https://reader.example/page.html'\n",
      "printf '%s\\n' 'done'\n",
    ];
    for output in outputs {
      let program = write_publish_program(&home_path, output);
      let config = command_config(command_for(&program, &[]));

      let message = publish_error_message(publish_artifact(&artifact, &config, &[]));

      assert!(message.contains("exited 0"));
      fs::remove_file(program).unwrap();
    }
  }

  #[test]
  #[ignore = "integration"]
  fn test_command_lane_names_a_program_that_cannot_start() {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().join("home");
    fs::create_dir_all(&home_path).unwrap();
    let artifact = artifact(&home_path);
    let missing = home_path.join("no-such-program");
    let config = command_config(vec![missing.to_string_lossy().into_owned()]);

    let message = publish_error_message(publish_artifact(&artifact, &config, &[]));

    assert!(message.contains(missing.to_str().unwrap()));
  }

  #[test]
  fn test_command_lane_checks_the_artifact_before_running_the_program() {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().join("home");
    fs::create_dir_all(&home_path).unwrap();
    let absent = home_path.join("artifacts").join("gone.html");
    let marker = home_path.join("ran");
    let program = write_publish_program(&home_path, &format!("touch '{}'\n", marker.display()));
    let config = command_config(command_for(&program, &[]));

    let message = publish_error_message(publish_artifact(&absent, &config, &[]));

    assert!(message.contains(absent.to_str().unwrap()));
    assert!(!marker.exists());
  }

  #[test]
  fn test_command_with_a_directory_lane_key_is_a_config_error() {
    for (key, value) in [
      ("dir", "/srv/charliebot_pub"),
      ("public_base_url", "https://pub.example.com/charliebot_pub"),
    ] {
      let mut mapping = Mapping::new();
      mapping.insert(
        Value::String("command".to_string()),
        Value::Sequence(vec![Value::String("publish-program".to_string())]),
      );
      mapping.insert(Value::String(key.to_string()), Value::String(value.to_string()));

      let message =
        publish_error_message(parse_config(Path::new(CONFIG_FILENAME), &Value::Mapping(mapping)));

      assert!(message.contains("publish.command"));
      assert!(message.contains(&format!("publish.{key}")));
    }
  }

  #[test]
  fn test_empty_command_list_is_a_config_error() {
    let mut mapping = Mapping::new();
    mapping.insert(Value::String("command".to_string()), Value::Sequence(Vec::new()));

    let message =
      publish_error_message(parse_config(Path::new(CONFIG_FILENAME), &Value::Mapping(mapping)));

    assert!(message.contains("publish.command is an empty list"));
  }

  #[test]
  fn test_lane_options_on_the_directory_lane_are_refused_before_any_write() {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().join("home");
    fs::create_dir_all(&home_path).unwrap();
    let lane = home_path.join("publish");
    fs::create_dir_all(&lane).unwrap();
    fs::write(lane.join("index.html"), "index").unwrap();
    let artifact = artifact(&home_path);
    let config =
      directory_config(Some(lane.clone()), Some("https://pub.example.test/charliebot_pub"));
    let lane_options = [OsString::from("--reader"), OsString::from("reader@example.com")];

    let message = publish_error_message(publish_artifact(&artifact, &config, &lane_options));

    assert!(message.contains("publish.command"));
    assert_eq!(
      fs::read_dir(&lane).unwrap().map(|entry| entry.unwrap().path()).collect::<Vec<_>>(),
      [lane.join("index.html")]
    );
  }
}
