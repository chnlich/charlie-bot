//! Reads a Python or Node program that a command runs, and says whether it walks the session store: its text names the
//! store and enumerates it. A file is read with the modules that it imports from its own directory, within a fixed
//! number of files of a bounded size, so the hook stays fast. A program that cannot be read walks nothing.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use super::super::command::{base_name, is_python};
use super::super::words::names_one_session;

/// A larger file is not read.
const MAX_FILE_BYTES: u64 = 256 * 1024;

/// The most imported modules read for one program.
const MAX_MODULES: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Language {
  Python,
  Node,
}

/// The program that a command runs: its text, or its file.
pub(super) enum Program {
  Text(String),
  File(Language, String),
}

/// The program that `argv` runs, with `stdin` as the command's heredoc.
pub(super) fn program(argv: &[String], stdin: Option<&str>) -> Option<Program> {
  let first = argv.first()?;
  let name = base_name(first);
  let language = if is_python(name) {
    Language::Python
  } else if matches!(name, "node" | "nodejs") {
    Language::Node
  } else {
    let language = language_of(first)?;
    return first.contains('/').then(|| Program::File(language, first.clone()));
  };
  let mut args = argv[1..].iter();
  while let Some(arg) = args.next() {
    match language {
      Language::Python => {
        // `-c`, alone or at the end of a flag cluster such as `-Ic`.
        if arg.starts_with('-') && !arg.starts_with("--") && arg.ends_with('c') {
          return args.next().map(|text| Program::Text(text.clone()));
        }
        if arg == "-m" {
          return None;
        }
        if arg == "-W" || arg == "-X" {
          args.next();
          continue;
        }
      }
      Language::Node => {
        if matches!(arg.as_str(), "-e" | "-p" | "--eval" | "--print") {
          return args.next().map(|text| Program::Text(text.clone()));
        }
      }
    }
    if arg == "-" {
      break;
    }
    if !arg.starts_with('-') {
      return Some(Program::File(language, arg.clone()));
    }
  }
  stdin.map(|text| Program::Text(text.to_string()))
}

fn language_of(path: &str) -> Option<Language> {
  match Path::new(path).extension()?.to_str()? {
    "py" => Some(Language::Python),
    "js" | "mjs" | "cjs" => Some(Language::Node),
    _ => None,
  }
}

/// Whether the program in `path`, or a module that it imports from its own directory, walks the store.
pub(super) fn file_scans_store(language: Language, path: &Path) -> bool {
  let Some(text) = read(path) else {
    return false;
  };
  if text_scans_store(&text) {
    return true;
  }
  let Some(dir) = path.parent() else {
    return false;
  };
  imports(language, &text, dir)
    .iter()
    .filter_map(|module| read(module))
    .take(MAX_MODULES)
    .any(|module| text_scans_store(&module))
}

fn read(path: &Path) -> Option<String> {
  let metadata = std::fs::metadata(path).ok()?;
  if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
    return None;
  }
  std::fs::read_to_string(path).ok()
}

/// The files that the imports of `text` may name under `dir`.
fn imports(language: Language, text: &str, dir: &Path) -> Vec<PathBuf> {
  let mut found = Vec::new();
  match language {
    Language::Python => {
      for captures in python_import_pattern().captures_iter(text) {
        let names = captures.get(1).or_else(|| captures.get(2)).map_or("", |names| names.as_str());
        for name in names.split(',') {
          let name = name.split_whitespace().next().unwrap_or("").trim_start_matches('.');
          if !name.is_empty() {
            let module = name.replace('.', "/");
            found.push(dir.join(format!("{module}.py")));
            found.push(dir.join(module).join("__init__.py"));
          }
        }
      }
    }
    Language::Node => {
      for captures in node_import_pattern().captures_iter(text) {
        let module = dir.join(&captures[1]).display().to_string();
        for suffix in ["", ".js", ".mjs", ".cjs", "/index.js"] {
          found.push(PathBuf::from(format!("{module}{suffix}")));
        }
      }
    }
  }
  found
}

fn python_import_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(r"(?m)^[ \t]*(?:from[ \t]+([\w.]+)[ \t]+import\b|import[ \t]+([^\n#;]+))")
      .expect("python import pattern is valid")
  })
}

fn node_import_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(r#"(?:require\(\s*|\bfrom\s+|\bimport\s+)['"](\./[^'"\n]+)['"]"#)
      .expect("node import pattern is valid")
  })
}

/// Docstrings and whole-line comments, which name paths without reading them.
fn prose_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(r#"(?ms)^[ \t]*(?:""".*?"""|'''.*?'''|#[^\n]*$|//[^\n]*$)"#)
      .expect("prose pattern is valid")
  })
}

/// A place where a program names the session store: the path `.charliebot/sessions`, its parts joined, or `sessions`
/// under `CHARLIEBOT_HOME`.
fn store_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(concat!(
      r#"\.charliebot(?:/|['"`]\s*[,/+]\s*['"`]/?)sessions\b"#,
      r#"|CHARLIEBOT_HOME[^\n]{0,60}?['"`/}]sessions\b"#
    ))
    .expect("store pattern is valid")
  })
}

/// An enumeration of directory entries. Group 1 is set for the calls that list one directory, whose entries are only
/// names until the program reads them.
fn enumeration_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(
      r"\b(?:(listdir|readdir|readdirSync|scandir|iterdir|opendir)|glob|iglob|globSync|walk|rglob)\s*\(",
    )
    .expect("enumeration pattern is valid")
  })
}

/// A call that reads more of an entry than its name.
fn entry_read_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(concat!(
      r"\b(?:open|read_text|read_bytes|stat|statSync|getsize|getmtime|isfile|exists|existsSync|readFile",
      r"|readFileSync)\s*\("
    ))
    .expect("entry read pattern is valid")
  })
}

/// Whether `text` names the store as a whole and enumerates it. A name that goes on to one session is no such name.
pub(super) fn text_scans_store(text: &str) -> bool {
  if !text.contains("sessions") {
    return false;
  }
  let code = prose_pattern().replace_all(text, "");
  let mut calls = enumeration_pattern().captures_iter(&code).peekable();
  if calls.peek().is_none() {
    return false;
  }
  if calls.all(|call| call.get(1).is_some()) && !entry_read_pattern().is_match(&code) {
    return false;
  }
  if picks_listed_sessions(&code) {
    return false;
  }
  // A store name after a backslash is part of a regular expression, not a path.
  store_pattern()
    .find_iter(&code)
    .filter(|found| !code[..found.start()].ends_with('\\') && !found.as_str().contains('|'))
    .any(|found| names_whole_store(&code, found.start(), found.end()))
}

/// Whether the program keeps only the entries whose name matches session ids that its text lists.
fn picks_listed_sessions(code: &str) -> bool {
  static FILTER: OnceLock<Regex> = OnceLock::new();
  static ID: OnceLock<Regex> = OnceLock::new();
  let filter = FILTER.get_or_init(|| {
    Regex::new(r"\.name(?:\[[^\]\n]*\])?(?:\.startswith\(|[ \t]*==|[ \t]+in\b)")
      .expect("name filter pattern is valid")
  });
  let id =
    ID.get_or_init(|| Regex::new(r#"['"][0-9a-f]{8}[0-9a-f-]*['"]"#).expect("id pattern is valid"));
  filter.is_match(code) && id.is_match(code)
}

/// Whether the store name at `start..end` stands for every session: the path goes on to no one session, either in its
/// own string or where the variable that takes it is used.
fn names_whole_store(code: &str, start: usize, end: usize) -> bool {
  let line_start = code[..start].rfind('\n').map_or(0, |at| at + 1);
  let before = &code[line_start..start];
  if goes_to_one_session(&code[end..], before) {
    return false;
  }
  let Some(variable) = assigned_pattern().captures(before).map(|captures| captures[1].to_string())
  else {
    return true;
  };
  let uses = Regex::new(&format!(r"\b{}\b", regex::escape(&variable)))
    .expect("an escaped name is a pattern");
  let mut used = uses.find_iter(&code[end..]).peekable();
  used.peek().is_none()
    || used.any(|found| {
      let at = end + found.start();
      let line_start = code[..at].rfind('\n').map_or(0, |at| at + 1);
      !goes_to_one_session(&code[end + found.end()..], &code[line_start..at])
    })
}

/// A line that assigns to a variable, up to the value: the name is group 1.
fn assigned_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(r"(?:^|;)[ \t]*(?:const |let |var )?(\w+)[ \t]*=[^=;]*$")
      .expect("assignment pattern is valid")
  })
}

/// Whether the text `after` a store name goes on to one session: a further path component that is no wildcard over
/// every session. `before` is the line ahead of the name, which tells a path join from another argument list.
fn goes_to_one_session(after: &str, before: &str) -> bool {
  let joins = before.contains("join(") || before.contains("Path(");
  let mut rest = after.strip_prefix('}').unwrap_or(after);
  // The name's own string goes on (`sessions/<component>`), or ends (`sessions'`, `sessions/'`).
  if let Some(component) = rest.strip_prefix('/')
    && !component.is_empty()
    && !component.starts_with([' ', '\'', '"', '`'])
  {
    return is_one_session(component);
  }
  rest = rest.strip_prefix('/').unwrap_or(rest);
  rest = rest.strip_prefix(['\'', '"', '`']).unwrap_or(rest).trim_start();
  // `+ name`, `/ name`, or the next argument of a path join.
  let next = rest
    .strip_prefix('+')
    .or_else(|| rest.strip_prefix('/'))
    .or_else(|| rest.strip_prefix(',').filter(|_| joins));
  let Some(next) = next else {
    return false;
  };
  let next = next.trim_start().trim_start_matches(['f', 'r']);
  match next.strip_prefix(['\'', '"', '`']) {
    Some(literal) => {
      let literal = literal.trim_start_matches('/');
      !literal.starts_with(['\'', '"', '`']) && is_one_session(literal)
    }
    // A name that the program computes may be one session.
    None => true,
  }
}

/// Whether a path component names one session, or a value that does.
fn is_one_session(component: &str) -> bool {
  let component = component.split(['/', '\'', '"', '`']).next().unwrap_or("");
  if component.is_empty() || component.starts_with(['*', '?', '[']) {
    return false;
  }
  component.starts_with(['{', '$']) || !component.contains('*') || names_one_session(component)
}
