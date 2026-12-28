//! Which changed paths alter a CharlieBot web page, and which the protected list covers. `charliebot land`,
//! `charliebot screenshots check`, an improve round's merge and the `screenshots-status` workflow all take this verdict.
//!
//! A changed path counts when `is_web_page_path` counts it by its path, or when the protected list marks it as a web
//! change (the classifier files, `protected::counts_as_web`). A listed Rust source (`rust_pages::PAGE_SOURCES`, markup
//! or the data a page renders) counts when its served code changes between the merge base of the base revision and the
//! head (`rust_pages::alters_served_code`), so a change confined to its test code needs no screenshots.
//!
//! The decision fails safe. A Rust page source that cannot be compared counts as a web page change, and its
//! `WebPagePath::undecided` names why: no base revision was given, git cannot read a revision or a text, or the source
//! does not parse.
//!
//! The workflow builds this crate's binary alone, so the crate depends on no other workspace crate: it spells
//! the names it needs itself (the structure test's `STANDALONE_SPELLINGS`). The caller brings the git access (`GitRead`).

use std::future::Future;

pub mod protected;
pub mod rust_pages;
pub mod served;
pub mod test_lines;

/// The git reads of the decision, in the repository whose change is classified.
pub trait GitRead: Sync {
  /// The stdout of `git <args>`, untrimmed. A failed command is an Err that names the command.
  fn read(&self, args: &[&str]) -> impl Future<Output = Result<Vec<u8>, String>> + Send;
}

/// A changed path that counts toward a web page change. `undecided` is None when the path counts by its decision, and
/// names why the served code could not be read when the path counts by fail-safe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebPagePath {
  pub path: String,
  pub undecided: Option<String>,
}

/// Whether a changed path alters a CharlieBot web page by its path alone: a file the server serves or renders
/// (`served::is_served_path`), a page template directly under `prompts/`, or an HTML page source that builds a served
/// page or fragment (`rust_pages::PAGE_SOURCES`). A listed Rust source is not decided by its path: `web_page_paths`
/// decides it by its served code.
pub fn is_web_page_path(path: &str) -> bool {
  served::is_served_path(path)
    || (rust_pages::is_page_source(path) && !rust_pages::is_rust_page_source(path))
    || path
      .strip_prefix("prompts/")
      .is_some_and(|name| !name.contains('/') && name.ends_with("_template.html"))
}

/// The changed paths, in the order given, that count toward a web page change. `base` is the revision whose merge base
/// with `head` is the old side of each listed Rust page source's comparison. None names no base, so each listed Rust
/// page source counts as undecided.
pub async fn web_page_paths(
  git: &impl GitRead,
  base: Option<&str>,
  head: &str,
  changed: &[String],
) -> Vec<WebPagePath> {
  let mut pages = Vec::new();
  for path in changed {
    if rust_pages::is_rust_page_source(path) {
      match served_code_altered(git, base, head, path).await {
        Ok(true) => pages.push(WebPagePath { path: path.clone(), undecided: None }),
        Ok(false) => {}
        Err(reason) => pages.push(WebPagePath { path: path.clone(), undecided: Some(reason) }),
      }
    } else if is_web_page_path(path) || protected::counts_as_web(path) {
      pages.push(WebPagePath { path: path.clone(), undecided: None });
    }
  }
  pages
}

/// Whether a listed Rust page source's served code changes between the merge base of `base` and `head`. The error names
/// why the change is undecided.
async fn served_code_altered(
  git: &impl GitRead,
  base: Option<&str>,
  head: &str,
  path: &str,
) -> Result<bool, String> {
  let Some(base) = base else {
    return Err(format!(
      "no base revision was given, so the served code of {path} cannot be compared"
    ));
  };
  // The merge base is the old side of the three-dot range.
  let merged = git.read(&["merge-base", base, head]).await?;
  let old_rev = String::from_utf8_lossy(&merged).trim().to_string();
  let before = text_at(git, &old_rev, path).await?;
  let after = text_at(git, head, path).await?;
  rust_pages::alters_served_code(&before, &after)
    .map_err(|error| format!("cannot read the test code of {path}: {error}"))
}

/// The text of `path` at `revision`, read untrimmed so that each line keeps its number. A revision that does not hold
/// the file gives an empty text: an added file has none before the change, and a deleted file none after it.
async fn text_at(git: &impl GitRead, revision: &str, path: &str) -> Result<String, String> {
  if git.read(&["ls-tree", "--name-only", revision, "--", path]).await?.is_empty() {
    return Ok(String::new());
  }
  let spec = format!("{revision}:{path}");
  let bytes = git.read(&["show", &spec]).await?;
  String::from_utf8(bytes).map_err(|error| format!("{spec} is not UTF-8: {error}"))
}

/// The changed paths that `screenshots check` reads on stdin, one per line.
pub fn parse_changed_paths(input: &str) -> Vec<String> {
  input.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_string).collect()
}

/// The stderr lines that name why each path that counts by fail-safe counts. The callers print these lines and the ones
/// below, so each binary handles its own closed pipe.
pub fn undecided_lines(pages: &[WebPagePath]) -> String {
  let reasons = pages.iter().filter_map(|page| Some((&page.path, page.undecided.as_ref()?)));
  reasons.map(|(path, reason)| format!("{path} counts as a web page change: {reason}\n")).collect()
}

/// The web page line of a change that alters a web page. An exempt change also gets the logging-only line, which says
/// that it needs no screenshots and no View line; the scripts that merge a change read that line.
pub fn web_change_lines(pages: &[WebPagePath], exempt: bool) -> String {
  let mut lines = format!("web page change: {} path(s)\n", pages.len());
  if exempt {
    lines += &format!(
      "logging-only web page change: {} path(s), which needs no screenshots\n",
      pages.len()
    );
  }
  lines
}

/// The protected lines of a change; empty when the protected list covers none of its paths.
pub fn protected_lines(changed: &[String]) -> String {
  let protected = protected::protected_paths(changed);
  if protected.is_empty() {
    return String::new();
  }
  let mut lines = format!("protected path: {} path(s)\n", protected.len());
  for path in &protected {
    lines += &format!("{path}\n");
  }
  lines
}
