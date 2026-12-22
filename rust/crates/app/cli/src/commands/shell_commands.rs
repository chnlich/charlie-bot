//! Reads a shell command text into its command positions, for the kill guard, the kill-signal check and the wait guard.
//!
//! The lexer in `shell_lexer` reads the text into its simple commands. This module names the command positions among
//! them. A command word that holds a variable or a substitution has no known name, so it reads as `Invocation::Dynamic`.
//! Each command reads with the line its first word is on. A wrapper such as `sudo` or `timeout` runs the command named
//! by one of its arguments, so the caller names the commands it classifies, and the reader descends into a wrapper's
//! argument that names one. The text of a shell's `-c` argument and of `eval` is read as commands of its own.

use charliebot_core::ssh::SSH_PROGRAM;

use super::shell_lexer::{Bodies, SHELLS, SUBSTITUTION, WRAPPERS, base_name, command_start, lex};

/// The commands the readers classify.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Killer {
  Pkill,
  Pgrep,
  Killall,
  Kill,
}

/// One command position: a command with its words, or a command word whose name the reader cannot know.
#[derive(Debug)]
pub enum Invocation {
  Dynamic,
  /// A wrapper argument after `ssh` whose value the reader cannot know. It is text of the remote command, not the name
  /// of a command that the wrapper runs here.
  SshArgument,
  /// The command's words from its name on, and the line its first word is on. A wrapper that runs the command is not
  /// among them.
  Call {
    words: Vec<String>,
    line: usize,
  },
}

/// Every command position in a text: the commands at its top level, inside its substitutions and heredocs, and in the
/// text of a shell's `-c` argument or of `eval`. A wrapper argument that names one of `classified` is the command the
/// wrapper runs, so the position is that command's, and the wrapper itself is not a position. The text's first line is
/// line 1.
pub fn invocations(
  text: &str,
  bodies: Bodies,
  classified: &[&str],
) -> Result<Vec<Invocation>, String> {
  invocations_from(text, 1, bodies, classified)
}

/// `invocations` for a text whose first line is line `first_line` of its file, such as a shell's `-c` argument.
pub fn invocations_from(
  text: &str,
  first_line: usize,
  bodies: Bodies,
  classified: &[&str],
) -> Result<Vec<Invocation>, String> {
  let lexed = lex(text, first_line, bodies)?;
  // The old kill-guard reader refused `case` syntax as unparseable. Keep that fail-closed behavior while allowing
  // callers such as kill-check to inspect the commands that the shared reader can now parse inside each arm.
  let mut found = if lexed.saw_case { vec![Invocation::Dynamic] } else { Vec::new() };
  for command in &lexed.commands {
    call(&command.words, command.line, bodies, classified, &mut found)?;
  }
  Ok(found)
}

/// Classifies one simple command: its command word, and the command that a wrapper runs.
fn call(
  words: &[String],
  line: usize,
  bodies: Bodies,
  classified: &[&str],
  found: &mut Vec<Invocation>,
) -> Result<(), String> {
  let Some(start) = command_start(words) else {
    return Ok(());
  };
  let command = &words[start];
  if is_dynamic(command) {
    found.push(Invocation::Dynamic);
    return Ok(());
  }
  let name = base_name(command);
  let arguments = &words[start + 1..];
  if name == "eval" {
    found.extend(invocations_from(&arguments.join(" "), line, bodies, classified)?);
  } else if SHELLS.contains(&name) {
    if let Some(flag) = arguments.iter().position(|word| is_c_flag(word))
      && let Some(script) = arguments.get(flag + 1)
    {
      found.extend(invocations_from(script, line, bodies, classified)?);
    }
  } else if WRAPPERS.contains(&name) {
    if name == "command" && is_command_query(arguments) {
      return Ok(());
    }
    let mut after_ssh = false;
    for (offset, word) in arguments.iter().enumerate() {
      if is_dynamic(word) {
        found.push(if after_ssh { Invocation::SshArgument } else { Invocation::Dynamic });
        break;
      }
      after_ssh |= base_name(word) == SSH_PROGRAM;
      if is_classified(word, classified) {
        call(&arguments[offset..], line, bodies, classified, found)?;
        break;
      }
    }
  } else {
    found.push(Invocation::Call { words: words[start..].to_vec(), line });
  }
  Ok(())
}

fn is_command_query(arguments: &[String]) -> bool {
  for arg in arguments {
    if arg == "--" || !arg.starts_with('-') || arg == "-" {
      break;
    }
    if arg.chars().skip(1).any(|flag| matches!(flag, 'v' | 'V')) {
      return true;
    }
  }
  false
}

fn is_dynamic(text: &str) -> bool {
  text.contains(['$', SUBSTITUTION])
}

/// Whether a wrapper's argument names a command that the wrapper runs: one of the callers' `classified` names, a
/// killer, or a shell or `eval`, whose text is read as commands.
fn is_classified(text: &str, classified: &[&str]) -> bool {
  let name = base_name(text);
  killer_named(name).is_some()
    || classified.contains(&name)
    || name == "eval"
    || SHELLS.contains(&name)
}

fn is_c_flag(text: &str) -> bool {
  text.len() > 1 && text.starts_with('-') && !text.starts_with("--") && text.contains('c')
}

/// The killer that a command word names, if it names one.
pub fn killer_named(text: &str) -> Option<Killer> {
  match base_name(text) {
    "pkill" => Some(Killer::Pkill),
    "pgrep" => Some(Killer::Pgrep),
    "killall" => Some(Killer::Killall),
    "kill" => Some(Killer::Kill),
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn reads(text: &str) -> Result<Vec<Invocation>, String> {
    invocations(text, Bodies::Data, &[])
  }

  fn command_words(found: &[Invocation]) -> Vec<&str> {
    found
      .iter()
      .filter_map(|invocation| match invocation {
        Invocation::Call { words, .. } => words.first().map(String::as_str),
        Invocation::Dynamic | Invocation::SshArgument => None,
      })
      .collect()
  }

  #[test]
  fn a_parameter_expansion_pattern_reads_as_one_unit() {
    // The `)` in `${stat##*) }` belongs to the pattern, as bash reads it, so the next command still reads.
    let found = reads("rest=${stat##*) }\nread -r state <<<\"$rest\"\n").unwrap();
    assert_eq!(command_words(&found), ["read"]);
  }

  #[test]
  fn a_parameter_expansion_pattern_that_opens_a_parenthesis_reads() {
    let found = reads("x=$(echo ${var%(*})\n").unwrap();
    assert_eq!(command_words(&found), ["echo"]);
  }

  #[test]
  fn a_parameter_expansion_and_a_command_substitution_nest() {
    // The substitution runs inside the expansion, and an expansion's own `)` does not close the substitution around it.
    assert_eq!(command_words(&reads("echo ${a:-$(b)}\n").unwrap()), ["b", "echo"]);
    assert_eq!(command_words(&reads("echo $(echo ${a:-)})\n").unwrap()), ["echo", "echo"]);
  }

  #[test]
  fn a_parameter_expansion_nests_another_expansion() {
    let found = reads("echo ${a:-${b%)}}\n").unwrap();
    assert_eq!(command_words(&found), ["echo"]);
  }

  #[test]
  fn a_parameter_expansion_holds_a_quoted_parenthesis() {
    // The `)` in the quoted part of the expansion is part of the expansion, as it is in bash.
    let found = reads("echo \"${a:-\"x)\"}\"\n").unwrap();
    assert_eq!(command_words(&found), ["echo"]);
  }

  #[test]
  fn a_single_quoted_run_in_double_quotes_still_runs_its_substitution() {
    // In double quotes, in arithmetic and in an unquoted heredoc body, bash reads the `'` in an expansion as text, so
    // the `$(b)` between the quotes runs.
    assert_eq!(command_words(&reads("echo \"${a:-'$(b)'}\"\n").unwrap()), ["b", "echo"]);
    assert_eq!(command_words(&reads("echo $(( ${a:-'$(b)'} + 1 ))\n").unwrap()), ["b", "echo"]);
    assert_eq!(command_words(&reads("cat <<EOF\n${a:-'$(b)'}\nEOF\n").unwrap()), ["cat", "b"]);
  }

  #[test]
  fn a_single_quoted_run_outside_double_quotes_still_runs_its_substitution() {
    // Bash 5.2 runs the `$(b)` between the `'` of an unquoted expansion and of an unquoted arithmetic run, as it does in
    // double quotes. Only a `'` outside any expansion or arithmetic hides it.
    assert_eq!(command_words(&reads("echo ${a:-'$(b)'}\n").unwrap()), ["b", "echo"]);
    assert_eq!(command_words(&reads("echo $(( 1 + '$(b)' ))\n").unwrap()), ["b", "echo"]);
    assert_eq!(command_words(&reads("echo '$(b)'\n").unwrap()), ["echo"]);
  }

  #[test]
  fn an_unbalanced_parenthesis_outside_an_expansion_is_refused() {
    let error = reads("echo )\n").unwrap_err();
    assert!(error.contains("never opened"), "{error}");
  }

  #[test]
  fn an_unterminated_parameter_expansion_is_refused() {
    let error = reads("echo ${a:-x\n").unwrap_err();
    assert!(error.contains("before `}`"), "{error}");
  }
}
