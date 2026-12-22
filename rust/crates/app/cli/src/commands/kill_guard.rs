//! The `PreToolUse` hook that refuses a Bash command which ends processes by name or pattern, feeds a
//! process-table scan to `kill`, or kills a pid that can reach the user's service manager, for Claude Code, codex
//! and Devin.
//!
//! A name or pattern match reaches every process of the same user, so it can end other sessions' jobs and
//! watch triggers. The guard refuses `killall`, which has no scope. It refuses `pkill` unless a scope option
//! limits the match. It also refuses an unscoped `pgrep` or `ps` in a command that runs `kill`, because that
//! `kill` can receive the scan's matches. The scope options of `pkill` and `pgrep` are `-P`, `-g`, `-s` and
//! `--cgroup`; `ps` is scoped by `-p`/`--pid` or bare `p`, `-q`/`--quick-pid` or bare `q`, `--ppid`, or
//! `--sid`. A kill by PID or by process group names its target.
//!
//! A `kill` that can reach a process the agent did not start is refused too:
//!
//! - A command that reads a parent pid and runs a `kill`. The parent reads are `$PPID` and `${PPID}`, a `ps`
//!   output format with a `ppid` column, and `PPid` read from a `/proc/<pid>/status` file. An orphan's parent
//!   can be the user's service manager, so the pid can name it.
//! - A `kill` whose operand is `-1`, with or without a signal and with or without `--`: it signals every
//!   process of the user. `kill -1 <pid>` sends SIGHUP to one pid and passes.
//! - A `kill` whose operand is a literal pid whose `/proc/<pid>/cmdline` names `systemd --user`. A pid that
//!   is gone or cannot be read passes.
//!
//! A `kill` that sends no signal — `kill -0`, `kill -l`, or a signal of `0` or `EXIT` — is left alone by these
//! rules. The guard reads the Bash command text, so a kill inside a script file or another language's runtime
//! is not seen.
//!
//! The remote command of an `ssh` call is judged by the same rules, as a command of its own. A literal pid there names
//! a process of the remote host, so it is not looked up in `/proc`.
//!
//! A command that the reader cannot read is refused only when its text also holds a word that can end processes:
//! `pkill`, `killall`, or `kill` beside `ps` or `pgrep`. A command without such a word is judged by the calls the
//! reader can read, so a process listing passes, and so does a kill of a recorded pid beside a `case` or a
//! `"$python" x.py`.

use std::ffi::OsString;
use std::io::{Read, Write};

use charliebot_cli_common::exit::CliExit;
use charliebot_core::proc_identity::{process_dir, read_cmdline};

use super::hook_io::run_bash_guard;
use super::shell_commands::{Invocation, Killer, invocations, killer_named};
use super::shell_lexer::{Bodies, base_name, commands};

mod remote;

/// The command names whose presence sends a command to the reader. A command with none of them passes unread.
/// `ps` is matched as a whole word by `names_ps`, because a substring match would send every `https` to the reader.
const KILL_NAMES: [&str; 3] = ["pkill", "killall", "pgrep"];

/// The signal names that `pkill` and `pgrep` accept as an option, with or without the `SIG` prefix. Such an option
/// names the signal, so it is not a scope.
const SIGNAL_NAMES: &[&str] = &[
  "ABRT", "ALRM", "BUS", "CHLD", "CONT", "FPE", "HUP", "ILL", "INT", "IO", "IOT", "KILL", "PIPE",
  "POLL", "PROF", "PWR", "QUIT", "RTMAX", "RTMIN", "SEGV", "STKFLT", "STOP", "SYS", "TERM", "TRAP",
  "TSTP", "TTIN", "TTOU", "URG", "USR1", "USR2", "VTALRM", "WINCH", "XCPU", "XFSZ",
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
const DENY_REASON: &str = "Kill the PID you recorded instead: start the process, keep `pid=$!`, and run `kill \"$pid\"`. A `kill` of `-1` signals every process of the user, and a parent pid read at run time — `$PPID`, a `ps` `ppid` column, or `PPid` in `/proc/<pid>/status` — can name the user's service manager, because an orphan's parent can be the user's service manager. To match by name, scope `pkill` or `pgrep` with `-P <parent pid>`, `-g <process group>`, `-s <session id>` or `--cgroup <path>`; `killall` has no scope. Scope `ps` by `-p`, `-q`, `--ppid` or `--sid` when its output feeds a kill. An unscoped match also ends other sessions' jobs and watch triggers.";

/// Read one agent hook event and emit a deny decision when its Bash command ends processes by name or pattern.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  if !args.is_empty() {
    return Err(CliExit::usage("kill-guard takes no arguments"));
  }
  run(std::io::stdin().lock(), &mut std::io::stdout().lock())
}

fn run<R: Read, W: Write>(input: R, output: &mut W) -> Result<(), CliExit> {
  run_bash_guard(input, output, |_event, command| Ok(refuses(command).then_some(DENY_REASON)))
    .map_err(CliExit::error)
}

/// Whether a Bash command ends processes by name or pattern without a scope that limits them to the caller's
/// processes, or kills a pid that can reach the user's service manager, here or in the remote command of an `ssh`
/// call.
fn refuses(command: &str) -> bool {
  refuses_with_proc(command, proc_cmdline)
}

/// `refuses` with the `/proc/<pid>/cmdline` reader passed in, so the service-manager check is tested without a
/// live process table.
fn refuses_with_proc(command: &str, cmdline: impl Fn(u32) -> Option<String>) -> bool {
  let names_scan = holds_scan(command);
  if !names_scan && !names_kill(command) {
    return false;
  }
  // Whether the command is refused when the reader cannot read all of it.
  let unreadable_refused =
    command.contains("pkill") || command.contains("killall") || (names_scan && names_kill(command));
  let Ok(found) = invocations(command, Bodies::Data, &["ps"]) else {
    return unreadable_refused;
  };
  let mut scan_unscoped = false;
  let mut kill_seen = false;
  let mut kill_armed = false;
  let mut ps_ppid = false;
  let mut ssh_argument = false;
  for invocation in &found {
    let words = match invocation {
      Invocation::Call { words, .. } => words,
      Invocation::Dynamic if unreadable_refused => return true,
      Invocation::Dynamic => continue,
      Invocation::SshArgument => {
        ssh_argument = true;
        continue;
      }
    };
    let args = &words[1..];
    if base_name(&words[0]) == "ps" {
      scan_unscoped |= !ps_scoped(args);
      ps_ppid |= ps_outputs_ppid(args);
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
      Killer::Kill => {
        kill_seen = true;
        let kill = kill_args(args);
        kill_armed |= kill.armed;
        if kill.hits_all
          || (kill.armed && kill.pids.iter().any(|pid| is_user_systemd(cmdline(*pid))))
        {
          return true;
        }
      }
    }
  }
  // A local `kill` can take its pids from the output of an `ssh` call whose scan the local calls do not show.
  if (scan_unscoped && kill_seen) || (ssh_argument && kill_armed && names_scan) {
    return true;
  }
  if kill_armed && (ps_ppid || reads_parent_pid_text(command)) {
    return true;
  }
  // Behind a wrapper, a remote command whose own command name is unknown, such as `"$SCRIPT"`, is unreadable, and the
  // words of the whole text judge it.
  remote::remote_commands(command).iter().any(|remote| {
    // Behind a wrapper, a scan outside the remote command can give a remote `kill` its pids.
    refuses_with_proc(&remote.text, no_process)
      || (ssh_argument && unreadable_refused && remote::names_unknown_command(&remote.text))
      || (ssh_argument
        && names_scan
        && sends_kill(&remote.text)
        && (remote.expanded || !holds_scan(&remote.text)))
  })
}

/// Whether a text names a command that reads the process table.
fn holds_scan(text: &str) -> bool {
  names_ps(text) || KILL_NAMES.iter().any(|name| text.contains(name))
}

/// Whether a text holds a `kill` call that can send a signal.
fn sends_kill(text: &str) -> bool {
  invocations(text, Bodies::Data, &["ps"]).is_ok_and(|found| {
    found.iter().any(|invocation| {
      matches!(invocation, Invocation::Call { words, .. }
        if killer_named(&words[0]) == Some(Killer::Kill) && kill_args(&words[1..]).armed)
    })
  })
}

/// The `/proc` reader for a remote command, whose pids name no local process.
fn no_process(_pid: u32) -> Option<String> {
  None
}

/// The argument bytes of a process as text, `None` when the pid is gone or its cmdline cannot be read.
fn proc_cmdline(pid: u32) -> Option<String> {
  read_cmdline(&process_dir(pid)).ok().map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// Whether a `/proc/<pid>/cmdline` text names the user's service manager: `systemd` with a `--user` argument.
fn is_user_systemd(cmdline: Option<String>) -> bool {
  let Some(text) = cmdline else { return false };
  let mut args = text.split('\0').filter(|arg| !arg.is_empty());
  args.next().is_some_and(|program| base_name(program) == "systemd")
    && args.any(|arg| arg == "--user")
}

/// What one `kill` invocation can do, read from its arguments.
struct KillArgs {
  /// The call is not a signal query (`-l`) and its signal is not `0` or `EXIT`, so it can send a signal. A
  /// `kill` with no operand still counts: a wrapper such as `xargs` can give it operands the text does not show.
  armed: bool,
  /// The call targets pid `-1`: an operand `-1`, or a lone `-1` before `--` with no operand after it, which
  /// `kill` can read as the pid -1 that signals every process of the user.
  hits_all: bool,
  /// The literal pid operands.
  pids: Vec<u32>,
}

/// Reads the arguments of one `kill` call. The first `-` word before `--` is the signal, as `-9`, `-TERM`,
/// `-s KILL` or `-n 9`; every later word and every word after `--` is an operand. `kill -1 <pid>` keeps `-1`
/// as its signal, so it passes; `kill -1` alone has no operand that proves `-1` is the signal, so `-1` is also
/// read as the pid -1.
fn kill_args(args: &[String]) -> KillArgs {
  let mut operands: Vec<&str> = Vec::new();
  let mut signal_sends = true;
  let mut lists = false;
  let mut dash_one_signal = false;
  let mut signal_done = false;
  let mut after_ddash = false;
  let mut i = 0;
  while i < args.len() {
    let arg = args[i].as_str();
    i += 1;
    if after_ddash {
      operands.push(arg);
      continue;
    }
    if arg == "--" {
      after_ddash = true;
      continue;
    }
    if !signal_done {
      signal_done = true;
      if arg.starts_with('-') && arg != "-" {
        match arg {
          "-l" | "-L" | "--list" => lists = true,
          "-s" | "-n" => {
            if let Some(value) = args.get(i) {
              signal_sends &= !no_signal(value);
              i += 1;
            }
          }
          _ => {
            dash_one_signal = arg == "-1";
            signal_sends &= !no_signal(arg);
          }
        }
        continue;
      }
    }
    operands.push(arg);
  }
  let armed = !lists && signal_sends;
  let hits_all = armed && (operands.contains(&"-1") || (dash_one_signal && operands.is_empty()));
  let pids = operands
    .iter()
    .filter(|operand| !operand.is_empty() && operand.bytes().all(|byte| byte.is_ascii_digit()))
    .filter_map(|operand| operand.parse::<u32>().ok())
    .collect();
  KillArgs { armed, hits_all, pids }
}

/// Whether a kill signal word sends no signal: `0` or `EXIT`, with an optional sign and `SIG` prefix.
fn no_signal(text: &str) -> bool {
  let name = text.trim_start_matches('-').to_ascii_uppercase();
  let name = name.strip_prefix("SIG").unwrap_or(name.as_str());
  name == "EXIT" || (!name.is_empty() && name.bytes().all(|byte| byte == b'0'))
}

/// Whether the command text reads a parent pid outside a `ps` format: `$PPID` or `${PPID}`, or `PPid` read from
/// a `/proc/<pid>/status` file.
fn reads_parent_pid_text(command: &str) -> bool {
  let Ok(found) = commands(command) else {
    return true;
  };
  let mut status_path = false;
  let mut ppid_field = false;
  for simple in &found {
    for word in simple.words.iter().chain(simple.redirects.iter().map(|redirect| &redirect.target))
    {
      if reads_ppid_variable(word) {
        return true;
      }
      status_path |= is_proc_status_path(word);
      ppid_field |= word.contains("PPid");
    }
  }
  status_path && ppid_field
}

/// Whether a word reads `$PPID` or `${PPID...}`, not a longer name such as `$PPIDX`.
fn reads_ppid_variable(word: &str) -> bool {
  word.match_indices("PPID").any(|(at, _)| {
    let before = &word[..at];
    (before.ends_with('$') || before.ends_with("${") || before.ends_with("${!"))
      && !word[at + 4..].chars().next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
  })
}

/// Whether a word names a `/proc/<pid>/status` file, with anything between `proc` and `status`. The word can be a
/// whole command text, such as a shell's `-c` argument, so more text can follow the path.
fn is_proc_status_path(word: &str) -> bool {
  let Some(at) = word.find("proc/") else { return false };
  let rest = &word[at + "proc".len()..];
  rest.match_indices("/status").any(|(at, path)| {
    !rest[at + path.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
  })
}

/// Whether a `ps` invocation's output format selects the `ppid` column: an `-o`, bare `o`, `-O` or `--format`
/// argument that names it.
fn ps_outputs_ppid(args: &[String]) -> bool {
  let mut i = 0;
  while i < args.len() {
    let arg = args[i].as_str();
    i += 1;
    if arg == "--" {
      break;
    }
    if let Some(long) = arg.strip_prefix("--") {
      let (name, attached) =
        long.split_once('=').map_or((long, None), |(name, value)| (name, Some(value)));
      if name == "format" {
        let format = match attached {
          Some(value) => Some(value),
          None => {
            i += 1;
            args.get(i - 1).map(String::as_str)
          }
        };
        if format.is_some_and(format_names_ppid) {
          return true;
        }
      } else if attached.is_none() && PS_LONG_ARGUMENT_OPTIONS.contains(&name) {
        i += 1;
      }
      continue;
    }
    let is_dash = arg.starts_with('-') && arg.len() > 1;
    let cluster = if is_dash { &arg[1..] } else { arg };
    let mut chars = cluster.chars();
    while let Some(letter) = chars.next() {
      let rest = chars.as_str();
      let takes_next = rest.is_empty();
      if letter == 'o' || (is_dash && letter == 'O') {
        // Each takes the rest of its cluster, or the next word, as the output format.
        let format = if takes_next {
          i += 1;
          args.get(i - 1).map(String::as_str)
        } else {
          Some(rest)
        };
        if format.is_some_and(format_names_ppid) {
          return true;
        }
        break;
      }
      // A letter that takes an argument consumes the rest of its cluster, or the next word when it ends the
      // cluster, so a later letter is never read as an option.
      let takes_argument = if is_dash {
        matches!(letter, 'p' | 'q') || PS_ARGUMENT_OPTIONS.contains(&letter)
      } else {
        matches!(letter, 'p' | 'q' | 't' | 'U' | 'O' | 'k')
      };
      if takes_argument {
        if takes_next {
          i += 1;
        }
        break;
      }
    }
  }
  false
}

/// Whether a `ps` output format names the `ppid` column, as `pid,ppid` or `ppid=` does, case-insensitively.
fn format_names_ppid(format: &str) -> bool {
  let lower = format.to_ascii_lowercase();
  lower.match_indices("ppid").any(|(at, _)| {
    !lower[..at].chars().next_back().is_some_and(|c| c.is_ascii_alphabetic())
      && !lower[at + 4..].chars().next().is_some_and(|c| c.is_ascii_alphabetic())
  })
}

/// Whether a command has a word whose base name is `ps`. A word that only contains the letters, such as the `https`
/// of a URL, does not name `ps`.
fn names_ps(command: &str) -> bool {
  names_command(command, "ps")
}

/// Whether a command has a word whose base name is `kill`.
fn names_kill(command: &str) -> bool {
  names_command(command, "kill")
}

/// Whether a command has a word whose base name is `name`. A word that only contains the letters, such as the
/// `https` of a URL, does not name it.
fn names_command(command: &str, name: &str) -> bool {
  let is_separator = |c: char| c.is_whitespace() || ";&|()<>`\"'$={}".contains(c);
  command.split(is_separator).any(|word| base_name(word) == name)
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
      if matches!(
        letter,
        'A' | 'a' | 'd' | 'e' | 'r' | 'x' | 'C' | 'G' | 'U' | 'g' | 's' | 't' | 'u'
      ) {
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
        return if chars.as_str().is_empty() {
          OptionKind::TakesNextArg
        } else {
          OptionKind::Other
        };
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

  /// `refuses` with a `/proc` reader that finds no process, so a literal pid passes as a gone one does and no
  /// test reads the live process table.
  fn refuses(command: &str) -> bool {
    refuses_with_proc(command, |_| None)
  }

  /// Writes each `@` as `-`, so that a test source holds no form that `charliebot kill-check` refuses.
  fn fixture(template: &str) -> String {
    template.replace('@', "-")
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

  /// A parent-pid read plus a `kill` is refused: an orphan's parent can be the user's service manager, so the
  /// pid can name it.
  #[test]
  fn refuses_a_kill_of_a_parent_pid_read_at_run_time() {
    for command in [
      "p=$(ps -o ppid= -p \"$x\"); kill \"$p\"",
      "kill $PPID",
      "kill ${PPID}",
      "kill ${PPID:-1}",
      "p=$PPID; kill $p",
      "ppid=$(awk '/PPid/{print $2}' /proc/$x/status); kill $ppid",
      "grep PPid /proc/1/status; kill 5",
      "ps -o pid,ppid -p 1 | awk '{print $2}' | xargs kill",
      "ps --format=ppid -p 1 | xargs kill",
      "ps -eo user,ppid | awk '{print $2}' | xargs kill",
      "ps u -o ppid | xargs kill",
      "ps o ppid= -p 1 | xargs kill",
      "ps -O ppid -p 1 | xargs kill",
      "bash -c 'p=$PPID; kill $p'",
      "eval 'p=$PPID; kill $p'",
      "kill $PPID; sleep 1",
      "bash -c 'p=$(grep PPid /proc/5/status); kill $p'",
      "eval 'grep PPid /proc/5/status; kill 5'",
    ] {
      assert!(refuses(command), "{command}");
    }
  }

  /// A parent-pid read with no `kill`, and a `kill` that sends no signal, pass.
  #[test]
  fn passes_a_parent_pid_read_without_a_kill_and_a_kill_that_sends_no_signal() {
    for command in [
      "p=$PPID; echo $p",
      "echo $PPID; ps -p 1 -o pid=",
      "awk '/PPid/{print $2}' /proc/1/status",
      "cat /proc/1/status; kill 5",
      "ps -o pid= -p 123; kill $x",
      "ps --ppid 123 -o pid=; kill $children",
      "p=$PPID; kill -0 $p",
      "p=$PPID; kill -l",
      "kill -0 $PPID",
      "p=$PPIDX; kill $p",
    ] {
      assert!(!refuses(command), "{command}");
    }
  }

  /// A command that names only `kill` keeps passing beside a command word or syntax the reader cannot resolve.
  #[test]
  fn passes_a_kill_of_a_recorded_pid_beside_an_unreadable_command() {
    for command in [
      "\"$VENV/bin/python\" x.py & pid=$!; kill \"$pid\"",
      "nohup \"$BIN\" & pid=$!; kill $pid",
      "case $1 in stop) kill \"$pid\" ;; esac",
      "echo ) ; kill 5",
    ] {
      assert!(!refuses(command), "{command}");
    }
    assert!(refuses(&fixture("\"$BIN\" & kill @9 @1")));
  }

  /// A `kill` whose target is `-1` signals every process of the user, with or without a signal and with or
  /// without `--`.
  #[test]
  fn refuses_a_kill_of_every_process_of_the_user() {
    for command in [
      "kill @1",
      "kill @9 @1",
      "kill @@ @1",
      "kill @s KILL @1",
      "kill @TERM @@ @1",
      "kill @1 @@",
      "kill @1 @1",
      "kill @n 9 @@ @1",
      "xargs kill @1",
    ] {
      assert!(refuses(&fixture(command)), "{command}");
    }
  }

  /// `kill -1 <pid>` sends SIGHUP to one pid, a process-group kill names its group, and a `kill` that sends no
  /// signal is left alone.
  #[test]
  fn passes_a_kill_of_one_pid_a_group_or_no_signal() {
    for command in [
      "kill @1 12345",
      "kill @1 $$",
      "kill @@ @4321",
      "kill @9 @@ @4321",
      "kill @0 12345",
      "kill @0 @1",
      "kill @s 0 @1",
      "kill @l",
      "kill @l 9",
      "kill @EXIT 123",
    ] {
      assert!(!refuses(&fixture(command)), "{command}");
    }
  }

  /// A literal pid whose `/proc/<pid>/cmdline` names `systemd --user` is refused.
  #[test]
  fn refuses_a_kill_of_the_user_service_manager() {
    let reader = |pid: u32| match pid {
      4321 => Some("/usr/lib/systemd/systemd\0--user\0".to_string()),
      _ => None,
    };
    for command in
      ["kill 4321", "kill -9 4321", "kill 1111 4321", "sudo kill -TERM 4321", "kill -s KILL 4321"]
    {
      assert!(refuses_with_proc(command, reader), "{command}");
    }
  }

  /// A pid that is gone or cannot be read, a pid that is not `systemd --user`, a non-literal target, a
  /// process-group target and a `kill` that sends no signal all pass.
  #[test]
  fn passes_a_kill_of_a_pid_that_is_gone_or_not_the_user_manager() {
    let reader = |pid: u32| match pid {
      4321 => Some("/usr/lib/systemd/systemd\0--user\0".to_string()),
      4322 => Some("systemd\0--system\0".to_string()),
      4323 => Some("/usr/bin/bash\0-c\0x".to_string()),
      _ => None,
    };
    for command in [
      "kill 4322",
      "kill 4323",
      "kill 9999",
      "kill -0 4321",
      "kill $pid",
      "kill -- -4321",
      "kill -0 -- -4321",
    ] {
      assert!(!refuses_with_proc(command, reader), "{command}");
    }
  }

  #[test]
  fn an_unreadable_command_is_refused_only_with_a_word_that_ends_processes() {
    assert!(!refuses("pgrep -x y; echo )"));
    assert!(!refuses("ps -e; timeout 5 \"$BIN\" x"));
    assert!(refuses("pgrep -x y | xargs kill; echo )"));
    assert!(refuses("timeout 5 \"$BIN\" x; ps -e | awk 1 | xargs kill"));
    assert!(refuses("echo ); killall node"));
  }

  #[test]
  fn hook_refuses_a_pkill_with_a_deny_decision() {
    let (result, output) =
      run_input(r#"{"tool_name":"Bash","tool_input":{"command":"pkill -f x"}}"#);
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

    let (result, output) =
      run_input(r#"{"tool_name":"exec","tool_input":{"command":"pkill -P $$ -f example"}}"#);
    result.unwrap();
    assert!(output.is_empty());
  }

  #[test]
  fn hook_passes_a_scoped_match_and_other_tools() {
    let (result, output) =
      run_input(r#"{"tool_name":"Bash","tool_input":{"command":"pkill -P $$ -f x"}}"#);
    result.unwrap();
    assert!(output.is_empty());
    let (result, output) = run_input(r#"{"tool_name":"Read","tool_input":{}}"#);
    result.unwrap();
    assert!(output.is_empty());
  }
}
