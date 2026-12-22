//! The logging-only exemption of the screenshot check: a web page change whose every added line is logging, a comment
//! or a catch binding needs no screenshots, when its caller confirms that (`--confirm-logging-only-web-change`).
//!
//! An added line, trimmed, is logging when it is one of: a comment line; a catch binding line (`} catch (e) {` or
//! `catch (e) {`); a JavaScript `console.` call that is the whole line; a Rust `tracing::`, `log::` or `eprintln!` macro
//! call that is the whole line. A line that mixes another text with one of these is display code. A removed line, a
//! binary change, a file with no added line, and any other added line are display code too.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::WebPagePath;
use crate::git::{self, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC};

static CATCH_BINDING: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^(\}\s*)?catch\s*\(\s*[A-Za-z_$][\w$]*\s*\)\s*\{$").expect("the pattern compiles")
});

/// What one file's diff holds: its added lines, its removed lines count, and whether git reported it binary.
#[derive(Default)]
struct FileDiff {
  added: Vec<String>,
  removed: usize,
  binary: bool,
}

/// Whether every page in `pages` changes only logging, comment or catch-binding lines in the range `base...head`. A
/// page the diff does not list, or lists with no added line, is display code.
pub async fn is_logging_only(
  worktree: &Path,
  base: &str,
  head: &str,
  pages: &[WebPagePath],
) -> anyhow::Result<bool> {
  let range = format!("{base}...{head}");
  let mut args = vec!["diff", "--no-color", "--unified=0", "--no-renames", range.as_str(), "--"];
  args.extend(pages.iter().map(|page| page.path.as_str()));
  let (ok, bytes, err) =
    git::git_bytes(worktree, &args, SUBPROCESS_GIT_READ_TIMEOUT_ASYNC, "git diff").await;
  anyhow::ensure!(ok, "git diff {range} failed in {}: {err}", worktree.display());
  let files = parse_diff(&String::from_utf8_lossy(&bytes));
  Ok(pages.iter().all(|page| files.get(&page.path).is_some_and(logging_only_file)))
}

/// The per-file diffs of a unified diff, keyed by the new path. Within a hunk each `+` line is an added line and each `-`
/// line a removed one; the `---` and `+++` file headers come only before the first hunk of a file.
fn parse_diff(diff: &str) -> BTreeMap<String, FileDiff> {
  let mut files: BTreeMap<String, FileDiff> = BTreeMap::new();
  let mut current: Option<String> = None;
  let mut in_hunk = false;
  for line in diff.lines() {
    if let Some(rest) = line.strip_prefix("diff --git ") {
      let path = rest.rsplit_once(" b/").map_or_else(String::new, |(_, path)| path.to_string());
      files.entry(path.clone()).or_default();
      current = Some(path);
      in_hunk = false;
      continue;
    }
    let Some(path) = &current else {
      continue;
    };
    let file = files.entry(path.clone()).or_default();
    if line.starts_with("@@") {
      in_hunk = true;
    } else if line.starts_with("Binary files ") {
      file.binary = true;
    } else if !in_hunk {
      continue;
    } else if let Some(added) = line.strip_prefix('+') {
      file.added.push(added.to_string());
    } else if line.starts_with('-') {
      file.removed += 1;
    }
  }
  files
}

/// Whether one file's diff is logging only: it adds lines, removes none, is not binary, and each added line is logging.
fn logging_only_file(file: &FileDiff) -> bool {
  !file.binary
    && file.removed == 0
    && !file.added.is_empty()
    && file.added.iter().all(|line| is_logging_line(line))
}

/// Whether one added line, trimmed, is one of the logging, comment or catch-binding kinds.
pub fn is_logging_line(line: &str) -> bool {
  let line = line.trim();
  is_comment(line)
    || CATCH_BINDING.is_match(line)
    || call_is_whole_line(line.strip_prefix("console.").and_then(identifier_call))
    || call_is_whole_line(line.strip_prefix("tracing::").and_then(identifier_macro))
    || call_is_whole_line(line.strip_prefix("log::").and_then(identifier_macro))
    || call_is_whole_line(
      line.strip_prefix("eprintln!").filter(|rest| rest.starts_with('(')).map(str::to_string),
    )
}

/// A full-line comment: `//`, or one `/* */` or `<!-- -->` that opens and closes the line with no other text between.
fn is_comment(line: &str) -> bool {
  let block = |open: &str, close: &str| {
    line
      .strip_prefix(open)
      .and_then(|rest| rest.strip_suffix(close))
      .is_some_and(|inner| !inner.contains(close))
  };
  line.starts_with("//") || block("/*", "*/") || block("<!--", "-->")
}

/// The text after `console.` that starts with `name(`: the method name, then the call's open parenthesis.
fn identifier_call(rest: &str) -> Option<String> {
  let name_end =
    rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(rest.len());
  (name_end > 0 && rest[name_end..].starts_with('(')).then(|| rest[name_end..].to_string())
}

/// The text after `tracing::` or `log::` that starts with `name!(`: the macro name, then the call's open parenthesis.
fn identifier_macro(rest: &str) -> Option<String> {
  let name_end =
    rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(rest.len());
  let after = rest[name_end..].strip_prefix('!')?;
  (name_end > 0 && after.starts_with('(')).then(|| after.to_string())
}

/// Whether `call` (the text from the open parenthesis on) is one call that ends the line, with an optional `;`. Quotes
/// hide their parentheses. A call that a `||`, a `.then(` or any other text follows is not the whole line.
fn call_is_whole_line(call: Option<String>) -> bool {
  let Some(call) = call else {
    return false;
  };
  let mut depth = 0i32;
  let mut quote: Option<char> = None;
  let mut escaped = false;
  for (index, c) in call.char_indices() {
    if let Some(open) = quote {
      if escaped {
        escaped = false;
      } else if c == '\\' {
        escaped = true;
      } else if c == open {
        quote = None;
      }
      continue;
    }
    match c {
      '"' | '\'' | '`' => quote = Some(c),
      '(' => depth += 1,
      ')' => {
        depth -= 1;
        if depth == 0 {
          let rest = call[index + 1..].trim();
          return rest.is_empty() || rest == ";";
        }
      }
      _ => {}
    }
  }
  false
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn logging_lines_are_the_four_kinds_and_only_those() {
    for line in [
      "console.log('saved', id);",
      "  console.warn(`retry ${n}`)",
      "// a comment",
      "/* a note */",
      "} catch (e) {",
      "catch (error) {",
      "tracing::info!(session = %id, \"opened\");",
      "log::warn!(\"slow\");",
      "eprintln!(\"debug {}\", value);",
    ] {
      assert!(is_logging_line(line), "{line} is logging");
    }
  }

  #[test]
  fn a_line_that_mixes_display_code_with_a_log_call_is_display_code() {
    for line in [
      "console.log(a) || render(b);",
      "console.log('x'); render();",
      "console.error('boom').then(render);",
      "el.textContent = 'done'; console.log('done');",
      "tracing::info!(x); return render();",
      "} catch (e) { render(e); }",
      "",
      "let y = 1;",
      ".catch(function (e) { showError(e); })",
      "/* note */ render(); /* end */",
      "<!-- a --><p>x</p><!-- b -->",
    ] {
      assert!(!is_logging_line(line), "{line} is display code");
    }
  }

  #[test]
  fn a_parenthesis_inside_a_string_does_not_end_the_call() {
    assert!(is_logging_line("console.log(\"(unbalanced\");"));
    assert!(is_logging_line("console.log('a) b');"));
  }

  #[test]
  fn a_file_is_logging_only_when_it_adds_only_logging_lines() {
    let logging = FileDiff { added: vec!["console.log('x');".into()], removed: 0, binary: false };
    assert!(logging_only_file(&logging));
    let removed = FileDiff { added: vec!["console.log('x');".into()], removed: 1, binary: false };
    assert!(!logging_only_file(&removed));
    let binary = FileDiff { added: Vec::new(), removed: 0, binary: true };
    assert!(!logging_only_file(&binary));
    let no_lines = FileDiff::default();
    assert!(!logging_only_file(&no_lines));
  }

  #[test]
  fn the_diff_keys_each_file_by_its_new_path_and_counts_its_removed_lines() {
    let diff = "diff --git a/web/static/app.js b/web/static/app.js\n--- a/web/static/app.js\n+++ b/web/static/app.js\n@@ -1 \
                +1,2 @@\n+console.log('a');\n-old();\n";
    let files = parse_diff(diff);
    let file = files.get("web/static/app.js").expect("the file is keyed by its new path");
    assert_eq!(file.added, ["console.log('a');"]);
    assert_eq!(file.removed, 1);
  }
}
