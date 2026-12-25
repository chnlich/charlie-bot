//! The embedded-script half of the metadata write guard: the code an interpreter runs from `-c`/`-e` or its stdin,
//! scanned for writes to a guarded `metadata.json`. A guarded path reaches a write call directly, through a variable
//! bound to it, through `os.path.join`/`Path(...) / '...'`/`path.join`, or through a shell `system(...)`/backtick.
//! Read-only scripts pass: only the write calls below are judged, and only when their target resolves guarded.
//!
//! Scanning works on `Vec<char>` throughout: `mask` blanks string contents and comments one char for one, so code
//! structure keeps its offsets while quoted text cannot fake calls, and argument text is sliced back out of the
//! original code.

use std::collections::HashMap;

use charliebot_core::paths;

use super::super::command::{self, base_name, is_python};
use super::location::{Dir, Roots, normalize};
use super::rule::{CheckShell, WriteJudge, WriteRule};

mod replace;
mod text;

use self::replace::{Replace, classify};
use self::text::{
  CallSite, bindings, call_inner, calls, env_lookup, expanduser_text, expandvars_text, is_ident,
  literal, literal_full, literals, mask, receiver_before, slice_text, split_args, split_top,
  whole_call,
};

/// Which interpreter runs the script, which decides the write-call and shell-out spellings.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialect {
  Python,
  Node,
  Perl,
  Ruby,
}

/// The script text `argv` runs inline or on stdin, or `None` when it runs a script file whose content the guard
/// cannot read. A here-doc or `-` operand makes stdin the program only when no `-c`/`-e`/`-m`/file operand took it.
pub(super) fn script_text(argv: &[String], stdin: Option<&str>) -> Option<String> {
  let name = base_name(argv.first()?);
  let dialect = dialect(name)?;
  let mut index = 1;
  while let Some(arg) = argv.get(index) {
    match dialect {
      Dialect::Python => {
        if arg == "-c" {
          return argv.get(index + 1).cloned();
        }
        if let Some(code) =
          arg.strip_prefix("-c").filter(|_| !arg.starts_with("--") && arg.len() > 2)
        {
          return Some(code.to_string());
        }
        if arg == "-m" || (!arg.starts_with('-') && arg != "-") {
          return None;
        }
        if matches!(arg.as_str(), "-W" | "-X" | "--check-hash-based-pycs") {
          index += 1;
        }
      }
      Dialect::Node => {
        if matches!(arg.as_str(), "-e" | "-p" | "--eval" | "--print") {
          return argv.get(index + 1).cloned();
        }
        if let Some(code) = arg.strip_prefix("--eval=").or_else(|| arg.strip_prefix("--print=")) {
          return Some(code.to_string());
        }
        if arg.starts_with("-e") && !arg.starts_with("--") && arg.len() > 2 {
          return Some(arg[2..].to_string());
        }
        if matches!(arg.as_str(), "-r" | "--require" | "--import" | "--loader" | "--input-type") {
          index += 1;
        } else if !arg.starts_with('-') && arg != "-" {
          return None;
        }
      }
      Dialect::Ruby | Dialect::Perl => {
        for flag in ["-e", "-E"] {
          if arg == flag {
            return argv.get(index + 1).cloned();
          }
        }
        if arg.starts_with("-e") && !arg.starts_with("--") && arg.len() > 2 {
          return Some(arg[2..].to_string());
        }
        if arg.starts_with("-E") && !arg.starts_with("--") && arg.len() > 2 {
          return Some(arg[2..].to_string());
        }
        if matches!(arg.as_str(), "-r" | "-I" | "-M" | "-m") {
          index += 1;
        } else if !arg.starts_with('-') && arg != "-" {
          return None;
        }
      }
    }
    index += 1;
  }
  stdin.map(str::to_string)
}

/// Whether a shell command's stdin is its program: no `-c` script and no script-file operand.
pub(super) fn shell_reads_stdin(argv: &[String]) -> bool {
  if command::nested_text(argv).is_some() {
    return false;
  }
  let mut index = 1;
  while let Some(arg) = argv.get(index) {
    if arg == "-c" || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c')) {
      return false;
    }
    if matches!(arg.as_str(), "-o" | "--init-file" | "--rcfile") {
      index += 1;
    } else if !arg.starts_with('-') && arg != "-" {
      return false;
    }
    index += 1;
  }
  true
}

fn dialect(name: &str) -> Option<Dialect> {
  if is_python(name) {
    Some(Dialect::Python)
  } else if matches!(name, "node" | "nodejs") {
    Some(Dialect::Node)
  } else if name == "perl" {
    Some(Dialect::Perl)
  } else if name == "ruby" {
    Some(Dialect::Ruby)
  } else {
    None
  }
}

/// The reason `code` writes a path `rule` refuses, or `None`. `check_shell` runs the shell-level check on a
/// `system(...)` argument or backtick body.
pub(super) fn check(
  code: &str,
  argv: &[String],
  dir: Dir,
  roots: &Roots,
  depth: usize,
  rule: &WriteRule<'_>,
  check_shell: &CheckShell<'_>,
) -> Option<String> {
  if rule.probe.is_some_and(|needles| !needles.iter().any(|needle| code.contains(needle))) {
    return None;
  }
  let dialect = dialect(base_name(argv.first()?))?;
  let code_chars: Vec<char> = code.chars().collect();
  let vars = bindings(&code_chars);
  let masked = mask(&code_chars);
  for call in calls(&masked) {
    let args = slice_text(&code_chars, call.args);
    if let Some(reason) = call_reason(
      &call,
      &code_chars,
      &masked,
      &args,
      &vars,
      dir.as_deref(),
      roots,
      dialect,
      depth,
      rule.judge,
      check_shell,
    ) {
      return Some(reason);
    }
  }
  // Perl and Ruby backticks run a shell command.
  if matches!(dialect, Dialect::Perl | Dialect::Ruby) {
    for (start, end, quote) in literals(&code_chars) {
      if quote == '`' {
        let body: String = code_chars[start..end].iter().collect();
        if let Some(reason) = check_shell(&body, dir.as_deref(), roots, depth + 1) {
          return Some(reason);
        }
      }
    }
  }
  None
}

/// The reason one call site writes a refused path, judging its callee name, argument list and any `.method` that
/// follows a `Path(...)` receiver.
#[allow(clippy::too_many_arguments)] // the call carries its site, code view, bindings and the evaluation context
fn call_reason(
  call: &CallSite,
  code: &[char],
  masked: &[char],
  args: &str,
  vars: &HashMap<String, String>,
  dir: Option<&str>,
  roots: &Roots,
  dialect: Dialect,
  depth: usize,
  judge: &WriteJudge<'_>,
  check_shell: &CheckShell<'_>,
) -> Option<String> {
  let name = call.name.as_str();
  let last = name.rsplit('.').next().unwrap_or(name);
  // `Path(...)`/`pathlib.Path(...)` followed by `.method(`: the receiver is the path.
  if (name == "Path" || name.ends_with(".Path"))
    && let Some(method) = method_after(code, call.end)
  {
    return path_method_reason(&method, args, code, vars, dir, roots, judge);
  }
  let qualified = |prefixes: &[&str]| {
    prefixes.iter().any(|prefix| name == *prefix || name.starts_with(&format!("{prefix}.")))
  };
  if qualified(&["os"]) {
    match last {
      "replace" | "rename" => return target_arg(args, 1, vars, dir, roots, judge),
      "remove" | "unlink" => return target_arg(args, 0, vars, dir, roots, judge),
      "system" | "popen" => return shell_arg(args, vars, dir, roots, depth, check_shell),
      _ => {}
    }
  }
  if qualified(&["shutil"]) && matches!(last, "move" | "copy" | "copyfile" | "copy2") {
    return copy_dst(args, vars, dir, roots, judge);
  }
  if qualified(&["io", "codecs"])
    && matches!(
      last,
      "replace" | "rename" | "remove" | "unlink" | "move" | "copy" | "copyfile" | "copy2"
    )
  {
    let index = if matches!(last, "replace" | "rename" | "move" | "copy" | "copyfile" | "copy2") {
      1
    } else {
      0
    };
    return target_arg(args, index, vars, dir, roots, judge);
  }
  // `open`: python `open(path, mode)`, ruby `File.open`/`IO.open`, perl's three-argument `open($fh, '>', path)`.
  if name == "open" || qualified(&["File", "IO"]) && last == "open" {
    return open_reason(args, vars, dir, roots, dialect, judge);
  }
  // Node's fs writes: distinctive names match bare or qualified.
  let node_arg = match last {
    "writeFileSync" | "writeFile" | "appendFileSync" | "appendFile" | "createWriteStream"
    | "rmSync" | "rm" | "rmdir" | "rmdirSync" | "unlinkSync" | "unlink" => Some(0),
    "renameSync" | "rename" | "copyFile" | "copyFileSync" => Some(1),
    _ => None,
  };
  if let Some(index) = node_arg {
    return target_arg(args, index, vars, dir, roots, judge);
  }
  // Ruby's File/FileUtils/IO writes.
  if qualified(&["File", "FileUtils", "IO", "Pathname"]) {
    match last {
      "write" | "binwrite" | "delete" | "unlink" | "truncate" | "rm_rf" | "remove_file"
      | "install" => {
        return target_arg(args, 0, vars, dir, roots, judge);
      }
      "rename" | "mv" | "cp" | "copy" | "copy_file" => {
        return target_arg(args, 1, vars, dir, roots, judge);
      }
      _ => {}
    }
  }
  // Shell-outs whose first argument is a command string.
  if matches!(last, "system" | "popen") || (dialect != Dialect::Python && last == "exec") {
    return shell_arg(args, vars, dir, roots, depth, check_shell);
  }
  if dialect == Dialect::Python {
    match classify(call, masked, args, vars) {
      Replace::Text => return None,
      // Both ends of a module's two-path move: the destination, then the source the move consumes.
      Replace::ModuleMove => {
        return target_arg(args, 1, vars, dir, roots, judge)
          .or_else(|| target_arg(args, 0, vars, dir, roots, judge));
      }
      Replace::Other => {}
    }
  }
  // Bare `move`/`copy`/`replace`/`rename`/`remove`/`unlink` from `from os/shutil import ...`.
  if matches!(
    last,
    "replace" | "rename" | "move" | "copy" | "copyfile" | "copy2" | "remove" | "unlink"
  ) && !name.contains('.')
    && let Some(reason) = target_arg(
      args,
      if matches!(last, "replace" | "rename" | "move" | "copy" | "copyfile" | "copy2") {
        1
      } else {
        0
      },
      vars,
      dir,
      roots,
      judge,
    )
  {
    return Some(reason);
  }
  // Method-call writes on a path receiver: `p.write_text(...)`, `path.unlink()`, `p.rename(target)`.
  if let Some((receiver, method)) = name.rsplit_once('.')
    && !matches!(
      receiver,
      "os"
        | "shutil"
        | "io"
        | "codecs"
        | "fs"
        | "fsp"
        | "File"
        | "FileUtils"
        | "IO"
        | "Pathname"
        | "promises"
    )
  {
    return method_reason(method, receiver, args, code, vars, dir, roots, judge);
  }
  // `(expr).method(...)`: a parenthesized or indexed receiver leaves the method name bare.
  if !name.contains('.')
    && WRITE_METHODS.contains(&last)
    && let Some(receiver) = receiver_before(code, masked, call.at)
  {
    return method_reason(last, &receiver, args, code, vars, dir, roots, judge);
  }
  None
}

/// Method names that write through their receiver: the receiver is the target for most, the first argument for
/// `rename`/`replace`-style moves.
const WRITE_METHODS: &[&str] = &[
  "write_text",
  "write_bytes",
  "unlink",
  "touch",
  "mkdir",
  "write",
  "binwrite",
  "rename",
  "replace",
  "renameSync",
  "rmSync",
  "rmdirSync",
  "unlinkSync",
  "appendFileSync",
  "writeFileSync",
  "rm",
  "rmdir",
  "copyFile",
  "copyFileSync",
];

/// `Path(<arg>)` or `pathlib.Path(<arg>)` followed by `.method(`: judge the method against the Path's argument.
fn path_method_reason(
  method: &str,
  args: &str,
  code: &[char],
  vars: &HashMap<String, String>,
  dir: Option<&str>,
  roots: &Roots,
  judge: &WriteJudge<'_>,
) -> Option<String> {
  let inner = split_args(args).into_iter().next()?;
  match method {
    // The receiver is the target.
    "write_text" | "write_bytes" | "unlink" | "touch" | "mkdir" => {
      eval_judged(&inner, code, vars, dir, roots, judge)
    }
    // The argument is the target.
    "rename" | "replace" => {
      split_args(args).get(1).and_then(|arg| eval_judged(arg, code, vars, dir, roots, judge))
    }
    _ => None,
  }
}

/// A `.method(args)` call whose receiver precedes the dot: `p.write_text`, `self.path.unlink`, `Path(p).rename`.
#[allow(clippy::too_many_arguments)] // the call carries its method, receiver, bindings and the evaluation context
fn method_reason(
  method: &str,
  receiver: &str,
  args: &str,
  code: &[char],
  vars: &HashMap<String, String>,
  dir: Option<&str>,
  roots: &Roots,
  judge: &WriteJudge<'_>,
) -> Option<String> {
  match method {
    "write_text" | "write_bytes" | "unlink" | "touch" | "mkdir" | "write" | "binwrite" => {
      eval_judged(receiver, code, vars, dir, roots, judge)
    }
    "rename" | "replace" | "renameSync" => {
      split_args(args).first().and_then(|arg| eval_judged(arg, code, vars, dir, roots, judge))
    }
    _ => None,
  }
}

/// The `.method(` that follows a `Path(...)` call's closing paren, if any.
fn method_after(code: &[char], end: usize) -> Option<String> {
  let mut index = end;
  while index < code.len() && code[index].is_whitespace() {
    index += 1;
  }
  if code.get(index) != Some(&'.') {
    return None;
  }
  index += 1;
  while index < code.len() && code[index].is_whitespace() {
    index += 1;
  }
  let start = index;
  while index < code.len() && (code[index] == '_' || code[index].is_ascii_alphanumeric()) {
    index += 1;
  }
  let name: String = code[start..index].iter().collect();
  while index < code.len() && code[index].is_whitespace() {
    index += 1;
  }
  (code.get(index) == Some(&'(')).then_some(name)
}

/// `open(path, mode)`: a write only when the mode says so. Perl's `open($fh, '>', path)` reads its mode from arg 1.
fn open_reason(
  args: &str,
  vars: &HashMap<String, String>,
  dir: Option<&str>,
  roots: &Roots,
  dialect: Dialect,
  judge: &WriteJudge<'_>,
) -> Option<String> {
  let parts = split_args(args);
  if dialect == Dialect::Perl {
    // `open($fh, '>', $path)`: the mode is arg 1, the target arg 2.
    let writes = parts
      .get(1)
      .and_then(|arg| literal(arg))
      .is_some_and(|mode| mode.starts_with('>') || mode.starts_with('+'));
    return writes
      .then(|| parts.get(2))
      .flatten()
      .and_then(|arg| eval_judged(arg, &[], vars, dir, roots, judge));
  }
  let target = parts.first()?;
  let writes = parts.iter().skip(1).any(|arg| {
    let mode_text = arg.strip_prefix("mode=").unwrap_or(arg);
    literal(mode_text).is_some_and(|mode| mode.chars().any(|c| matches!(c, 'w' | 'a' | 'x' | '+')))
  });
  writes.then(|| eval_judged(target, &[], vars, dir, roots, judge)).flatten()
}

/// `os.replace`/`shutil.move`-style two-path calls: also judge `dst/basename(src)` for a directory destination.
fn copy_dst(
  args: &str,
  vars: &HashMap<String, String>,
  dir: Option<&str>,
  roots: &Roots,
  judge: &WriteJudge<'_>,
) -> Option<String> {
  let parts = split_args(args);
  let (src, dst) = (parts.first()?, parts.get(1)?);
  if let Some(reason) = eval_judged(dst, &[], vars, dir, roots, judge) {
    return Some(reason);
  }
  let src_text = eval_text(src, &[], vars, dir, roots)?;
  let dst_text = eval_text(dst, &[], vars, dir, roots)?;
  let base = src_text.rsplit('/').next()?;
  let joined = format!("{}/{}", dst_text.trim_end_matches('/'), base);
  judge(&joined, dir, roots)
}

/// The `index`th argument evaluated as a refused write path.
fn target_arg(
  args: &str,
  index: usize,
  vars: &HashMap<String, String>,
  dir: Option<&str>,
  roots: &Roots,
  judge: &WriteJudge<'_>,
) -> Option<String> {
  split_args(args).get(index).and_then(|arg| eval_judged(arg, &[], vars, dir, roots, judge))
}

/// A shell command string argument (`system('...')`, `os.system('...')`) run through the shell-level check.
fn shell_arg(
  args: &str,
  vars: &HashMap<String, String>,
  dir: Option<&str>,
  roots: &Roots,
  depth: usize,
  check_shell: &CheckShell<'_>,
) -> Option<String> {
  let arg = split_args(args).into_iter().next()?;
  let text = literal(&arg).or_else(|| eval_text(&arg, &[], vars, dir, roots))?;
  check_shell(&text, dir, roots, depth + 1)
}

/// `expr` evaluated to path text, then judged by `judge`: `Some(reason)` when the write target is refused.
fn eval_judged(
  expr: &str,
  code: &[char],
  vars: &HashMap<String, String>,
  dir: Option<&str>,
  roots: &Roots,
  judge: &WriteJudge<'_>,
) -> Option<String> {
  let text = eval_text(expr, code, vars, dir, roots)?;
  judge(&text, dir, roots)
}

/// `expr` evaluated to path text: literals keep their content, variables read their binding, `Path(...)`,
/// `os.path.join`/`*.join`, `Path / 'x'` and env lookups compose. `None` when the expression names no known path.
fn eval_text(
  expr: &str,
  code: &[char],
  vars: &HashMap<String, String>,
  dir: Option<&str>,
  roots: &Roots,
) -> Option<String> {
  eval_text_depth(expr.trim(), code, vars, dir, roots, 0)
}

fn eval_text_depth(
  expr: &str,
  code: &[char],
  vars: &HashMap<String, String>,
  dir: Option<&str>,
  roots: &Roots,
  depth: usize,
) -> Option<String> {
  if depth > 12 || expr.is_empty() {
    return None;
  }
  // `name=value` keyword argument.
  if let Some((name, value)) = expr.split_once('=')
    && !name.is_empty()
    && name.chars().next().is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
    && name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
    && !expr.starts_with("==")
    && !expr.starts_with("=>")
  {
    return eval_text_depth(value.trim(), code, vars, dir, roots, depth + 1);
  }
  // String literal, possibly prefixed (`r`, `b`, `f`, `u` combos).
  if let Some((content, quoted, dynamic)) = literal_full(expr) {
    if dynamic {
      return None;
    }
    let _ = quoted;
    return Some(content);
  }
  // Parenthesized expression.
  if expr.starts_with('(') && expr.ends_with(')') {
    return eval_text_depth(&expr[1..expr.len() - 1], code, vars, dir, roots, depth + 1);
  }
  // `Path(...)`, `pathlib.Path(...)`, `os.fspath(...)`, `str(...)`, `os.path.expanduser/expandvars/abspath(...)`.
  for wrapper in [
    "pathlib.Path",
    "os.path.expanduser",
    "os.path.expandvars",
    "os.path.abspath",
    "os.fspath",
    "Path",
    "str",
  ] {
    if let Some(inner) = call_inner(expr, wrapper) {
      let inner = eval_text_depth(&inner, code, vars, dir, roots, depth + 1)?;
      return match wrapper {
        "os.path.expanduser" => Some(expanduser_text(&inner, roots)),
        "os.path.expandvars" => Some(expandvars_text(&inner, roots)),
        "os.path.abspath" => Some(if inner.starts_with('/') {
          normalize(&inner)
        } else {
          normalize(&format!("{}/{}", dir?, inner))
        }),
        _ => Some(inner),
      };
    }
  }
  // `os.path.join(a, ...)`, `path.join(a, ...)`, `*.join(a, ...)`.
  if let Some((name, args_text)) = whole_call(expr)
    && name.rsplit('.').next() == Some("join")
  {
    return join_text(&args_text, code, vars, dir, roots, depth);
  }
  // `Path(base) / 'x' / 'y'`: pathlib's `/` operator at top level.
  if let Some(parts) = split_top(expr, '/')
    && parts.len() > 1
  {
    return div_text(&parts, code, vars, dir, roots, depth);
  }
  // Environment lookups.
  if let Some(value) = env_lookup(expr, roots) {
    return Some(value);
  }
  // `os.getcwd()`/`Path.cwd()`/`Path.home()` directory constants.
  if expr == "os.getcwd()"
    || expr.ends_with(".getcwd()")
    || expr == "Path.cwd()"
    || expr.ends_with("Path.cwd()")
  {
    return dir.map(str::to_string);
  }
  if expr == "Path.home()" || (expr.ends_with(".home()") && expr.contains("Path")) {
    return Some(paths::display(&roots.home));
  }
  // A variable bound earlier.
  if is_ident(expr) {
    let bound = vars.get(expr)?;
    return eval_text_depth(bound, code, vars, dir, roots, depth + 1);
  }
  None
}

/// `os.path.join`-style fold: an absolute argument resets, a relative one appends; a relative result resolves
/// against `dir`.
fn join_text(
  args: &str,
  code: &[char],
  vars: &HashMap<String, String>,
  dir: Option<&str>,
  roots: &Roots,
  depth: usize,
) -> Option<String> {
  let mut acc: Option<String> = None;
  for arg in split_args(args) {
    let text = eval_text_depth(arg.trim(), code, vars, dir, roots, depth + 1)?;
    acc = Some(if text.starts_with('/') {
      normalize(&text)
    } else {
      match acc {
        Some(base) => normalize(&format!("{base}/{text}")),
        None => text,
      }
    });
  }
  let joined = acc?;
  Some(if joined.starts_with('/') { joined } else { format!("{}/{}", dir?, joined) })
}

/// `a / 'b' / 'c'` pathlib division: each right part appends, an absolute part resets.
fn div_text(
  parts: &[&str],
  code: &[char],
  vars: &HashMap<String, String>,
  dir: Option<&str>,
  roots: &Roots,
  depth: usize,
) -> Option<String> {
  let mut base = eval_text_depth(parts[0].trim(), code, vars, dir, roots, depth + 1)?;
  for part in &parts[1..] {
    let text = eval_text_depth(part.trim(), code, vars, dir, roots, depth + 1)?;
    base =
      if text.starts_with('/') { normalize(&text) } else { normalize(&format!("{base}/{text}")) };
  }
  Some(base)
}
