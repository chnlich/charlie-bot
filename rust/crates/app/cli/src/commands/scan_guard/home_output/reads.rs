//! Whether a shell command only reads a new home entry: every command that names it, or uses a variable that holds
//! it, is a reader, and its output goes to readers alone.

use std::collections::HashSet;

use charliebot_core::git::{GIT_PROGRAM, merge_base_args, object_id_args};
use charliebot_core::ssh::SSH_PROGRAM;
use regex::Regex;

use super::super::command::{self, Invocation, KEYWORDS, base_name, ssh_call};
use crate::commands::shell_lexer::{self, Bodies, Command};

/// The programs that only read their arguments. `is_reader` drops the calls whose options write or run a program.
const READERS: &[&str] = &[
  "ls", "cat", "head", "tail", "stat", "file", "wc", "du", "readlink", "realpath", "rg", "grep",
  "egrep", "fgrep", "sort", "test", "[", "[[", "find", "fd", "sed", "locate",
];

/// The `find` actions that write, delete or run a program.
const FIND_ACTIONS: &[&str] =
  &["-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprint0", "-fprintf", "-fls"];

/// The spellings of the home directory that start a path below it.
pub(super) fn home_prefixes(home: &str) -> [String; 4] {
  let absolute = format!("{}/", home.trim_end_matches('/'));
  ["~/".to_string(), "$HOME/".to_string(), "${HOME}/".to_string(), absolute]
}

/// The name of the top-level home entry that `path` lies in.
pub(super) fn top_entry<'a>(path: &'a str, home: &str) -> Option<&'a str> {
  let rest = home_prefixes(home).iter().find_map(|prefix| path.strip_prefix(prefix.as_str()))?;
  Some(rest.split_once('/').map_or(rest, |(first, _)| first))
}

/// Whether `text` only reads the entry of `path`: it names the entry, or a variable that holds it, in arguments of
/// readers and nowhere else. `$_` hands a reader's argument to the next command, so a text that holds it does not pass.
pub(super) fn only_read(text: &str, home: &str, path: &str) -> bool {
  let Some(name) = top_entry(path, home) else {
    return false;
  };
  let entry = Entry { paths: home_prefixes(home).map(|prefix| prefix + name), name };
  let mut read = false;
  !text.contains("$_")
    && !text.contains("${_")
    && entry.tainted_variables(text, &HashSet::new(), &mut read).is_some()
    && read
}

struct Entry<'a> {
  /// The entry under each spelling of the home directory.
  paths: [String; 4],
  name: &'a str,
}

/// The commands of one text, with what decides where each one's output goes.
struct Script {
  commands: Vec<Command>,
  invocations: Vec<Invocation>,
  /// The scope ids that are substitutions of a word. Another scope is a subshell.
  substitutions: HashSet<usize>,
  /// For each command, the commands that close the compound commands around it.
  closers: Vec<Vec<usize>>,
  /// Whether the text holds a `case`, a function or a compound command whose opener the walk did not see, so that the
  /// guard cannot tell which pipe takes an output.
  unsure_pipes: bool,
}

impl Script {
  fn read(text: &str) -> Option<Self> {
    let lexed = shell_lexer::lex(text, 1, Bodies::Data).ok()?;
    let commands = lexed.commands;
    let invocations =
      commands.iter().map(|one| command::unwrap(&one.words)).collect::<Result<Vec<_>, _>>().ok()?;
    let substitutions = commands.iter().flat_map(|one| one.substitutions.clone()).collect();
    let mut closers = vec![Vec::new(); commands.len()];
    let mut open: Vec<Vec<usize>> = Vec::new();
    // A closer without an opener, as after `time {`, closes a compound command that this walk did not see.
    let mut unopened = false;
    for (at, one) in commands.iter().enumerate() {
      for word in &one.words {
        match word.as_str() {
          "if" | "while" | "until" | "for" | "select" | "{" => open.push(Vec::new()),
          "fi" | "done" | "}" => {
            unopened |= open.is_empty();
            for inside in open.pop().unwrap_or_default() {
              closers[inside].push(at);
            }
          }
          word if KEYWORDS.contains(&word) => {}
          _ => break,
        }
        if matches!(word.as_str(), "for" | "select") {
          break;
        }
      }
      for block in &mut open {
        block.push(at);
      }
    }
    let function =
      text.contains("function ") || text.replace(char::is_whitespace, "").contains("()");
    let unsure_pipes = lexed.saw_case || function || unopened;
    Some(Script { commands, invocations, substitutions, closers, unsure_pipes })
  }

  /// Whether the command at `at` holds, in a substitution, the output of a command that `carries` marks.
  fn takes(&self, at: usize, carries: &[bool]) -> bool {
    self.commands[..at].iter().zip(carries).any(|(inner, held)| {
      *held && self.commands[at].substitutions.iter().any(|id| inner.scope.contains(id))
    })
  }

  /// Whether the output of the command at `at` stays with readers: each command that a pipe hands it to, from the
  /// command itself, a compound command or a subshell around it, only reads or filters it.
  fn output_is_read(&self, at: usize) -> bool {
    if self.unsure_pipes {
      return self.commands[at].scope.iter().all(|id| self.substitutions.contains(id))
        && (at + 1..self.commands.len())
          .all(|later| !self.commands[later].piped || is_filter(&self.invocations[later].argv));
    }
    std::iter::once(at).chain(self.closers[at].iter().copied()).all(|end| {
      let scope = &self.commands[end].scope;
      // The command's own pipeline, then the pipeline of each subshell around it, up to a substitution.
      let outer = scope.iter().rev().take_while(|id| !self.substitutions.contains(id)).count();
      (0..=outer).all(|left| self.pipeline_is_read(end, &scope[..scope.len() - left]))
    })
  }

  /// Whether the commands of `scope` that a pipe feeds after the command at `end`, or after the subshell of that
  /// command, only read or filter.
  fn pipeline_is_read(&self, end: usize, scope: &[usize]) -> bool {
    let inner = self.commands[end].scope.get(..scope.len() + 1);
    for (later, next) in self.commands.iter().enumerate().skip(end + 1) {
      if inner.is_some_and(|inner| next.scope.starts_with(inner)) {
        continue;
      }
      if !next.scope.starts_with(scope) {
        break;
      }
      if next.scope.len() > scope.len() {
        if next.scope[scope.len()..].iter().all(|id| self.substitutions.contains(id)) {
          continue;
        }
        return !next.piped;
      }
      // The redirection that follows a `)`.
      if next.words.is_empty() {
        continue;
      }
      if !next.piped {
        break;
      }
      let opens = next
        .words
        .first()
        .is_some_and(|word| matches!(word.as_str(), "{" | "if" | "while" | "until" | "for"));
      if opens || !is_filter(&self.invocations[later].argv) {
        return false;
      }
    }
    true
  }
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

  /// The variables of `text` that can hold the entry, `inherited` included, when every command that names the entry or
  /// uses such a variable only reads; `read` is set when one does. A shell's or `ssh`'s command text is read the same
  /// way. A text that does not parse is another use.
  fn tainted_variables(
    &self,
    text: &str,
    inherited: &HashSet<String>,
    read: &mut bool,
  ) -> Option<HashSet<String>> {
    let script = Script::read(text)?;
    let mut tainted = inherited.clone();
    let carries = loop {
      let before = tainted.len();
      let mut carries: Vec<bool> = Vec::new();
      for (one, invocation) in script.commands.iter().zip(&script.invocations) {
        let takes_output = script.takes(carries.len(), &carries);
        let held = takes_output
          || one.words.iter().enumerate().any(|(index, word)| {
            !runs_from_path(one, invocation, index) && self.named_by(word) || uses(word, &tainted)
          })
          || one.stdin.as_deref().is_some_and(|stdin| uses(stdin, &tainted));
        if held {
          let argv = invocation.argv.as_slice();
          if argv.is_empty() {
            tainted.extend(invocation.env.iter().map(|(name, _)| name.clone()));
          } else if argv[0] == "for" {
            tainted.extend(argv.get(1).cloned());
          }
        }
        carries.push(held);
      }
      if tainted.len() == before {
        break carries;
      }
    };
    if tainted.iter().any(|name| can_be_a_setting(name))
      || (!tainted.is_empty() && reaches_variables_by_name(text, &script, &tainted))
      // A process substitution and an array take an output or a word where the walk below does not follow it.
      || (carries.contains(&true)
        && ([">(", "<(", "=("].iter().any(|form| text.contains(form))
          || assigns_in_expansion(text)
          || script.commands.iter().any(substitutes_in_expansion)))
    {
      return None;
    }
    for (at, held) in carries.iter().enumerate() {
      let (one, invocation) = (&script.commands[at], &script.invocations[at]);
      let holds = |word: &str| self.named_by(word) || uses(word, &tainted);
      let takes_output = script.takes(at, &carries);
      let receives =
        |word: &str| holds(word) || takes_output && word.contains(shell_lexer::SUBSTITUTION);
      if one.redirects.iter().any(|redirect| receives(&redirect.target))
        || one.stdin.as_deref().is_some_and(receives)
      {
        return None;
      }
      let argv = invocation.argv.as_slice();
      let program = argv.first().map(|name| base_name(name));
      // The command text that a shell or `ssh` runs is read whether or not the outer words name the entry.
      let nested = match program {
        Some(SSH_PROGRAM) => {
          ssh_call(&argv[1..]).ok().flatten().map(|(_, remote)| remote.join(" "))
        }
        _ => command::nested_text(argv),
      };
      if let Some(nested) = &nested {
        // The text to run is the output of a command that names the entry.
        if takes_output {
          return None;
        }
        let after = self.tainted_variables(nested, &tainted, read)?;
        // `eval` sets its variables in this shell, where the loop above does not see them.
        if program == Some("eval") && after.len() > tainted.len() {
          return None;
        }
      }
      if !held {
        continue;
      }
      if !script.output_is_read(at) || !one.words.ends_with(argv) {
        return None;
      }
      let prefix = one.words.len() - argv.len();
      // A computed option can select a file action. Only follow expansions of known roots.
      if matches!(program, Some("find" | "fd"))
        && argv.iter().zip(&one.expansion_sites[prefix..]).any(|(word, sites)| {
          !sites.is_empty()
            && (word.starts_with('-')
              || !(uses(word, &tainted)
                || word.starts_with("$HOME/")
                || word.starts_with("${HOME}/")))
        })
      {
        return None;
      }
      let mut others: Vec<&String> = one
        .words
        .iter()
        .enumerate()
        .filter(|(index, _)| !runs_from_path(one, invocation, *index))
        .map(|(_, word)| word)
        .collect();
      match program {
        // An assignment or a loop list: its variable carries the entry on.
        None => others.clear(),
        Some("for") => others.clear(),
        Some("echo" | "printf") => {
          let writes_file = one.redirects.iter().any(|redirect| {
            redirect.operator.contains('>')
              && !redirect.operator.ends_with(">&")
              && redirect.target != "/dev/null"
          });
          if writes_file || argv.iter().any(|word| word.starts_with("-v") || self.named_by(word)) {
            return None;
          }
          others.truncate(prefix);
        }
        Some(_) if is_reader(argv) || is_read_only_git(argv) => {
          *read = true;
          others.truncate(prefix);
        }
        Some(SSH_PROGRAM) => {
          if let Ok(Some((_, remote))) = ssh_call(&argv[1..]) {
            others.retain(|word| !remote.contains(word));
          }
        }
        // `eval` runs its arguments, and a shell runs the word after `-c`.
        Some("eval") => others.truncate(prefix),
        Some(_) if nested.is_some() => others.retain(|word| Some(*word) != nested.as_ref()),
        // A program that the rule does not know.
        Some(_) => return None,
      }
      if others.into_iter().any(|word| holds(word)) {
        return None;
      }
    }
    Some(tainted)
  }
}

/// Whether the word at `index` is a command name without a `/`, which the shell finds on `PATH`, so it names no path.
fn runs_from_path(one: &Command, invocation: &Invocation, index: usize) -> bool {
  let argv = invocation.argv.as_slice();
  !argv.is_empty()
    && one.words.ends_with(argv)
    && index == one.words.len() - argv.len()
    && !argv[0].contains('/')
}

/// Whether an assignment to `name` can change a setting that a later program takes a directory from without naming the
/// variable, such as `CARGO_HOME` or `npm_config_cache`.
fn can_be_a_setting(name: &str) -> bool {
  name.len() > 1 && name.contains(|c: char| c.is_ascii_uppercase())
    || std::env::var_os(name).is_some()
    || name.starts_with("npm_config_")
}

/// Whether `word` expands one of `variables`.
fn uses(word: &str, variables: &HashSet<String>) -> bool {
  variables.iter().any(|name| {
    ["$", "${", "${#"].iter().any(|opener| {
      let reference = format!("{opener}{name}");
      word.match_indices(&reference).any(|(at, _)| {
        !word[at + reference.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
      })
    })
  })
}

/// Whether an expansion such as `${name=word}` sets a variable, which the walk over the commands does not see.
fn assigns_in_expansion(text: &str) -> bool {
  text.split("${").skip(1).any(|rest| {
    let rest = rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
    rest.starts_with('=') || rest.starts_with(":=")
  })
}

/// Whether a `${...}` of the command holds a substitution. The lexer marks no word with that substitution, so the walk
/// cannot tell where its output goes.
fn substitutes_in_expansion(one: &Command) -> bool {
  one.words.iter().chain(one.redirects.iter().map(|redirect| &redirect.target)).any(|word| {
    let mut depth = 0usize;
    let mut previous = ' ';
    word.chars().any(|character| {
      match character {
        '{' if previous == '$' => depth += 1,
        '}' => depth = depth.saturating_sub(1),
        _ => {}
      }
      previous = character;
      depth > 0 && character == shell_lexer::SUBSTITUTION
    })
  })
}

/// Whether the text can use a variable without expanding it by its name: an indirect or assigning expansion, a match
/// array, a script that runs in this shell, or a command that exports or aliases the variable.
fn reaches_variables_by_name(text: &str, script: &Script, variables: &HashSet<String>) -> bool {
  text.contains("${!")
    || text.contains("BASH_REMATCH")
    || script.invocations.iter().any(|invocation| {
      let argv = invocation.argv.as_slice();
      match argv.first().map(String::as_str) {
        Some("source" | ".") => true,
        Some("set") => argv.iter().any(|word| word == "allexport" || has_short_option(word, 'a')),
        Some("export" | "declare" | "typeset" | "local" | "readonly") => {
          argv[1..].iter().any(|word| {
            has_short_option(word, 'n')
              || variables.contains(word.split('=').next().unwrap_or(word))
          })
        }
        _ => false,
      }
    })
}

/// Whether `word` is a cluster of short options that holds `option`.
fn has_short_option(word: &str, option: char) -> bool {
  word.starts_with('-') && !word.starts_with("--") && word.contains(option)
}

/// Whether the words call a reader, or a program that only filters the text on its stdin.
fn is_filter(argv: &[String]) -> bool {
  let name = argv.first().map(|word| base_name(word));
  is_reader(argv)
    || matches!(name, Some("cut" | "tr" | "nl" | "column" | "jq" | "echo"))
      && !argv.iter().any(|word| word.contains('$'))
    || name == Some("uniq") && argv[1..].iter().all(|word| word.starts_with('-'))
}

/// Whether the words call a `git` command that only reads.
fn is_read_only_git(argv: &[String]) -> bool {
  if argv.first().is_none_or(|name| base_name(name) != GIT_PROGRAM) {
    return false;
  }
  let mut words = argv[1..].iter();
  let subcommand = loop {
    match words.next().map(String::as_str) {
      Some("-C") => {
        words.next();
      }
      Some("--no-optional-locks" | "--no-pager") => {}
      other => break other,
    }
  };
  const READS: &[&str] = &[
    "log",
    "show",
    "status",
    "diff",
    "rev-list",
    "cat-file",
    "ls-files",
    "ls-tree",
    "grep",
    "blame",
    "describe",
    "for-each-ref",
  ];
  let merge_base = merge_base_args("", "")[0];
  let rev_parse = object_id_args(&[])[0];
  subcommand.is_some_and(|subcommand| {
    READS.contains(&subcommand) || subcommand == merge_base || subcommand == rev_parse
  }) && !words.any(|word| {
    ["--out", "--op", "--ext", "--textc", "-O"].iter().any(|option| word.starts_with(option))
  })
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
  // A brace expansion such as `{-delete,x}` hands `find` or `fd` an option that no word spells.
  let braced_option = || argv.iter().any(|arg| arg.starts_with(['-', '{']) && arg.contains('{'));
  let writes = match name {
    "file" => has_flag('C', &["comp"]),
    "sort" => has_flag('o', &["o", "compress"]),
    "rg" => argv
      .iter()
      .any(|arg| arg == "--pre" || arg.starts_with("--pre=") || arg.starts_with("--hostname-bin")),
    "find" => braced_option() || argv.iter().any(|arg| FIND_ACTIONS.contains(&arg.as_str())),
    "fd" => braced_option() || has_flag('x', &["exec"]) || has_flag('X', &[]),
    "sed" => !sed_only_prints(&argv[1..]),
    _ => false,
  };
  READERS.contains(&name) && !writes
}

/// Whether `sed` with these arguments writes only to its stdout: no `-i` or `-f`, and scripts that `sed_script_prints`
/// accepts.
fn sed_only_prints(args: &[String]) -> bool {
  let mut scripts = Vec::new();
  let mut operands = Vec::new();
  let mut words = args.iter();
  while let Some(word) = words.next() {
    match word.strip_prefix('-') {
      Some(flags) if !flags.is_empty() => {
        let (flags, takes_script) =
          flags.strip_suffix('e').map_or((flags, false), |flags| (flags, true));
        if !flags.chars().all(|flag| "nErsz".contains(flag)) {
          return false;
        }
        if takes_script {
          scripts.extend(words.next());
        }
      }
      _ => operands.push(word),
    }
  }
  if scripts.is_empty() {
    scripts.extend(operands.first().copied());
  }
  scripts.iter().all(|script| sed_script_prints(script))
}

/// Whether each command of a `sed` script is `p`, `d`, `q`, `=`, or an `s` or `y` without the `w` and `e` flags.
fn sed_script_prints(script: &str) -> bool {
  let pattern = r"(?:[0-9]+|\$|/(?:\\.|[^/\\])*/)";
  let address = format!(r"(?:{pattern}(?:\s*,\s*{pattern})?\s*!?\s*)?");
  // The delimiters that the `s` forms take; a script with another one is not read.
  let substitute = ['/', '|', '#', ',', ':', '@']
    .map(|at| {
      let part = format!(r"(?:\\.|[^\\{at}])*");
      let at = regex::escape(&at.to_string());
      format!(r"[sy]{at}{part}{at}{part}{at}[gpiI0-9]*")
    })
    .join("|");
  let one = format!(r"{address}(?:[pdq=]|{substitute})");
  Regex::new(&format!(r"^[\s;]*(?:{one}\s*(?:[;\n][\s;]*|$))*$"))
    .is_ok_and(|whole| whole.is_match(script))
}

#[cfg(test)]
mod tests {
  use super::super::check;

  #[test]
  fn each_reading_form_passes_and_its_nearest_writing_form_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path().to_str().unwrap();
    for (reads, writes) in [
      // `find` and `fd` without an action.
      ("find ~/new /tmp -maxdepth 2 -name x", "find ~/new /tmp -maxdepth 2 -exec mkdir {} ';'"),
      ("find ~/new -type f", "find /tmp -fprint ~/new"),
      ("fd x ~/new", "fd x ~/new -x mkdir"),
      // A substitution whose output only readers get.
      ("r=$(ls -d ~/new /tmp | head -1); echo $r", "r=$(ls -d ~/new | head -1); mkdir $r"),
      (r#"r=`ls -d ~/new`; ls "$r""#, r#"r=`ls -d ~/new`; touch "$r""#),
      (r#"cat "$(ls -d ~/new)/x""#, r#"mkdir "$(realpath ~/new)""#),
      (r#"echo "$(ls ~/new)""#, r#"echo "$(ls -d ~/new)" > /tmp/s"#),
      (r#"r=$(ls -d ~/new); [ -n "$r" ]"#, r#"r=$(ls -d ~/new); bash -c "mkdir $r""#),
      // Pipes, around a command, a group, a loop or a subshell.
      ("ls -d ~/new | cut -c1-9 | sort | uniq -c", "ls -d ~/new | sort | xargs mkdir"),
      ("{ ls -d ~/new; } | head", "{ ls -d ~/new; } | xargs mkdir"),
      ("(ls -d ~/new) 2>&1 | head", "(ls -d ~/new) 2>&1 | xargs mkdir"),
      ("(ls -d ~/new; date) > /tmp/o &", "(ls -d ~/new; date) | sh"),
      ("if ls -d ~/new; then date; fi | head", "if ls -d ~/new; then date; fi | sh"),
      // Loops over home paths.
      (
        r#"for d in ~/new /tmp; do [ -d $d/.git ] && git -C "$d" log -1 && break; done"#,
        "for d in ~/new /tmp; do [ -d $d ] || mkdir $d; done",
      ),
      ("for d in ~/new; do ls ${d}/x; echo $d; done", "for d in ~/new; do git -C $d pull; done"),
      ("for d in ~/new; do e=$d; ls $e; done", "for d in ~/new; do e=$d; cp /tmp/a $e; done"),
      ("for d in ~/new; do ls $d; done", "for d in ~/new; do ls $d; done | xargs mkdir"),
      ("for d in ~/new; do stat $d; done", r#"for d in ~/new; do ./make.sh "$d"; done"#),
      ("for d in ~/new; do du $d; done", "for d in ~/new; do echo $d >> /tmp/s; done"),
      ("for d in ~/new; do wc $d; done", "for CARGO_HOME in ~/new; do ls; done; cargo build"),
      // A path in the pattern of a search program.
      ("grep -c 'at ~/new' /tmp/a", "grep -c x /tmp/a > ~/new"),
      ("rg -n 'x|[~/new$]' /tmp/a | cut -c1-9", "rg -n 'x|[~/new$]' /tmp/a | sh"),
      ("sed -n 's|~/new|x|p' /tmp/a", "sed -n 's|x|y|w ~/new' /tmp/a"),
      ("sed -n '/x/,$p' ~/new/a", "sed -i 's/x/y/' ~/new/a"),
      // The text that `ssh` runs.
      ("ssh h 'for d in ~/new; do ls $d; done'", "ssh h 'for d in ~/new; do mkdir $d; done'"),
      ("( ssh h 'ls ~/new' ) > /tmp/o &", "( ssh h 'ls -d ~/new' ) | xargs mkdir"),
      ("r=$(ssh h 'find ~/new'); echo $r", r#"r=$(ssh h 'ls -d ~/new'); ssh h "mkdir $r""#),
      // A program name that equals the entry is found on `PATH`.
      ("ls ~/new; new --version | head", "ls ~/new; ./new"),
    ] {
      assert!(check(reads, home, true).unwrap().is_none(), "{reads}");
      assert!(check(writes, home, true).unwrap().is_some(), "{writes}");
    }
    for command in [
      r#"cat /dev/null > "$(realpath ~/new)""#,
      "mkdir ${x:-$(realpath ~/new)}",
      r#"r="${x:-`realpath ~/new`}"; mkdir $r"#,
      "time { realpath ~/new; } | xargs mkdir",
      "action=-fprint; find /tmp $action ~/new",
      "action=-x; fd x /tmp $action touch ~/new",
      "while read d; do mkdir $d; done < <(ls -d ~/new)",
      "ls -d ~/new > >(xargs mkdir)",
      "f() (ls -d ~/new); f | xargs mkdir",
      "d=~/new; declare -n r=d; mkdir $r",
      "d=~/new; ls $d; mkdir ${!d}",
      "eval 'd=~/new'; ls $d; mkdir $d",
      "ls ${e=~/new}; mkdir $e",
      "d=~/new; ls ${e:=$d}; mkdir $e",
      "d=~/new; ls $d; printf -vr %s $d; mkdir $r",
      "d=~/new; ls $d; declare -gn r=d; mkdir $r",
      "d=~/new; ls $d; set -ea; ./make.sh",
      "find /tmp {-fprint,-print} ~/new",
      "find /tmp -{fprint,print} ~/new",
      "fd x ~/new {-x,touch} /tmp/a",
    ] {
      assert!(check(command, home, true).unwrap().is_some(), "{command}");
    }
  }
}
