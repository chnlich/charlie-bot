//! The `host_auth:` config section: the browser logins the login page offers.
//!
//! A login is a command that prints a device-approval link, plus a readback command that exits 0 while the login is
//! valid. The operator's host config names custom logins; `accounts.claude` supplies Claude logins.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::anyhow;
use charliebot_core::claude_credentials::ACCESS_TOKEN_KEY;
pub use charliebot_core::config::{BrowserLoginConfig, HostAuthConfig};
use charliebot_core::config::{
  CharlieBotConfig, ConfigSection, HOST_AUTH_BROWSER_LOGINS_PATH, HOST_AUTH_SECTION_KEY,
  SectionError, SectionValue, parse_section_value,
};
use charliebot_core::home::CREDENTIALS_FILE;
use charliebot_core::paths;
use charliebot_core::ui_text::check_label;
use charliebot_services::backend::CLAUDE_CONFIG_DIR_ENV;
use regex::Regex;
use serde_yaml::Value;
use time::{Duration, OffsetDateTime};

/// The names a start route accepts, one URL segment without separators.
const NAME_PATTERN: &str = r"^[a-z0-9-]+$";
const CLAUDE_APPROVAL_URL_PATTERN: &str = r"https://claude\.ai/\S+";
/// `claude auth login` asks for the code that its approval page shows.
const CLAUDE_INPUT_PROMPT: &str = "Code from the approval page";
/// The text of the access token pattern that follows the quoted key.
const CLAUDE_TOKEN_VALUE_PATTERN: &str = r#"[[:space:]]*:[[:space:]]*"[^"]"#;

/// The configured browser logins followed by each Claude account, in config order.
pub fn browser_logins(cfg: &CharlieBotConfig) -> anyhow::Result<Vec<BrowserLoginConfig>> {
  let mut logins = cfg.section::<HostAuthConfig>(HOST_AUTH_SECTION_KEY).browser_logins.clone();
  let home = paths::process_home_text().ok().map(PathBuf::from);
  for account in &cfg.accounts.claude {
    let config_dir =
      paths::expanduser_under(&account.config_dir, home.as_deref()).ok_or_else(|| {
        anyhow!("HOME is required to expand Claude login {:?} config_dir", account.label)
      })?;
    let mut name = claude_login_name(&account.label);
    while logins.iter().any(|login| login.name == name) {
      name.insert_str(0, "account-");
    }
    logins.push(BrowserLoginConfig {
      name,
      label: format!("Claude {}", account.label),
      host: None,
      login_command: vec![
        "env".to_string(),
        format!("{CLAUDE_CONFIG_DIR_ENV}={}", config_dir.display()),
        "claude".to_string(),
        "auth".to_string(),
        "login".to_string(),
      ],
      approval_url_pattern: CLAUDE_APPROVAL_URL_PATTERN.to_string(),
      // The check that follows an approval: the credentials file holds an access token.
      // `claude auth status` is not that check, because it can rewrite the file.
      readback_command: vec![
        "grep".to_string(),
        "-q".to_string(),
        format!(r#""{ACCESS_TOKEN_KEY}"{CLAUDE_TOKEN_VALUE_PATTERN}"#),
        config_dir.join(CREDENTIALS_FILE).display().to_string(),
      ],
      use_pty: true,
      enter_after_pattern: None,
      user_code_pattern: None,
      input_prompt: Some(CLAUDE_INPUT_PROMPT.to_string()),
      lifetime_sec: None,
      on_demand: false,
      claude_config_dir: Some(config_dir),
    });
  }

  let name_pattern = Regex::new(NAME_PATTERN).expect("the built-in name pattern compiles");
  let mut seen = HashSet::new();
  for (index, login) in logins.iter().enumerate() {
    if !name_pattern.is_match(&login.name) {
      return Err(anyhow!("browser login {index} name must match {NAME_PATTERN}"));
    }
    if !seen.insert(login.name.as_str()) {
      return Err(anyhow!("browser login name '{}' is used by more than one login", login.name));
    }
  }
  Ok(logins)
}

/// The host-auth row name of one Claude account label. A label outside the name pattern is hex-encoded.
fn claude_login_name(label: &str) -> String {
  let plain = !label.is_empty()
    && !label.starts_with("encoded-")
    && label.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
  if plain {
    format!("claude-{label}")
  } else {
    let encoded = label.bytes().map(|byte| format!("{byte:02x}")).collect::<String>();
    format!("claude-encoded-{encoded}")
  }
}

/// How long before its end a login is marked for renewal.
const RENEW_BEFORE: Duration = Duration::days(3);

/// Whether a login that ends at `ends_at` has not ended and has less than [`RENEW_BEFORE`] left. A login whose whole
/// configured lifetime is no longer than that uses a quarter of its lifetime instead, so that it is not marked for its
/// whole life.
pub(crate) fn within_renew_limit(
  lifetime_sec: Option<u64>,
  ends_at: OffsetDateTime,
  now: OffsetDateTime,
) -> bool {
  let lifetime =
    lifetime_sec.and_then(|seconds| i64::try_from(seconds).ok()).map(Duration::seconds);
  let limit = match lifetime {
    Some(lifetime) if lifetime <= RENEW_BEFORE => lifetime / 4,
    _ => RENEW_BEFORE,
  };
  let left = ends_at - now;
  left.is_positive() && left < limit
}

/// The ssh aliases of the hosts in Tailscale's check mode, in config order.
pub fn tailscale_check_hosts(cfg: &CharlieBotConfig) -> Vec<String> {
  cfg.section::<HostAuthConfig>(HOST_AUTH_SECTION_KEY).tailscale_check_hosts.clone()
}

/// Whether `login` renews a host that `check_hosts`, the list of [`tailscale_check_hosts`], names.
pub fn in_check_mode(login: &BrowserLoginConfig, check_hosts: &[String]) -> bool {
  login.host.as_ref().is_some_and(|host| check_hosts.contains(host))
}

/// Refuse a browser login whose label or input prompt holds a character that product UI text rejects. The config
/// load runs this check, so a rejected label keeps the previous config. It reads the configured entries only: a Claude
/// row's label comes from its account label, which the `accounts.claude` check names by the key the operator wrote.
pub fn check_labels(cfg: &CharlieBotConfig) -> Result<(), String> {
  for login in &cfg.section::<HostAuthConfig>(HOST_AUTH_SECTION_KEY).browser_logins {
    check_label(&format!("{HOST_AUTH_BROWSER_LOGINS_PATH}[{}].label", login.name), &login.label)?;
    if let Some(input_prompt) = &login.input_prompt {
      check_label(
        &format!("{HOST_AUTH_BROWSER_LOGINS_PATH}[{}].input_prompt", login.name),
        input_prompt,
      )?;
    }
  }
  Ok(())
}

/// The name of the login that renews `alias`, if one does. Validation keeps one login per host.
pub fn login_bound_to<'a>(logins: &'a [BrowserLoginConfig], alias: &str) -> Option<&'a str> {
  logins.iter().find(|login| login.host.as_deref() == Some(alias)).map(|login| login.name.as_str())
}

pub fn section() -> ConfigSection {
  ConfigSection { parse: parse_section, ..ConfigSection::of::<HostAuthConfig>(&[]) }
}

/// The parsed section, with the field rules its entries carry checked.
fn parse_section(raw: &Value) -> Result<SectionValue, SectionError> {
  let settings: HostAuthConfig = parse_section_value(raw.clone())?;
  validate(&settings)?;
  Ok(Arc::new(settings))
}

/// The entry checks of `BrowserLoginConfig`: the name pattern, the command lengths, the pattern compile, and the
/// unique names of `HostAuthConfig`.
fn validate(settings: &HostAuthConfig) -> Result<(), String> {
  if settings.enable_slack_dm {
    let empty_user = match &settings.slack_dm_user {
      None => true,
      Some(user) => user.trim().is_empty(),
    };
    if empty_user {
      return Err("slack_dm_user: must be set when enable_slack_dm is true".to_string());
    }
  }
  let name_pattern = Regex::new(NAME_PATTERN).expect("the built-in name pattern compiles");
  let mut seen = HashSet::new();
  let mut renewed_hosts = HashSet::new();
  let indexed_logins = settings.browser_logins.iter().enumerate();
  for (index, login) in indexed_logins {
    if !name_pattern.is_match(&login.name) {
      return Err(format!("browser_logins[{index}].name: must match {NAME_PATTERN}"));
    }
    if login.login_command.is_empty() {
      return Err(format!("browser_logins[{index}].login_command: must name a command"));
    }
    if let Err(error) = Regex::new(&login.approval_url_pattern) {
      return Err(format!(
        "browser_logins[{index}].approval_url_pattern: is not a valid regular expression: {error}"
      ));
    }
    if login.readback_command.is_empty() {
      return Err(format!("browser_logins[{index}].readback_command: must name a command"));
    }
    if !seen.insert(login.name.as_str()) {
      return Err(format!(
        "browser_logins[{index}].name: name '{}' is used by more than one login",
        login.name
      ));
    }
    if let Some(host) = &login.host {
      if host.trim().is_empty() {
        return Err(format!("browser_logins[{index}].host: must name an ssh alias"));
      }
      if !renewed_hosts.insert(host.as_str()) {
        return Err(format!(
          "browser_logins[{index}].host: host '{host}' is renewed by more than one login"
        ));
      }
    }
    if let Some(pattern) = &login.enter_after_pattern {
      if !login.use_pty {
        return Err(format!(
          "browser_logins[{index}].enter_after_pattern: needs use_pty, because a pipe has no terminal to write to"
        ));
      }
      if let Err(error) = Regex::new(pattern) {
        return Err(format!(
          "browser_logins[{index}].enter_after_pattern: is not a valid regular expression: {error}"
        ));
      }
    }
    if let Some(pattern) = &login.user_code_pattern {
      match Regex::new(pattern) {
        Err(error) => {
          return Err(format!(
            "browser_logins[{index}].user_code_pattern: is not a valid regular expression: {error}"
          ));
        }
        Ok(user_code_pattern) if user_code_pattern.captures_len() < 2 => {
          return Err(format!(
            "browser_logins[{index}].user_code_pattern: needs a capture group that holds the user code"
          ));
        }
        Ok(_) => {}
      }
    }
    if login.input_prompt.as_deref().is_some_and(|prompt| prompt.trim().is_empty()) {
      return Err(format!("browser_logins[{index}].input_prompt: must not be empty when set"));
    }
    if login.lifetime_sec == Some(0) {
      return Err(format!("browser_logins[{index}].lifetime_sec: must be greater than 0 when set"));
    }
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use std::fs;

  use charliebot_core::config::{CONFIG_FILENAME, ConfigSchema, load_config};
  use charliebot_services::RuntimeHooks;

  use super::*;

  fn login(name: &str, pattern: &str) -> BrowserLoginConfig {
    BrowserLoginConfig {
      name: name.to_string(),
      label: "AWS SSO".to_string(),
      host: None,
      login_command: vec!["/usr/bin/aws".to_string(), "sso".to_string()],
      approval_url_pattern: pattern.to_string(),
      readback_command: vec!["/usr/bin/true".to_string()],
      use_pty: false,
      enter_after_pattern: None,
      user_code_pattern: None,
      input_prompt: None,
      lifetime_sec: None,
      on_demand: false,
      claude_config_dir: None,
    }
  }

  #[test]
  fn claude_accounts_generate_host_auth_logins_scoped_to_their_config_directory() {
    let home = tempfile::tempdir().expect("the profile home is created");
    let config_dir = tempfile::tempdir().expect("the Claude config directory is created");
    let config_yaml = format!(
      "accounts:\n  claude:\n    - label: main\n      config_dir: {:?}\n",
      config_dir.path().display().to_string()
    );
    fs::write(home.path().join(CONFIG_FILENAME), config_yaml).expect("the config writes");
    let schema = ConfigSchema { sections: vec![section()], ..ConfigSchema::default() };
    let cfg = load_config(home.path(), &schema).expect("the config loads");
    crate::readback_rule::check_config(&cfg)
      .expect("the generated readback passes the readback rules");

    let logins = browser_logins(&cfg).expect("Claude accounts produce host-auth logins");
    assert_eq!(logins.len(), 1);
    let login = &logins[0];
    assert_eq!(login.name, "claude-main");
    assert_eq!(login.label, "Claude main");
    assert_eq!(login.claude_config_dir.as_deref(), Some(config_dir.path()));
    assert_eq!(
      login.login_command,
      [
        "env",
        &format!("CLAUDE_CONFIG_DIR={}", config_dir.path().display()),
        "claude",
        "auth",
        "login"
      ]
    );
  }

  #[test]
  fn a_custom_login_keeps_its_name_when_a_claude_account_would_use_it() {
    let home = tempfile::tempdir().expect("the profile home is created");
    let yaml = r"
host_auth:
  browser_logins:
    - name: claude-main
      label: Custom
      login_command: [/bin/true]
      approval_url_pattern: https://example.org
      readback_command: [/bin/true]
accounts:
  claude:
    - {label: main, config_dir: /example}
";
    fs::write(home.path().join(CONFIG_FILENAME), yaml).expect("the config writes");
    let schema = ConfigSchema { sections: vec![section()], ..ConfigSchema::default() };
    let cfg = load_config(home.path(), &schema).expect("the config loads");
    check_labels(&cfg).expect("the custom login and Claude account can coexist");
    let logins = browser_logins(&cfg).expect("both logins load");
    assert_eq!(logins[0].name, "claude-main");
    assert_eq!(logins[1].name, "account-claude-main");
  }

  #[test]
  fn claude_account_names_do_not_collide_after_encoding() {
    let home = tempfile::tempdir().expect("the profile home is created");
    let first_dir = tempfile::tempdir().expect("the first Claude config directory is created");
    let second_dir = tempfile::tempdir().expect("the second Claude config directory is created");
    let config_yaml = format!(
      "accounts:\n  claude:\n    - label: A\n      config_dir: {:?}\n    - label: encoded-41\n      config_dir: {:?}\n",
      first_dir.path().display().to_string(),
      second_dir.path().display().to_string()
    );
    fs::write(home.path().join(CONFIG_FILENAME), config_yaml).expect("the config writes");
    let schema = ConfigSchema { sections: vec![section()], ..ConfigSchema::default() };
    let cfg = load_config(home.path(), &schema).expect("the config loads");

    let logins = browser_logins(&cfg).expect("both Claude accounts produce host-auth logins");
    assert_eq!(logins.len(), 2);
    assert_eq!(logins[0].name, "claude-encoded-41");
    assert_eq!(logins[1].name, "claude-encoded-656e636f6465642d3431");
  }

  #[test]
  fn the_section_parses_entries_and_defaults_to_no_logins() {
    let raw = serde_yaml::from_str::<Value>(
      "\
browser_logins:
  - name: aws-sso
    label: AWS SSO
    login_command: [/usr/bin/aws, sso, login]
    approval_url_pattern: 'https://device\\.sso\\S*'
    readback_command: [/usr/bin/aws, sso, get-caller-identity]
",
    )
    .expect("the section parses");
    let settings: HostAuthConfig = serde_yaml::from_value(raw).expect("the settings deserialize");
    validate(&settings).expect("the settings validate");
    assert_eq!(settings.browser_logins.len(), 1);
    assert_eq!(settings.browser_logins[0].name, "aws-sso");
    assert_eq!(settings.browser_logins[0].login_command.len(), 3);
    validate(&HostAuthConfig::default()).expect("an omitted section holds no logins");
  }

  #[test]
  fn a_bad_name_a_bad_pattern_and_a_repeated_name_are_refused() {
    let bad_name = HostAuthConfig {
      browser_logins: vec![login("AWS SSO", "https://\\S*")],
      enable_slack_dm: false,
      slack_dm_user: None,
      ..HostAuthConfig::default()
    };
    assert_eq!(
      validate(&bad_name).expect_err("the name pattern refuses upper case and spaces"),
      "browser_logins[0].name: must match ^[a-z0-9-]+$"
    );
    let bad_pattern = HostAuthConfig {
      browser_logins: vec![login("aws-sso", "https://[")],
      enable_slack_dm: false,
      slack_dm_user: None,
      ..HostAuthConfig::default()
    };
    assert!(
      validate(&bad_pattern)
        .expect_err("the approval-url pattern must compile")
        .contains("is not a valid regular"),
      "the error names the invalid pattern"
    );
    let repeated = HostAuthConfig {
      browser_logins: vec![login("aws-sso", "https://\\S*"), login("aws-sso", "https://\\S*")],
      enable_slack_dm: false,
      slack_dm_user: None,
      ..HostAuthConfig::default()
    };
    assert_eq!(
      validate(&repeated).expect_err("two logins share one name"),
      "browser_logins[1].name: name 'aws-sso' is used by more than one login"
    );
  }

  #[test]
  fn a_wrong_value_in_a_row_is_refused_with_its_full_key_path() {
    let mut registry = RuntimeHooks::new();
    registry.config_section(section()).expect("the section registers");
    let home = tempfile::tempdir().unwrap();
    let row = |name: &str, readback: &str| {
      format!(
        "    - {{name: {name}, label: L, login_command: [a], approval_url_pattern: x, readback_command: {readback}}}\n"
      )
    };
    let yaml =
      format!("host_auth:\n  browser_logins:\n{}{}", row("one", "[a]"), row("two", "[a, 20]"));
    std::fs::write(home.path().join("config.yaml"), yaml).unwrap();
    let error = registry.load_config(home.path()).expect_err("an integer is no command word");
    let error = error.to_string();
    assert!(error.contains("host_auth.browser_logins[1].readback_command["), "{error}");
  }

  #[test]
  fn an_empty_command_is_refused() {
    let mut empty = login("aws-sso", "https://\\S*");
    empty.login_command = Vec::new();
    assert!(
      validate(&HostAuthConfig {
        browser_logins: vec![empty],
        enable_slack_dm: false,
        slack_dm_user: None,
        ..HostAuthConfig::default()
      })
      .is_err(),
      "a login needs a command"
    );
  }

  #[test]
  fn the_new_fields_default_to_the_existing_behavior() {
    let raw = serde_yaml::from_str::<Value>(
      "\
browser_logins:
  - name: sso-login
    label: Existing login entry
    login_command: [/usr/bin/python3, /opt/login.py]
    approval_url_pattern: 'https://example\\.invalid/login'
    readback_command: [/usr/bin/python3, /opt/readback.py]
",
    )
    .expect("the section parses");
    let settings: HostAuthConfig = serde_yaml::from_value(raw).expect("the settings deserialize");
    validate(&settings).expect("an entry without the new fields validates");
    let login = &settings.browser_logins[0];
    assert_eq!(login.host, None);
    assert!(!login.use_pty, "a login without use_pty keeps the pipe the existing entries use");
    assert_eq!(login.enter_after_pattern, None);
    assert_eq!(login.user_code_pattern, None);
    assert_eq!(login.input_prompt, None, "an entry without input_prompt takes no in-row input");
    assert_eq!(
      login.lifetime_sec, None,
      "an entry without lifetime_sec shows only its last approval"
    );
  }

  #[test]
  fn an_empty_input_prompt_and_a_zero_lifetime_are_refused_by_name() {
    let mut empty_prompt = login("router-host1", "https://\\S*");
    empty_prompt.input_prompt = Some("   ".to_string());
    assert_eq!(
      validate(&HostAuthConfig {
        browser_logins: vec![empty_prompt],
        enable_slack_dm: false,
        slack_dm_user: None,
        ..HostAuthConfig::default()
      })
      .expect_err("a blank input prompt is refused"),
      "browser_logins[0].input_prompt: must not be empty when set"
    );

    let mut zero_lifetime = login("router-host1", "https://\\S*");
    zero_lifetime.lifetime_sec = Some(0);
    assert_eq!(
      validate(&HostAuthConfig {
        browser_logins: vec![zero_lifetime],
        enable_slack_dm: false,
        slack_dm_user: None,
        ..HostAuthConfig::default()
      })
      .expect_err("a zero lifetime is refused"),
      "browser_logins[0].lifetime_sec: must be greater than 0 when set"
    );

    let mut both = login("router-host1", "https://\\S*");
    both.input_prompt = Some("Paste the code".to_string());
    both.lifetime_sec = Some(86400);
    validate(&HostAuthConfig {
      browser_logins: vec![both],
      enable_slack_dm: false,
      slack_dm_user: None,
      ..HostAuthConfig::default()
    })
    .expect("a prompt and a positive lifetime validate");
  }

  #[test]
  fn a_host_is_renewed_by_at_most_one_login() {
    let mut first = login("router-host1", "https://\\S*");
    first.host = Some("host1".to_string());
    let mut second = login("router-host1-again", "https://\\S*");
    second.host = Some("host1".to_string());
    assert_eq!(
      validate(&HostAuthConfig {
        browser_logins: vec![first, second],
        enable_slack_dm: false,
        slack_dm_user: None,
        ..HostAuthConfig::default()
      })
      .expect_err("two logins name one host"),
      "browser_logins[1].host: host 'host1' is renewed by more than one login"
    );

    let mut blank = login("router-host1", "https://\\S*");
    blank.host = Some("  ".to_string());
    assert!(
      validate(&HostAuthConfig {
        browser_logins: vec![blank],
        enable_slack_dm: false,
        slack_dm_user: None,
        ..HostAuthConfig::default()
      })
      .expect_err("a blank host is refused")
      .contains("must name an ssh alias")
    );
  }

  #[test]
  fn an_enter_pattern_needs_a_terminal_and_every_new_pattern_compiles() {
    let mut no_pty = login("router-host1", "https://\\S*");
    no_pty.enter_after_pattern = Some("Press Enter after approval".to_string());
    assert_eq!(
      validate(&HostAuthConfig {
        browser_logins: vec![no_pty],
        enable_slack_dm: false,
        slack_dm_user: None,
        ..HostAuthConfig::default()
      })
      .expect_err("an enter pattern needs use_pty"),
      "browser_logins[0].enter_after_pattern: needs use_pty, because a pipe has no terminal to write to"
    );

    let mut bad_enter = login("router-host1", "https://\\S*");
    bad_enter.use_pty = true;
    bad_enter.enter_after_pattern = Some("Press Enter [".to_string());
    assert!(
      validate(&HostAuthConfig {
        browser_logins: vec![bad_enter],
        enable_slack_dm: false,
        slack_dm_user: None,
        ..HostAuthConfig::default()
      })
      .expect_err("the enter pattern must compile")
      .contains("enter_after_pattern: is not a valid regular expression")
    );

    let mut bad_code = login("router-host1", "https://\\S*");
    bad_code.user_code_pattern = Some("Code: (".to_string());
    assert!(
      validate(&HostAuthConfig {
        browser_logins: vec![bad_code],
        enable_slack_dm: false,
        slack_dm_user: None,
        ..HostAuthConfig::default()
      })
      .expect_err("the user-code pattern must compile")
      .contains("user_code_pattern: is not a valid regular expression")
    );
  }

  #[test]
  fn a_user_code_pattern_needs_a_capture_group() {
    let mut no_group = login("router-host1", "https://\\S*");
    no_group.user_code_pattern = Some("Code:\\s*\\S+".to_string());
    assert!(
      validate(&HostAuthConfig {
        browser_logins: vec![no_group],
        enable_slack_dm: false,
        slack_dm_user: None,
        ..HostAuthConfig::default()
      })
      .expect_err("a pattern without a capture group holds no user code")
      .contains("needs a capture group")
    );

    let mut pty_login = login("router-host1", "https://\\S*");
    pty_login.use_pty = true;
    pty_login.user_code_pattern = Some("Code:\\s*(\\S+)".to_string());
    pty_login.enter_after_pattern = Some("Press Enter after approval".to_string());
    validate(&HostAuthConfig {
      browser_logins: vec![pty_login],
      enable_slack_dm: false,
      slack_dm_user: None,
      ..HostAuthConfig::default()
    })
    .expect("a pty login with both patterns validates");
  }

  #[test]
  fn the_section_dumps_its_settings() {
    let settings = HostAuthConfig {
      browser_logins: vec![login("aws-sso", "https://\\S*")],
      enable_slack_dm: true,
      slack_dm_user: Some("U_SYNTHETIC".to_string()),
      ..HostAuthConfig::default()
    };
    let raw = Arc::new(settings) as SectionValue;
    let dumped = (section().dump)(&raw).expect("the section dumps");
    assert_eq!(dumped["browser_logins"][0]["name"], serde_json::json!("aws-sso"));
    assert_eq!(dumped["browser_logins"][0]["label"], serde_json::json!("AWS SSO"));
    assert_eq!(dumped["enable_slack_dm"], serde_json::json!(true));
    assert_eq!(dumped["slack_dm_user"], serde_json::json!("U_SYNTHETIC"));
  }

  #[test]
  fn slack_dm_user_is_required_when_enable_slack_dm_is_true() {
    let missing_user = HostAuthConfig {
      browser_logins: Vec::new(),
      enable_slack_dm: true,
      slack_dm_user: None,
      ..HostAuthConfig::default()
    };
    let error = validate(&missing_user).expect_err("missing user is refused");
    assert!(error.contains("slack_dm_user"), "error message names slack_dm_user: {error}");

    let empty_user = HostAuthConfig {
      browser_logins: Vec::new(),
      enable_slack_dm: true,
      slack_dm_user: Some("   ".to_string()),
      ..HostAuthConfig::default()
    };
    let error = validate(&empty_user).expect_err("empty user is refused");
    assert!(error.contains("slack_dm_user"), "error message names slack_dm_user: {error}");

    let valid = HostAuthConfig {
      browser_logins: Vec::new(),
      enable_slack_dm: true,
      slack_dm_user: Some("U_PLACEHOLDER".to_string()),
      ..HostAuthConfig::default()
    };
    validate(&valid).expect("valid user is accepted");

    let disabled = HostAuthConfig {
      browser_logins: Vec::new(),
      enable_slack_dm: false,
      slack_dm_user: None,
      ..HostAuthConfig::default()
    };
    validate(&disabled).expect("disabled switch needs no user");
  }
}
