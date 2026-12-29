//! The check that a `config.star` version must pass before the server takes it, and the check of the credentials and
//! programs it names. `charliebot-server --check-config`, the server start and the running server share them.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use charliebot_agents::local_work_guard;
use charliebot_core::config::source::{
  CONFIG_STAR_FILENAME, config_path, is_star, name_config_file, read_config_document,
};
use charliebot_core::config::{
  self, BACKENDS_KEY, BACKENDS_OPTIONS_KEY, BACKENDS_ROUTING_COMMAND_PATH, CODE_SERVER_BIN_PATH,
  CREDENTIAL_KEY, CREDENTIALS_FILENAME, CharlieBotConfig, DISK_SWEEP_REFERENCE_COMMAND_PATH,
  GITHUB_APP_TOKEN_COMMAND_PATH, GITHUB_USER_TOKEN_COMMAND_PATH, HEADLESS_CHROME_BIN_KEY,
  HOST_AUTH_BROWSER_LOGINS_PATH, PUBLISH_COMMAND_PATH, VOICE_BACKENDS_PATH,
  VOICE_DEFAULT_BACKEND_PATH, VOICE_TALK_TRIAL_CREDENTIAL_PATH,
};
use charliebot_core::credentials::{API_KEY_FIELD, Credentials, load_credentials_form};
use charliebot_core::secret_mask::SecretMask;
use charliebot_core::{home, paths};
use charliebot_services::RuntimeHooks;
use serde_yaml::Value;

/// The checks that the start and the running server share, beside the credentials load. None reads a session directory:
/// the start waits for them while no server answers.
fn startup_checks(
  registry: &RuntimeHooks,
  repo_root: &Path,
  cfg: &CharlieBotConfig,
) -> Result<(), String> {
  config::require_backends(cfg).map_err(|error| error.to_string())?;
  local_work_guard::check(repo_root, &cfg.server, &cfg.remote_run)?;
  for (_, check) in registry.startup_checks() {
    check(registry, cfg)?;
  }
  Ok(())
}

/// The checks of the configuration that a start loaded. A `config.yaml` home is also asked for the credentials of its
/// startup checks; the credentials of a `config.star` home do not stop the start. The must-schedule check reads the cron
/// directory, so it does not stop a start: the started scheduler reports what it finds.
pub fn checks_at_start(
  registry: &RuntimeHooks,
  repo_root: &Path,
  cfg: &CharlieBotConfig,
) -> Result<(), String> {
  let path = cfg.config_file();
  startup_checks(registry, repo_root, cfg).map_err(|message| match message.split_once(": ") {
    Some((CONFIG_STAR_FILENAME | config::CONFIG_FILENAME, _)) => name_config_file(message, &path),
    _ => message,
  })?;
  if !is_star(&path) {
    for (_, check) in registry.credential_checks() {
      check(registry, cfg)?;
    }
  }
  Ok(())
}

/// Why `--check-config` refuses a home.
pub enum Refusal {
  /// The only faults are credentials and programs that a `config.star` names and this host lacks.
  Lacking(String),
  /// Any other fault, with or without those.
  Invalid(String),
}

/// What `--check-config` asks beyond a start: the must-schedule check of the cron directory, and for a `config.star`
/// home that the credentials and programs it names exist.
pub fn preflight_checks(registry: &RuntimeHooks, cfg: &CharlieBotConfig) -> Result<(), Refusal> {
  charliebot_cron::must_schedule::check(registry, cfg).map_err(Refusal::Invalid)?;
  let path = cfg.config_file();
  if !is_star(&path) {
    return Ok(());
  }
  let document =
    read_config_document(&path).map_err(|error| Refusal::Invalid(error.to_string()))?;
  let faults = faults(&cfg.charliebot_home, &document, std::env::var_os("PATH").as_deref());
  if faults.lines.is_empty() {
    return Ok(());
  }
  let message = format!("{}:\n{}", paths::display(&path), faults.lines.join("\n"));
  Err(if faults.only_lacking { Refusal::Lacking(message) } else { Refusal::Invalid(message) })
}

/// [`mask`] for an error of a `config.star` home; the error of a `config.yaml` home stays as written.
pub fn mask_for_star_home(message: String) -> String {
  match home::charliebot_home_dir() {
    Ok(home) if is_star(&config_path(&home)) => mask(&home, message),
    _ => message,
  }
}

/// The check of `document`, a `config.star` value of `home` that is not in use: everything `--check-config` runs but
/// the must-schedule check, which is about the cron directory, and the credentials and programs of [`missing`]. It
/// changes nothing in the process.
pub fn check_document(
  registry: &RuntimeHooks,
  repo_root: &Path,
  home: &Path,
  document: &Value,
) -> Result<(), String> {
  let cfg = registry.load_config_document(home, document).map_err(|error| error.to_string())?;
  let star = home.join(CONFIG_STAR_FILENAME);
  startup_checks(registry, repo_root, &cfg).map_err(|message| name_config_file(message, &star))
}

/// One line per credential that `document` names and `<home>/credentials.yaml` lacks, and per program that it names
/// for this host and that is missing or not executable. Of the `voice.backends` credentials, only the one of the
/// `voice.default_backend` entry counts. Each line starts with the field's path. No line holds a credential's value.
/// A `credentials.yaml` that does not load is one line.
pub fn missing(home: &Path, document: &Value, search_path: Option<&OsStr>) -> Vec<String> {
  faults(home, document, search_path).lines
}

/// The lines of [`missing`].
struct Faults {
  lines: Vec<String>,
  /// Every line is about a credential or a program that this host lacks, not about a value that is wrong.
  only_lacking: bool,
}

fn faults(home: &Path, document: &Value, search_path: Option<&OsStr>) -> Faults {
  let mut lines = Vec::new();
  let mut only_lacking = true;
  match load_credentials_form(home) {
    Ok(credentials) => missing_credentials(document, &credentials, &mut lines),
    // The parser's message can quote the file's content.
    Err(_) => {
      only_lacking = false;
      lines.push(format!("{} does not load", paths::display(&home.join(CREDENTIALS_FILENAME))))
    }
  }
  only_lacking &= missing_programs(document, search_path, &mut lines);
  Faults { lines, only_lacking }
}

/// `text` with every secret of `<home>/credentials.yaml` masked.
pub fn mask(home: &Path, text: String) -> String {
  // A file that does not load has no value to mask, and the checks quote none of it.
  let Ok(mask) = SecretMask::load(home) else { return text };
  match mask.mask_bytes(text.as_bytes()) {
    Some(masked) => String::from_utf8_lossy(&masked).into_owned(),
    None => text,
  }
}

/// The value at `path`, a dot-separated chain of mapping keys.
fn at<'a>(document: &'a Value, path: &str) -> Option<&'a Value> {
  path.split('.').try_fold(document, |value, key| value.get(key))
}

/// The non-empty text at `path`; an unset or empty value names nothing.
fn text<'a>(document: &'a Value, path: &str) -> Option<&'a str> {
  at(document, path).and_then(Value::as_str).filter(|text| !text.is_empty())
}

fn list<'a>(document: &'a Value, path: &str) -> impl Iterator<Item = (usize, &'a Value)> {
  at(document, path).and_then(Value::as_sequence).into_iter().flatten().enumerate()
}

fn missing_credentials(document: &Value, credentials: &Credentials, lines: &mut Vec<String>) {
  // `backends.options[].credential` names a section, whose `api_key` the entry authenticates with.
  let options = format!("{BACKENDS_KEY}.{BACKENDS_OPTIONS_KEY}");
  for (index, option) in list(document, &options) {
    if let Some(section) = text(option, CREDENTIAL_KEY)
      // A referenced key is set; the check reads the form and no value.
      && !credentials.is_reference(section, API_KEY_FIELD)
      && let Err(error) = credentials.require_api_key(section)
    {
      lines.push(format!("{options}[{index}].{CREDENTIAL_KEY}: {error}"));
    }
  }
  // The voice fields are written `section.field`. The voice menu shows an entry without its key as a disabled row,
  // which is a normal state for every entry but the default one.
  let default_backend = text(document, VOICE_DEFAULT_BACKEND_PATH)
    .map(|name| format!("{VOICE_BACKENDS_PATH}.{name}.{CREDENTIAL_KEY}"));
  let talk = VOICE_TALK_TRIAL_CREDENTIAL_PATH.to_string();
  for field in default_backend.into_iter().chain([talk]) {
    let Some((section, key)) = text(document, &field).and_then(|named| named.split_once('.'))
    else {
      continue;
    };
    if !credentials.is_reference(section, key)
      && !matches!(credentials.get(section, key), Ok(Some(value)) if value.is_truthy())
    {
      lines.push(format!(
        "{field}: credentials.{section}.{key} is not set in {}",
        paths::display(&credentials.path)
      ));
    }
  }
}

/// Each field that names a program of this host; an argv names it first. `false` when a field is not a command line.
fn missing_programs(
  document: &Value,
  search_path: Option<&OsStr>,
  lines: &mut Vec<String>,
) -> bool {
  let mut command_lines_parse = true;
  let mut programs: Vec<(String, String)> = Vec::new();
  let mut named = |field: String, program: Option<String>| {
    if let Some(program) = program.filter(|program| !program.is_empty()) {
      programs.push((field, program));
    }
  };
  let owned = |path: &str| text(document, path).map(str::to_string);
  let first = |value: &Value, path: &str| {
    list(value, path).next().and_then(|(_, item)| item.as_str()).map(str::to_string)
  };

  named(HEADLESS_CHROME_BIN_KEY.into(), owned(HEADLESS_CHROME_BIN_KEY));
  named(
    CODE_SERVER_BIN_PATH.into(),
    owned(CODE_SERVER_BIN_PATH).map(|bin| paths::expanduser(&bin)),
  );
  named(format!("{PUBLISH_COMMAND_PATH}[0]"), first(document, PUBLISH_COMMAND_PATH));
  named(
    format!("{BACKENDS_ROUTING_COMMAND_PATH}[0]"),
    first(document, BACKENDS_ROUTING_COMMAND_PATH),
  );
  // These two are command lines that run without a shell; the load expands a leading `~`.
  for field in [GITHUB_USER_TOKEN_COMMAND_PATH, GITHUB_APP_TOKEN_COMMAND_PATH] {
    if let Some(line) = owned(field) {
      match shlex::split(&paths::expanduser(&line)).and_then(|words| words.into_iter().next()) {
        Some(program) => named(field.into(), Some(program)),
        None => {
          command_lines_parse = false;
          lines.push(format!("{field}: is not a valid command line"));
        }
      }
    }
  }
  for (index, login) in list(document, HOST_AUTH_BROWSER_LOGINS_PATH) {
    for key in ["login_command", "readback_command"] {
      named(format!("{HOST_AUTH_BROWSER_LOGINS_PATH}[{index}].{key}[0]"), first(login, key));
    }
  }
  // A `sh -c` line.
  named(
    DISK_SWEEP_REFERENCE_COMMAND_PATH.into(),
    owned(DISK_SWEEP_REFERENCE_COMMAND_PATH).and_then(|line| shell_program(&line)),
  );

  for (field, program) in programs {
    let found = if program.contains('/') {
      paths::is_executable(Path::new(&program)) && !Path::new(&program).is_dir()
    } else {
      search_path.and_then(|path| paths::executable_on_path(&program, path)).is_some()
    };
    if !found {
      let place = if program.contains('/') {
        "does not exist or is not executable"
      } else {
        "is not on the server's PATH"
      };
      lines.push(format!("{field}: program {program:?} {place}"));
    }
  }
  command_lines_parse
}

/// The program that a shell command line starts with, or `None` when the line starts with something only the shell
/// can resolve: a builtin, a keyword, an expansion or a group.
fn shell_program(line: &str) -> Option<String> {
  const SHELL_WORDS: [&str; 16] = [
    "!", ".", ":", "[", "case", "cd", "command", "exec", "export", "for", "if", "set", "source",
    "test", "until", "while",
  ];
  let program = line.split_whitespace().find(|word| !word.contains('='))?;
  if SHELL_WORDS.contains(&program)
    || program.contains(['$', '`', '(', '{', ';', '|', '&', '<', '>', '"', '\''])
  {
    return None;
  }
  Some(match program.strip_prefix("~/") {
    Some(_) => paths::expanduser(program),
    None => program.to_string(),
  })
}

/// The home's `config.star`.
pub fn star_path(home: &Path) -> PathBuf {
  home.join(CONFIG_STAR_FILENAME)
}
