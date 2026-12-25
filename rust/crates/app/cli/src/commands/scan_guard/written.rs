//! The shell scripts that a command starts. The guard looks before the command runs, so a script that the command
//! writes with literal text is not on disk yet and its text is in the command; any other script is read by `disk`.

use std::collections::HashMap;

use super::command::{self as words, base_name};
use super::disk::{Disk, runs_by_shell};
use super::vars::Vars;
use crate::commands::shell_lexer::Command;

/// The shell options that take a separate argument.
const SHELL_ARG_OPTIONS: &[&str] = &["-o", "-O", "--rcfile", "--init-file"];

/// The files written so far, by path, and the output of the last command, which a pipe hands on.
#[derive(Default)]
pub(super) struct Written {
  disk: Disk,
  files: HashMap<String, Text>,
  output: Option<Text>,
}

/// A written text, and the variables that the writing shell expands into it: those of an unquoted heredoc.
#[derive(Clone, Default)]
struct Text {
  body: String,
  vars: Vars,
}

impl Written {
  pub(super) fn is_remote(&self) -> bool {
    self.disk.remote
  }

  pub(super) fn remote() -> Self {
    Self { disk: Disk::remote(), ..Self::default() }
  }

  /// Records what `argv` writes: `cat` of a heredoc, or literal `echo` and `printf` text, redirected to a file or sent
  /// through `tee`. `path` names the file a word stands for.
  pub(super) fn record(
    &mut self,
    command: &Command,
    argv: &[String],
    vars: &Vars,
    path: impl Fn(&str) -> String,
  ) {
    let input = match &command.stdin {
      Some(stdin) => Some(Text {
        body: stdin.clone(),
        vars: if command.heredoc_expansions { vars.clone() } else { Vars::default() },
      }),
      None if command.piped => self.output.take(),
      None => None,
    };
    let name = argv.first().map(|word| base_name(word)).unwrap_or_default();
    let text = match name {
      "cat" if argv[1..].iter().all(|arg| arg == "-") => input,
      "tee" => input,
      "echo" | "printf" if !command.expansions.iter().any(|quoted| *quoted) => {
        literal_output(name, &argv[1..]).map(|body| Text { body, vars: Vars::default() })
      }
      _ => None,
    };
    if name == "tee" {
      let append = argv.iter().any(|arg| arg == "-a" || arg == "--append");
      for file in argv[1..].iter().filter(|arg| !arg.starts_with('-')) {
        self.write(path(file), text.as_ref(), append);
      }
    }
    let mut redirected = false;
    for redirect in &command.redirects {
      // A redirect to a descriptor (`>&`) writes no file.
      if redirect.operator.contains('>') && !redirect.operator.ends_with(">&") {
        redirected = true;
        if redirect.target != "/dev/null" && name != "tee" {
          self.write(path(&redirect.target), text.as_ref(), redirect.operator.ends_with(">>"));
        }
      }
    }
    self.output = if redirected && name != "tee" { None } else { text };
  }

  /// Keeps `text` as the file's content. A redirect of an unknown text, such as the `2>` of a command that starts the
  /// file, changes nothing.
  fn write(&mut self, file: String, text: Option<&Text>, append: bool) {
    let Some(text) = text else {
      return;
    };
    let entry = self.files.entry(file).or_default();
    if !append {
      *entry = Text::default();
    }
    entry.body.push_str(&text.body);
    entry.vars.merge(&text.vars);
  }

  /// The shell script that `argv` starts, by a shell, `source` or its own path. The text is taken out while its own
  /// commands are read, so a script that starts itself ends.
  pub(super) fn take_started(
    &mut self,
    command: &Command,
    argv: &[String],
    path: impl Fn(&str) -> String,
  ) -> Option<Started> {
    let first = argv.first()?;
    let sourced = matches!(first.as_str(), "source" | ".");
    // Where the script's arguments start in `argv`.
    let mut args_from = argv.len();
    let (file, by_path) = if sourced {
      args_from = argv.len().min(2);
      (path(argv.get(1)?), false)
    } else if words::SHELLS.contains(&base_name(first)) {
      let operand = match script_operand(&argv[1..]) {
        Operand::Script(at) => {
          args_from = at + 2;
          argv[at + 1].as_str()
        }
        Operand::Text => return None,
        Operand::None => {
          command.redirects.iter().find(|redirect| redirect.operator == "<")?.target.as_str()
        }
      };
      (path(operand), false)
    } else if first.contains('/') || first.starts_with('$') {
      args_from = 1;
      (path(first), true)
    } else {
      return None;
    };
    let (text, disk) = if let Some(text) = self.files.get(&file) {
      if by_path && !runs_by_shell(&text.body) {
        return None;
      }
      (self.files.remove(&file)?, false)
    } else {
      let body = self.disk.start(&file, by_path)?;
      (Text { body, vars: Vars::default() }, true)
    };
    Some(Started { file, text, sourced, disk, args_from })
  }

  pub(super) fn give_back(&mut self, started: Started) {
    if started.disk {
      self.disk.finish();
    } else {
      self.files.insert(started.file, started.text);
    }
  }
}

impl Started {
  pub(super) fn body(&self) -> &str {
    &self.text.body
  }

  /// Whether the text was read from disk, not written by the command.
  pub(super) fn on_disk(&self) -> bool {
    self.disk
  }

  /// The variables that were expanded into the text when it was written.
  pub(super) fn written_vars(&self) -> &Vars {
    &self.text.vars
  }
}

/// A shell script that a command starts.
pub(super) struct Started {
  file: String,
  disk: bool,
  text: Text,
  /// Whether it runs in the current shell, with its variables.
  pub sourced: bool,
  /// Where its arguments start in the words of the call.
  pub args_from: usize,
}

enum Operand {
  /// The position of the script's name in the shell's arguments.
  Script(usize),
  /// The shell reads its command text from `-c`.
  Text,
  None,
}

fn script_operand(args: &[String]) -> Operand {
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    if arg == "--" {
      return args.get(index + 1).map_or(Operand::None, |_| Operand::Script(index + 1));
    }
    if !arg.starts_with(['-', '+']) {
      return Operand::Script(index);
    }
    if arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c') {
      return Operand::Text;
    }
    index += if SHELL_ARG_OPTIONS.contains(&arg.as_str()) { 2 } else { 1 };
  }
  Operand::None
}

/// The text that `echo` or `printf` writes for literal arguments, with `\n` and `\t` read as the characters.
fn literal_output(name: &str, args: &[String]) -> Option<String> {
  let unescape = |text: &str| text.replace("\\n", "\n").replace("\\t", "\t");
  if name == "echo" {
    let start =
      args.iter().position(|arg| !matches!(arg.as_str(), "-n" | "-e" | "-E")).unwrap_or(args.len());
    return Some(format!("{}\n", unescape(&args[start..].join(" "))));
  }
  let args = args.strip_prefix(&["--".to_string()]).unwrap_or(args);
  let (format, values) = args.split_first()?;
  let format = unescape(format);
  let mut values = values.iter();
  let mut text = String::new();
  loop {
    let before = values.len();
    for (at, piece) in format.split("%s").enumerate() {
      if at > 0 {
        text.push_str(values.next().map_or("", String::as_str));
      }
      text.push_str(piece);
    }
    // `printf` repeats its format until the values are used up.
    if values.len() == 0 || values.len() == before {
      return Some(text);
    }
  }
}
