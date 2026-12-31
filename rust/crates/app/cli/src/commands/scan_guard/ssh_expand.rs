//! The ssh expansion guard: refuses an `ssh` call whose remote command words or unquoted heredoc body expands locally.
//!
//! Inside double quotes the local shell expands `$VAR`, `${...}`, `$(...)` and backticks before `ssh` runs, so the
//! remote command differs from the text the guard read — and a backtick or `$(...)` runs locally at all. A
//! single-quoted payload reaches the remote shell literally and expands there, which the guard's remote reading
//! already models; an escaped `\$` inside double quotes is literal too. The lexer records expansions per word and
//! attached heredoc (`Command::expansions` and `Command::heredoc_expansions`), so this guard reads those marks before
//! the shell runs.
//!
//! One double-quoted form passes: the author of `D=/data/x; ssh h "ls $D"` wants the local value. Every expansion of the
//! remote words must then be a plain `$NAME` or `${NAME}` that the same text visibly sets for the call (`Locals`), and
//! that the remote text does not set itself. The other scan rules read the remote text as written, so `check` hands
//! them each such call again with the values in place. A value that is no literal cannot be put in place, so the call
//! then passes only when each such value is an argument (`runs_unknown`), its remote text deletes nothing and the
//! command touches no credential.

use std::collections::HashMap;
use std::ops::ControlFlow;

use charliebot_core::paths;
use charliebot_core::shell_word::quoted;
use charliebot_core::ssh::SSH_PROGRAM;
use regex::Regex;

use crate::commands::shell_lexer::{self, Command};

use super::command::{self as words, KEYWORDS, assignment, base_name, ssh_call};
use super::remote_credentials::touches_credentials;
use super::tmp_env::option_texts;
use super::vars::Vars;

/// The most value combinations of one call that are put in place. A call with more counts as having no literal value.
const MAX_CALLS: usize = 64;

/// The remote words that delete, as the delete rules name them, and `rsync`'s delete flag.
const DELETE_WORDS: &[&str] = &["rm", "rmdir", "unlink", "shred", "-delete", "--delete"];

/// Stands for a value that is no literal where the guard looks for the commands of a remote text.
const UNKNOWN: &str = "CHARLIEBOT_UNKNOWN_VALUE";

/// The programs that run the words after `--` as a command. Another program can take them as arguments.
const DASH_RUNNERS: &[&str] = &["docker", "kubectl", "nsenter", "parallel", "podman", "srun"];

/// What the guard says of one command.
pub(super) enum Verdict {
  Refuse(String),
  /// The command passes. Each text is one of its ssh calls with the local values in place.
  Pass(Vec<String>),
}

/// Refuses a command with an ssh call whose remote payload expands locally, except in the form the module docstring
/// states. A command the guard cannot read is refused.
pub(super) fn check(command: &str, cwd: &str) -> Verdict {
  if !command.contains('"') && !command.contains("<<") {
    return Verdict::Pass(Vec::new());
  }
  let checked = paths::process_home_text().map_err(|error| error.to_string()).and_then(|home| {
    let mut guard = Guard { command, cwd, home, substituted: Vec::new() };
    Ok(match guard.check_text(command)? {
      Some(reason) => Verdict::Refuse(reason),
      None => Verdict::Pass(guard.substituted),
    })
  });
  checked.unwrap_or_else(|error| {
    Verdict::Refuse(format!(
      "ssh_expand guard could not check this command, so it refuses it: {error}"
    ))
  })
}

fn refusal_text(word: &str, line: usize) -> String {
  let shown: String = word.chars().take(80).collect();
  format!(
    "line {line}: this ssh argument was double-quoted with an unescaped `$` or backtick ({shown}), so the local \
     shell expands it before ssh runs and the remote command differs from the text. Pass the remote command in \
     single quotes or send it through a single-quoted heredoc (`<<'EOF'`); if double quotes are required, escape each \
     `$` or backtick. A plain `$NAME` passes when this command sets it first (`NAME=value;` or an enclosing \
     `for NAME in`)."
  )
}

fn heredoc_refusal_text(line: usize) -> String {
  format!(
    "line {line}: this ssh command has an unquoted heredoc body with an unescaped `$` or backtick, so the local shell \
     expands it before ssh runs. Quote the heredoc delimiter, for example `<<'EOF'`, to send the body literally."
  )
}

/// The variables that a text has visibly set at one point of one shell. A value of `None` is no literal.
#[derive(Clone, Default)]
struct Locals {
  assigned: HashMap<String, Option<Vec<String>>>,
  /// The compound commands that hold the point, outermost first.
  blocks: Vec<Block>,
}

/// One `{ ...; }`, `if` or loop.
#[derive(Clone)]
struct Block {
  /// What was set when the block opened, and whether a `|` feeds it.
  before: HashMap<String, Option<Vec<String>>>,
  piped: bool,
  /// The variable of a `for NAME in`, with its items.
  variable: Option<(String, Option<Vec<String>>)>,
}

impl Locals {
  fn get(&self, name: &str) -> Option<&Option<Vec<String>>> {
    let mut variables = self.blocks.iter().rev().filter_map(|block| block.variable.as_ref());
    let looped = variables.find(|(variable, _)| variable == name);
    looped.map(|(_, values)| values).or_else(|| self.assigned.get(name))
  }

  /// The literal values that `word` of an assignment or a loop list stands for.
  fn values(&self, word: &str, quoted: bool, home: &str) -> Option<Vec<String>> {
    let mut vars = Vars::default();
    let variables = self.blocks.iter().filter_map(|block| block.variable.as_ref());
    let looped = variables.map(|(name, values)| (name, values));
    for (name, values) in self.assigned.iter().chain(looped) {
      vars.define(name, values.clone().unwrap_or_default());
    }
    Some(vars.expand(word, quoted, home)).filter(|values| !values.is_empty())
  }

  /// Takes what one simple command changes. `in_subshell` marks a part of a pipeline or a background command, whose
  /// assignments end with it.
  fn apply(&mut self, command: &Command, in_subshell: bool, home: &str) {
    let start = command.words.iter().position(|word| !KEYWORDS.contains(&word.as_str()));
    let start = start.unwrap_or(command.words.len());
    for word in &command.words[..start] {
      match word.as_str() {
        "{" | "if" | "while" | "until" => self.open(command.piped),
        "}" | "fi" | "done" => self.close(in_subshell),
        _ => {}
      }
    }
    let words = &command.words[start..];
    let Some(first) = words.first().map(String::as_str) else {
      return;
    };
    match first {
      "for" | "select" => {
        self.open(command.piped);
        let listed = first == "for" && words.get(2).is_some_and(|word| word == "in");
        let variable = listed.then(|| {
          let mut items = Some(Vec::new());
          for (word, quoted) in words.iter().zip(&command.expansions[start..]).skip(3) {
            // A glob or a brace list names items that the text does not spell out.
            let found = self
              .values(word, *quoted, home)
              .filter(|values| !values.iter().any(|value| value.contains(['*', '?', '[', '{'])));
            items = items.zip(found).map(|(mut items, found): (Vec<String>, _)| {
              items.extend(found);
              items
            });
          }
          (words[1].clone(), items.filter(|items| !items.is_empty()))
        });
        if let Some(block) = self.blocks.last_mut() {
          block.variable = variable;
        }
      }
      "unset" => words[1..].iter().for_each(|name| drop(self.assigned.remove(name))),
      _ if first == "export" || words.iter().all(|word| assignment(word).is_some()) => {
        if in_subshell {
          return;
        }
        for (name, value) in words.iter().filter_map(|word| assignment(word)) {
          let found = self.values(&value, true, home);
          self.add(name, found);
        }
      }
      // Any other form that writes a variable leaves it with no literal value, and sets none.
      _ => self.unfix(words),
    }
  }

  fn open(&mut self, piped: bool) {
    self.blocks.push(Block { before: self.assigned.clone(), piped, variable: None });
  }

  /// Ends the innermost block. A block that a pipeline or `&` runs in a subshell leaves nothing set.
  fn close(&mut self, in_subshell: bool) {
    let Some(block) = self.blocks.pop() else {
      return;
    };
    if block.piped || in_subshell {
      self.assigned = block.before;
    } else if let Some((name, items)) = block.variable
      && self.assigned.contains_key(&name)
    {
      // The shell keeps the last item, so a variable that the text also assigns can hold any of them afterwards.
      self.add(name, items);
    }
  }

  /// Adds one assignment. Every value that the text assigns stays, since the guard cannot tell which branch runs.
  fn add(&mut self, name: String, found: Option<Vec<String>>) {
    let merged = match self.assigned.remove(&name) {
      Some(old) => old.zip(found).map(|(mut old, found)| {
        old.extend(found);
        old.sort();
        old.dedup();
        old
      }),
      None => found,
    };
    self.assigned.insert(name, merged);
  }

  /// Marks each set variable that `words` writes as no literal: `NAME+=value`, or an argument of `read` and its kin.
  fn unfix(&mut self, words: &[String]) {
    let command = words.iter().find(|word| assignment(word).is_none());
    let writes = command.is_some_and(|command| {
      matches!(
        command.as_str(),
        "read" | "mapfile" | "readarray" | "printf" | "declare" | "local" | "typeset"
      )
    });
    for word in words {
      let appended = word.split_once("+=").map(|(name, _)| name);
      let named = writes.then(|| word.split('=').next().unwrap_or(word));
      if let Some(values) = appended.or(named).and_then(|name| self.assigned.get_mut(name)) {
        *values = None;
      }
    }
  }
}

/// The name of a plain `$NAME` or `${NAME}` at the start of `text`, and the length of the reference.
fn plain_reference(text: &str) -> Option<(&str, usize)> {
  let rest = text.strip_prefix('$')?;
  let (rest, braced) = rest.strip_prefix('{').map_or((rest, false), |rest| (rest, true));
  let length = rest.find(|c: char| c != '_' && !c.is_ascii_alphanumeric()).unwrap_or(rest.len());
  let name = &rest[..length];
  let starts = name.starts_with(|c: char| c == '_' || c.is_ascii_alphabetic());
  if !starts || (braced && !rest[length..].starts_with('}')) {
    return None;
  }
  Some((name, 1 + length + 2 * usize::from(braced)))
}

/// Whether the remote text sets `name`: an assignment where a command starts, a loop variable or a `read`.
fn remote_sets(remote: &str, name: &str) -> Result<bool, String> {
  let pattern = [
    r#"(?:(?:^|[;&|({\n'"])|\b(?:do|then|else|export|local|declare|typeset|readonly|env)\s)\s*(?:\w+=\S*\s+)*NAME\+?="#,
    r"|\b(?:for|select)\s+NAME\b",
    r"|\b(?:read|mapfile|readarray|getopts|printf\s+-v)\b[^;&|\n]*\sNAME\b",
  ]
  .concat()
  .replace("NAME", name);
  Ok(Regex::new(&pattern).map_err(|error| error.to_string())?.is_match(remote))
}

fn deletes(text: &str) -> bool {
  text
    .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
    .any(|word| DELETE_WORDS.contains(&word))
}

/// Whether the shell that runs `text` reads `UNKNOWN` as a command word or a part of one, in `text` itself or in a text
/// that it nests.
fn runs_unknown(text: &str) -> Result<bool, String> {
  for command in shell_lexer::commands(text)? {
    if command_runs_unknown(&command.words, command.stdin.as_deref())? {
      return Ok(true);
    }
  }
  Ok(false)
}

fn command_runs_unknown(command: &[String], stdin: Option<&str>) -> Result<bool, String> {
  let argv = words::unwrap(command)?.argv;
  let Some(first) = argv.first() else {
    return Ok(false);
  };
  if first.contains(UNKNOWN) {
    return Ok(true);
  }
  let name = base_name(first);
  if let Some(at) = command.iter().position(|word| word == "--") {
    let tail = &command[at + 1..];
    let read =
      DASH_RUNNERS.contains(&name) || tail.first().is_some_and(|word| !word.contains(UNKNOWN));
    if read && command_runs_unknown(tail, stdin)? {
      return Ok(true);
    }
  }
  let mut texts: Vec<String> = option_texts(&argv).into_iter().map(str::to_string).collect();
  texts.extend(words::nested_text(&argv));
  if name == SSH_PROGRAM {
    texts.extend(ssh_call(&argv[1..])?.map(|(_, remote)| remote.join(" ")));
  }
  if words::SHELLS.contains(&name) {
    texts.extend(stdin.map(str::to_string));
  }
  for text in texts {
    if runs_unknown(&text)? {
      return Ok(true);
    }
  }
  Ok(false)
}

/// The ssh call with the words `args` as a command text, each word single-quoted.
fn call_text(args: &[String], stdin: Option<&str>) -> String {
  let mut text = SSH_PROGRAM.to_string();
  for arg in args {
    text.push(' ');
    text.push_str(&quoted(arg));
  }
  if let Some(body) = stdin {
    let end = if body.ends_with('\n') { "" } else { "\n" };
    text.push_str(&format!(" <<'CHARLIEBOT_STDIN'\n{body}{end}CHARLIEBOT_STDIN"));
  }
  text
}

struct Guard<'a> {
  command: &'a str,
  cwd: &'a str,
  home: String,
  substituted: Vec<String>,
}

impl Guard<'_> {
  /// The refusal of the first ssh call in `text` whose remote payload expands locally.
  fn check_text(&mut self, text: &str) -> Result<Option<String>, String> {
    let commands = shell_lexer::commands(text)?;
    let in_subshell: Vec<bool> = (0..commands.len())
      .map(|at| {
        let command = &commands[at];
        let next = commands[at + 1..].iter().find(|next| next.scope == command.scope);
        command.piped || command.background || next.is_some_and(|next| next.piped)
      })
      .collect();
    let mut in_subshell = in_subshell.into_iter();
    words::each_lexed_command_in_scope(commands, Locals::default(), |command, locals| {
      let found = self.check_command(command, locals)?;
      locals.apply(command, in_subshell.next() == Some(true), &self.home);
      Ok(found.map_or(ControlFlow::Continue(()), ControlFlow::Break))
    })
  }

  /// The refusal of one simple command: its own ssh call, then the texts it nests — a `--` tail, `--cmd` and
  /// `--command` options, a shell's `-c` text or `eval`, and a shell's stdin script.
  fn check_command(
    &mut self,
    command: &Command,
    locals: &Locals,
  ) -> Result<Option<String>, String> {
    let invocation = words::unwrap(&command.words)?;
    let argv = invocation.argv.as_slice();
    if argv.first().is_some_and(|word| base_name(word) == SSH_PROGRAM)
      && let Some(reason) = self.check_ssh(command, locals)?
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
        expansion_sites: command.expansion_sites[index + 1..].to_vec(),
        substitutions: Vec::new(),
        literal_dollars: Vec::new(),
        disguised_keyword: false,
        redirects: Vec::new(),
        stdin: command.stdin.clone(),
        heredoc_expansions: command.heredoc_expansions,
        heredoc_body: command.heredoc_body.clone(),
        scope: command.scope.clone(),
        piped: command.piped,
        background: command.background,
        line: command.line,
      };
      if let Some(reason) = self.check_command(&tail, locals)? {
        return Ok(Some(reason));
      }
    }
    let mut texts: Vec<String> = option_texts(argv).into_iter().map(str::to_string).collect();
    texts.extend(words::nested_text(argv));
    for text in texts {
      if let Some(reason) = self.check_text(&text)? {
        return Ok(Some(reason));
      }
    }
    match command.stdin.as_deref() {
      Some(script) if argv.first().is_some_and(|word| words::SHELLS.contains(&base_name(word))) => {
        self.check_text(script)
      }
      _ => Ok(None),
    }
  }

  /// The refusal of one ssh command's remote payload: the words after the destination that carry the expansion mark.
  /// `ssh_call` reads the options and the destination off the words after the `ssh` name, so the remote words are the
  /// suffix of that slice of the same length.
  fn check_ssh(&mut self, command: &Command, locals: &Locals) -> Result<Option<String>, String> {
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
    let first = command.words.len() - remote.len();
    let Some(quoted) = (first..command.words.len()).find(|at| command.expansions[*at]) else {
      return Ok(None);
    };
    let refused = Ok(Some(refusal_text(&command.words[quoted], command.line)));
    let remote_text = remote.join(" ");
    // The call passes as a whole, so the unquoted expansions of the remote words count too.
    let mut names: Vec<&str> = Vec::new();
    for at in first..command.words.len() {
      for &site in &command.expansion_sites[at] {
        let Some((name, _)) = plain_reference(&command.words[at][site..]) else {
          return refused;
        };
        if locals.get(name).is_none() || remote_sets(&remote_text, name)? {
          return refused;
        }
        if !names.contains(&name) {
          names.push(name);
        }
      }
    }
    let mut calls: Vec<HashMap<&str, &str>> = vec![HashMap::new()];
    let mut literal = true;
    for name in names {
      match locals.get(name) {
        Some(Some(values)) if calls.len() * values.len() <= MAX_CALLS => {
          calls = calls
            .iter()
            .flat_map(|call| {
              values.iter().map(move |value| {
                let mut call = call.clone();
                call.insert(name, value);
                call
              })
            })
            .collect();
        }
        _ => literal = false,
      }
    }
    if !literal
      && (deletes(&remote_text)
        || command.stdin.as_deref().is_some_and(deletes)
        || touches_credentials(self.command, self.cwd)?)
    {
      return refused;
    }
    let filled = |call: &HashMap<&str, &str>, other: Option<&str>| {
      let mut words = args.to_vec();
      for at in first..command.words.len() {
        // From the last site back, so that each earlier offset still holds.
        for &site in command.expansion_sites[at].iter().rev() {
          if let Some((name, length)) = plain_reference(&command.words[at][site..])
            && let Some(value) = call.get(name).copied().or(other)
          {
            words[at - index - 1].replace_range(site..site + length, value);
          }
        }
      }
      words
    };
    for call in calls {
      if !literal && runs_unknown(&filled(&call, Some(UNKNOWN))[first - index - 1..].join(" "))? {
        return refused;
      }
      self.substituted.push(call_text(&filled(&call, None), command.stdin.as_deref()));
    }
    Ok(None)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn refused(command: &str) -> bool {
    matches!(check(command, "/home/test"), Verdict::Refuse(_))
  }

  fn substituted(command: &str) -> Vec<String> {
    match check(command, "/home/test") {
      Verdict::Pass(texts) => texts,
      Verdict::Refuse(reason) => panic!("expected {command:?} to pass: {reason}"),
    }
  }

  #[test]
  fn variables_that_the_command_sets_pass_with_their_values_in_place() {
    assert_eq!(
      substituted(r#"D=/data/x; ssh host "mkdir -p $D""#),
      ["ssh 'host' 'mkdir -p /data/x'"]
    );
    assert_eq!(
      substituted(
        r#"R=/data/x; ssh h "test ! -e $R && mkdir -p ${R}"; tar -czf - . | ssh h "tar -xzf - -C $R""#
      ),
      ["ssh 'h' 'test ! -e /data/x && mkdir -p /data/x'", "ssh 'h' 'tar -xzf - -C /data/x'"]
    );
    assert_eq!(
      substituted(r#"for f in a b; do ssh h "sha256sum /repo/$f"; done"#),
      ["ssh 'h' 'sha256sum /repo/a'", "ssh 'h' 'sha256sum /repo/b'"]
    );
    assert_eq!(
      substituted(r#"export D=/a; E=$D/b; (ssh h "ls $E \$HOME")"#),
      ["ssh 'h' 'ls /a/b $HOME'"]
    );
    assert_eq!(substituted(r#"D=/tmp; ssh h "rm -rf $D/*""#), ["ssh 'h' 'rm -rf /tmp/*'"]);
    assert_eq!(substituted(r#"if x; then D=/a; else D=/b; fi; ssh h "ls $D""#).len(), 2);
    assert!(!refused(r#"D=$(mktemp -d); ssh h "mkdir -p $D""#));
    assert!(!refused(r#"for f in out/*; do ssh h "ls $f"; done"#));
  }

  #[test]
  fn a_block_in_the_same_shell_keeps_what_it_sets() {
    for command in [
      r#"true && { D=/a; }; ssh h "ls $D""#,
      r#"while x; do D=/a; done < list; ssh h "ls $D" 2>&1 &"#,
      r#"for f in a; do while x; do y; done; ssh h "ls $f"; done"#,
      r#"cat l | { x; }; D=/a; ssh h "ls $D""#,
    ] {
      assert_eq!(substituted(command).len(), 1, "{command}");
    }
  }

  #[test]
  fn a_name_that_the_text_does_not_visibly_set_for_the_call_refuses() {
    for command in [
      r#"ssh h "ls $D"; D=/a"#,
      r#"D=/a ssh h "ls $D""#,
      r#"(D=/a); ssh h "ls $D""#,
      r#"D=/a | cat; ssh h "ls $D""#,
      r#"echo | D=/a; ssh h "ls $D""#,
      r#"D=/a & ssh h "ls $D""#,
      r#"{ D=/a; } | cat; ssh h "ls $D""#,
      r#"{ D=/a; } & ssh h "ls $D""#,
      r#"cat l | while read x; do D=/a; done; ssh h "ls $D""#,
      r#"for x in 1; do D=/a; done | cat; ssh h "ls $D""#,
      r#"echo | if true; then D=/a; fi; ssh h "ls $D""#,
      r#"env D=/a; ssh h "ls $D""#,
      r#"D=/a; unset D; ssh h "ls $D""#,
      r#"D=/a; bash -c 'ssh h "ls $D"'"#,
      r#"for f in a; do :; done; ssh h "ls $f""#,
      r#"D=/a; ssh h "ls $D $HOME""#,
      r#"D=/a; ssh h "ls $PWD""#,
      r#"D=/a; ssh h "ls $D" $E"#,
      r#"D=/a; ssh h "ls $D"/$E"#,
      r#"D=/a; ssh h "D=/b; ls $D""#,
      r#"D=/a; ssh h "for D in x; do ls $D; done""#,
      r#"D=/a; ssh h "read D; ls $D""#,
    ] {
      assert!(refused(command), "{command}");
    }
    for expansion in ["$(date)", "`date`", "$1", "$@", "$$", "$?", "${D:-x}", "${#D}"] {
      assert!(refused(&format!(r#"D=/a; ssh h "ls $D {expansion}""#)), "{expansion}");
    }
  }

  #[test]
  fn the_other_rules_judge_a_passing_call_with_its_values() {
    let judged = |command: &str| {
      substituted(command)
        .iter()
        .any(|text| super::super::text_refusal(text, "/home/test").unwrap().is_some())
    };
    assert!(judged(r#"D=/tmp; ssh h "rm -rf $D/*""#));
    assert!(judged(r#"D=/safe; for D in /tmp; do :; done; ssh h "rm -rf $D/*""#));
    assert!(!judged(r#"D=/data/x; ssh h "mkdir -p $D && rm -rf $D/old""#));
  }

  #[test]
  fn a_value_that_is_no_literal_refuses_a_delete_or_a_credential() {
    for command in [
      r#"D=$(mktemp -d); ssh h "rm -rf $D""#,
      r#"D=/a; D+=/b; ssh h "find $D -delete""#,
      r#"D=x; read -r D; ssh h "rm $D""#,
      r#"D=x; while IFS= read -r D; do ssh h "rm $D"; done"#,
      r#"for f in /tmp/*; do ssh h "rm $f"; done"#,
      "D=$(mktemp -d); ssh h \"cd $D && bash -s\" <<'EOF'\nrm -rf x\nEOF",
      r#"K=$(cat ~/.charliebot/credentials.yaml); ssh h "echo $K > f""#,
    ] {
      assert!(refused(command), "{command}");
    }
  }

  #[test]
  fn a_value_that_is_no_literal_passes_only_as_an_argument() {
    for remote in [
      "$C",
      "${C} -v",
      "$C/run.sh",
      "cd /x && $C",
      "true; if $C; then :; fi",
      "sudo $C",
      "timeout 5 env A=1 $C",
      "bash -c \\\"$C\\\"",
      "bash -lc 'cd /x && $C'",
      "eval $C",
      "echo \\$($C)",
      "tool --cmd=$C",
      "kubectl exec p -- $C",
      "git log -- x; parallel -- sudo $C",
      "ssh h2 $C",
      "bash <<'EOF'\n$C\nEOF",
      "$B -c $C",
    ] {
      let command = format!(r#"B=bash; C=$(cat s.sh); ssh h "{remote}""#);
      assert!(refused(&command), "{command}");
    }
    for command in [
      r#"D=$(mktemp -d); ssh h "mkdir -p $D""#,
      r#"for f in *.sh; do ssh h "sha256sum /data/$f"; done"#,
      r#"T=$(git rev-parse HEAD); ssh h "git -C /data/repo cat-file -t $T""#,
      r#"D=$(mktemp -d); ssh h "cd $D && sudo -u x ls $D; bash -c 'ls $D'""#,
      r#"D=$(mktemp -d); ssh h "git log -- $D""#,
    ] {
      assert!(!refused(command), "{command}");
    }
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
