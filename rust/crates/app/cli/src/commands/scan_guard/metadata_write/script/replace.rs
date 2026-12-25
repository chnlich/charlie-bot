//! Tells a `.replace(` that replaces text from one that moves a file. `str.replace(old, new[, count])` takes two or
//! three arguments and `Path.replace(target)` takes one, so two or more arguments name no write target unless the
//! receiver is a module, as in `os.replace(src, dst)`. The guard stops accidents, so it follows a module through the
//! ordinary forms only: an import, a plain assignment and a function argument. A receiver chosen at run time passes.

use std::collections::{HashMap, HashSet};

use super::text::{CallSite, calls, mask, slice_text, split_args};

pub(super) enum Replace {
  /// A text replacement: no write target.
  Text,
  /// A two-path move through a module receiver, such as `import os as o; o.replace(src, dst)`.
  ModuleMove,
  /// Every other call, which the caller judges by its name.
  Other,
}

pub(super) fn classify(
  call: &CallSite,
  masked: &[char],
  args: &str,
  vars: &HashMap<String, String>,
) -> Replace {
  let receiver = match call.name.rsplit_once('.') {
    Some((receiver, "replace")) => Some(receiver),
    // The name scan leaves `.replace(` bare when its receiver ends in a quote or bracket.
    None if call.name == "replace" && follows_dot(masked, call.at) => None,
    _ => return Replace::Other,
  };
  let syntax: String = mask(&args.chars().collect::<Vec<_>>()).iter().collect();
  let parts = split_args(&syntax);
  // A starred argument hides the real argument count.
  if parts.len() < 2 || parts.iter().any(|part| part.starts_with('*')) {
    return Replace::Other;
  }
  if receiver.is_some_and(|receiver| is_module(receiver, masked, vars)) {
    Replace::ModuleMove
  } else {
    Replace::Text
  }
}

fn follows_dot(masked: &[char], at: usize) -> bool {
  masked[..at].iter().rev().find(|c| !c.is_whitespace()) == Some(&'.')
}

/// Whether `receiver` is a module, or `Path` for the unbound `Path.replace(path, target)`.
fn is_module(receiver: &str, masked: &[char], vars: &HashMap<String, String>) -> bool {
  let code: String = masked.iter().collect();
  let imports = imported_modules(&code);
  let module = |value: &str| {
    let mut expr = value;
    for _ in 0..=vars.len() {
      expr = expr.trim();
      if matches!(expr, "os" | "shutil" | "Path" | "pathlib.Path") || imports.contains(expr) {
        return true;
      }
      let Some(bound) = vars.get(expr) else {
        break;
      };
      expr = bound;
    }
    false
  };
  if module(receiver) {
    return true;
  }
  let sites = calls(masked);
  sites.iter().any(|definition| {
    let prefix: String = masked[..definition.at].iter().collect();
    if prefix.split_whitespace().next_back() != Some("def") {
      return false;
    }
    let params = split_args(&slice_text(masked, definition.args));
    let Some(index) = params
      .iter()
      .position(|param| param.split([':', '=']).next().is_some_and(|name| name.trim() == receiver))
    else {
      return false;
    };
    sites.iter().filter(|site| site.name == definition.name).any(|site| {
      split_args(&slice_text(masked, site.args)).iter().enumerate().any(|(i, arg)| {
        match arg.split_once('=') {
          Some((key, value)) => key.trim() == receiver && module(value),
          None => i == index && module(arg),
        }
      })
    })
  })
}

/// The names that `import a` and `import a as b` statements bind. A `from` import binds a function or a value.
fn imported_modules(masked: &str) -> HashSet<&str> {
  let mut names = HashSet::new();
  for statement in masked.split(['\n', ';', ':']) {
    let Some(items) = statement.trim().strip_prefix("import ") else {
      continue;
    };
    for item in items.split(',') {
      let name = item.split_once(" as ").map_or(item, |(_, alias)| alias);
      names.insert(name.trim());
    }
  }
  names
}
