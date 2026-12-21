//! The `PreToolUse` hook that refuses a Bash command which ends processes by name or pattern, or one that
//! feeds a process-table scan to `kill`, for Claude Code, codex and Devin.
//!
//! A name or pattern match reaches every process of the same user, so it can end other sessions' jobs and
//! watch triggers. The guard refuses `killall`, which has no scope. It refuses `pkill` unless a scope option
//! limits the match. It also refuses an unscoped `pgrep` or `ps` in a command that runs `kill`, because that
//! `kill` can receive the scan's matches. The scope options of `pkill` and `pgrep` are `-P`, `-g`, `-s` and
//! `--cgroup`; `ps` is scoped by `-p`/`--pid` or bare `p`, `-q`/`--quick-pid` or bare `q`, `--ppid`, or
//! `--sid`. A kill by PID or by process group passes, since it names its target. A command that names one of
//! these commands and that the reader cannot parse is refused, so a parse failure never lets such a command
//! through.

use std::ffi::OsString;
use std::io::{Read, Write};

use charliebot_cli_common::exit::CliExit;

use super::hook_io::run_bash_guard;
use super::shell_commands::{Invocation, Killer, invocations, killer_named};
use super::shell_lexer::{Bodies, base_name};

/// The command names whose presence sends a command to the reader. A command with none of them passes unread.
/// `ps` is matched as a whole word by `names_ps`, because a substring match would send every `https` to the reader.
const KILL_NAMES: [&str; 3] = ["pkill", "killall", "pgrep"];

/// The signal names that `pkill` and `pgrep` accept as an option, with or without the `SIG` prefix. Such an option
/// names the signal, so it is not a scope.
const SIGNAL_NAMES: &[&str] = &[
  "ABRT", "ALRM", "BUS", "CHLD", "CONT", "FPE", "HUP", "ILL", "INT", "IO", "IOT", "KILL", "PIPE", "POLL", "PROF",
  "PWR", "QUIT", "RTMAX", "RTMIN", "SEGV", "STKFLT", "STOP", "SYS", "TERM", "TRAP", "TSTP", "TTIN", "TTOU", "URG",
  "USR1", "USR2", "VTALRM", "WINCH", "XCPU", "XFSZ",
];

/// The short options of `pkill` and `pgrep` that take an argument. When one ends a cluster, the next word is its
/// argument; otherwise the rest of the cluster is that argument.
const ARGUMENT_OPTIONS: &[char] = &['d', 'F', 'G', 'O', 'q', 'r', 't', 'U', 'u'];

/// The long options of `pkill` and `pgrep` that take a separate argument word when written without `=`.
const LONG_ARGUMENT_OPTIONS: &[&str] = &[
  "delimiter",
  "euid",
  "group",
  "ns",
  "nslist",
  "older",
  "pidfile",
  "queue",
  "runstates",
  "signal",
  "terminal",
  "uid",
];

enum OptionKind {
  Scope,
  TakesNextArg,
  Other,
}

/// The refusal. It leads with the working alternative, the PID the caller recorded when it started the process.
const DENY_REASON: &str = "Kill the PID you recorded instead: start the process, keep `pid=$!`, and run `kill \"$pid\"`. To match by name, scope `pkill` or `pgrep` with `-P <parent pid>`, `-g <process group>`, `-s <session id>` or `--cgroup <path>`; `killall` has no scope. Scope `ps` by `-p`, `-q`, `--ppid` or `--sid` when its output feeds a kill. An unscoped match also ends other sessions' jobs and watch triggers.";

/// Read one agent hook event and emit a deny decision when its Bash command ends processes by name or pattern.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  if !args.is_empty() {
    return Err(CliExit::usage("kill-guard takes no arguments"));
  }
  run(std::io::stdin().lock(), &mut std::io::stdout().lock())
}

fn run<R: Read, W: Write>(input: R, output: &mut W) -> Result<(), CliExit> {
  run_bash_guard(input, output, |_event, command| Ok(refuses(command).then_some(DENY_REASON))).map_err(CliExit::error)
}

/// Whether a Bash command ends processes by name or pattern without a scope that limits them to the caller's processes.
/// A command that the reader cannot read is refused when it names one of the commands.
fn refuses(command: &str) -> bool {
  if !names_ps(command) && !KILL_NAMES.iter().any(|name| command.contains(name)) {
    return false;
  }
  let Ok(found) = invocations(command, Bodies::Data, &["ps"]) else {
    return true;
  };
  let mut scan_unscoped = false;
  let mut kill_seen = false;
  for invocation in &found {
    let Invocation::Call { words, .. } = invocation else { return true };
    let args = &words[1..];
    if base_name(&words[0]) == "ps" {
      scan_unscoped |= !ps_scoped(args);
      continue;
    }
    let Some(killer) = killer_named(&words[0]) else { continue };
    match killer {
      Killer::Killall => return true,
      Killer::Pkill => {
        if !scoped(args) {
          return true;
        }
      }
      Killer::Pgrep => scan_unscoped |= !scoped(args),
      Killer::Kill => kill_seen = true,
    }
  }
  scan_unscoped && kill_seen
}

/// Whether a command has a word whose base name is `ps`. A word that only contains the letters, such as the `https`
/// of a URL, does not name `ps`.
fn names_ps(command: &str) -> bool {
  let is_separator = |c: char| c.is_whitespace() || ";&|()<>`\"'$={}".contains(c);
  command.split(is_separator).any(|word| base_name(word) == "ps")
}

/// Whether `ps` selects only explicit processes or a parent or session scope. Another selection adds to its
/// output rather than narrowing it, so one user, command, terminal or broad selector, or `--deselect`, loses
/// the scope. `-s` stays unscoped: with no following word procps `ps` reads it as the signal output format,
/// so the word alone cannot prove a session selection.
fn ps_scoped(args: &[String]) -> bool {
  let mut scoped = false;
  let mut deselected = false;
  let mut other_selection = false;
  let mut expect_arg = false;
  for arg in args {
    if expect_arg {
      expect_arg = false;
      continue;
    }
    if arg == "--" {
      break;
    }
    if let Some(long) = arg.strip_prefix("--") {
      let (name, has_value) = long.split_once('=').map_or((long, false), |(name, _)| (name, true));
      if name == "deselect" {
        deselected = true;
      }
      if matches!(name, "pid" | "quick-pid" | "ppid" | "sid") {
        scoped = true;
      }
      if matches!(name, "Group" | "User" | "group" | "tty" | "user") {
        other_selection = true;
      }
      if !has_value && PS_LONG_ARGUMENT_OPTIONS.contains(&name) {
        expect_arg = true;
      }
      continue;
    }
    let Some(cluster) = arg.strip_prefix('-') else {
      // procps `ps` reads a word without a dash as a BSD option cluster. Its `p`, `q`, `t` and `U`
      // selections and its `o`, `O` and `k` format or sort options take the rest of the cluster, or
      // the next word when they end it. Bare `u` and `s` are output formats, not user or session selections.
      let mut chars = arg.chars().peekable();
      while let Some(letter) = chars.next() {
        if matches!(letter, 'a' | 'r' | 'T' | 'x') {
          other_selection = true;
        }
        if matches!(letter, 'p' | 'q') {
          scoped = true;
          expect_arg = chars.peek().is_none();
          break;
        }
        if matches!(letter, 't' | 'U') {
          other_selection = true;
          expect_arg = chars.peek().is_none();
          break;
        }
        if matches!(letter, 'O' | 'k' | 'o') {
          expect_arg = chars.peek().is_none();
          break;
        }
      }
      continue;
    };
    let mut chars = cluster.chars().peekable();
    while let Some(letter) = chars.next() {
      if letter == 'N' {
        deselected = true;
      }
      if matches!(letter, 'A' | 'a' | 'd' | 'e' | 'r' | 'x' | 'C' | 'G' | 'U' | 'g' | 's' | 't' | 'u') {
        other_selection = true;
      }
      if matches!(letter, 'p' | 'q') {
        scoped = true;
        expect_arg = chars.peek().is_none();
        break;
      }
      if PS_ARGUMENT_OPTIONS.contains(&letter) {
        expect_arg = chars.peek().is_none();
        break;
      }
    }
  }
  scoped && !deselected && !other_selection
}

/// The short `ps` options whose argument is the rest of their cluster or the next word. Reading through one keeps
/// output-format text such as `-opid` from looking like the `-p` process selection.
const PS_ARGUMENT_OPTIONS: &[char] = &['C', 'D', 'G', 'O', 'U', 'g', 'k', 'o', 't', 'u'];

/// The long `ps` options that take a separate argument word when written without `=`.
const PS_LONG_ARGUMENT_OPTIONS: &[&str] = &[
  "Group",
  "User",
  "cgroup",
  "cols",
  "columns",
  "format",
  "group",
  "help",
  "lines",
  "pid",
  "ppid",
  "quick-pid",
  "rows",
  "sid",
  "sort",
  "tty",
  "user",
  "width",
];

/// Whether a `pkill` or `pgrep` selection carries a scope option before `--`.
fn scoped(args: &[String]) -> bool {
  let mut expect_arg = false;
  for arg in args {
    if expect_arg {
      expect_arg = false;
      continue;
    }
    if arg == "--" {
      break;
    }
    match classify_option(arg) {
      OptionKind::Scope => return true,
      OptionKind::TakesNextArg => expect_arg = true,
      OptionKind::Other => {}
    }
  }
  false
}

fn classify_option(text: &str) -> OptionKind {
  if let Some(long) = text.strip_prefix("--") {
    let (name, has_value) = long.split_once('=').map_or((long, false), |(name, _)| (name, true));
    if matches!(name, "cgroup" | "parent" | "pgroup" | "session") {
      return OptionKind::Scope;
    }
    if !has_value && LONG_ARGUMENT_OPTIONS.contains(&name) {
      return OptionKind::TakesNextArg;
    }
    return OptionKind::Other;
  }
  let Some(cluster) = text.strip_prefix('-') else {
    return OptionKind::Other;
  };
  if cluster.is_empty() || is_signal_name(cluster) {
    return OptionKind::Other;
  }
  let mut chars = cluster.chars();
  while let Some(letter) = chars.next() {
    match letter {
      'P' | 'g' | 's' => return OptionKind::Scope,
      letter if ARGUMENT_OPTIONS.contains(&letter) => {
        return if chars.as_str().is_empty() { OptionKind::TakesNextArg } else { OptionKind::Other };
      }
      _ => {}
    }
  }
  OptionKind::Other
}

fn is_signal_name(name: &str) -> bool {
  let upper = name.to_ascii_uppercase();
  SIGNAL_NAMES.contains(&upper.strip_prefix("SIG").unwrap_or(upper.as_str()))
}

#[cfg(test)]
mod tests {
  use std::io::Cursor;

  use serde_json::{Value, json};

  use super::*;

  fn run_input(input: &str) -> (Result<(), CliExit>, Vec<u8>) {
    let mut output = Vec::new();
    let result = run(Cursor::new(input.as_bytes()), &mut output);
    (result, output)
  }

  #[test]
  fn refuses_name_based_kills_without_a_scope() {
    for command in [
      "pkill -f x",
      "pkill -x flock",
      "killall node",
      "pgrep -f x | xargs kill",
      "kill $(pgrep -f x)",
      "pkill -f 'sleep -s 60'",
      "case $x in a) pkill -f x;; esac",
      "pkill -f -- -s",
      "pkill -u -s x",
      "pkill --signal -P x",
      "pkill -STOP -f x",
      "killall -g node",
      "x=$(( 1 << 2 ))\npkill -f foo",
      "echo $(( $(pkill -f foo) + 1 ))",
      "echo $((pkill -f foo); (echo bar))",
    ] {
      assert!(refuses(command), "{command}");
    }
  }

  #[test]
  fn refuses_name_based_kills_in_case_arms_to_preserve_fail_closed_parsing() {
    assert!(refuses("case $x in a) pkill -P $$ -f x;; esac"));
  }

  /// A word that only contains the letters `ps`, such as the `https` of a URL, does not name `ps`, so a command with
  /// a dynamic command word and no `ps` word passes as it did before `ps` was guarded.
  #[test]
  fn passes_commands_whose_words_only_contain_the_letters_ps() {
    let fetch = r#""$BIN" fetch https://example.com/api"#;
    let pipe = r#"curl -s https://example.com/api | "$JQ" .ok && echo steps"#;
    for command in [fetch, pipe] {
      assert!(!refuses(command), "{command}");
    }
  }

  /// A process-table scan can feed `kill` a pid list without naming `pkill`, so only the scan rule refuses it.
  #[test]
  fn refuses_a_process_table_scan_that_feeds_a_kill() {
    let awk_scan = r#"descendants=$(ps -eo pid,ppid | awk -v root=1234 'BEGIN{p[root]=1} {if(p[$2]){p[$1]=1}} END{for(k in p) if(k!=root) print k}' | tr '\n' ' '); kill $descendants 1234 2>/dev/null"#;
    for command in [
      awk_scan,
      "pids=$(ps -eo pid=); kill $pids",
      "kill $(ps -eo pid=)",
      "ps -eo pid,ppid | awk '{print $1}' | xargs kill",
      "timeout 5 ps -eo pid=; kill $pids",
      "if ps aux | grep -q x; then kill $pids; fi",
    ] {
      assert!(refuses(command), "{command}");
    }
  }

  #[test]
  fn passes_scoped_process_table_reads_and_scans_without_a_kill() {
    for command in [
      "ps -p 123 -o stat=; kill 123",
      "children=$(ps --ppid 123 -o pid=); kill $children",
      "children=$(ps --pid=123 -o pid=); kill $children",
      "children=$(ps p 123 -o pid=); kill $children",
      "details=$(ps u -p 123); kill $details",
      "timeout 5 ps --pid=123 -o pid=; kill 123",
      "ps -eo pid,ppid | awk '{print $1}' | head",
      "echo 'ps -eo pid,ppid; kill $descendants'",
      "echo steps; kill 123",
    ] {
      assert!(!refuses(command), "{command}");
    }
  }

  #[test]
  fn output_format_text_is_not_a_ps_pid_scope() {
    assert!(refuses("ps -opid; kill $pids"));
    assert!(refuses("ps opid; kill $pids"));
    assert!(refuses("pids=$(ps k pid -o pid=); kill $pids"));
    assert!(refuses("pids=$(ps -s -o pid=); kill $pids"));
    assert!(refuses("pids=$(ps -s 123 -o pid=); kill $pids"));
    assert!(refuses("ps -N -p 123 -o pid=; kill $pids"));
  }

  #[test]
  fn another_ps_selection_does_not_keep_the_explicit_pid_scope() {
    for command in [
      "pids=$(ps -e -p 123 -o pid=); kill $pids",
      "pids=$(ps aux -p 123); kill $pids",
      "pids=$(ps xu -p 123); kill $pids",
      "pids=$(ps Uroot -p 123); kill $pids",
      "pids=$(ps t pts/0 -p 123); kill $pids",
      "pids=$(ps -u root -p 123 -o pid=); kill $pids",
    ] {
      assert!(refuses(command), "{command}");
    }
  }

  #[test]
  fn passes_kills_by_pid_and_scoped_matches() {
    for command in [
      "kill 12345",
      "kill -- -4321",
      "pkill -P $$ -f x",
      r#"pkill -P"$$" -f x"#,
      "pkill -g 4321 x",
      "pkill --cgroup /x y",
      r#"pkill --cgroup="/x" y"#,
      r#"pkill --cgroup="$CG" y"#,
      "pgrep -P $$ -f x | xargs kill",
      "pkill -STOP -P 5 x",
      "pkill -u me -s 7 x",
      "sleep 5 & kill $!",
    ] {
      assert!(!refuses(command), "{command}");
    }
  }

  #[test]
  fn passes_names_that_only_appear_as_text() {
    for command in [
      r#"echo "pkill -f x""#,
      "grep -rn 'killall' docs",
      r#"echo "pgrep -f x | xargs kill""#,
      "git commit -m 'stop pkill use'",
      "cat <<'EOF'\npkill -f x\nEOF",
      "command -v pkill",
      "command -V killall",
      "x=$(( 1 << 2 ))\necho pkill",
    ] {
      assert!(!refuses(command), "{command}");
    }
  }

  #[test]
  fn refuses_the_same_kills_behind_a_wrapper_a_shell_or_eval() {
    for command in [
      "timeout 5 pkill -f x",
      "sudo -u root pkill -f x",
      "bash -c 'pkill -f x'",
      r#"eval "killall node""#,
      "echo x; (pkill -f y)",
      "if pgrep -f x; then kill $p; fi",
      "x=pkill; $x -f y",
      "cat <<EOF\n$(pkill -f x)\nEOF",
      "pkill -f 'unterminated",
    ] {
      assert!(refuses(command), "{command}");
    }
  }

  #[test]
  fn a_redirection_does_not_hide_the_command() {
    assert!(refuses("2>/dev/null pkill -f x"));
    assert!(!refuses("pkill -P $$ -f x 2>/dev/null"));
  }

  #[test]
  fn hook_refuses_a_pkill_with_a_deny_decision() {
    let (result, output) = run_input(r#"{"tool_name":"Bash","tool_input":{"command":"pkill -f x"}}"#);
    result.unwrap();
    let actual: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(actual["hookSpecificOutput"]["permissionDecision"], json!("deny"));
    assert_eq!(actual["hookSpecificOutput"]["hookEventName"], json!("PreToolUse"));
  }

  /// The production server runs as charliebot-prod and trial servers as charliebot-server; a name kill of either is
  /// refused, in each form that reaches every process of the user.
  #[test]
  fn hook_refuses_name_kills_of_the_production_and_default_server_names() {
    for name in ["charliebot-prod", "charliebot-server"] {
      for command in [
        format!(r#"pkill -f "{name}""#),
        format!("pkill {name}"),
        format!("killall {name}"),
        format!("kill $(pgrep -f {name})"),
      ] {
        let input = json!({"tool_name": "Bash", "tool_input": {"command": command}}).to_string();
        let (result, output) = run_input(&input);
        result.unwrap();
        let actual: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(actual["hookSpecificOutput"]["permissionDecision"], json!("deny"), "{command}");
      }
    }
  }

  #[test]
  fn hook_refuses_a_devin_exec_pkill_and_passes_a_scoped_match() {
    let (result, output) = run_input(
      r#"{"hook_event_name":"PreToolUse","tool_name":"exec","tool_input":{"command":"pkill -f \"charliebot-server\""}}"#,
    );
    result.unwrap();
    let actual: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(actual["hookSpecificOutput"]["permissionDecision"], json!("deny"));
    assert_eq!(actual["hookSpecificOutput"]["hookEventName"], json!("PreToolUse"));

    let awk_scan = r#"descendants=$(ps -eo pid,ppid | awk -v root=1234 'BEGIN{p[root]=1} {if(p[$2]){p[$1]=1}} END{for(k in p) if(k!=root) print k}'); kill $descendants 1234"#;
    let input = json!({"tool_name": "exec", "tool_input": {"command": awk_scan}}).to_string();
    let (result, output) = run_input(&input);
    result.unwrap();
    let actual: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(actual["hookSpecificOutput"]["permissionDecision"], json!("deny"));

    let (result, output) = run_input(r#"{"tool_name":"exec","tool_input":{"command":"pkill -P $$ -f example"}}"#);
    result.unwrap();
    assert!(output.is_empty());
  }

  #[test]
  fn hook_passes_a_scoped_match_and_other_tools() {
    let (result, output) = run_input(r#"{"tool_name":"Bash","tool_input":{"command":"pkill -P $$ -f x"}}"#);
    result.unwrap();
    assert!(output.is_empty());
    let (result, output) = run_input(r#"{"tool_name":"Read","tool_input":{}}"#);
    result.unwrap();
    assert!(output.is_empty());
  }
}
