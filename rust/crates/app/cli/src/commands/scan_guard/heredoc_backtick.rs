//! The heredoc backtick rule: refuses a command with a heredoc whose delimiter has no quoting and whose body holds an
//! unescaped backtick. The shell runs each backticked span of such a body as a command and puts its output there, so
//! prose that quotes code with backticks reaches its file with those words gone.
//!
//! The shell lexer decides which heredocs expand. This module adds the texts that a command hands to another shell: a
//! `-c` or `eval` text, a shell's stdin script, and the remote command and remote script of an `ssh` call.

use charliebot_core::ssh::SSH_PROGRAM;

use crate::commands::shell_lexer::backtick::backtick_heredoc;
use crate::commands::shell_lexer::{self, BacktickHeredoc};

use super::command::{self as words, SHELLS, base_name, ssh_call};

/// The refusal for `command`, or `None` when no heredoc it reads would run a backtick. A part that does not read holds
/// no finding here; the guard's other shell rules report it.
pub(super) fn refusal(command: &str) -> Option<String> {
  if !command.contains("<<") || !command.contains('`') {
    return None;
  }
  find(command).map(|heredoc| refusal_text(&heredoc))
}

fn refusal_text(heredoc: &BacktickHeredoc) -> String {
  let BacktickHeredoc { delimiter, strips_tabs } = heredoc;
  let operator = if *strips_tabs { "<<-" } else { "<<" };
  format!(
    "The heredoc `{operator}{delimiter}` has an unquoted delimiter and its body holds a backtick, so the shell would \
     run each backticked span as a command and replace it with that command's output, which deletes the words from the \
     text. Quote the delimiter, `{operator}'{delimiter}'`, to keep the body as written. A quoted body expands \
     nothing, so pass a value it needs another way (an environment variable the program reads, or a second command \
     that appends it). If the body is meant to run a substitution, keep the delimiter unquoted, write it as `$(...)` \
     and escape each literal backtick as \\`."
  )
}

/// The first backtick heredoc in `text` or in a text that `text` hands to another shell.
fn find(text: &str) -> Option<BacktickHeredoc> {
  let (found, commands) = backtick_heredoc(text);
  if found.is_some() {
    return found;
  }
  for command in commands {
    let Ok(invocation) = words::unwrap(&command.words) else {
      continue;
    };
    let argv = invocation.argv.as_slice();
    let Some(name) = argv.first().map(|word| base_name(word)) else {
      continue;
    };
    let mut texts: Vec<String> = words::nested_text(argv).into_iter().collect();
    let mut stdin_is_script = SHELLS.contains(&name);
    if name == SSH_PROGRAM
      && let Ok(Some((_, remote))) = ssh_call(&argv[1..])
    {
      let remote_text = remote.join(" ");
      // With no remote command, or a remote shell, ssh's stdin is a script; otherwise it is that command's data.
      stdin_is_script = remote.is_empty() || reads_script_from_stdin(&remote_text);
      texts.push(remote_text);
    }
    if stdin_is_script {
      texts.extend(command.stdin);
    }
    if let Some(found) = texts.iter().find_map(|nested| find(nested)) {
      return Some(found);
    }
  }
  None
}

/// Whether a command of `text` is a shell with no `-c` text, so it runs its stdin. The text is read as the remote shell
/// reads it, since a quoted `'cd /x && bash -s'` is one word of the `ssh` call.
fn reads_script_from_stdin(text: &str) -> bool {
  shell_lexer::commands(text).is_ok_and(|commands| {
    commands.iter().any(|command| {
      words::unwrap(&command.words).is_ok_and(|invocation| {
        let argv = invocation.argv.as_slice();
        argv.first().is_some_and(|word| SHELLS.contains(&base_name(word)))
          && words::nested_text(argv).is_none()
      })
    })
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  fn delimiter(command: &str) -> Option<String> {
    find(command).map(|heredoc| heredoc.delimiter)
  }

  #[test]
  fn an_expanding_heredoc_with_a_backtick_is_refused() {
    for command in [
      "cat > spec.md <<EOF\nrun `make` first\nEOF\n",
      "cat <<-EOF > f\n\trun `make`\n\tEOF\n",
      "cat <<'A' <<B\nx\nA\n`y`\nB\n",
      "cat <<A; cat <<B\nplain\nA\n`y`\nB\n",
      "(cat) <<EOF\n`y`\nEOF\n",
      "git commit -m \"$(cat <<EOF\nfix `x`\nEOF\n)\"",
      // An unpaired backtick, and a span that is not a command text.
      "cat <<EOF\na ` b\nEOF\n",
      "cat <<EOF\n`don't`\nEOF\n",
      "cat <<EOF\n\\\\`y`\nEOF\n",
      "bash -c 'cat <<EOF\n`y`\nEOF'",
      "timeout 5 bash <<'OUT'\ncat <<EOF\n`y`\nEOF\nOUT\n",
      "ssh h 'cat > f <<EOF\n`y`\nEOF'",
      "ssh h bash -s <<'OUT'\ncat <<EOF\n`y`\nEOF\nOUT\n",
      "ssh h <<EOF\necho `hostname`\nEOF\n",
      "ssh h 'bash -s' <<'OUT'\ncat <<EOF\n`y`\nEOF\nOUT\n",
      "ssh h 'cd /x && sudo bash -s' <<'OUT'\ncat <<EOF\n`y`\nEOF\nOUT\n",
    ] {
      assert!(refusal(command).is_some(), "{command}");
    }
    assert_eq!(delimiter("cat <<A; cat <<B\nplain\nA\n`y`\nB\n").as_deref(), Some("B"));
  }

  #[test]
  fn a_heredoc_that_keeps_its_backticks_passes() {
    for command in [
      "cat <<'EOF'\n`y`\nEOF\n",
      "cat <<\"EOF\"\n`y`\nEOF\n",
      "cat <<\\EOF\n`y`\nEOF\n",
      "cat <<-'EOF'\n\t`y`\n\tEOF\n",
      "cat <<EOF\n\\`y\\`\nEOF\n",
      "cat <<EOF\n$(date) $HOME ${USER}\nEOF\n",
      "cat <<< \"`date`\"",
      "echo `date`; cat <<EOF\nplain\nEOF\necho `date`\n",
      "git commit -m \"$(cat <<'EOF'\nfix `x`\nEOF\n)\"",
      "bash -c \"cat <<'EOF'\n\\`y\\`\nEOF\"",
      "ssh h 'cat > f' <<'OUT'\ncat <<EOF\n`y`\nEOF\nOUT\n",
      "ssh h 'bash -c \"cat > f\"' <<'OUT'\ncat <<EOF\n`y`\nEOF\nOUT\n",
    ] {
      assert_eq!(refusal(command), None, "{command}");
    }
  }
}
