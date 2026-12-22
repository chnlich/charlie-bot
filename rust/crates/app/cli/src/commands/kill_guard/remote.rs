//! Finds the remote commands that the `ssh` calls of a text run, so the kill guard judges each as a command of its own.

use charliebot_core::ssh::SSH_PROGRAM;

use crate::commands::scan_guard::command::{nested_text, ssh_call, unwrap};
use crate::commands::shell_commands::{Invocation, invocations};
use crate::commands::shell_lexer::{
  Bodies, SHELLS, SUBSTITUTION, WRAPPERS, base_name, command_start, commands,
};

/// The remote command of one `ssh` call.
pub(super) struct Remote {
  pub text: String,
  /// Whether the local shell fills in a part of the text, such as `$(...)` or `$P` in double quotes.
  pub expanded: bool,
}

/// Whether a text runs a command whose name the reader cannot know.
pub(super) fn names_unknown_command(text: &str) -> bool {
  invocations(text, Bodies::Data, &["ps"])
    .is_ok_and(|found| found.iter().any(|invocation| matches!(invocation, Invocation::Dynamic)))
}

/// The remote command of each `ssh` call in a text, behind wrappers and inside a shell's `-c` text or `eval`. A call
/// that the reader cannot read gives none; the local reading judges it.
pub(super) fn remote_commands(text: &str) -> Vec<Remote> {
  let mut found = Vec::new();
  for command in commands(text).unwrap_or_default() {
    let Ok(invocation) = unwrap(&command.words) else { continue };
    let mut argv = invocation.argv.as_slice();
    // `unwrap` does not read every wrapper form that the shared reader does, such as `watch`, so behind a wrapper the
    // call starts at the first word that runs a text, as the shared reader finds it.
    let wrapped = command_start(&command.words)
      .is_some_and(|at| WRAPPERS.contains(&base_name(&command.words[at])));
    if wrapped && !argv.first().is_some_and(|name| runs_text(name)) {
      let Some(at) = command.words.iter().position(|word| runs_text(word)) else { continue };
      argv = &command.words[at..];
    }
    let Some((name, args)) = argv.split_first() else { continue };
    if base_name(name) == SSH_PROGRAM {
      if let Ok(Some((_, remote))) = ssh_call(args) {
        let mut words = command.words.iter().zip(&command.expansions);
        let expanded = words.any(|(word, &expands)| expands && remote.contains(word));
        let text = remote.join(" ");
        found.push(Remote { expanded: expanded || text.contains(SUBSTITUTION), text });
      }
    } else if let Some(nested) = nested_text(argv) {
      found.extend(remote_commands(&nested));
    }
  }
  found
}

/// Whether a command word runs the text it is given: `ssh`, a shell, or `eval`.
fn runs_text(word: &str) -> bool {
  let name = base_name(word);
  name == SSH_PROGRAM || name == "eval" || SHELLS.contains(&name)
}

#[cfg(test)]
mod tests {
  use crate::commands::kill_guard::refuses;

  const WRAPPED: [&str; 6] = ["", "timeout 50 ", "nohup ", "env A=1 ", "sudo -u me ", "nice -n 5 "];

  #[test]
  fn passes_a_remote_process_listing_behind_a_wrapper() {
    for script in [
      r#"for f in a b; do echo "$f $(cat $f)"; done; ps -e | wc -l"#,
      "for p in $(pgrep -u me -x sccache); do ps -o pid= -p $p; done",
      "ps -p $p -o pid=; kill $p",
    ] {
      for wrapper in WRAPPED {
        let command = format!("{wrapper}ssh build-host '{script}'");
        assert!(!refuses(&command), "{command}");
      }
    }
  }

  #[test]
  fn refuses_a_remote_kill_that_takes_pids_from_outside() {
    for command in [
      r#"timeout 5 ssh h "kill $(pgrep x)""#,
      r#"timeout 5 ssh h "for p in $(pgrep x); do kill $p; done""#,
      r#"P=$(pgrep x); timeout 5 ssh h "ps; kill $P""#,
      r#"timeout 5 ssh h "kill $(ssh h pgrep x)""#,
      r#"timeout 5 ssh "$H" kill $(pgrep x)"#,
      r#"ps -eo pid= | timeout 5 ssh "$H" xargs kill"#,
    ] {
      assert!(refuses(command), "{command}");
    }
  }

  #[test]
  fn refuses_a_remote_kill_that_a_scan_feeds() {
    for script in [
      "for p in $(pgrep -u me -x sccache); do kill $p; done",
      "pgrep -x sccache | xargs kill",
      r#"echo "$(cat f)"; ps -eo pid= | xargs kill"#,
    ] {
      for wrapper in WRAPPED {
        let command = format!("{wrapper}ssh h '{script}'");
        assert!(refuses(&command), "{command}");
      }
    }
    assert!(refuses("bash -c \"ssh h 'pgrep x | xargs kill'\""));
    assert!(refuses("kill $(timeout 5 ssh h 'for p in $(pgrep x); do echo $p; done')"));
    assert!(refuses("watch -n 5 ssh h 'for p in $(pgrep x); do kill $p; done'"));
    assert!(refuses("xargs --max-args 1 ssh h 'for p in $(pgrep x); do kill $p; done'"));
    assert!(refuses("K='pgrep x | xargs kill'; timeout 5 ssh h \"$K\""));
  }
}
