//! Python program text, read for the wait guard: where its string literals are, when the program only handles text.
//!
//! A program is read only when it starts no process and runs no other text. The test is an allow list: the modules it
//! imports, the attributes of `os` and `sys` it names, and no name that reaches another object by its text. A program
//! that this reader cannot settle is not read.

use std::ops::Range;

/// The standard modules that start no process and run no text on their own.
const MODULES: &[&str] = &[
  "__future__",
  "argparse",
  "ast",
  "base64",
  "bisect",
  "collections",
  "copy",
  "csv",
  "dataclasses",
  "datetime",
  "decimal",
  "difflib",
  "enum",
  "errno",
  "fcntl",
  "fnmatch",
  "functools",
  "glob",
  "gzip",
  "hashlib",
  "heapq",
  "html",
  "io",
  "itertools",
  "json",
  "math",
  "os",
  "os.path",
  "pathlib",
  "random",
  "re",
  "shlex",
  "shutil",
  "signal",
  "stat",
  "statistics",
  "string",
  "struct",
  "sys",
  "tempfile",
  "textwrap",
  "time",
  "tomllib",
  "typing",
  "unicodedata",
  "urllib.parse",
  "uuid",
  "zlib",
];

const OS_ATTRIBUTES: &[&str] = &[
  "chdir",
  "chmod",
  "cpu_count",
  "devnull",
  "environ",
  "fsync",
  "getcwd",
  "getenv",
  "getpid",
  "getuid",
  "link",
  "linesep",
  "listdir",
  "lstat",
  "makedirs",
  "mkdir",
  "path",
  "readlink",
  "remove",
  "rename",
  "replace",
  "rmdir",
  "scandir",
  "sep",
  "stat",
  "symlink",
  "unlink",
  "utime",
  "walk",
];

const SYS_ATTRIBUTES: &[&str] = &[
  "argv",
  "exit",
  "maxsize",
  "path",
  "platform",
  "setrecursionlimit",
  "stderr",
  "stdin",
  "stdout",
  "version",
  "version_info",
];

/// The names that run text, or reach an object by its name.
const FORBIDDEN_NAMES: &[&str] =
  &["breakpoint", "eval", "exec", "get_type_hints", "getattr", "globals", "locals", "vars"];

/// The names with a leading underscore that a program may use.
const DUNDERS: &[&str] = &["__doc__", "__file__", "__future__", "__init__", "__main__", "__name__"];

pub(super) struct Program {
  /// The content of each string literal, quotes excluded, as character ranges of the program. Literals that only
  /// space, `+` or a continuation separates are one group, since they make one text. An f-string's `{...}` parts are
  /// code and are in no range.
  pub(super) literals: Vec<Vec<Range<usize>>>,
  /// The modules the program imports.
  pub(super) modules: Vec<String>,
}

/// The program in `text`, when it starts no process and runs no other text.
pub(super) fn text_only_program(text: &[char]) -> Option<Program> {
  let mut scan = Scan::default();
  scan.code(text, 0)?;
  let modules = check(&scan.tokens)?;
  Some(Program { literals: scan.literals, modules })
}

#[derive(Default)]
struct Scan {
  /// The words and punctuation of the code. `\n` ends a statement, and a string literal is `""`.
  tokens: Vec<String>,
  literals: Vec<Vec<Range<usize>>>,
  /// Whether the last token is a string literal, or a `+` after one, so that the next literal joins its group.
  joins: bool,
}

impl Scan {
  fn code(&mut self, text: &[char], offset: usize) -> Option<()> {
    let mut at = 0;
    let mut depth = 0usize;
    while at < text.len() {
      let character = text[at];
      if character == '#' {
        let end = text[at..].iter().position(|&one| one == '\n').map_or(text.len(), |n| at + n);
        // A coding comment changes how Python reads the whole program.
        let comment: String = text[at..end].iter().collect();
        if comment.contains("coding:") || comment.contains("coding=") {
          return None;
        }
        at = end;
      } else if character == '"' || character == '\'' {
        at = self.literal(text, at, offset, "")?;
      } else if character == '_' || character.is_ascii_alphanumeric() {
        let end = text[at..]
          .iter()
          .position(|&one| !(one == '_' || one.is_ascii_alphanumeric()))
          .map_or(text.len(), |n| at + n);
        let word: String = text[at..end].iter().collect();
        let prefix = word.to_ascii_lowercase();
        if matches!(text.get(end), Some('"' | '\''))
          && ["r", "b", "u", "f", "rb", "br", "rf", "fr"].contains(&prefix.as_str())
        {
          at = self.literal(text, end, offset, &prefix)?;
        } else {
          self.push(word);
          at = end;
        }
      } else if character == '\\' && text.get(at + 1) == Some(&'\n') {
        at += 2;
      } else if character == '\n' || character == ';' {
        if depth == 0 || character == ';' {
          self.push("\n".to_string());
        }
        at += 1;
      } else if character.is_ascii_whitespace() {
        at += 1;
      } else if character.is_ascii() {
        match character {
          '(' | '[' | '{' => depth += 1,
          ')' | ']' | '}' => depth = depth.saturating_sub(1),
          _ => {}
        }
        let joins = self.joins && character == '+';
        self.push(character.to_string());
        self.joins = joins;
        at += 1;
      } else {
        // Python folds some non-ASCII names into ASCII ones.
        return None;
      }
    }
    Some(())
  }

  fn push(&mut self, token: String) {
    self.joins = false;
    self.tokens.push(token);
  }

  /// Reads the literal whose quote is at `text[at]` and returns the index after it.
  fn literal(&mut self, text: &[char], at: usize, offset: usize, prefix: &str) -> Option<usize> {
    let quote = text[at];
    let triple = text.get(at + 1) == Some(&quote) && text.get(at + 2) == Some(&quote);
    let width = if triple { 3 } else { 1 };
    let start = at + width;
    let mut end = start;
    loop {
      let one = *text.get(end)?;
      if one == '\\' {
        end += 2;
      } else if one == quote && (0..width).all(|n| text.get(end + n) == Some(&quote)) {
        break;
      } else if one == '\n' && !triple {
        return None;
      } else {
        end += 1;
      }
    }
    let mut parts = Vec::new();
    let mut expressions = Vec::new();
    if prefix.contains('f') {
      let mut part = start;
      let mut here = start;
      while here < end {
        if matches!(text[here], '{' | '}') && text.get(here + 1) == Some(&text[here]) {
          here += 2;
        } else if text[here] == '{' {
          let mut open = 0usize;
          let mut close = here;
          loop {
            match text.get(close).filter(|_| close < end)? {
              '{' => open += 1,
              '}' => open -= 1,
              '"' | '\'' | '#' | '\\' => return None,
              _ => {}
            }
            if open == 0 {
              break;
            }
            close += 1;
          }
          parts.push(offset + part..offset + here);
          expressions.push(here + 1..close);
          here = close + 1;
          part = here;
        } else {
          here += 1;
        }
      }
      parts.push(offset + part..offset + end);
    } else {
      parts.push(offset + start..offset + end);
    }
    match self.literals.last_mut() {
      Some(group) if self.joins => group.extend(parts),
      _ => self.literals.push(parts),
    }
    self.push("\"\"".to_string());
    for expression in expressions {
      self.push("(".to_string());
      self.code(&text[expression.clone()], offset + expression.start)?;
      self.push(")".to_string());
    }
    self.joins = true;
    Some(end + width)
  }
}

/// The modules that `tokens` import, when no statement can start a process or run text.
fn check(tokens: &[String]) -> Option<Vec<String>> {
  let mut modules = Vec::new();
  for statement in tokens.split(|token| token == "\n") {
    let words: Vec<&str> = statement.iter().map(String::as_str).collect();
    if words.contains(&"import") {
      modules.extend(imported(&words)?);
      continue;
    }
    for (at, &word) in words.iter().enumerate() {
      let before = at.checked_sub(1).map(|n| words[n]);
      let after = words.get(at + 1).copied();
      let dotted = before == Some(".");
      if FORBIDDEN_NAMES.contains(&word)
        || (word.starts_with('_') && word != "_" && (dotted || word.starts_with("__")))
          && !DUNDERS.contains(&word)
        || (word == "compile" && !(dotted && at >= 2 && words[at - 2] == "re"))
        || (word == "help" && after == Some("("))
      {
        return None;
      }
      let attributes = match word {
        "os" => OS_ATTRIBUTES,
        "sys" => SYS_ATTRIBUTES,
        _ => continue,
      };
      let attribute = words.get(at + 2).copied()?;
      if dotted || after != Some(".") || !attributes.contains(&attribute) {
        return None;
      }
    }
  }
  Some(modules)
}

/// The modules of an `import` or `from ... import` statement, when each is in `MODULES` and no name it binds stands for
/// `os`, `sys` or a private object.
fn imported(words: &[&str]) -> Option<Vec<String>> {
  let is_name =
    |word: &str| word.starts_with(|first: char| first == '_' || first.is_ascii_alphabetic());
  let dotted_name = |rest: &mut &[&str]| -> Option<String> {
    let mut name = rest.first().copied().filter(|word| is_name(word))?.to_string();
    *rest = &rest[1..];
    while let [".", next, tail @ ..] = *rest {
      name = format!("{name}.{next}");
      *rest = tail;
    }
    Some(name)
  };
  let allowed = |module: &String| MODULES.contains(&module.as_str());
  let private = |name: &str| name == "os" || name == "sys" || name.starts_with('_');
  match words {
    ["import", rest @ ..] => {
      let mut rest = rest;
      let mut modules = Vec::new();
      loop {
        let module = dotted_name(&mut rest).filter(allowed)?;
        if let ["as", alias, tail @ ..] = rest {
          if module.starts_with("os") || module == "sys" || private(alias) {
            return None;
          }
          rest = tail;
        }
        modules.push(module);
        match rest {
          [] => return Some(modules),
          [",", tail @ ..] => rest = tail,
          _ => return None,
        }
      }
    }
    ["from", rest @ ..] => {
      let mut rest = rest;
      let module = dotted_name(&mut rest).filter(allowed)?;
      let ["import", names @ ..] = rest else {
        return None;
      };
      let plain = names
        .iter()
        .all(|name| matches!(*name, "(" | ")" | ",") || (is_name(name) && !private(name)));
      (plain && module != "os" && module != "sys").then(|| vec![module])
    }
    _ => None,
  }
}
