//! Refuses new non-hidden home-directory entries named by guarded tool calls. A shell command passes an entry that it
//! names only as an argument of a program that reads.

use std::io::ErrorKind;
use std::path::Path;

use charliebot_core::event_types;
use charliebot_core::paths;
use charliebot_core::ssh::SSH_PROGRAM;
use regex::Regex;
use serde_json::Value;

use super::command::{self, base_name, ssh_call};
use crate::commands::hook_io;
use crate::commands::shell_lexer;

/// The programs that only read their arguments. `is_reader` drops the calls whose options write or run a program.
const READERS: &[&str] = &[
  "ls", "cat", "head", "tail", "stat", "file", "wc", "du", "readlink", "realpath", "rg", "grep",
  "egrep", "fgrep", "sort", "test", "[", "[[",
];

pub(super) fn refusal(event: &Value) -> Result<Option<String>, String> {
  let tool = event.get(event_types::TOOL_NAME).and_then(Value::as_str).unwrap_or("");
  let is_shell = matches!(tool, event_types::SHELL_TOOL | event_types::DEVIN_SHELL_TOOL);
  let field = match tool {
    event_types::SHELL_TOOL | event_types::DEVIN_SHELL_TOOL | event_types::APPLY_PATCH_TOOL => {
      "command"
    }
    event_types::WRITE_TOOL
    | event_types::EDIT_TOOL
    | event_types::MULTI_EDIT_TOOL
    | event_types::DEVIN_WRITE_TOOL
    | event_types::DEVIN_EDIT_TOOL => event_types::TOOL_INPUT_FILE_PATH,
    event_types::NOTEBOOK_EDIT_TOOL => event_types::TOOL_INPUT_NOTEBOOK_PATH,
    _ => return Ok(None),
  };
  let input = event
    .pointer(&format!("/{}/{field}", event_types::TOOL_INPUT))
    .and_then(Value::as_str)
    .ok_or_else(|| format!("{tool} hook input must include a string tool_input.{field}"))?;
  let home = paths::process_home()
    .ok_or_else(|| "the process home is not set".to_string())?
    .to_string_lossy()
    .into_owned();
  if tool == event_types::APPLY_PATCH_TOOL {
    let cwd = hook_io::required_cwd(event)?;
    for line in input.lines() {
      if let Some(path) = ["*** Add File: ", "*** Update File: ", "*** Move to: "]
        .into_iter()
        .find_map(|prefix| line.strip_prefix(prefix))
        && let Some(reason) = check_file(path, Some(&cwd), &home)?
      {
        return Ok(Some(reason));
      }
    }
    return Ok(None);
  }
  if is_shell {
    return check(input, &home, true);
  }
  let cwd = hook_io::event_cwd(event)?;
  check_file(input, cwd.as_deref(), &home)
}

/// The refusal for a file a tool names: an absolute, `~` or `$` path is checked as written, and a relative path is
/// checked after it is joined to `cwd` and folded.
fn check_file(path: &str, cwd: Option<&str>, home: &str) -> Result<Option<String>, String> {
  if path.starts_with(['/', '~', '$']) {
    return check_path(path, home, false);
  }
  let absolute = hook_io::absolute_file_path(path, cwd)
    .ok_or_else(|| "file hook input must include a string cwd for a relative path".to_string())?;
  check_path(&absolute, home, false)
}

fn check(input: &str, home: &str, is_shell: bool) -> Result<Option<String>, String> {
  if !is_shell {
    return check_path(input, home, false);
  }
  let prefix = format!(r"(?:~|\$HOME|\$\{{HOME\}}|{})/", regex::escape(home.trim_end_matches('/')));
  let pattern =
    Regex::new(&prefix).map_err(|error| format!("invalid home path pattern: {error}"))?;
  let punctuation = Regex::new(r"[\p{P}&&[^\x00-\x7F]]")
    .map_err(|error| format!("invalid punctuation pattern: {error}"))?;
  for found in pattern.find_iter(input) {
    let previous = input[..found.start()].chars().next_back();
    if let Some(previous) = previous
      && !previous.is_whitespace()
      && !"=:'\"`([{;|&<>".contains(previous)
      && !punctuation.is_match(&previous.to_string())
    {
      continue;
    }
    let mut quote = previous.filter(|character| *character == '\'' || *character == '"');
    let mut quoted = quote.is_some();
    let mut path = found.as_str().to_string();
    let mut first_segment = true;
    let mut dynamic_segment = false;
    let mut characters = input[found.end()..].chars();
    while let Some(character) = characters.next() {
      if punctuation.is_match(&character.to_string()) {
        break;
      }
      if let Some(current_quote) = quote {
        if character == current_quote {
          quote = None;
          continue;
        }
      } else if character == '\'' || character == '"' {
        quote = Some(character);
        quoted = true;
        continue;
      } else if character.is_whitespace() || ";`|&<>()".contains(character) {
        break;
      }
      if character == '\\' && quote != Some('\'') {
        if let Some(escaped) = characters.next() {
          path.push(escaped);
          if escaped == '/' {
            first_segment = false;
          }
        }
      } else {
        let variable = character == '$'
          && quote != Some('\'')
          && characters.clone().next().is_some_and(is_shell_expansion_start);
        let wildcard = quote.is_none() && matches!(character, '*' | '?' | '[');
        if first_segment && (variable || wildcard) {
          dynamic_segment = true;
        }
        if character == '/' {
          first_segment = false;
        }
        path.push(character);
      }
    }
    let first_word = if quoted { path.split_whitespace().next().unwrap_or(&path) } else { &path };
    let reason = check_path(first_word, home, dynamic_segment)?;
    let (judged, reason) = if reason.is_some() && quoted && !dynamic_segment {
      (path.as_str(), check_path(&path, home, false)?)
    } else {
      (first_word, reason)
    };
    if let Some(reason) = reason
      && !only_read(input, home, judged)
    {
      return Ok(Some(reason));
    }
  }
  Ok(None)
}

/// The spellings of the home directory that start a path below it.
fn home_prefixes(home: &str) -> [String; 4] {
  let absolute = format!("{}/", home.trim_end_matches('/'));
  ["~/".to_string(), "$HOME/".to_string(), "${HOME}/".to_string(), absolute]
}

/// The name of the top-level home entry that `path` lies in.
fn top_entry<'a>(path: &'a str, home: &str) -> Option<&'a str> {
  let rest = home_prefixes(home).iter().find_map(|prefix| path.strip_prefix(prefix.as_str()))?;
  Some(rest.split_once('/').map_or(rest, |(first, _)| first))
}

/// Whether `text` names the entry of `path` in arguments of readers and nowhere else. `$_` hands a reader's argument to
/// the next command, so a text that holds it does not pass.
fn only_read(text: &str, home: &str, path: &str) -> bool {
  let Some(name) = top_entry(path, home) else {
    return false;
  };
  let entry = Entry { paths: home_prefixes(home).map(|prefix| prefix + name), name };
  let mut read = false;
  !text.contains("$_") && !text.contains("${_") && entry.has_no_other_use(text, &mut read) && read
}

struct Entry<'a> {
  /// The entry under each spelling of the home directory.
  paths: [String; 4],
  name: &'a str,
}

impl Entry<'_> {
  /// Whether `word` holds a path to the entry, or is a relative path that starts at it, as after `cd ~`.
  fn named_by(&self, word: &str) -> bool {
    let ends_name =
      |rest: &str| !rest.starts_with(|c: char| c.is_alphanumeric() || "-_.".contains(c));
    let relative = word.trim_start_matches("./").strip_prefix(self.name);
    relative.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
      || self
        .paths
        .iter()
        .any(|path| word.match_indices(path).any(|(at, _)| ends_name(&word[at + path.len()..])))
  }

  /// Whether every command of `text` that names the entry is a reader, with `read` set when one does. A shell's or
  /// `ssh`'s command text is read the same way. A command in a subshell or substitution, or one with a later pipe into
  /// another program, can hand its output to a writer, so none of its words count as read. A text that does not parse
  /// is another use.
  fn has_no_other_use(&self, text: &str, read: &mut bool) -> bool {
    let Ok(commands) = shell_lexer::commands(text) else {
      return false;
    };
    let invocations: Result<Vec<_>, _> =
      commands.iter().map(|one| command::unwrap(&one.words)).collect();
    let Ok(invocations) = invocations else {
      return false;
    };
    commands.iter().zip(&invocations).enumerate().all(|(at, (one, invocation))| {
      if one.redirects.iter().any(|redirect| self.named_by(&redirect.target))
        || one.stdin.as_deref().is_some_and(|stdin| self.named_by(stdin))
      {
        return false;
      }
      let argv = invocation.argv.as_slice();
      let flows = !one.scope.is_empty()
        || commands
          .iter()
          .zip(&invocations)
          .skip(at + 1)
          .any(|(later, next)| later.piped && !is_reader(&next.argv));
      let mut others: Vec<&String> = one.words.iter().collect();
      if !flows && one.words.ends_with(argv) {
        if is_reader(argv) {
          *read |= argv.iter().any(|word| self.named_by(word));
          others.truncate(one.words.len() - argv.len());
        } else if argv.first().is_some_and(|name| base_name(name) == SSH_PROGRAM) {
          if let Ok(Some((_, remote))) = ssh_call(&argv[1..]) {
            if !self.has_no_other_use(&remote.join(" "), read) {
              return false;
            }
            others.retain(|word| !remote.contains(word));
          }
        } else if let Some(script) = command::nested_text(argv) {
          if !self.has_no_other_use(&script, read) {
            return false;
          }
          others.retain(|word| **word != script);
        }
      }
      !others.into_iter().any(|word| self.named_by(word))
    })
  }
}

/// Whether the words call a reader without an option that writes a file or runs a program.
fn is_reader(argv: &[String]) -> bool {
  let Some(name) = argv.first().map(|word| base_name(word)) else {
    return false;
  };
  let has_flag = |short: char, long: &[&str]| {
    argv[1..].iter().any(|arg| match arg.strip_prefix("--") {
      Some(option) => long.iter().any(|prefix| option.starts_with(prefix)),
      None => arg.starts_with('-') && arg.contains(short),
    })
  };
  let writes = match name {
    "file" => has_flag('C', &["comp"]),
    "sort" => has_flag('o', &["o", "compress"]),
    "rg" => argv
      .iter()
      .any(|arg| arg == "--pre" || arg.starts_with("--pre=") || arg.starts_with("--hostname-bin")),
    _ => false,
  };
  READERS.contains(&name) && !writes
}

fn is_shell_expansion_start(character: char) -> bool {
  character.is_ascii_alphanumeric() || "_{(*@#?$!-".contains(character)
}

fn check_path(path: &str, home: &str, dynamic_segment: bool) -> Result<Option<String>, String> {
  let Some(first) = top_entry(path, home) else {
    return Ok(None);
  };
  if first.is_empty() || first.starts_with('.') || dynamic_segment {
    return Ok(None);
  }
  let target = Path::new(home).join(first);
  match target.symlink_metadata() {
    Ok(_) => Ok(None),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(Some(format!(
      "Refused home path {path}: put disposable files in /tmp, files kept for a few days in \
       the scratch directory that the instance's own rules name (the session directory when \
       they name none), and long-term files in the session directory."
    ))),
    Err(error) => Err(format!("cannot inspect {}: {error}", target.display())),
  }
}

#[cfg(test)]
mod tests {
  use std::io::Cursor;

  use super::*;
  use serde_json::json;

  fn hook(event: Value) -> Option<Value> {
    let mut output = Vec::new();
    super::super::run(Cursor::new(event.to_string()), &mut output).unwrap();
    if output.is_empty() { None } else { Some(serde_json::from_slice(&output).unwrap()) }
  }

  #[test]
  fn home_output_refusals_reach_the_hook_decision() {
    let home = std::env::var("HOME").unwrap();
    let path = format!("{home}/scratch-r1203/target");
    if !Path::new(&home).join("scratch-r1203").exists() {
      let decision = hook(json!({"tool_name": "Bash", "tool_input": {
        "command": format!("mkdir -p {path}")}, "cwd": home}))
      .unwrap();
      let reason = decision["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap();
      for expected in [
        path.as_str(),
        "/tmp",
        "the scratch directory that the instance's own rules name",
        "session directory",
      ] {
        assert!(reason.contains(expected));
      }
    }
    let filename = format!("~/charliebot-guard-test-{}.md", std::process::id());
    for (tool, field) in [
      ("Write", "file_path"),
      ("Edit", "file_path"),
      ("MultiEdit", "file_path"),
      ("NotebookEdit", "notebook_path"),
    ] {
      let decision = hook(json!({"tool_name": tool, "tool_input": {(field): filename}})).unwrap();
      assert_eq!(decision["hookSpecificOutput"]["permissionDecision"], "deny");
    }
    let nested_filename = format!("~/charliebot-guard-test-{}/target/file.md", std::process::id());
    let decision =
      hook(json!({"tool_name": "Write", "tool_input": {"file_path": nested_filename}})).unwrap();
    assert_eq!(decision["hookSpecificOutput"]["permissionDecision"], "deny");
    let existing = format!("{home}/.cache/existing.md");
    assert!(hook(json!({"tool_name": "Write", "tool_input": {"file_path": existing}})).is_none());
    let patch = format!("*** Begin Patch\n*** Add File: {filename}\n+test\n*** End Patch");
    let decision =
      hook(json!({"tool_name": "apply_patch", "tool_input": {"command": patch}, "cwd": home}))
        .unwrap();
    assert_eq!(decision["hookSpecificOutput"]["permissionDecision"], "deny");
    let patch = "*** Begin Patch\n*** Add File: newfile.md\n+test\n*** End Patch";
    assert!(
      hook(json!({"tool_name": "apply_patch", "tool_input": {"command": patch}, "cwd": home}))
        .is_some()
    );
    let patch = format!(
      "*** Begin Patch\n*** Update File: {home}/.cache/old\n*** Move to: {filename}\n@@\n-a\n+b\n*** End Patch"
    );
    assert!(
      hook(json!({"tool_name": "apply_patch", "tool_input": {"command": patch}, "cwd": home}))
        .is_some()
    );
  }

  #[test]
  fn home_paths_follow_lifetime_boundary() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path().to_str().unwrap();
    std::fs::create_dir(Path::new(home).join("scripts")).unwrap();
    std::fs::create_dir(Path::new(home).join("tools")).unwrap();
    std::fs::create_dir(Path::new(home).join("workspace")).unwrap();
    std::fs::create_dir(Path::new(home).join("existing folder")).unwrap();
    for path in [
      format!("{home}/scratch-r1203/target"),
      "~/scratch-r1203/target".to_string(),
      "$HOME/scratch-r1203/target".to_string(),
      "${HOME}/scratch-r1203/target".to_string(),
    ] {
      let reason = check(&format!("mkdir -p {path}"), home, true).unwrap().unwrap();
      for expected in [
        path.as_str(),
        "/tmp",
        "the scratch directory that the instance's own rules name",
        "session directory",
      ] {
        assert!(reason.contains(expected), "{reason}");
      }
    }
    assert!(check("~/newfile.md", home, false).unwrap().is_some());
    assert!(check("~/new file.md", home, false).unwrap().is_some());
    assert!(check("~/scratch-r1203/target/file.md", home, false).unwrap().is_some());
    for (input, shell) in [
      ("~/workspace/file.md", false),
      ("mkdir -p ~/scripts/new-run", true),
      ("ls ~/scripts", true),
      ("ls ~/tools/charliebot-releases/current", true),
      ("touch ~/.cache/x", true),
      ("cat /tmp/x > /tmp/y", true),
      ("ls '$HOME/existing folder'", true),
      ("ls ~/existing\\ folder", true),
    ] {
      assert!(check(input, home, shell).unwrap().is_none(), "{input}");
    }
  }

  #[test]
  fn a_home_path_that_a_command_only_reads_passes() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path().to_str().unwrap();
    for command in [
      "ssh host4 'ls ~/workspace ~/code | head -30; ls -t ~/scratch'",
      "ls -d ~/demo-research ~/*/demo-research 2>/dev/null",
      "rg -n \"pixi\" ~/demo-envelope/docs/guide.md",
      "ssh host2a 'tail -n 30 ~/charliebot_runs/20261226T212856-0ae200/log'",
      "timeout 60 ssh -o BatchMode=yes h \"bash -lc 'du -sh $HOME/new | sort -h'\"",
      "if [ -d ~/new ]; then stat ~/new/a && wc -l ~/new/a; fi",
    ] {
      assert!(check(command, home, true).unwrap().is_none(), "{command}");
    }
  }

  #[test]
  fn a_home_path_that_a_command_can_write_stays_refused() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path().to_str().unwrap();
    let mut commands: Vec<String> = [
      "mkdir ~/new",
      "cp /tmp/a ~/new",
      "git clone url ~/new",
      "touch ~/new",
      "echo x | tee ~/new",
    ]
    .into_iter()
    .flat_map(|write| [write.to_string(), format!("ssh h '{write}'")])
    .collect();
    commands.extend(
      [
        "ls x > ~/new",
        "wc -l < ~/new",
        "ls ~/new; mkdir ~/new",
        "ls ~/new; ssh h 'mkdir \"$HOME\"/new'",
        "[ -d ~/new ] || mkdir \"$HOME\"/new",
        "[ -d ~/new ] || (cd ~ && mkdir new)",
        "test -d ~/new || mkdir $_",
        "mkdir \"$(realpath ~/new)\"",
        "realpath ~/new | xargs mkdir",
        "ssh h 'ls -d ~/new' | xargs mkdir",
        "file -C -m ~/new",
        "sort /tmp/a -o ~/new",
        "rg --pre mkdir x ~/new",
        "cat <<'EOF'\n~/new\nEOF",
        "ls ~/new 'unclosed",
      ]
      .map(String::from),
    );
    for command in commands {
      assert!(check(&command, home, true).unwrap().is_some(), "{command}");
    }
  }

  #[test]
  fn shell_paths_end_at_fullwidth_punctuation_and_whitespace() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path().to_str().unwrap();
    for name in ["tools", "scripts"] {
      std::fs::create_dir(Path::new(home).join(name)).unwrap();
    }
    let command =
      "cat <<'EOF'\n「~/tools）与「~/.local/opt/charliebot/releases」；~/scripts」\nEOF";
    assert!(check(command, home, true).unwrap().is_none());
    for punctuation in ['）', '」', '「', '；', '，', '。', '、', '“', '”'] {
      for command in [
        format!("echo ~/tools{punctuation}~/new-entry"),
        format!("echo ~/new-entry{punctuation}~/tools"),
        format!("echo ~/new-entry{punctuation}suffix"),
      ] {
        assert!(check(&command, home, true).unwrap().is_some(), "{command}");
      }
    }
    for command in ["cd ~/new-entry next", "cd \"~/new-entry next\"", "cd ~/new-entry\u{3000}next"]
    {
      assert!(check(command, home, true).unwrap().is_some(), "{command}");
    }
  }

  #[test]
  fn shell_dynamic_home_entries_pass_but_literal_entries_remain_checked() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path().to_str().unwrap();
    for command in [
      "for p in tools scripts; do du -sh ~/$p; done",
      "cat <<'EOF'\nfor p in tools scripts; do du -sh ~/$p; done\nEOF",
      "mkdir ~/$x",
      "ls ~/${name}",
      "ls ~/$(printf name)",
      "ls ~/prefix$name",
      "ls \"~/new-entry $p\"",
      "ls ~/new-entry\"$p\"",
      "ls ~/*",
      "ls ~/prefix?",
      "ls ~/[abc]",
    ] {
      assert!(check(command, home, true).unwrap().is_none(), "{command}");
    }
    for command in [
      "cd ~/new-entry",
      "cd ~/new-entry ~/$p",
      "cd \"~/new-entry \\$p\"",
      "cd '~/$p'",
      "cd '~/[abc]'",
    ] {
      assert!(check(command, home, true).unwrap().is_some(), "{command}");
    }
    assert!(check("~/$p", home, false).unwrap().is_some());
  }
}
