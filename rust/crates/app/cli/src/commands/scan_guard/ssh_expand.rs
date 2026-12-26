//! The ssh expansion guard: refuses an `ssh` call whose remote command words or unquoted heredoc body expands locally.
//!
//! Inside double quotes the local shell expands `$VAR`, `${...}`, `$(...)` and backticks before `ssh` runs, so the
//! remote command differs from the text the guard read — and a backtick or `$(...)` runs locally at all. A
//! single-quoted payload reaches the remote shell literally and expands there, which the guard's remote reading
//! already models; an escaped `\$` inside double quotes is literal too. The lexer records expansions per word and
//! attached heredoc (`Command::expansions` and `Command::heredoc_expansions`), so this guard reads those marks before
//! the shell runs.

use charliebot_core::ssh::SSH_PROGRAM;

use crate::commands::shell_lexer::{self, Command};

use super::command::{self as words, base_name, ssh_call};
use super::tmp_env::option_texts;

/// The refusal for an ssh call whose remote payload expands locally, or `None` when every ssh call's payload is
/// literal. A command the guard cannot read is refused.
pub(super) fn refusal(command: &str) -> Option<String> {
  if !command.contains('"') && !command.contains("<<") {
    return None;
  }
  match check_text(command) {
    Ok(reason) => reason,
    Err(error) => {
      Some(format!("ssh_expand guard could not check this command, so it refuses it: {error}"))
    }
  }
}

fn refusal_text(word: &str, line: usize) -> String {
  let shown: String = word.chars().take(80).collect();
  format!(
    "line {line}: this ssh argument was double-quoted with an unescaped `$` or backtick ({shown}), so the local \
     shell expands it before ssh runs and the remote command differs from the text. Pass the remote command in \
     single quotes or send it through a single-quoted heredoc (`<<'EOF'`); if double quotes are required, escape each \
     `$` or backtick."
  )
}

fn heredoc_refusal_text(line: usize) -> String {
  format!(
    "line {line}: this ssh command has an unquoted heredoc body with an unescaped `$` or backtick, so the local shell \
     expands it before ssh runs. Quote the heredoc delimiter, for example `<<'EOF'`, to send the body literally."
  )
}

/// The refusal of the first ssh call in `text` whose remote payload expands locally.
fn check_text(text: &str) -> Result<Option<String>, String> {
  for command in shell_lexer::commands(text)? {
    if let Some(reason) = check_command(&command)? {
      return Ok(Some(reason));
    }
  }
  Ok(None)
}

/// The refusal of one simple command: its own ssh call, then the texts it nests — a `--` tail, `--cmd` and
/// `--command` options, a shell's `-c` text or `eval`, and a shell's stdin script.
fn check_command(command: &Command) -> Result<Option<String>, String> {
  let invocation = words::unwrap(&command.words)?;
  let argv = invocation.argv.as_slice();
  if argv.first().is_some_and(|word| base_name(word) == SSH_PROGRAM)
    && let Some(reason) = check_ssh(command)?
  {
    return Ok(Some(reason));
  }
  // The `--` tail is read off the command's own words, not the unwrapped argv, so each word keeps its expansion
  // mark: `parallel -- ssh host "p $X"` still refuses.
  if let Some(index) = command.words.iter().position(|word| word == "--")
    && index + 1 < command.words.len()
  {
    let tail = Command {
      words: command.words[index + 1..].to_vec(),
      expansions: command.expansions[index + 1..].to_vec(),
      redirects: Vec::new(),
      stdin: command.stdin.clone(),
      heredoc_expansions: command.heredoc_expansions,
      heredoc_body: command.heredoc_body.clone(),
      scope: command.scope.clone(),
      piped: command.piped,
      line: command.line,
    };
    if let Some(reason) = check_command(&tail)? {
      return Ok(Some(reason));
    }
  }
  let mut texts: Vec<String> = option_texts(argv).into_iter().map(str::to_string).collect();
  texts.extend(words::nested_text(argv));
  for text in texts {
    if let Some(reason) = check_text(&text)? {
      return Ok(Some(reason));
    }
  }
  match command.stdin.as_deref() {
    Some(script) if argv.first().is_some_and(|word| words::SHELLS.contains(&base_name(word))) => {
      check_text(script)
    }
    _ => Ok(None),
  }
}

/// The refusal of one ssh command's remote payload: the words after the destination that carry the expansion mark.
/// `ssh_call` reads the options and the destination off the words after the `ssh` name, so the remote words are the
/// suffix of that slice of the same length.
fn check_ssh(command: &Command) -> Result<Option<String>, String> {
  let Some(index) = command.words.iter().position(|word| base_name(word) == SSH_PROGRAM) else {
    return Ok(None);
  };
  let args = &command.words[index + 1..];
  let Some((_, remote)) = ssh_call(args)? else {
    return Ok(None);
  };
  if command.heredoc_expansions {
    return Ok(Some(heredoc_refusal_text(command.line)));
  }
  let payload = args.len() - remote.len();
  for (offset, word) in args[payload..].iter().enumerate() {
    if command.expansions.get(index + 1 + payload + offset) == Some(&true) {
      return Ok(Some(refusal_text(word, command.line)));
    }
  }
  Ok(None)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn refused(command: &str) -> bool {
    refusal(command).is_some()
  }

  #[test]
  fn double_quoted_payload_expansions_refuse() {
    assert!(refused("ssh host \"rm -rf $DIR/*\""));
    assert!(refused("ssh host \"echo `whoami`\""));
    assert!(refused("ssh host \"echo $(date)\""));
    assert!(refused("ssh host \"echo ${HOME}\""));
    assert!(refused("ssh host \"echo $$\""));
    assert!(refused("ssh host \"echo $1\""));
    assert!(refused("timeout 60 ssh -o BatchMode=yes host \"cd $D && run\""));
    assert!(refused("ssh host cmd1 \"p $X\""));
    assert!(refused("FOO=1 ssh host \"p $X\""));
    assert!(refused("s'sh' host \"p $X\""));
    assert!(refused("bash -c 'ssh host \"p $X\"'"));
    assert!(refused("ssh host \"say \\\"hi $X\\\"\""));
    assert!(refused("ssh host \"a$b\""));
    assert!(refused("parallel -- ssh host \"p $X\""));
  }

  #[test]
  fn literal_payloads_pass() {
    assert!(!refused("ssh host 'rm -rf $DIR/*'"));
    assert!(!refused("ssh host \"rm -rf \\$DIR/*\""));
    assert!(!refused("ssh host \"echo \\`whoami\\`\""));
    assert!(!refused("ssh host \"echo hello\""));
    assert!(!refused("ssh host \"cost is $ \""));
    assert!(!refused("ssh host cmd arg"));
    assert!(!refused("ssh -p 22 host 'ls $HOME'"));
    assert!(!refused("ssh host bash -s <<'EOF'\necho $HOME\nEOF"));
    assert!(!refused("ssh host bash -s <<\"EOF\"\necho $HOME\nEOF"));
    assert!(!refused("ssh host bash -s <<\\EOF\necho $HOME\nEOF"));
    assert!(!refused("ssh host bash -s <<EOF\necho hello\nEOF"));
    assert!(!refused("ssh host bash -s <<EOF\necho \\$HOME\nEOF"));
    assert!(!refused("ssh host bash -s <<EOF\necho \\`whoami\\`\nEOF"));
    assert!(!refused("cat <<EOF\necho $HOME `whoami`\nEOF"));
    assert!(!refused("echo \"ssh host \\\"p $X\\\"\""));
    assert!(!refused("parallel -- ssh host 'p $X'"));
    assert!(!refused("ls"));
  }

  #[test]
  fn unquoted_and_single_quoted_expansions_pass() {
    // The guard's scope is the double-quoted payload: an unquoted `$` or a single-quoted payload expands remotely or
    // is read as written.
    assert!(!refused("ssh host rm $DIR/x"));
    assert!(!refused("ssh host 'echo `whoami`'"));
  }

  #[test]
  fn expanding_ssh_heredocs_refuse() {
    assert!(refused("ssh host bash -s <<EOF\necho $HOME\nEOF"));
    assert!(refused("ssh host bash -s <<EOF\necho ${HOME}\nEOF"));
    assert!(refused("ssh host bash -s <<EOF\necho $(date)\nEOF"));
    assert!(refused("ssh host bash -s <<EOF\necho $$\nEOF"));
    assert!(refused("ssh host bash -s <<EOF\necho $1\nEOF"));
    assert!(refused("ssh host bash -s <<EOF\necho `whoami`\nEOF"));
    assert!(refused("ssh host bash -s <<EOF\necho '$HOME'\nEOF"));
    assert!(refused("ssh host bash -s <<-EOF\n\techo $HOME\n\tEOF"));
    assert!(!refused("ssh host bash -s <<EOF\necho $ and hello\nEOF"));
  }

  #[test]
  fn wrapped_and_nested_ssh_heredocs_refuse() {
    assert!(refused("timeout 60 ssh host bash -s <<EOF\necho $HOME\nEOF"));
    assert!(refused("parallel -- ssh host bash -s <<EOF\necho $(date)\nEOF"));
    assert!(refused("bash -c 'ssh host bash -s <<EOF\necho $HOME\nEOF'"));
  }
}
