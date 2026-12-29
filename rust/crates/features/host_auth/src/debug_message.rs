//! The first message of a row's debug session. The page's Debug button creates a manager session and sends this text to
//! it, so the session starts on the row at once.
//!
//! The text is built from the row alone: its config entry, its state record and the server log's location. It names no
//! host, group or backend, and it states no limit on what the session may do.

use charliebot_core::config::HOST_AUTH_BROWSER_LOGINS_PATH;
use charliebot_core::config::source::config_path;
use charliebot_core::home;
use charliebot_core::log_dir::log_dir_from_environment;
use charliebot_services::backend::Env;

use crate::config::BrowserLoginConfig;
use crate::host_auth;
use crate::row::{Row, next_step};

/// The launcher's stable pointer to the newest server log: `scripts/start-server.sh` links it on each start.
const NEWEST_SERVER_LOG: &str = "server-latest.log";

/// The first message of the debug session for `row`.
pub(crate) fn message(row: &Row) -> anyhow::Result<String> {
  let home = home::charliebot_home_dir()?;
  let config_file = config_path(&home);
  let state_file = host_auth::default_state_path()?;
  let env: Env = std::env::vars().collect();
  let server_log = log_dir_from_environment(&env)?.join(NEWEST_SERVER_LOG);
  let mut lines = vec![
    format!(
      "Debug the /host-auth row {}: find out what goes wrong with it, and say what would fix it.",
      row.name
    ),
    String::new(),
  ];
  match row.login {
    Some(login) => login_facts(&mut lines, row, login),
    None => host_facts(&mut lines, row),
  }
  lines.push(String::new());
  lines.push("Where to read more:".to_string());
  match row.login {
    Some(login) => {
      lines.push(format!(
        "- Config entry: {HOST_AUTH_BROWSER_LOGINS_PATH}.{} in {}",
        login.name,
        config_file.display()
      ));
      lines.push(format!(
        "- State file: {}, the record logins.{} (its last attempt and its last check)",
        state_file.display(),
        login.name
      ));
      lines.push(format!(
        "- Server log: {}, the lines with login={}",
        server_log.display(),
        login.name
      ));
    }
    None => {
      lines.push(
        "- Config entry: none; the host comes from the operator's ssh config, and no browser login renews it"
          .to_string(),
      );
      lines.push(format!(
        "- State file: {}, the hosts entry with alias {}",
        state_file.display(),
        row.name
      ));
      lines.push(format!(
        "- Server log: {}; a host probe writes no line of its own",
        server_log.display()
      ));
    }
  }
  Ok(lines.join("\n"))
}

/// The facts of a browser login's row: its input, its state, its last check and attempt, and its two commands.
fn login_facts(lines: &mut Vec<String>, row: &Row, login: &BrowserLoginConfig) {
  lines.push(format!("Row: {}", row.name));
  lines.push(format!("Label: {}", login.label));
  if let Some(prompt) = &login.input_prompt {
    lines.push(format!("Input the row asks for: {prompt}"));
  }
  lines.push(state_line(row));
  lines.push(format!("Last check: {}", row.checked_at.as_deref().unwrap_or("none")));
  lines.push(format!("Next step, as the page shows it: {}", next_step(row)));
  match &row.record.last_attempt {
    Some(attempt) => {
      lines.push(format!("Last attempt: {}", attempt.display_label()));
      lines.push(format!("  started at: {} (UTC)", attempt.started_at));
      lines.push(format!(
        "  finished at: {} (UTC)",
        attempt.finished_at.as_deref().unwrap_or("not recorded")
      ));
      lines.push(format!("  last line of the login output: {}", or_empty(&attempt.last_line)));
      lines.push(format!(
        "  readback exit code: {}",
        attempt.readback_exit.map_or_else(|| "none".to_string(), |code| code.to_string())
      ));
      lines.push(format!("  readback output: {}", or_empty(&attempt.readback_output)));
    }
    None => lines.push("Last attempt: none recorded".to_string()),
  }
  lines.push(format!("Login command: {}", login.login_command.join(" ")));
  lines.push(format!("Readback command: {}", login.readback_command.join(" ")));
}

/// The facts of an ssh host's row, which no browser login renews: its state, its last probe and its next step.
fn host_facts(lines: &mut Vec<String>, row: &Row) {
  lines.push(format!("Row: {}, an ssh host that no browser login renews", row.name));
  lines.push(state_line(row));
  lines.push(format!("Last check: {}", row.checked_at.as_deref().unwrap_or("none")));
  lines.push(format!("Next step, as the page shows it: {}", next_step(row)));
  lines.push("Login command: none; no browser login renews this host".to_string());
}

fn state_line(row: &Row) -> String {
  if row.detail.is_empty() {
    format!("State: {}", row.state.label())
  } else {
    format!("State: {}. {}", row.state.label(), row.detail)
  }
}

fn or_empty(text: &str) -> &str {
  if text.is_empty() { "(empty)" } else { text }
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;
  use crate::host_auth::{State, empty_state};
  use crate::rows;
  use crate::timestamps;

  fn login(name: &str) -> BrowserLoginConfig {
    BrowserLoginConfig {
      name: name.to_string(),
      label: format!("{name} label"),
      host: None,
      login_command: vec!["/usr/bin/feishu-login".to_string(), "--consent".to_string()],
      approval_url_pattern: r"https://\S*".to_string(),
      readback_command: vec!["/usr/bin/feishu-readback".to_string()],
      use_pty: false,
      enter_after_pattern: None,
      user_code_pattern: None,
      input_prompt: Some("Paste the address the browser shows".to_string()),
      lifetime_sec: None,
      on_demand: false,
      claude_config_dir: None,
    }
  }

  /// The debug message of the row `id` in the table built from `state` and `logins`.
  fn message_of(state: &State, logins: &[BrowserLoginConfig], id: &str) -> String {
    let now = timestamps::parse("2026-12-10T21:00:00+00:00").expect("the stamp parses");
    let table = rows::rows(state, None, logins, &[], now).expect("the rows build");
    let row = table.iter().find(|row| row["id"] == json!(id)).expect("the row is listed");
    row["debug_message"].as_str().expect("the row carries its debug message").to_string()
  }

  #[test]
  fn a_login_row_message_holds_its_facts_and_its_three_pointers() {
    let mut state = empty_state();
    state.insert(
      "logins".to_string(),
      json!({"feishu": {
        "status": "broken",
        "detail": "",
        "last_check_at": "2026-12-10T20:26:09.210052Z",
        "last_attempt": {
          "outcome": "readback_failed",
          "started_at": "2026-12-10T20:25:58.014574Z",
          "finished_at": "2026-12-10T20:26:09.210052Z",
          "last_line": "",
          "readback_exit": 1,
          "readback_output": ""
        }
      }}),
    );
    let message = message_of(&state, &[login("feishu")], "login:feishu");
    for fact in [
      "feishu",
      "Paste the address the browser shows",
      "2026-12-10T20:25:58.014574Z",
      "2026-12-10T20:26:09.210052Z",
      "/usr/bin/feishu-login --consent",
      "/usr/bin/feishu-readback",
      "host_auth.browser_logins.feishu",
      "host_auth.json",
      "logins.feishu",
      "server-latest.log",
      "login=feishu",
    ] {
      assert!(message.contains(fact), "the message names {fact}:\n{message}");
    }
  }

  #[test]
  fn a_host_row_message_names_its_alias_and_no_login_line() {
    let mut state = empty_state();
    state.insert(
      "hosts".to_string(),
      json!([{"alias": "host0", "hostname": "host0.example.internal"}]),
    );
    let message = message_of(&state, &[], "host:host0");
    assert!(message.contains("host0"), "the message names the host row:\n{message}");
    assert!(message.contains("host_auth.json"), "the message names the state file:\n{message}");
    assert!(!message.contains("login="), "a host row has no login line to name:\n{message}");
  }
}
