//! A `for` loop over plain words gives its variable one known value per item, so a write target that names only such
//! variables is read once per combination of items and each resulting path judged. The reading fails closed. A text
//! that can change a variable where the guard does not follow it (`poisons`) binds nothing. A variable that the loop
//! sets another way (an assignment, `read`, `printf -v`, a nested loop on the same name) is not bound, and neither is
//! one whose loop's own shell may change directory, which leaves a later iteration's directory unproved. A subshell
//! that sets the variable, or that loops and changes directory, unbinds it for its own commands.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::paths;
use regex::Regex;

use crate::commands::shell_lexer::{self, Command, SUBSTITUTION};

use super::super::command::{self, KEYWORDS, assignment, base_name, export_assignments};
use super::super::vars::Vars;
use super::rule::WriteJudge;

/// The variables one command's write targets may expand through: each name's item words.
pub(super) type Bindings = HashMap<String, Vec<String>>;

/// The per-command bindings of one shell text, indexed as `shell_lexer::commands` returns it.
pub(super) struct Loops {
  per_command: Vec<Option<Bindings>>,
}

impl Loops {
  /// The bindings each command of `commands` sees. With `track` off the vector is empty marks: the rule does not
  /// read loop variables, so nothing is computed.
  pub(super) fn new(text: &str, commands: &[Command], track: bool) -> Loops {
    if !track || poisons(text, commands) {
      return Loops { per_command: vec![None; commands.len()] };
    }
    let mut infos: HashMap<usize, FrameInfo> = HashMap::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut active: Vec<Vec<usize>> = vec![Vec::new(); commands.len()];
    for (index, command) in commands.iter().enumerate() {
      for keyword in leading_keywords(command) {
        match keyword {
          "done" => {
            if let Some(frame) = stack.pop()
              && frame.for_loop
              && let Some(outer) =
                stack.iter().rev().find(|open| open.for_loop && open.name == frame.name)
              && let Some(info) = infos.get_mut(&outer.id)
            {
              // The inner loop leaves its last item in the shared variable, so the outer binding is unproved too.
              info.tainted = true;
            }
          }
          "while" | "until" => stack.push(Frame::other(index, command)),
          _ => {}
        }
      }
      // After the `done`s: the redirects of a `done` expand before its loop sets the variable.
      active[index] = stack.iter().filter(|frame| frame.for_loop).map(|frame| frame.id).collect();
      if let Some(frame) = for_header(command, index) {
        let nested = stack.iter().any(|open| open.for_loop && open.name == frame.name);
        if nested {
          // A loop on the name the outer loop bound sets the variable another way.
          if let Some(outer) =
            stack.iter().rev().find(|open| open.for_loop && open.name == frame.name)
            && let Some(info) = infos.get_mut(&outer.id)
          {
            info.tainted = true;
          }
        }
        infos.insert(
          index,
          FrameInfo {
            name: frame.name.clone(),
            items: frame.items.clone(),
            scope: frame.scope.clone(),
            tainted: nested,
          },
        );
        stack.push(frame);
      }
      apply_sets(&stack, &mut infos, command, command_sets(command));
      if command_changes_dir(command)
        && let Some(outer) = stack.iter().find(|frame| frame.scope == command.scope)
      {
        // A directory change in a loop's own shell reaches every later iteration, the iterations of each loop inside
        // it included, so no item's path is proved there.
        for (&id, info) in &mut infos {
          info.tainted |= id >= outer.id && info.scope.starts_with(&command.scope);
        }
      }
    }
    let sets: Vec<Sets> = commands.iter().map(command_sets).collect();
    let moves: Vec<bool> = commands.iter().map(command_changes_dir).collect();
    let mut per_command = Vec::with_capacity(commands.len());
    for (command, ids) in commands.iter().zip(&active) {
      // A `$name` the shell reads as text is no reference to the loop variable.
      let literal = &command.literal_dollars;
      let mut bindings = Bindings::new();
      for id in ids.iter().rev() {
        let Some(info) = infos.get(id) else { continue };
        let written_as_text = |word: &String| {
          word.contains(&format!("${}", info.name)) || word.contains(&format!("${{{}", info.name))
        };
        if info.tainted
          || literal.iter().any(written_as_text)
          || subshell_unbinds(info, command, commands, &sets, &moves)
        {
          continue;
        }
        if let Some(items) = &info.items {
          bindings.entry(info.name.clone()).or_insert_with(|| items.clone());
        }
      }
      per_command.push((!bindings.is_empty()).then_some(bindings));
    }
    Loops { per_command }
  }

  /// The bindings command `index` sees, `None` where no clean loop variable is bound.
  pub(super) fn at(&self, index: usize) -> Option<&Bindings> {
    self.per_command.get(index).and_then(Option::as_ref)
  }
}

/// One open `for`/`select` or `while`/`until`. Only `For` binds a name; `Other` keeps `done` matched to its loop.
struct Frame {
  /// The header command's index, which identifies the frame.
  id: usize,
  name: String,
  /// The item words of a `for`/`select`, `None` where they are not all plain words.
  items: Option<Vec<String>>,
  scope: Vec<usize>,
  for_loop: bool,
}

impl Frame {
  fn other(id: usize, command: &Command) -> Frame {
    Frame { id, name: String::new(), items: None, scope: command.scope.clone(), for_loop: false }
  }
}

/// What a `for`/`select` frame resolved to for the bindings pass.
struct FrameInfo {
  name: String,
  items: Option<Vec<String>>,
  scope: Vec<usize>,
  tainted: bool,
}

/// Whether a subshell between the frame and `command` may give the variable another value there, or repeats commands
/// around a directory change.
fn subshell_unbinds(
  info: &FrameInfo,
  command: &Command,
  commands: &[Command],
  sets: &[Sets],
  moves: &[bool],
) -> bool {
  commands.iter().enumerate().any(|(index, other)| {
    let scope = &other.scope;
    scope.len() > info.scope.len()
      && command.scope.starts_with(scope)
      && (sets[index].all
        || sets[index].names.iter().any(|name| sets_reach(name, &info.name))
        || (moves[index]
          && commands.iter().any(|inner| {
            inner.scope.starts_with(scope) && leading_keywords(inner).any(|word| word == "done")
          })))
  })
}

/// The reserved words that can lead a command, in order.
fn leading_keywords(command: &Command) -> impl Iterator<Item = &str> {
  command.words.iter().take_while(|word| KEYWORDS.contains(&word.as_str())).map(String::as_str)
}

/// The `for` or `select` frame `command` opens, or `None`. The variable binds only for a `for` whose list is `in`
/// followed by words that are all plain. A `select` variable is also empty on an unlisted answer.
fn for_header(command: &Command, id: usize) -> Option<Frame> {
  let start = shell_lexer::command_start(&command.words)?;
  let word = command.words.get(start)?;
  // After an assignment, `for` is an ordinary command word and opens no loop.
  let reserved = command.words[..start].iter().all(|word| KEYWORDS.contains(&word.as_str()));
  if !reserved || (word != "for" && word != "select") {
    return None;
  }
  let name = command.words.get(start + 1).cloned().unwrap_or_default();
  let listed = command.words.get(start + 2).is_some_and(|word| word == "in");
  let items = if word == "for" && ident(&name) && !shell_owned(&name) && listed {
    let items: Vec<String> = command.words[start + 3..].to_vec();
    (!items.is_empty() && items.iter().all(|item| plain_word(item))).then_some(items)
  } else {
    None
  };
  Some(Frame { id, name, items, scope: command.scope.clone(), for_loop: true })
}

/// Whether `name` is a shell variable name.
fn ident(name: &str) -> bool {
  let mut chars = name.chars();
  chars.next().is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
    && chars.all(|character| character == '_' || character.is_ascii_alphanumeric())
}

/// Whether bash may set `name` by itself (`$_`, `RANDOM`, `SECONDS`, `BASH_*`): those names are `_` or all capitals.
fn shell_owned(name: &str) -> bool {
  name == "_"
    || (name.len() > 1 && !name.contains(|character: char| character.is_ascii_lowercase()))
}

/// Whether a `for` item is a plain word: no glob, brace expansion, variable or command substitution, nothing that a
/// quoted item would read differently (empty, whitespace, `~`), and no leading `-`, which a command reads as an option.
fn plain_word(word: &str) -> bool {
  !word.is_empty()
    && !word.starts_with('-')
    && !word.contains(char::is_whitespace)
    && !word.contains(['$', SUBSTITUTION, '*', '?', '[', '{', '~'])
}

/// Whether `text` can change a loop variable, or what `$name` stands for, where the per-command reading does not
/// follow it: a function definition, an arithmetic `((`, a `trap`, `source`, `eval`, `let`, `alias` or loaded
/// builtin, a variable attribute, a `mapfile` callback, `wait -p`, `coproc`, a `{NAME}>` redirect, a new `IFS`, a
/// name or command word the shell computes, a loop's reserved word written so that bash reads it as a command, or a
/// `for` whose body is no `do` list (a `{ }` body has no `done` to end its frame).
fn poisons(text: &str, commands: &[Command]) -> bool {
  static FUNCTION: OnceLock<Regex> = OnceLock::new();
  let function = FUNCTION.get_or_init(|| {
    Regex::new(
      r#"(?m)(?:^|[;&|(){}!]|\b(?:then|do|else|elif|if|while|until|time)\b)[ \t]*(?:function[ \t]+\S|[^\s;&|()<>'"=$`]+[ \t]*\([ \t]*\)(?:\s|#[^\n]*\n)*(?:[{(]|\[\[|(?:if|for|while|until|case|select)\b))"#,
    )
    .expect("function definition pattern is valid")
  });
  // `{NAME}>file` makes bash store the descriptor number in NAME.
  static DESCRIPTOR: OnceLock<Regex> = OnceLock::new();
  let descriptor = DESCRIPTOR.get_or_init(|| {
    Regex::new(r"\{[A-Za-z_]\w*(?:\[[^\]\n]*\])?\}[<>]")
      .expect("descriptor variable pattern is valid")
  });
  // Bash joins a continued line before it reads it.
  let text = &text.replace("\\\n", "");
  text.contains("((")
    || descriptor.is_match(text)
    || function.is_match(text)
    || commands.iter().enumerate().any(|(index, command)| {
      let sets = command_sets(command);
      if command.disguised_keyword
        || timed_loop(command)
        || sets.all
        || sets.names.iter().any(|name| sets_reach(name, "IFS"))
        || for_header(command, 0).is_some_and(|frame| {
          frame.name == "IFS" || !opens_do_list(command, &commands[index + 1..])
        })
      {
        return true;
      }
      let Ok(invocation) = command::unwrap(&command.words) else {
        return true;
      };
      let argv = invocation.argv.as_slice();
      let Some(program) = argv.first() else {
        return invocation.env.iter().any(|(name, _)| name == "IFS");
      };
      let args = &argv[1..];
      let sets_ifs = || args.iter().any(|arg| arg.starts_with("IFS="));
      match base_name(program) {
        "trap" | "source" | "." | "eval" | "let" | "alias" | "coproc" => true,
        "enable" => has_flag(args, "f"),
        "declare" | "typeset" | "local" => has_flag(args, "nilucI") || sets_ifs(),
        "export" | "readonly" => sets_ifs(),
        "mapfile" | "readarray" => has_flag(args, "C"),
        "wait" => has_flag(args, "p"),
        _ => false,
      }
    })
}

/// Whether the next command of the `for` header's own shell starts its `do` list. The commands of a substitution that
/// the list's first command holds stand before it, in a deeper scope.
fn opens_do_list(header: &Command, rest: &[Command]) -> bool {
  let next = rest.iter().find(|command| command.scope == header.scope);
  next.is_some_and(|command| command.words.first().is_some_and(|word| word == "do"))
}

/// Whether `command` opens a loop after `time`, which the frame reading does not see.
fn timed_loop(command: &Command) -> bool {
  let mut rest =
    command.words.iter().skip_while(|word| KEYWORDS.contains(&word.as_str())).map(String::as_str);
  rest.next() == Some("time")
    && rest
      .find(|word| *word != "-p")
      .is_some_and(|word| ["for", "select", "while", "until"].contains(&word))
}

/// The `NAME` of `NAME+=value`, or `None`.
fn plus_name(word: &str) -> Option<String> {
  let (name, _) = word.split_once("+=")?;
  ident(name).then(|| name.to_string())
}

/// The `NAME` of an array-element assignment `NAME[SUBSCRIPT]=VALUE` or `NAME[SUBSCRIPT]+=VALUE`, which
/// `assignment` does not read as an assignment. Bash runs a lone one as an assignment that sets `NAME`.
fn array_assignment(word: &str) -> Option<String> {
  let open = word.find('[')?;
  let name = &word[..open];
  if !ident(name) {
    return None;
  }
  let rest = &word[open..];
  let close = rest.find(']')?;
  let tail = &rest[close + 1..];
  (tail.starts_with('=') || tail.starts_with("+=")).then(|| name.to_string())
}

/// The variables that the leading `NAME+=VALUE` and array-element words set, and with no command word after them, the
/// plain assignments beside them. A word that is neither an assignment nor a reserved word is the command word.
fn leading_names(words: &[String]) -> HashSet<String> {
  let mut appended = HashSet::new();
  let mut plain = HashSet::new();
  for word in words {
    if KEYWORDS.contains(&word.as_str()) {
      continue;
    }
    if let Some(name) = array_assignment(word).or_else(|| plus_name(word)) {
      appended.insert(name);
    } else if let Some((name, _)) = assignment(word) {
      plain.insert(name);
    } else {
      return appended;
    }
  }
  appended.extend(plain);
  appended
}

/// Whether the leading options of `args` hold one of `flags`.
fn has_flag(args: &[String], flags: &str) -> bool {
  args
    .iter()
    .take_while(|arg| arg.starts_with(['-', '+']) && *arg != "--")
    .any(|arg| !arg.starts_with("--") && arg[1..].contains(|flag| flags.contains(flag)))
}

/// Whether a set name reaches a loop variable: the name itself, or `NAME[SUBSCRIPT]` on it.
fn sets_reach(name: &str, frame: &str) -> bool {
  name == frame || name.strip_prefix(frame).is_some_and(|rest| rest.starts_with('['))
}

/// The variables `command` can set in its own shell, as names, or `all` when it can set any of them. A command
/// whose `argv` is empty is a pure assignment, so its environment names are shell variables; with a command word
/// they are only that command's environment.
fn command_sets(command: &Command) -> Sets {
  let mut sets = command_sets_inner(command);
  sets.names.extend(leading_names(&command.words));
  // A name the shell computes (`printf -v "$v"`, `read {a,b}`) can be any name.
  sets.all |= sets.names.iter().any(|name| name.contains(['$', '{', SUBSTITUTION]));
  sets
}

fn command_sets_inner(command: &Command) -> Sets {
  let Ok(invocation) = command::unwrap(&command.words) else {
    return Sets::default();
  };
  let argv = invocation.argv.as_slice();
  if argv.is_empty() {
    let names = invocation.env.iter().map(|(name, _)| name.clone()).collect();
    return Sets { names, all: false };
  }
  // An appending or array-element word is an assignment, which `leading_names` reads.
  if plus_name(&argv[0]).is_some() || array_assignment(&argv[0]).is_some() {
    return Sets::default();
  }
  // A command word the shell computes can be any builtin.
  if computed(&argv[0]) {
    return Sets { names: HashSet::new(), all: true };
  }
  match base_name(&argv[0]) {
    "export" | "declare" | "typeset" | "local" | "readonly" => Sets {
      names: export_assignments(argv)
        .into_iter()
        .map(|(name, _)| name)
        .chain(argv[1..].iter().filter_map(|word| array_assignment(word)))
        .chain(argv[1..].iter().filter_map(|word| plus_name(word)))
        .collect(),
      // A computed word before any `=` can be any assignment or option.
      all: argv[1..]
        .iter()
        .any(|word| word.split('=').next().is_some_and(|name| name.contains(['$', SUBSTITUTION]))),
    },
    "read" => Sets { names: read_names(&argv[1..]), all: false },
    "mapfile" | "readarray" => {
      Sets { names: mapfile_name(&argv[1..]).into_iter().collect(), all: false }
    }
    // A computed first word can be `-v`.
    "printf" => Sets {
      names: printf_v(&argv[1..]).into_iter().collect(),
      all: argv.get(1).is_some_and(|word| word.starts_with('$')),
    },
    "unset" => Sets { names: unset_names(&argv[1..]), all: false },
    // Each operand may be the name, after `--` or not.
    "getopts" => Sets {
      names: ["OPTARG", "OPTIND", "OPTERR"]
        .into_iter()
        .map(String::from)
        .chain(argv[1..].iter().cloned())
        .collect(),
      all: false,
    },
    _ => Sets::default(),
  }
}

/// Whether the shell computes the command word `word`: an expansion, or a brace or glob pattern. `[` is a command.
fn computed(word: &str) -> bool {
  word.contains(['$', '`', '{', '*', '?', SUBSTITUTION]) && word != "{"
}

/// Whether one command can change the directory of the shell that runs it: a `cd`, `pushd` or `popd`, or a command
/// word the shell computes. A subshell or substitution command is skipped by the caller's scope check, as its
/// directory never reaches the caller.
fn command_changes_dir(command: &Command) -> bool {
  // A background command runs in a subshell of its own, so it changes no caller's directory.
  if command.background {
    return false;
  }
  let Ok(invocation) = command::unwrap(&command.words) else {
    return false;
  };
  invocation.argv.first().is_some_and(|program| {
    computed(program) || matches!(base_name(program), "cd" | "pushd" | "popd")
  })
}

/// Marks each `for` frame `sets` touches: every frame at the command's scope for `all`, else the innermost frame
/// binding each name at that scope. A set inside a subshell or substitution runs in a deeper scope and marks none.
fn apply_sets(
  stack: &[Frame],
  infos: &mut HashMap<usize, FrameInfo>,
  command: &Command,
  sets: Sets,
) {
  let ids: Vec<usize> = if sets.all {
    stack
      .iter()
      .filter(|frame| frame.for_loop && frame.scope == command.scope)
      .map(|frame| frame.id)
      .collect()
  } else {
    sets
      .names
      .iter()
      .filter_map(|name| {
        stack.iter().rev().find(|frame| {
          frame.for_loop && frame.scope == command.scope && sets_reach(name, &frame.name)
        })
      })
      .map(|frame| frame.id)
      .collect()
  };
  for id in ids {
    if let Some(info) = infos.get_mut(&id) {
      info.tainted = true;
    }
  }
}

/// What one command can set: variable names, or `all`.
#[derive(Default)]
struct Sets {
  names: HashSet<String>,
  all: bool,
}

/// The variables `read ARGS` sets: every operand that is not an option or an option's value. `-a` names the array
/// variable itself. With no operand, `read` sets `REPLY`.
fn read_names(args: &[String]) -> HashSet<String> {
  let mut names = HashSet::new();
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    if arg == "--" {
      names.extend(args[index + 1..].iter().cloned());
      break;
    }
    if arg.starts_with('-') && arg != "-" {
      let (flag, value, words) = option_value(args, index, "adinNptu");
      if flag == Some('a') {
        names.extend(value);
      }
      index += words;
    } else {
      names.insert(arg.clone());
      index += 1;
    }
  }
  if names.is_empty() {
    names.insert("REPLY".to_string());
  }
  names
}

/// The variable `mapfile`/`readarray` sets: its first operand that is not an option or an option's value.
fn mapfile_name(args: &[String]) -> Option<String> {
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    if arg == "--" {
      return args.get(index + 1).cloned();
    }
    if arg.starts_with('-') && arg != "-" {
      index += option_value(args, index, "COcdnsu").2;
    } else {
      return Some(arg.clone());
    }
  }
  None
}

/// The option of the cluster `args[index]` (such as `-ra`) that takes a value, its value, and the words both fill.
/// The value is the rest of the cluster, else the next word.
fn option_value(
  args: &[String],
  index: usize,
  takers: &str,
) -> (Option<char>, Option<String>, usize) {
  let cluster = &args[index][1..];
  let Some((at, flag)) = cluster.char_indices().find(|(_, flag)| takers.contains(*flag)) else {
    return (None, None, 1);
  };
  let attached = &cluster[at + flag.len_utf8()..];
  if attached.is_empty() {
    (Some(flag), args.get(index + 1).cloned(), 2)
  } else {
    (Some(flag), Some(attached.to_string()), 1)
  }
}

/// The variable `printf -v NAME` sets, or `None`. `-v` counts only before the format word.
fn printf_v(args: &[String]) -> Option<String> {
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    if arg == "--" || !arg.starts_with('-') || arg == "-" {
      return None;
    }
    if arg == "-v" {
      return args.get(index + 1).cloned();
    }
    if let Some(name) = arg.strip_prefix("-v").filter(|rest| !rest.is_empty()) {
      return Some(name.to_string());
    }
    index += 1;
  }
  None
}

/// The names `unset` removes: its operands after the `-f`/`-v` flags.
fn unset_names(args: &[String]) -> HashSet<String> {
  let mut names = HashSet::new();
  let mut options = true;
  for arg in args {
    if options && arg == "--" {
      options = false;
      continue;
    }
    if options
      && arg.starts_with('-')
      && arg != "-"
      && arg[1..].chars().all(|flag| "fv".contains(flag))
    {
      continue;
    }
    names.insert(arg.clone());
  }
  names
}

/// The judge `rule` applies with each loop variable expanded to its items: `text` is read once per item
/// combination and each resulting path judged. An arithmetic context (`[[ n=5 -eq 0 ]]`, `a[y]=1`) can assign the
/// variable in forms the text does not show, but only an integer, so each target must pass with one too. A target that
/// still names an unknown variable is judged as written, so it keeps the cannot-read refusal.
pub(super) fn expanded_judge<'a>(
  inner: &'a WriteJudge<'a>,
  bindings: &'a Bindings,
  store: String,
) -> Box<WriteJudge<'a>> {
  let mut vars = Vars::default();
  vars.define(CHARLIEBOT_HOME_ENV, vec![store]);
  for (name, items) in bindings {
    vars.define(name, items.iter().cloned().chain(["0".to_string()]).collect());
  }
  Box::new(move |text, dir, roots| {
    if !text.contains('$') {
      return inner(text, dir, roots);
    }
    let home = paths::display(&roots.home);
    // Read as quoted: no item holds whitespace, so any in `text` was quoted and belongs to the one path.
    let values = vars.expand(text, true, &home);
    if values.is_empty() {
      return inner(text, dir, roots);
    }
    values.iter().find_map(|value| inner(value, dir, roots))
  })
}
