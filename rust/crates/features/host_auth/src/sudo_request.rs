//! The per-request `sudo` record: its schema, its limits, and the validation of a create request.
//!
//! One record is one command that an agent asks to run as root on one configured host. The record is written once with
//! `pending` status and moves only through the lifecycle in `sudo_api`. It never holds the password.

use charliebot_core::config::HostAuthConfig;
use charliebot_core::text_repr::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use time::OffsetDateTime;
use time::UtcOffset;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

/// The command timeout a request takes when it names none, in seconds.
pub const SUDO_DEFAULT_TIMEOUT_SEC: u64 = 300;
/// The longest command timeout a request may name, in seconds.
pub const SUDO_MAX_TIMEOUT_SEC: u64 = 1800;
/// The longest command a request may carry, in bytes.
pub const MAX_COMMAND_BYTES: usize = 16 * 1024;
/// The longest reason, rollback, or change ticket a request may carry, in bytes.
pub const MAX_TEXT_BYTES: usize = 2 * 1024;
/// The longest output summary a finished request keeps, in bytes.
pub const MAX_SUMMARY_BYTES: usize = 8 * 1024;
/// The command words that mark a kernel or reboot change, which needs a change ticket on any host.
const KERNEL_KEYWORDS: [&str; 5] = ["reboot", "shutdown", "kexec", "linux-image", "initramfs"];

/// The lifecycle state of one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
  Pending,
  Running,
  Done,
  Failed,
  Rejected,
  Expired,
  Interrupted,
}

impl Status {
  /// Whether the request still awaits or holds the operator's decision or its command.
  pub fn is_active(self) -> bool {
    matches!(self, Status::Pending | Status::Running)
  }
}

/// One persisted request, the JSON file `<home>/host_auth_requests/<id>.json`. It never holds the password.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SudoRecord {
  #[serde(default)]
  pub passwordless: bool,
  pub id: String,
  pub session_id: String,
  pub host: String,
  pub command: String,
  /// The record's `fingerprint`. `sudo_store` computes it at every read, so the value in the file decides nothing.
  pub sha256: String,
  pub reason: String,
  pub rollback: String,
  pub change_ticket: Option<String>,
  pub timeout_sec: u64,
  pub status: Status,
  pub created_at: String,
  /// Written by no request now. A record that carries it, from before pending requests stopped expiring, still reads.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub expires_at: Option<String>,
  pub decided_at: Option<String>,
  pub finished_at: Option<String>,
  pub exit_code: Option<i32>,
  pub output_summary: Option<String>,
}

/// The body of a create request. `ttl_sec` is not a field: a request that names it fails to parse.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRequest {
  pub session_id: String,
  pub host: String,
  pub command: String,
  pub reason: String,
  pub rollback: String,
  #[serde(default)]
  pub change_ticket: Option<String>,
  #[serde(default)]
  pub timeout_sec: Option<u64>,
}

/// The request id shape: `sr_` and twelve lowercase hex digits. A path segment that fails it names no file.
pub fn is_valid_id(id: &str) -> bool {
  id.strip_prefix("sr_").is_some_and(|hex| {
    hex.len() == 12
      && hex.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
  })
}

/// A fresh request id.
pub fn new_id() -> String {
  let hex = Uuid::new_v4().simple().to_string();
  format!("sr_{}", &hex[..12])
}

/// The fingerprint of what an approval runs: the SHA-256 of the JSON array `[host, command, timeout_sec]`, lowercase
/// hex. The page sends back the one it showed, so every value that changes what runs belongs in it.
pub fn fingerprint(host: &str, command: &str, timeout_sec: u64) -> String {
  sha256_hex(&json!([host, command, timeout_sec]).to_string())
}

/// The RFC 3339 UTC text of an instant, as the records store it.
pub fn rfc3339(moment: OffsetDateTime) -> String {
  moment.to_offset(UtcOffset::UTC).format(&Rfc3339).expect("an instant formats as RFC 3339")
}

/// Whether the command names a kernel or reboot change.
fn is_kernel_change(command: &str) -> bool {
  let lowered = command.to_ascii_lowercase();
  KERNEL_KEYWORDS.iter().any(|keyword| lowered.contains(keyword))
}

/// Builds the pending record of a create request. A refusal is the 400 message that names the first bad field.
pub fn new_record(
  request: CreateRequest,
  settings: &HostAuthConfig,
  now: OffsetDateTime,
  id: String,
) -> Result<SudoRecord, String> {
  if request.host.trim().is_empty() {
    return Err("host must not be empty".to_string());
  }
  if !settings.sudo_hosts.iter().any(|host| host == &request.host) {
    return Err(format!(
      "host {:?} is not in host_auth.sudo_hosts; per-request sudo is refused for it",
      request.host
    ));
  }
  check_text("command", &request.command, MAX_COMMAND_BYTES)?;
  check_text("reason", &request.reason, MAX_TEXT_BYTES)?;
  check_text("rollback", &request.rollback, MAX_TEXT_BYTES)?;
  let change_ticket = match request.change_ticket.map(|ticket| ticket.trim().to_string()) {
    Some(ticket) if !ticket.is_empty() => {
      check_text("change_ticket", &ticket, MAX_TEXT_BYTES)?;
      Some(ticket)
    }
    Some(_) => return Err("change_ticket must not be empty when set".to_string()),
    None => None,
  };
  let production = settings.sudo_production_hosts.iter().any(|host| host == &request.host);
  if (production || is_kernel_change(&request.command)) && change_ticket.is_none() {
    return Err(format!(
      "a change_ticket is required for {:?}: it is a production host or the command changes the kernel or reboots",
      request.host
    ));
  }
  let timeout_sec = request.timeout_sec.unwrap_or(SUDO_DEFAULT_TIMEOUT_SEC);
  if !(1..=SUDO_MAX_TIMEOUT_SEC).contains(&timeout_sec) {
    return Err(format!(
      "timeout_sec must be between 1 and {SUDO_MAX_TIMEOUT_SEC}, not {timeout_sec}"
    ));
  }
  Ok(SudoRecord {
    passwordless: false,
    id,
    session_id: request.session_id,
    sha256: fingerprint(&request.host, &request.command, timeout_sec),
    host: request.host,
    command: request.command,
    reason: request.reason,
    rollback: request.rollback,
    change_ticket,
    timeout_sec,
    status: Status::Pending,
    created_at: rfc3339(now),
    expires_at: None,
    decided_at: None,
    finished_at: None,
    exit_code: None,
    output_summary: None,
  })
}

/// A required text field: non-blank, and within its byte cap.
fn check_text(field: &str, value: &str, cap: usize) -> Result<(), String> {
  if value.trim().is_empty() {
    return Err(format!("{field} must not be empty"));
  }
  if value.len() > cap {
    return Err(format!("{field} is {} bytes; the limit is {cap}", value.len()));
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn settings(hosts: &[&str], production: &[&str]) -> HostAuthConfig {
    HostAuthConfig {
      sudo_hosts: hosts.iter().map(|host| host.to_string()).collect(),
      sudo_production_hosts: production.iter().map(|host| host.to_string()).collect(),
      ..HostAuthConfig::default()
    }
  }

  fn request(host: &str, command: &str) -> CreateRequest {
    CreateRequest {
      session_id: "s1".to_string(),
      host: host.to_string(),
      command: command.to_string(),
      reason: "check swap".to_string(),
      rollback: "read only".to_string(),
      change_ticket: None,
      timeout_sec: None,
    }
  }

  fn now() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_800_000_000).expect("a valid instant")
  }

  #[test]
  fn an_empty_whitelist_refuses_every_host() {
    let error =
      new_record(request("host-a", "swapon --show"), &settings(&[], &[]), now(), new_id())
        .unwrap_err();
    assert!(error.contains("sudo_hosts"), "{error}");
  }

  #[test]
  fn a_whitelisted_host_records_the_fingerprint_and_the_default_timeout_with_no_expiry() {
    let record =
      new_record(request("host-a", "swapon --show"), &settings(&["host-a"], &[]), now(), new_id())
        .unwrap();
    assert_eq!(record.sha256, sha256_hex(r#"["host-a","swapon --show",300]"#));
    assert_eq!(record.timeout_sec, SUDO_DEFAULT_TIMEOUT_SEC);
    assert_eq!(record.status, Status::Pending);
    assert!(record.expires_at.is_none());
    let stored = serde_json::to_value(&record).unwrap();
    assert!(stored.get("expires_at").is_none(), "a new record is stored without expires_at");
  }

  #[test]
  fn a_record_from_before_the_expiry_removal_still_reads_and_keeps_its_old_expired_status() {
    let legacy = r#"{"id":"sr_a1b2c3d4e5f6","session_id":"s","host":"host-a","command":"true",
      "sha256":"x","reason":"r","rollback":"r","change_ticket":null,"timeout_sec":300,
      "status":"expired","created_at":"2026-12-01T00:00:00Z","expires_at":"2026-12-01T00:30:00Z",
      "decided_at":null,"finished_at":"2026-12-01T00:30:00Z","exit_code":null,"output_summary":null}"#;
    let record: SudoRecord = serde_json::from_str(legacy).expect("the legacy record reads");
    assert_eq!(record.expires_at.as_deref(), Some("2026-12-01T00:30:00Z"));
    assert_eq!(record.status, Status::Expired);
  }

  #[test]
  fn the_timeout_is_checked_at_both_ends_of_its_range() {
    let mut zero = request("host-a", "true");
    zero.timeout_sec = Some(0);
    assert!(new_record(zero, &settings(&["host-a"], &[]), now(), new_id()).is_err());
    let mut over = request("host-a", "true");
    over.timeout_sec = Some(SUDO_MAX_TIMEOUT_SEC + 1);
    assert!(new_record(over, &settings(&["host-a"], &[]), now(), new_id()).is_err());
    let mut max = request("host-a", "true");
    max.timeout_sec = Some(SUDO_MAX_TIMEOUT_SEC);
    assert!(new_record(max, &settings(&["host-a"], &[]), now(), new_id()).is_ok());
  }

  #[test]
  fn a_production_host_or_a_kernel_command_needs_a_change_ticket() {
    let production = settings(&["host-a"], &["host-a"]);
    assert!(new_record(request("host-a", "true"), &production, now(), new_id()).is_err());
    let mut with_ticket = request("host-a", "true");
    with_ticket.change_ticket = Some("CHG-42".to_string());
    assert_eq!(
      new_record(with_ticket, &production, now(), new_id()).unwrap().change_ticket.as_deref(),
      Some("CHG-42")
    );

    let open = settings(&["host-a"], &[]);
    assert!(new_record(request("host-a", "sudo reboot"), &open, now(), new_id()).is_err());
    let mut blank = request("host-a", "update-initramfs -u");
    blank.change_ticket = Some("   ".to_string());
    assert!(new_record(blank, &open, now(), new_id()).is_err(), "a blank ticket is no ticket");
    assert!(
      new_record(request("host-a", "swapon --show"), &open, now(), new_id())
        .unwrap()
        .change_ticket
        .is_none()
    );

    let mut optional_blank = request("host-a", "swapon --show");
    optional_blank.change_ticket = Some(String::new());
    assert!(
      new_record(optional_blank, &open, now(), new_id()).is_err(),
      "an explicit blank ticket is invalid"
    );
  }

  #[test]
  fn an_empty_or_oversized_field_is_refused() {
    let open = settings(&["host-a"], &[]);
    assert!(new_record(request("", "true"), &open, now(), new_id()).is_err());
    assert!(new_record(request("   ", "true"), &open, now(), new_id()).is_err());
    assert!(new_record(request("host-a", "  "), &open, now(), new_id()).is_err());
    let long = "x".repeat(MAX_COMMAND_BYTES + 1);
    assert!(new_record(request("host-a", &long), &open, now(), new_id()).is_err());
    let mut no_reason = request("host-a", "true");
    no_reason.reason = String::new();
    assert!(new_record(no_reason, &open, now(), new_id()).is_err());
  }

  #[test]
  fn ids_have_the_sr_twelve_hex_shape_and_nothing_else_passes() {
    let id = new_id();
    assert!(is_valid_id(&id), "{id}");
    assert!(is_valid_id("sr_a1b2c3d4e5f6"));
    for bad in ["sr_A1B2C3D4E5F6", "sr_a1b2c3d4e5f", "sr_a1b2c3d4e5f60", "../sr_a1b2c3d4e5f6", "x"]
    {
      assert!(!is_valid_id(bad), "{bad}");
    }
  }

  #[test]
  fn a_create_body_naming_a_ttl_fails_to_parse() {
    let parsed: Result<CreateRequest, _> = serde_json::from_str(
      r#"{"session_id":"s","host":"host-a","command":"true","reason":"r","rollback":"r","ttl_sec":60}"#,
    );
    assert!(parsed.is_err());
  }
}
