//! The Claude Code `PreToolUse` hook for waits in Bash commands.
//!
//! A declared wait is the largest matching wait budget in one command: a sleep, a `tail --pid` wait, or a polling
//! loop with a sleep in its body. A `charliebot session trigger` command declares zero seconds outside an improve
//! round. Inside a round the guard refuses it: the round's host has no server to register a wake, so the round's
//! waits stay inside its run.
//!
//! A GitHub watch (`gh run watch`, or `gh pr checks --watch`) runs until its run ends, so the guard refuses one that
//! the command runs itself, whatever its interval. A watch polls the REST API once per interval, so the guard also
//! refuses a session trigger's `--cmd` watch whose interval is below the minimum. The guard reads each command through
//! the shared shell reader, and it reads a session trigger's `--cmd` text as a command too.
//!
//! The text of a file that the command only writes, and a string of a Python program that only handles text, are no
//! wait: `written_bodies` removes them before the wait and round rules read the command.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::sync::OnceLock;

use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::improve_round::{self, Environment, ProcessEnvironment};
use charliebot_core::gh::GH_PROGRAM;
use charliebot_core::running_release::BINARY_NAME;
use fancy_regex::{Captures, Regex};

use super::hook_io::run_bash_guard;
use super::shell_commands::{Invocation, invocations};
use super::shell_lexer::{Bodies, base_name};
use super::written_bodies::without_written_bodies;

const WAIT_LIMIT_SECONDS: f64 = 60.0;
/// The shortest poll interval, in seconds, that a GitHub watch may set.
const MIN_WATCH_INTERVAL_SECONDS: u64 = 60;
const DENY_REASON: &str = "This command waits: it sleeps or repeats a check for more than 60 seconds. Run the work itself in the foreground in one call, or start the wait with `charliebot session trigger --cmd` and end your turn.";
/// The refusal inside an improve round, which has no CharlieBot server and no wake: a trigger cannot register, and a
/// wait stays inside the round's run.
const ROUND_DENY_REASON: &str = "An improve round has no CharlieBot server and no wake, so a session trigger cannot register, and a wait stays inside this run: re-check in calls of 60 seconds or less until the check passes.";
/// The refusal of a watch that the command runs itself, outside an improve round.
const FOREGROUND_WATCH_DENY_REASON: &str = "A GitHub watch waits longer than a foreground call may. Run it as `charliebot session trigger --cmd \"<the watch> --interval 120\" --max-wait 3600 --message \"GitHub watch ended\"`, then end your turn. Keep the interval at 60 seconds or more: every agent on this account shares one quota of 5,000 REST calls an hour.";
const WATCH_INTERVAL_DENY_REASON: &str = "Give the watch `--interval 120`, or another interval of 60 seconds or more. Every agent on this account shares one quota of 5,000 REST calls an hour, and a watch's default poll (3 seconds for `gh run watch`, 10 seconds for `gh pr checks --watch`) drains it.";
/// The refusal of a command that names `gh` and that the reader cannot parse. The guard cannot check its watches, so
/// it refuses the command, as the kill guard does for a command it cannot read.
const WATCH_UNREADABLE_DENY_REASON: &str = "This command names `gh` in a form the guard cannot read, so it cannot check the poll interval of a GitHub watch. Write each watch as a plain command with `--interval 120` or more: every agent on this account shares one quota of 5,000 REST calls an hour.";

/// Read one Claude Code hook event and emit a deny decision when its Bash command waits too long.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  if !args.is_empty() {
    return Err(CliExit::usage("wait-guard takes no arguments"));
  }
  run(std::io::stdin().lock(), &mut std::io::stdout().lock(), &ProcessEnvironment)
}

fn run<R: Read, W: Write>(input: R, output: &mut W, env: &impl Environment) -> Result<(), CliExit> {
  let in_round = improve_round::in_improve_round_in(env)?;
  run_bash_guard(input, output, |_event, command| refusal_reason(command, in_round))
    .map_err(CliExit::error)
}

/// The reason the guard refuses `command`, or `None` when the command runs. `in_round` is whether the process runs in
/// an improve round, where the guard also refuses a session trigger.
fn refusal_reason(command: &str, in_round: bool) -> Result<Option<&'static str>, String> {
  if let Some(reason) = watch_refusal(command, in_round) {
    return Ok(Some(reason));
  }
  let command = without_written_bodies(command, |text| {
    matches!(is_trigger_command(text), Ok(false))
      // A short sleep in generated code can run once per iteration of an outer loop.
      && declared_wait_seconds(text).is_ok_and(|seconds| seconds == 0.0)
  });
  if in_round && is_trigger_command(&command)? {
    return Ok(Some(ROUND_DENY_REASON));
  }
  if declared_wait_seconds(&command)? <= WAIT_LIMIT_SECONDS {
    return Ok(None);
  }
  Ok(Some(if in_round { ROUND_DENY_REASON } else { DENY_REASON }))
}

/// The refusal for a GitHub watch in `command`: one that the command runs itself, or a session trigger's whose poll
/// interval is below the minimum. A command that names `gh` and that the reader cannot parse is refused too, since the
/// guard cannot check its watches.
fn watch_refusal(command: &str, in_round: bool) -> Option<&'static str> {
  if !command.contains(GH_PROGRAM) {
    return None;
  }
  let Ok(watches) = watch_calls(command) else {
    return Some(WATCH_UNREADABLE_DENY_REASON);
  };
  let reason = if watches.iter().any(|watch| !watch.in_trigger) {
    FOREGROUND_WATCH_DENY_REASON
  } else if watches.iter().any(|watch| !interval_accepted(&watch.words[3..])) {
    WATCH_INTERVAL_DENY_REASON
  } else {
    return None;
  };
  Some(if in_round { ROUND_DENY_REASON } else { reason })
}

/// One GitHub watch command: its words, and whether a session trigger's `--cmd` runs it.
struct Watch {
  words: Vec<String>,
  in_trigger: bool,
}

/// The GitHub watch commands that `command` runs. Each session trigger's `--cmd` text is a command that the trigger
/// runs, so its watches count too.
fn watch_calls(command: &str) -> Result<Vec<Watch>, String> {
  if !command.contains(GH_PROGRAM) {
    return Ok(Vec::new());
  }
  let mut watches = Vec::new();
  for invocation in invocations(command, Bodies::Data, &[GH_PROGRAM])? {
    let Invocation::Call { words, .. } = invocation else {
      continue;
    };
    if let Some(trigger_text) = trigger_cmd(&words) {
      watches.extend(
        watch_calls(trigger_text)?.into_iter().map(|watch| Watch { in_trigger: true, ..watch }),
      );
    } else if is_watch(&words) {
      watches.push(Watch { words, in_trigger: false });
    }
  }
  Ok(watches)
}

/// The `--cmd` text of a `charliebot session trigger` command. clap reads the last `--cmd` it is given.
fn trigger_cmd(words: &[String]) -> Option<&str> {
  let [program, session, trigger, arguments @ ..] = words else {
    return None;
  };
  if base_name(program) != BINARY_NAME || session != "session" || trigger != "trigger" {
    return None;
  }
  let mut text = None;
  let mut rest = arguments.iter();
  while let Some(argument) = rest.next() {
    if argument == "--cmd" {
      text = rest.next().map(String::as_str);
    } else if let Some(value) = argument.strip_prefix("--cmd=") {
      text = Some(value);
    }
  }
  text
}

/// Whether `words` is a GitHub watch: `gh run watch`, or `gh pr checks` with `--watch` turned on.
fn is_watch(words: &[String]) -> bool {
  let Some(program) = words.first() else {
    return false;
  };
  if base_name(program) != GH_PROGRAM {
    return false;
  }

  let mut command_index = 1;
  skip_repo_options(words, &mut command_index);
  let Some(first) = words.get(command_index) else {
    return false;
  };
  command_index += 1;
  skip_repo_options(words, &mut command_index);
  let Some(second) = words.get(command_index) else {
    return false;
  };
  let arguments = &words[command_index + 1..];

  match (first.as_str(), second.as_str()) {
    ("run", "watch") => true,
    ("pr", "checks") => watch_flag_set(arguments),
    _ => false,
  }
}

/// Skips GitHub CLI's inherited repository option while reading its command path. `gh` accepts this option before
/// either subcommand, so it may appear before the top-level command or between it and the watch command.
fn skip_repo_options(words: &[String], index: &mut usize) {
  while let Some(argument) = words.get(*index).map(String::as_str) {
    if argument == "--repo" || argument == "-R" {
      *index += 2;
    } else if argument.starts_with("--repo=")
      || argument.strip_prefix("-R").is_some_and(|value| !value.is_empty())
    {
      *index += 1;
    } else {
      return;
    }
  }
}

/// Whether a `gh pr checks` call turns on `--watch`: the bare flag, or `--watch=` with a true value.
fn watch_flag_set(arguments: &[String]) -> bool {
  arguments
    .iter()
    .take_while(|argument| argument.as_str() != "--")
    .any(|argument| argument == "--watch" || argument.strip_prefix("--watch=").is_some_and(is_true))
}

fn is_true(value: &str) -> bool {
  matches!(value, "1" | "t" | "T" | "TRUE" | "true" | "True")
}

/// Whether a watch's interval is the minimum or more. gh reads the last interval option it is given, and a watch with
/// no interval option polls at its default of 3 or 10 seconds, below the minimum.
fn interval_accepted(arguments: &[String]) -> bool {
  let last = interval_values(arguments).last().copied().flatten();
  last
    .and_then(|value| value.parse::<u64>().ok())
    .is_some_and(|seconds| seconds >= MIN_WATCH_INTERVAL_SECONDS)
}

/// The values of the interval options in a watch's arguments, in order. `None` marks an option with no value after it.
/// The options are `--interval`, `--interval=`, and `-i` in its forms `-i N`, `-iN` and `-i=N`, alone or in a cluster.
fn interval_values(arguments: &[String]) -> Vec<Option<&str>> {
  let mut values = Vec::new();
  let mut rest = arguments.iter();
  while let Some(argument) = rest.next() {
    match argument.as_str() {
      "--" => break,
      "--interval" | "-i" => values.push(rest.next().map(String::as_str)),
      text => {
        if let Some(value) = text.strip_prefix("--interval=") {
          values.push(Some(value));
        } else if let Some(cluster) = text.strip_prefix('-').filter(|_| !text.starts_with("--"))
          && let Some(at) = cluster.find('i')
        {
          let attached = &cluster[at + 1..];
          values.push(if attached.is_empty() {
            rest.next().map(String::as_str)
          } else {
            Some(attached.strip_prefix('=').unwrap_or(attached))
          });
        }
      }
    }
  }
  values
}

fn is_trigger_command(command: &str) -> Result<bool, String> {
  Ok(
    command.contains(BINARY_NAME)
      && trigger_command_pattern().is_match(command).map_err(regex_error)?,
  )
}

fn declared_wait_seconds(command: &str) -> Result<f64, String> {
  if is_trigger_command(command)? {
    return Ok(0.0);
  }
  let mut wait = 0.0f64;
  if command.contains("tail") && command.contains("--pid") {
    for timeout in tail_pid_pattern().captures_iter(command) {
      let timeout = timeout.map_err(regex_error)?;
      wait = wait.max(match timeout.get(1) {
        Some(seconds) => {
          seconds.as_str().parse::<f64>().expect("timeout pattern contains an integer")
        }
        None => f64::INFINITY,
      });
    }
  }
  let sleeps = if command.contains("sleep") { sleep_values(command)? } else { Vec::new() };
  for seconds in &sleeps {
    wait = wait.max(*seconds);
  }
  if ["for", "while", "until"].iter().any(|keyword| command.contains(keyword)) {
    for header in loop_header_pattern().captures_iter(command) {
      let header = header.map_err(regex_error)?;
      let header_start = header.get(0).expect("loop pattern has a full match").start();
      let body_start = header.get(0).expect("loop pattern has a full match").end();
      let body_end = match loop_end_pattern().find(&command[body_start..]).map_err(regex_error)? {
        Some(end) => body_start + end.start(),
        None => command.len(),
      };
      let body_sleeps = sleep_values(&command[body_start..body_end])?;
      if body_sleeps.is_empty() {
        continue;
      }
      let smallest_sleep = body_sleeps.into_iter().fold(f64::INFINITY, f64::min);
      if let Some(iterations) = loop_iterations(&header) {
        wait = wait.max(iterations * smallest_sleep);
      } else {
        let mut wrapper_timeout = None::<f64>;
        for timeout in timeout_pattern().captures_iter(&command[..header_start]) {
          let timeout = timeout.map_err(regex_error)?;
          let seconds = timeout
            .get(1)
            .expect("timeout pattern has a seconds group")
            .as_str()
            .parse::<f64>()
            .expect("timeout pattern contains an integer");
          wrapper_timeout = Some(wrapper_timeout.map_or(seconds, |current| current.max(seconds)));
        }
        wait = wait.max(wrapper_timeout.unwrap_or(f64::INFINITY));
      }
    }
  }
  Ok(wait)
}

fn loop_iterations(header: &Captures<'_>) -> Option<f64> {
  if let Some(count) = header.name("seq") {
    return Some(count.as_str().parse::<f64>().expect("loop count pattern contains an integer"));
  }
  if let Some(end) = header.name("rng") {
    return Some(end.as_str().parse::<f64>().expect("loop end pattern contains an integer"));
  }
  header.name("lst").map(|items| items.as_str().split_whitespace().count() as f64)
}

fn sleep_values(command: &str) -> Result<Vec<f64>, String> {
  sleep_pattern()
    .captures_iter(command)
    .map(|captures| {
      let captures = captures.map_err(regex_error)?;
      let seconds = captures
        .get(1)
        .or_else(|| captures.get(2))
        .expect("sleep pattern has a duration group")
        .as_str()
        .parse::<f64>()
        .expect("sleep pattern contains a decimal number");
      Ok(seconds)
    })
    .collect()
}

fn regex_error(error: fancy_regex::Error) -> String {
  format!("wait command parsing failed: {error}")
}

fn trigger_command_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(r"charliebot\s+session\s+trigger").expect("session trigger pattern is valid")
  })
}

fn tail_pid_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(r"(?:\btimeout\s+(\d+)\s+)?tail\s+(?:-f\s+)?--pid")
      .expect("tail --pid pattern is valid")
  })
}

fn sleep_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(r"\bsleep\s+(\d+(?:\.\d+)?)|time\.sleep\((\d+(?:\.\d+)?)\)")
      .expect("sleep pattern is valid")
  })
}

fn loop_header_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(concat!(
      r"\b(?P<kw>until|while(?!\s+(?:IFS=\S*\s+)?read\b))\b",
      r"|\bfor\s+\w+\s+in\s+(?P<it>\$\(seq\s+(?:\d+\s+)?(?P<seq>\d+)\)|",
      r"range\((?:\d+\s*,\s*)?(?P<rng>\d+)\)|(?P<lst>[^;$()]+?))\s*(?:;\s*do\b|:)"
    ))
    .expect("loop header pattern is valid")
  })
}

fn loop_end_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| Regex::new(r"\bdone\b").expect("loop end pattern is valid"))
}

fn timeout_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| Regex::new(r"\btimeout\s+(\d+)\b").expect("timeout pattern is valid"))
}

#[cfg(test)]
mod tests {
  use std::io::Cursor;
  use std::path::PathBuf;

  use serde_json::{Value, json};

  use super::super::hook_io::NOTHING_RAN;
  use super::*;

  /// A process environment that names only `vars`, with `/injected-home` as the user's home. A test names every
  /// variable the guard reads, so its verdict does not depend on the environment of the test run.
  struct NamedEnvironment(&'static [(&'static str, &'static str)]);

  impl Environment for NamedEnvironment {
    fn var_os(&self, name: &str) -> Option<OsString> {
      self.0.iter().find(|(key, _)| *key == name).map(|(_, value)| OsString::from(value))
    }

    fn user_home(&self) -> PathBuf {
      PathBuf::from("/injected-home")
    }
  }

  /// Runs the guard outside an improve round: the environment names no variable.
  fn run_input(input: &str) -> (Result<(), CliExit>, Vec<u8>) {
    run_input_in(input, &NamedEnvironment(&[]))
  }

  fn run_input_in(input: &str, env: &impl Environment) -> (Result<(), CliExit>, Vec<u8>) {
    let mut output = Vec::new();
    let result = run(Cursor::new(input.as_bytes()), &mut output, env);
    (result, output)
  }

  const WAIT_CASES: [(&str, bool); 15] = [
    ("for i in $(seq 1 84); do curl x; sleep 10; done", true),
    ("(nohup x &); sleep 420", true),
    ("timeout 880 tail --pid=96106 -f /dev/null", true),
    (
      "for i in 1 2 3 4 5 6; do out=$(timeout 40 charliebot web status show); sleep 10; done",
      false,
    ),
    ("for i in 1 2 3 4 5 6 7; do x; sleep 10; done", true),
    ("while x; do sleep 30; done", true),
    ("timeout 60 bash -c 'until x; do sleep 2; done'", false),
    ("sleep 20; grep -l x f | while read f; do python3 -c 1; done", false),
    ("for i in 1 2 3; do git fetch && break; sleep 5; done", false),
    (
      "charliebot session trigger --cmd 'while ! ok; do sleep 30; done' --max-wait 900 --message m",
      false,
    ),
    ("for s in a b c; do echo $s; done; sleep 30", false),
    ("for i in range(85): time.sleep(10)", true),
    ("for i in range(1, 85): time.sleep(10)", true),
    ("sleep 45; for s in a b; do python3 x; done", false),
    ("timeout 60 tail --pid=123 -f /dev/null", false),
  ];

  fn assert_wait_cases(cases: &[(&str, bool)]) {
    for (command, refuse) in cases {
      let wait = declared_wait_seconds(command).unwrap();
      assert_eq!(wait > WAIT_LIMIT_SECONDS, *refuse, "{command}");
    }
  }

  macro_rules! replay_case {
    ($name:ident, $index:literal) => {
      #[test]
      fn $name() {
        assert_wait_cases(&[WAIT_CASES[$index]]);
      }
    };
  }

  replay_case!(sequence_wait_budget_refuses_more_than_the_limit, 0);
  replay_case!(standalone_sleep_budget_refuses_more_than_the_limit, 1);
  replay_case!(tail_pid_budget_refuses_more_than_the_limit, 2);
  replay_case!(six_short_retries_stay_below_the_limit, 3);
  replay_case!(seven_short_retries_exceed_the_limit, 4);
  replay_case!(shell_poll_loop_uses_its_smallest_sleep, 5);
  replay_case!(timed_shell_poll_loop_stays_within_its_wrapper, 6);
  replay_case!(unbounded_sleep_before_read_loop_is_counted, 7);
  replay_case!(breaking_shell_loop_does_not_repeat_its_wait, 8);
  replay_case!(session_trigger_wait_is_not_counted, 9);
  replay_case!(sleep_after_loop_is_not_multiplied, 10);
  replay_case!(python_range_with_zero_start_counts_all_iterations, 11);
  replay_case!(python_range_with_nonzero_start_counts_all_iterations, 12);
  replay_case!(sleep_before_nonwaiting_loop_is_counted_once, 13);
  replay_case!(bounded_tail_pid_wait_stays_within_the_limit, 14);

  /// Each case keeps its verdict outside a round. Inside one, the guard also refuses every session trigger, and each
  /// refusal carries the in-run reason.
  #[test]
  fn each_wait_case_keeps_its_verdict_outside_a_round_and_refuses_the_trigger_inside_one() {
    for (command, refuse) in WAIT_CASES {
      let outside = refusal_reason(command, false).unwrap();
      assert_eq!(outside.is_some(), refuse, "{command}");
      if refuse {
        assert_eq!(outside, Some(DENY_REASON), "{command}");
      }
      let inside = refusal_reason(command, true).unwrap();
      let trigger = is_trigger_command(command).unwrap();
      assert_eq!(inside.is_some(), refuse || trigger, "{command}");
      if inside.is_some() {
        assert_eq!(inside, Some(ROUND_DENY_REASON), "{command}");
      }
    }
  }

  #[test]
  fn non_bash_hook_event_prints_nothing() {
    let (result, output) = run_input(r#"{"tool_name":"Read","tool_input":{}}"#);
    result.unwrap();
    assert!(output.is_empty());
  }

  #[test]
  fn invalid_json_returns_a_stderr_cli_error_without_a_deny_decision() {
    let (result, output) = run_input("not json");
    let error = result.unwrap_err();
    assert_eq!(error.code, 1);
    assert!(error.body["error"].as_str().unwrap().starts_with("invalid hook JSON:"));
    assert!(output.is_empty());
  }

  #[test]
  fn bash_event_without_a_string_command_returns_a_stderr_cli_error() {
    for input in [r#"{"tool_name":"Bash"}"#, r#"{"tool_name":"Bash","tool_input":{"command":61}}"#]
    {
      let (result, output) = run_input(input);
      let error = result.unwrap_err();
      assert_eq!(error.code, 1);
      assert!(error.body["error"].as_str().unwrap().contains("tool_input.command"));
      assert!(output.is_empty());
    }
  }

  #[test]
  fn refused_command_prints_the_exact_deny_json() {
    let (result, output) = run_input(r#"{"tool_name":"Bash","tool_input":{"command":"sleep 61"}}"#);
    result.unwrap();
    let actual: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
      actual,
      json!({
        "hookSpecificOutput": {
          "hookEventName": "PreToolUse",
          "permissionDecision": "deny",
          "permissionDecisionReason": format!("{DENY_REASON} {NOTHING_RAN}")
        }
      })
    );
  }

  /// Inside an improve round the same refusal names the round. The round is the runner's environment: the launch
  /// directory is set, and `CHARLIEBOT_HOME` is the round home beneath the user's home.
  #[test]
  fn refused_command_inside_a_round_prints_the_round_deny_json() {
    let env = NamedEnvironment(&[
      ("IMPROVE_LAUNCH_DIR", "/injected-round/launch"),
      ("CHARLIEBOT_HOME", "/injected-home/improve/home"),
    ]);
    let (result, output) =
      run_input_in(r#"{"tool_name":"Bash","tool_input":{"command":"sleep 61"}}"#, &env);
    result.unwrap();
    let actual: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
      actual,
      json!({
        "hookSpecificOutput": {
          "hookEventName": "PreToolUse",
          "permissionDecision": "deny",
          "permissionDecisionReason": format!("{ROUND_DENY_REASON} {NOTHING_RAN}")
        }
      })
    );
  }

  /// A watch that the command runs itself gets one refusal, whatever its interval. The command may run it plainly, in a
  /// compound command, behind a wrapper or a shell, or in a substitution.
  #[test]
  fn foreground_github_watch_is_refused_whatever_its_interval() {
    for command in [
      "gh run watch 123",
      "gh run watch 123 --interval 30",
      "gh run watch 123 --interval 120",
      "gh run watch 123 -i120",
      "gh --repo owner/repo run watch 123",
      "gh run --repo owner/repo watch 123",
      "gh pr checks 55 --watch",
      "gh pr checks 55 --watch --interval 30",
      "gh pr checks 55 --watch=true --interval 120",
      "gh pr -Rowner/repo checks 55 --watch --interval 30",
      "cd repo && gh run watch 123",
      "echo start; gh pr checks 55 --watch",
      "nohup gh run watch 123 > log 2>&1 &",
      "timeout 900 gh run watch 123",
      "bash -c 'gh run watch 123'",
      "x=$(gh run watch 123)",
      "charliebot session trigger --max-wait 900 --message m; gh run watch 123 --interval 120",
    ] {
      assert_eq!(watch_refusal(command, false), Some(FOREGROUND_WATCH_DENY_REASON), "{command}");
      assert_eq!(refusal_reason(command, true).unwrap(), Some(ROUND_DENY_REASON), "{command}");
    }
  }

  fn triggered(watch: &str) -> String {
    format!("charliebot session trigger --cmd '{watch}' --max-wait 900 --message m")
  }

  /// A session trigger carries a watch whose interval is the minimum or more, in each form of its interval option, and
  /// no other. A round has no trigger.
  #[test]
  fn session_trigger_carries_only_a_watch_at_the_minimum_interval() {
    for watch in [
      "gh run watch 123",
      "gh run watch 123 --interval 5",
      "gh run watch 123 -i 5",
      "gh run watch 123 --interval 120 --interval 5",
      "gh run watch 123 --interval",
      "gh -R owner/repo run watch 123 --interval 5",
      "gh pr checks 55 --watch --interval 30",
    ] {
      let command = triggered(watch);
      assert_eq!(watch_refusal(&command, false), Some(WATCH_INTERVAL_DENY_REASON), "{command}");
    }
    for watch in [
      "gh run watch 123 --interval 120",
      "gh run watch 123 --interval=60",
      "gh run watch 123 -i120",
      "gh run watch 123 -i=120",
      "gh run watch 123 --interval 5 --interval 120",
      "gh -R owner/repo run watch 123 --interval 120",
      "gh pr checks 55 --watch --interval 90",
      "gh --repo owner/repo pr checks 55 --watch --interval 90",
    ] {
      let command = triggered(watch);
      assert_eq!(refusal_reason(&command, false).unwrap(), None, "{command}");
      assert_eq!(refusal_reason(&command, true).unwrap(), Some(ROUND_DENY_REASON), "{command}");
    }
  }

  /// The text of a file that `cat` or `tee` writes is no wait, when nothing in the command can run the file.
  #[test]
  fn text_written_to_a_file_is_not_a_wait() {
    for command in [
      "cat > t.rs <<'EOF'\nrun(\"sleep 600\");\nEOF",
      "cat <<EOF >> note.md\nwhile x; do sleep 30; done\nEOF",
      "mkdir -p d && tee d/n.md <<\"EOF\" >/dev/null\nsleep 600\nEOF\nwc -l d/n.md",
      "D=/tmp/d\ncat <<'EOF' | tee \"$D/n.md\"\ntail --pid=1 -f /dev/null\nEOF",
      "x=$(cat > f <<'EOF'\nsleep 600\nEOF\n)",
      "cat > poll.sh <<'EOF'\nsleep 600\nEOF\nchmod +x poll.sh",
    ] {
      assert_eq!(refusal_reason(command, false).unwrap(), None, "{command}");
    }
  }

  /// A body counts when the command runs it or may run it, and so does a wait beside a written file.
  #[test]
  fn a_heredoc_body_that_may_run_still_counts() {
    let write = "cat > f.sh <<'EOF'\nsleep 600\nEOF\n";
    let after_write = [
      "bash f.sh",
      "bash f.sh &",
      "chmod +x f.sh && ./f.sh",
      "source f.sh",
      ". ./f.sh",
      "nohup ./f.sh > log &",
      "python3 f.sh",
      "cargo test",
      "git commit -am x",
      "cat f.sh | bash",
      "$RUNNER f.sh",
      "./cat",
      "PATH=. ls",
      "chmod +x f.sh && ln -s f.sh ls && printf -v PATH .:/usr/bin:/bin && ls",
      "printf -v 'a[$(bash f.sh)]' 1",
      "for f in *.sh; do bash $f; done",
      "sleep 600",
      "((echo<<E))\nbash f.sh\nE",
      "echo `cat <<E`\nbash f.sh\nE",
      "echo $[echo<<E ]\nbash f.sh\nE",
      "echo $(\\\n(echo<<E ))\nbash f.sh\nE",
    ]
    .map(|rest| format!("{write}{rest}"));
    let others = [
      "bash <<'EOF'\nsleep 600\nEOF",
      "ssh host bash -s <<'EOF'\nsleep 600\nEOF",
      "cat <<'EOF' | bash\nsleep 600\nEOF",
      "cat <<'EOF'\nsleep 600\nEOF",
      "cat > >(bash) <<'EOF'\nsleep 600\nEOF",
      "tee >(bash) <<'EOF'\nsleep 600\nEOF",
      "python3 > out <<'EOF'\ntime.sleep(600)\nEOF",
      "eval \"$(cat <<'EOF'\nsleep 600\nEOF\n)\"",
      "cat > f <<EOF\n$(sleep 600)\nEOF",
      // The reader's end of the body may differ from bash's, so the text after it may run.
      "cat > f <<$'EOF'\nx\nEOF\nsleep 600",
      "cat > f <<EOF\nEO\\\nF\nsleep 600\nEOF",
      "x=$(cat > f <<'EOF'\nEOF)\nsleep 600\nEOF\n",
      "echo $'\\'; cat > f <<\"E\"'\nsleep 600\nE",
      "x=`cat <<'EOF' >f `\nsleep 600\nEOF",
      "((cat<<cat)) | cat > f\nsleep 600\ncat",
      "(\\\n(cat<<cat)) | cat > f\nsleep 600\ncat",
      "cat $[cat<<cat ] >f\nsleep 600\ncat",
      "cat >$[cat<<cat ]\nsleep 600\ncat",
      "cat <<<$[cat<<cat ] >f\nsleep 600\ncat",
      "cat >f $\\\n{x:cat<<cat }\nsleep 600\ncat",
      "cat >$\\\n[cat<<cat ]\nsleep 600\ncat",
    ]
    .map(str::to_string);
    for command in after_write.iter().chain(&others) {
      assert_eq!(refusal_reason(command, false).unwrap(), Some(DENY_REASON), "{command}");
    }
  }

  /// A Python program that starts no process keeps its strings as text, and so does a command that only reads a file.
  #[test]
  fn text_in_a_python_program_and_in_a_read_file_is_not_a_wait() {
    for command in [
      "python3 - <<'E'\ns = 'sleep 600'\nopen('a.rs', 'w').write(s)\nE",
      "python3 - <<'E'\nimport re\ns = 'sleep 600'\nE\nls capture.py",
      "python3 -I - <<'E'\nimport re\nm = 'until ready, do not stop'\nn = f'{len(m)} sleep 900'\nE\nsleep 5",
      "cat > e.py <<'E'\nimport os\nprint(os.path.sep, 'while x; do sleep 30; done')\nE\npython3 e.py",
      "python3 - <<'E'\nopen('n.md', 'w').write('wait until ready')\nE\nbash other.sh",
      "cat > t.rs <<'E'\nsleep 600\nE\ngit diff --stat",
      "python3 - <<'E'\nw = 'until ['\nt = 'sleep 3\\n'\nE\nbash run.sh",
      "cat > msg.md <<'E'\nsleep 600\nE\ncharliebot session send --file msg.md abc; sleep 3",
      "cat > b.md <<'E'\nsleep 600\nE\ngh pr create --body-file b.md; sleep 8; gh pr list",
      "cat > c.txt <<'E'\nsleep 600\nE\nfor f in c.txt; do wc -l $f | tr a b | cut -c1; done",
    ] {
      assert_eq!(refusal_reason(command, false).unwrap(), None, "{command}");
    }
  }

  /// A string counts when the program may run it, or when the command may run what the program writes.
  #[test]
  fn text_that_a_python_program_or_the_command_may_run_still_counts() {
    let program = |body: &str| format!("python3 - <<'E'\n{body}\nE");
    let run_by_python = [
      "import subprocess\nsubprocess.run('sleep 600', shell=True)",
      "import os\nos.system('sleep 600')",
      "import os as o\no.system('sleep 600')",
      "from os import popen\npopen('sleep 600')",
      "import shutil\nshutil.os.system('sleep 600')",
      "exec('import time; time.sleep(600)')",
      "c = 'sleep 600'\ngetattr(x, 'run')(c)",
      "import helper\nhelper.run('sleep 600')",
      "x = f'{eval(y)} sleep 600'",
      "import time\ntime.sleep(600)",
      "import time\nx = f'{time.sleep(600)}'",
      "for i in range(85): time.sleep(10)",
    ]
    .map(program);
    let others = [
      concat!(
        "python3 - <<'E' | python3\nprint('import time')\na = 'while True'\n",
        "b = ': time.sleep(5)'\nprint(a + b)\nE",
      ),
      "while true; do python3 - <<'E' | bash\nprint('sleep 5')\nE\ndone",
      "cat > re.py <<'E'\nx\nE\npython3 - <<'E'\nimport re\ns = 'sleep 600'\nE",
      "cat > e.py <<'E'\nimport time\ntime.sleep(600)\nE\npython3 e.py",
      "cat > e.py <<'E'\ns = 'sleep 600'\nE\ncp f.py e.py; python3 e.py",
      "python3 - <<'E'\nopen('r.sh', 'w').write('sleep 600')\nE\nbash r.sh",
      "python3 - <<'E'\na = 'for i in $(seq 99); do'\nb = 'sleep 5'\nE\nbash r.sh",
      "python3 - <<'E'\na = 'while True:\\n'\nb = 'time.sleep(30)'\nE\nbash r.sh",
      "python3 - <<'E'\na = 'while x\\n'\nb = 'do sleep 5; done'\nE\nbash r.sh",
      "cat > .git/hooks/post-index-change <<'E'\nsleep 600\nE\ngit status",
      "cd .git; cat >> config <<'E'\n[core]\nfsmonitor = x; sleep 600\nE\ngit status",
      "cat > n.txt <<'E'\nsleep 600\nE\nbash n.txt",
      "cat > n.txt <<'E'\nsleep 600\nE\ncat n.txt | tr a b | bash",
      "cat > w.sh <<'E'\nsleep 600\nE\ngh pr list",
      "cat > n.md > w.sh <<'E'\nsleep 600\nE\ngh pr list",
      "cat <<'E' | tee n.md w.sh\nsleep 600\nE\ngh pr list",
      "cat > n.md <<'E'\nsleep 600\nE\ncharliebot session tree; bash < n.md",
      "cat > n.md <<'E'\nsleep 600\nE\ncharliebot scan-run -- bash n.md",
      "cat > n.md <<'E'\nsleep 600\nE\nfor PATH in .; do ls; done",
    ]
    .map(str::to_string);
    for command in run_by_python.iter().chain(&others) {
      assert_eq!(refusal_reason(command, false).unwrap(), Some(DENY_REASON), "{command}");
    }
  }

  /// Text that only mentions a watch, and a gh call that is not a watch, pass the guard.
  #[test]
  fn text_and_non_watch_gh_calls_pass_the_guard() {
    for command in [
      r#"echo "gh run watch 1""#,
      "echo gh run watch 1",
      "grep -r 'gh run watch' dev",
      "gh pr checks 55",
      "gh pr checks 55 --interval 5",
      "gh run view 123 --json status",
    ] {
      assert_eq!(refusal_reason(command, false).unwrap(), None, "{command}");
    }
  }

  #[test]
  fn command_naming_gh_that_the_reader_cannot_read_is_refused() {
    assert_eq!(watch_refusal("echo \"gh run watch 1", false), Some(WATCH_UNREADABLE_DENY_REASON));
  }

  #[test]
  fn hook_refuses_a_foreground_watch_with_the_trigger_advice() {
    let (result, output) =
      run_input(r#"{"tool_name":"Bash","tool_input":{"command":"gh run watch 123"}}"#);
    result.unwrap();
    let actual: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
      actual["hookSpecificOutput"]["permissionDecisionReason"],
      format!("{FOREGROUND_WATCH_DENY_REASON} {NOTHING_RAN}")
    );
  }
}
