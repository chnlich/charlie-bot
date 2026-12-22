//! The agent-kill kernel rule's host state: the system unit that loads it and the probe that reads whether the
//! rule is active. The rule itself is `scripts/systemd/agent_kill.bpf.c`, installed by
//! `scripts/systemd/agent-kill.sh`.

use std::process::Command;

/// The system unit that loads the agent-kill rule at boot, before the user managers start.
pub const AGENT_KILL_UNIT: &str = "charliebot-agent-kill.service";

/// What the probe found for the agent-kill rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentKillRule {
  /// The unit is not installed: nothing to report.
  Absent,
  /// The unit is active: the rule is loaded.
  Active,
  /// The unit is installed but not active: the rule is not loaded.
  Inactive,
}

/// The server-start report for a rule state, or `None` when the start says nothing: an absent unit is a host that
/// never installed the rule, and an active one needs no report. An installed but inactive unit means a kill from an
/// agent session can reach any of the user's processes, so the start reports it once.
pub fn startup_message(rule: AgentKillRule) -> Option<&'static str> {
  match rule {
    AgentKillRule::Inactive => Some(
      "the server start found charliebot-agent-kill.service installed but not active, so the kernel rule that \
       keeps a kill from an agent session inside that session is not loaded; a kill from an agent session can \
       reach any of the user's processes until the unit is active. Check the unit with `systemctl status \
       charliebot-agent-kill.service` and prove the rule with `scripts/systemd/agent-kill.sh check`.",
    ),
    AgentKillRule::Absent | AgentKillRule::Active => None,
  }
}

/// The rule's state on this host, or `None` when systemd cannot be asked — no `systemctl`, or no answer. The
/// caller then says nothing, as for an absent unit.
pub fn agent_kill_rule() -> Option<AgentKillRule> {
  let output = Command::new("systemctl")
    .args(["show", AGENT_KILL_UNIT, "-p", "LoadState", "-p", "ActiveState"])
    .output()
    .ok()?;
  if !output.status.success() {
    return None;
  }
  Some(parse_agent_kill_show(&String::from_utf8_lossy(&output.stdout)))
}

/// The state a `systemctl show` answer names: `LoadState=not-found` is [`AgentKillRule::Absent`], a loaded unit
/// with `ActiveState=active` is [`AgentKillRule::Active`], and any other loaded state — inactive, failed, masked —
/// is [`AgentKillRule::Inactive`].
fn parse_agent_kill_show(show: &str) -> AgentKillRule {
  let mut load_state = "";
  let mut active_state = "";
  for line in show.lines() {
    if let Some(value) = line.strip_prefix("LoadState=") {
      load_state = value.trim();
    } else if let Some(value) = line.strip_prefix("ActiveState=") {
      active_state = value.trim();
    }
  }
  match load_state {
    "not-found" => AgentKillRule::Absent,
    "loaded" | "masked" | "masked-runtime" | "bad" => {
      if active_state == "active" {
        AgentKillRule::Active
      } else {
        AgentKillRule::Inactive
      }
    }
    _ => AgentKillRule::Absent,
  }
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use super::*;
  use crate::cgroup::{AGENTS_SLICE, agents_slice_dir, session_cgroup_path};

  /// The string literal `const char <name>[]` holds in the BPF source.
  fn c_string(source: &str, name: &str) -> String {
    let marker = format!("const char {name}[] = \"");
    let start = source.find(&marker).unwrap_or_else(|| panic!("no {marker:?} in the rule source"))
      + marker.len();
    let end = source[start..].find('"').map(|at| start + at).expect("the literal closes");
    source[start..end].to_string()
  }

  #[test]
  fn the_rule_source_matches_where_session_cgroups_are_created() {
    // agent_kill.bpf.c cannot include the Rust names. It groups processes by the cgroup directly under the slice
    // it names, so this test holds the slice name equal and each session cgroup a direct child of that slice.
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
      .join("../../../..")
      .join("scripts/systemd/agent_kill.bpf.c");
    let source = std::fs::read_to_string(&path)
      .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
    assert_eq!(c_string(&source, "SLICE"), AGENTS_SLICE);
    let slice = agents_slice_dir(&PathBuf::from("base"));
    let session = session_cgroup_path(&slice, "0123456789abcdef");
    assert_eq!(session.parent(), Some(slice.as_path()));
  }

  #[test]
  fn an_absent_unit_is_absent() {
    let show = "LoadState=not-found\nActiveState=inactive\nUnitFileState=\n";
    assert_eq!(parse_agent_kill_show(show), AgentKillRule::Absent);
    assert_eq!(startup_message(AgentKillRule::Absent), None);
  }

  #[test]
  fn an_active_unit_is_active() {
    let show = "LoadState=loaded\nActiveState=active\nSubState=exited\nUnitFileState=enabled\n";
    assert_eq!(parse_agent_kill_show(show), AgentKillRule::Active);
    assert_eq!(startup_message(AgentKillRule::Active), None);
  }

  #[test]
  fn a_failed_unit_is_inactive_and_reported() {
    let show = "LoadState=loaded\nActiveState=failed\nSubState=failed\nUnitFileState=enabled\n";
    assert_eq!(parse_agent_kill_show(show), AgentKillRule::Inactive);
    let stopped = "LoadState=loaded\nActiveState=inactive\nSubState=dead\nUnitFileState=enabled\n";
    assert_eq!(parse_agent_kill_show(stopped), AgentKillRule::Inactive);
    let message = startup_message(AgentKillRule::Inactive).expect("an inactive unit is reported");
    assert!(message.contains(AGENT_KILL_UNIT), "{message}");
  }
}
