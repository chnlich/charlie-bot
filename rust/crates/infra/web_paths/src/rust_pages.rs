//! The Rust sources and HTML assets that build a page or a page fragment a browser receives, and the Rust sources
//! whose output a page renders: the usage panel's server code, which builds the entries that the panel's script draws,
//! and the rows, USD figures and dates that the /token-usage page renders.
//!
//! `PAGE_SOURCES` is the classifier's list. Its HTML assets count as web page changes by their path
//! (`is_web_page_path`). A listed Rust file counts by its served code (`alters_served_code`, decided
//! by `web_page_paths`), so an edit confined to its test code needs no screenshots. A listed Rust file counts for each
//! change to its non-test code, refactors included: the text cannot tell a refactor from a change of served output.
//! The harness check, in the test module at the end of this file, keeps the markup sources complete. It scans the Rust
//! tree, and each `.html` file under `rust/`, outside test code, for the page markers it names, and it fails on each
//! marked file that neither list names. A new Rust page therefore fails the check until it is listed. A data source
//! carries no marker, so the harness cannot find it: its entry is kept by hand.
//!
//! The markers are in the harness below: an HTML content type or the HTML response helper, a render through the
//! templating engine, markup written in a string literal, the engine's autoescape setting (`AutoEscape`), and the
//! served-form strip of a page's markup (`without_comments(`). A helper that builds no markup of its own is not a page
//! source.

use crate::test_lines::test_gated_lines;

/// The Rust sources and HTML assets that build a page or a page fragment a browser receives, and the Rust sources whose
/// output a page renders, by path from the repository root.
pub const PAGE_SOURCES: &[&str] = &[
  "rust/crates/app/server/src/auth.rs", // the login page of a refused browser GET
  "rust/crates/app/server/src/login_page.html", // the login page that auth.rs sends
  "rust/crates/app/server/src/routes/pages.rs", // /, /home, /sessions/{session_id}/events
  "rust/crates/backends/all/src/drivers/antigravity/usage_quota.rs", // the Antigravity round of the usage panel
  "rust/crates/backends/all/src/drivers/claude_code/usage_quota.rs", // the Claude round of the usage panel
  "rust/crates/backends/all/src/drivers/codex/usage_quota.rs", // the Codex round of the usage panel
  "rust/crates/backends/all/src/drivers/devin/usage_quota.rs", // the Devin round of the usage panel
  "rust/crates/backends/all/src/drivers/opencode/usage_quota.rs", // the OpenCode round of the usage panel
  "rust/crates/backends/all/src/shared/quota.rs", // the usage panel's account adapter and its round trait
  "rust/crates/features/artifacts/src/artifact_view.rs", // artifact pages under /absolute_filepath/
  "rust/crates/features/artifacts/src/chart_html.rs", // the figure fragment the artifact chart verb writes
  "rust/crates/features/artifacts/src/cli/wrap.rs",   // the page the artifact wrap verb writes
  "rust/crates/features/artifacts/src/draft_card_page.rs", // the card script and policy of an artifact page
  "rust/crates/features/artifacts/src/figure_scroll.rs", // the scroll box of each drawn figure on a wrapped page
  "rust/crates/features/artifacts/src/plan_diff.rs", // revision marks of an artifact page (?diff=)
  "rust/crates/features/artifacts/src/table_scroll.rs", // the scroll box of each table on a wrapped page
  "rust/crates/features/artifacts/src/waiting_asks.rs", // the open-question block of a wrapped waiting page
  "rust/crates/features/browser/src/entry.rs",          // /browser/connect
  "rust/crates/features/diff_view/src/page.rs",         // /diff
  "rust/crates/features/files/src/document.rs", // the shell of every /absolute_filepath/ page
  "rust/crates/features/files/src/error_page.rs", // the 403 page under /absolute_filepath/
  "rust/crates/features/files/src/internals.rs", // the directory listing under /absolute_filepath/
  "rust/crates/features/files/src/listing.rs",  // the listing rows under /absolute_filepath/
  "rust/crates/features/files/src/lines.rs", // the numbered lines of a text file under /absolute_filepath/
  "rust/crates/features/files/src/lines_page.html", // the page that lines.rs fills
  "rust/crates/features/host_auth/src/already_signed_in.rs", // the 200 page of a Start on a login that is signed in
  "rust/crates/features/host_auth/src/api.rs", // the routes of /host-auth and its rows, and of their Start
  "rust/crates/features/host_auth/src/concurrent_wait.rs", // the 409 wait page of a login's start
  "rust/crates/features/host_auth/src/page.rs", // /host-auth
  "rust/crates/features/slack_auto_reply/src/routes.rs", // /slack-auto-reply, the list page
  "rust/crates/features/trace/src/api.rs",     // /perfetto and /perfetto/merged
  "rust/crates/features/usage/src/api.rs",     // GET /api/ext-usage, the body of the usage panel
  "rust/crates/features/usage/src/ext_usage.rs", // the usage panel's cache, its annotated entries and its poll loop
  "rust/crates/features/usage/src/initial_strip.rs", // GET /'s first paint of the usage strip and its inline readings
  "rust/crates/features/usage/src/calendar.rs", // the /token-usage calendar: the instance-zone weeks and stamps it prints
  "rust/crates/features/usage/src/page.rs",     // /token-usage
  "rust/crates/features/usage/src/page_rows.rs", // the /token-usage rows: the ledger's rows folded into one per model
  "rust/crates/features/usage/src/poller.rs", // the usage panel's service: the accounts each round reads, its frames
  "rust/crates/features/usage/src/usd.rs", // the /token-usage list-price equivalent of each week's rows
  "rust/crates/features/voice/src/api.rs", // /voice-recordings
  "rust/crates/infra/compat/src/jinja.rs", // the template environment every page renders through
  "rust/crates/infra/compat/src/responses.rs", // the HTML response helper
  "rust/crates/infra/html/src/comment.rs", // where the served-form strip closes a comment
  "rust/crates/infra/html/src/page_assembly.rs", // the page assembly of the artifact wrap verb
  "rust/crates/runtime/services/src/icons.rs", // icon markup of pages and the directory listing
  "rust/crates/runtime/services/src/inlined_markup.rs", // the served form of every page's markup
  "rust/crates/runtime/services/src/render.rs", // every page render: render_page, render_globals
  "rust/crates/runtime/services/src/templating.rs", // the template engine: sources, watch, asset digests
  "rust/crates/runtime/services/src/templating/minified_inline_script.rs", // every page's served inline scripts
  "rust/crates/runtime/services/src/usage.rs", // the usage panel's keys and the QuotaAccount boundary
];

/// Whether `path`, a repository-relative path with `/` separators, is a page source the classifier counts.
pub fn is_page_source(path: &str) -> bool {
  PAGE_SOURCES.contains(&path)
}

/// Whether `path`, a repository-relative path with `/` separators, is a Rust page source: a listed `.rs` file.
pub fn is_rust_page_source(path: &str) -> bool {
  is_page_source(path) && path.ends_with(".rs")
}

/// Whether a change from `old` to `new`, the text of a Rust page source before and after it, alters what the page
/// serves. The served code is the text outside the file's test code, so a change confined to test code leaves it
/// unchanged. Err is the parse error of a text that does not parse: its test code cannot be read, so the change is
/// undecided.
pub fn alters_served_code(old: &str, new: &str) -> Result<bool, String> {
  Ok(served_code(old)? != served_code(new)?)
}

/// The lines of `text` outside its test-gated lines (`test_gated_lines`), in order. Err is the parse error of a text
/// that does not parse.
fn served_code(text: &str) -> Result<Vec<&str>, String> {
  let gated = test_gated_lines(text).map_err(|error| error.to_string())?;
  Ok(
    text
      .lines()
      .enumerate()
      .filter(|(index, _)| !gated.iter().any(|range| range.contains(&(index + 1))))
      .map(|(_, line)| line)
      .collect(),
  )
}

#[cfg(test)]
mod harness {
  use std::collections::BTreeSet;
  use std::fs;
  use std::path::Path;
  use std::sync::LazyLock;

  use anyhow::{Context, bail};
  use regex::Regex;
  use tempfile::TempDir;

  use super::PAGE_SOURCES;

  /// The files that hold a page marker and build no page, each with the reason the harness accepts it. Each entry must
  /// still hold a marker, so the list shrinks when its marker goes.
  const NOT_PAGE_SOURCES: &[(&str, &str)] = &[
    (
      "rust/crates/app/script-tests/src/bin/fake_release_server/ready_actions.rs",
      "a stand-in server that only the switch tests start, so no user's browser receives its page",
    ),
    (
      "rust/crates/infra/html/src/script_policy.rs",
      "reads a document's scripts and names them; its markup is test input",
    ),
    (
      "rust/crates/features/artifacts/src/draft_card_check.rs",
      "checks the card form of a waiting page; its markup is test input",
    ),
    (
      "rust/crates/features/web_reply/src/decision_link.rs",
      "refuses a status set with a sentence that names the card link's markup",
    ),
    (
      "rust/crates/features/web_reply/src/draft_card_read.rs",
      "builds the page text that the status cold read gives a model, which no browser receives",
    ),
    (
      "rust/crates/app/mock-home/src/artifact_pages.rs",
      "builds a mock home's synthetic artifact pages from the genre templates, test data that assemble_page builds",
    ),
    (
      "rust/crates/app/mock-home/src/page_fill.rs",
      "fills a genre template's prose for a mock home's synthetic pages, test data that page_assembly.rs assembles",
    ),
    (
      "rust/crates/app/mock-home/src/plan_material.rs",
      "builds a mock home's synthetic plan pages from the plan template, test data that page_assembly.rs assembles",
    ),
    (
      "rust/crates/features/artifacts/src/artifact_check.rs",
      "its assertions match the markup of a page that a writer sends, and it builds no page",
    ),
    (
      "rust/crates/features/artifacts/src/height_report.rs",
      "its probe page is a temporary file that headless Chrome loads from disk, so no server sends it",
    ),
    (
      "rust/crates/features/artifacts/src/layout_probe.rs",
      "the script of the probe page that headless Chrome loads from disk, so no server sends it",
    ),
    (
      "rust/crates/infra/html/src/tag_balance.rs",
      "its failure messages name the tags of a page that a writer sends, and it builds no page",
    ),
    (
      "rust/crates/features/artifacts/src/plan_verbs.rs",
      "a goal section's text, wrapped as a paragraph, is the input of the text diff that a refusal prints",
    ),
    (
      "rust/crates/features/artifacts/src/requester_opening.rs",
      "its assertion reads the opening markup of a page that a writer sends, and it builds no page",
    ),
    (
      "rust/crates/features/taste/src/candidates.rs",
      "reads the paragraph and list-item blocks of a taste section and writes no markup",
    ),
  ];

  /// The HTML element names whose tag in a string literal marks markup.
  const ELEMENTS: &[&str] = &[
    "a", "article", "aside", "body", "button", "code", "details", "div", "em", "footer", "form",
    "h1", "h2", "h3", "h4", "h5", "h6", "head", "header", "html", "iframe", "img", "input", "li",
    "link", "main", "meta", "nav", "ol", "p", "pre", "script", "section", "select", "small",
    "span", "strong", "style", "summary", "svg", "table", "tbody", "td", "textarea", "th", "thead",
    "tr", "ul",
  ];

  /// The marker alternatives other than the element tags, each a regular expression. They name an HTML content type or
  /// the HTML response helper, a render call of the templating engine, a document opening, a class attribute, the
  /// engine's autoescape setting and the served-form strip of page markup.
  const MARKER_ALTERNATIVES: &[&str] = &[
    r"with_utf8_charset\([^\n]*TEXT_HTML",
    r"text/html;",
    r"responses::html\(",
    r"\.(?:render_page|render_page_html|render_page_template|page_response)\(",
    r"(?i:<!doctype html[ >]|<html[ >])",
    r#"class=\\?""#,
    r"AutoEscape",
    r"without_comments\(",
  ];

  /// Every marker in one pattern: the alternatives above and an element tag from `ELEMENTS`, followed by a tag's end.
  static MARKER: LazyLock<Regex> = LazyLock::new(|| {
    let elements = format!("<(?:{})[ />]", ELEMENTS.join("|"));
    let alternatives: Vec<&str> =
      MARKER_ALTERNATIVES.iter().copied().chain([elements.as_str()]).collect();
    Regex::new(&alternatives.join("|"))
      .expect("the marker alternatives are valid regular expressions")
  });

  /// The inline test module: a column-0 `#[cfg(test)]` line directly before a `mod name {` line.
  static INLINE_TEST_MODULE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^#\[cfg\(test\)\]\nmod [A-Za-z0-9_]+ *\{")
      .expect("the test module pattern is valid")
  });

  /// The directories the scan does not enter: build output and test code.
  const SKIPPED_DIRS: &[&str] = &["target", "tests", "test_support"];

  /// Refuses a tree in which a Rust source or an HTML asset under `rust/` holds a page marker that neither
  /// `page_sources` nor `not_page_sources` names, a listed path that is not a file, and an exempt path that holds no
  /// marker. The lists are `PAGE_SOURCES` and `NOT_PAGE_SOURCES`, or a fixture's own lists.
  pub fn check_page_sources(
    root: &Path,
    page_sources: &[&str],
    not_page_sources: &[(&str, &str)],
  ) -> anyhow::Result<()> {
    let marked = marked_sources(root)?;
    let mut problems = Vec::new();
    for path in &marked {
      let exempt = not_page_sources.iter().any(|(listed, _)| *listed == path.as_str());
      if !exempt && !page_sources.contains(&path.as_str()) {
        problems.push(format!(
          "{path} builds HTML but is in neither PAGE_SOURCES nor NOT_PAGE_SOURCES; list it in PAGE_SOURCES if it \
           renders a page or a fragment a browser receives"
        ));
      }
    }
    for path in page_sources {
      if !root.join(path).is_file() {
        problems.push(format!("{path} is listed in PAGE_SOURCES but is not a file"));
      }
    }
    for (path, _) in not_page_sources {
      if !marked.contains(*path) {
        problems.push(format!("{path} is in NOT_PAGE_SOURCES but holds no page marker"));
      }
    }
    if problems.is_empty() {
      return Ok(());
    }
    bail!("the page source list is out of date:\n  {}", problems.join("\n  "))
  }

  /// The repository-relative paths under `root/rust` that hold a page marker, outside the skipped directories.
  fn marked_sources(root: &Path) -> anyhow::Result<BTreeSet<String>> {
    let mut marked = BTreeSet::new();
    let mut pending = vec![root.join("rust")];
    while let Some(dir) = pending.pop() {
      let entries = fs::read_dir(&dir).with_context(|| format!("cannot read {}", dir.display()))?;
      for entry in entries {
        let path = entry.with_context(|| format!("cannot read {}", dir.display()))?.path();
        let name =
          path.file_name().expect("a directory entry has a name").to_string_lossy().into_owned();
        if path.is_dir() {
          if !SKIPPED_DIRS.contains(&name.as_str()) {
            pending.push(path);
          }
          continue;
        }
        let holds_marker = match path.extension().and_then(|extension| extension.to_str()) {
          Some("rs") if !name.ends_with("tests.rs") && !name.ends_with("test_support.rs") => {
            let text = fs::read_to_string(&path)
              .with_context(|| format!("cannot read {}", path.display()))?;
            marks_html(&text)
          }
          Some("html") => true,
          _ => false,
        };
        if holds_marker {
          marked.insert(relative_path(root, &path));
        }
      }
    }
    Ok(marked)
  }

  fn relative_path(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).expect("a scanned path lies under the root");
    relative
      .components()
      .map(|part| part.as_os_str().to_string_lossy().into_owned())
      .collect::<Vec<_>>()
      .join("/")
  }

  /// Whether a file's code holds a page marker. The code ends where the inline test module starts.
  fn marks_html(text: &str) -> bool {
    let code = match INLINE_TEST_MODULE.find(text) {
      Some(module) => &text[..module.start()],
      None => text,
    };
    MARKER.find_iter(code).any(|marker| is_code(code, marker.start()))
  }

  /// Whether a marker at `start` is code: its line is not a comment, and it is not the `?P<` of a regex named group.
  fn is_code(code: &str, start: usize) -> bool {
    let line_start = code[..start].rfind('\n').map_or(0, |newline| newline + 1);
    !code[line_start..start].trim_start().starts_with("//") && !code[..start].ends_with("?P")
  }

  /// The repository root: the checkout that holds this crate, four levels above its crate directory.
  fn repository_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
      .ancestors()
      .nth(4)
      .expect("the crate lies in a repository")
  }

  /// Writes each `(path, text)` under a fresh repository root and returns the root.
  fn tree(files: &[(&str, &str)]) -> TempDir {
    let root = tempfile::tempdir().expect("a temporary directory");
    for (path, text) in files {
      let file = root.path().join(path);
      fs::create_dir_all(file.parent().expect("a file has a parent"))
        .expect("the directory is created");
      fs::write(file, text).expect("the file is written");
    }
    root
  }

  const PAGE: &str =
    "pub fn answer() -> Response {\n  responses::html(String::from(\"<p>hello</p>\"))\n}\n";

  #[test]
  fn a_rust_source_that_answers_html_fails_until_it_is_listed() {
    let root = tree(&[("rust/crates/x/src/page.rs", PAGE)]);

    let refusal = check_page_sources(root.path(), &[], &[]).unwrap_err().to_string();

    assert!(refusal.contains("rust/crates/x/src/page.rs builds HTML"), "{refusal}");
    check_page_sources(root.path(), &["rust/crates/x/src/page.rs"], &[])
      .expect("a listed page passes");
  }

  #[test]
  fn plain_rust_test_code_and_comments_are_not_pages() {
    let test_only = "#[cfg(test)]\nmod tests {\n  fn page() -> Response {\n    responses::html(String::new())\n  }\n}\n";
    let root = tree(&[
      ("rust/crates/x/src/lib.rs", "pub fn plain() -> u8 {\n  1\n}\n"),
      ("rust/crates/x/src/inline.rs", test_only),
      ("rust/crates/x/src/page_tests.rs", PAGE),
      ("rust/crates/x/src/tests/fixtures.rs", PAGE),
      ("rust/crates/x/tests/data/page.html", "<html></html>\n"),
      ("rust/crates/x/src/commented.rs", "// responses::html(String::new())\n"),
    ]);

    check_page_sources(root.path(), &[], &[]).expect("no page marker outside test code");
  }

  #[test]
  fn an_exempt_source_must_still_hold_a_marker() {
    let root = tree(&[("rust/crates/x/src/plain.rs", "pub fn plain() -> u8 {\n  1\n}\n")]);

    let refusal = check_page_sources(
      root.path(),
      &[],
      &[("rust/crates/x/src/plain.rs", "no longer builds HTML")],
    )
    .unwrap_err()
    .to_string();

    assert!(
      refusal
        .contains("rust/crates/x/src/plain.rs is in NOT_PAGE_SOURCES but holds no page marker")
    );
  }

  #[test]
  fn the_repository_lists_every_page_source() {
    check_page_sources(repository_root(), PAGE_SOURCES, NOT_PAGE_SOURCES)
      .expect("the tree's page sources are listed");
  }
}

#[cfg(test)]
mod served_code_tests {
  use super::alters_served_code;

  /// A Rust page source: a served function, then a test module that checks it. Line 9 is the test's assertion.
  const PAGE: &str = "pub fn served() -> u8 {\n  1\n}\n\n#[cfg(test)]\nmod tests {\n  #[test]\n  fn checks() {\n    \
                      assert_eq!(super::served(), 1);\n  }\n}\n";

  #[test]
  fn an_edit_inside_the_test_module_alters_no_served_code() {
    let edited = PAGE.replace("assert_eq!(super::served(), 1);", "assert_eq!(super::served(), 2);");

    assert!(!alters_served_code(PAGE, &edited).expect("both texts parse"));
  }

  #[test]
  fn an_edit_to_the_served_function_alters_served_code() {
    let edited = PAGE.replace("  1\n}", "  2\n}");

    assert!(alters_served_code(PAGE, &edited).expect("both texts parse"));
  }

  #[test]
  fn a_test_gate_on_served_code_alters_served_code() {
    let gated = format!("#[cfg(test)]\n{PAGE}");

    assert!(alters_served_code(PAGE, &gated).expect("both texts parse"));
  }

  #[test]
  fn a_served_item_moved_into_a_test_module_alters_served_code() {
    let before = "#[cfg(test)]\nmod tests {\n  fn check() {}\n}\npub fn served() -> u8 {\n  1\n}\n";
    let moved =
      "#[cfg(test)]\nmod tests {\n  fn check() {}\n  pub fn served() -> u8 {\n    1\n  }\n}\n";

    assert!(alters_served_code(before, moved).expect("both texts parse"));
  }

  #[test]
  fn a_new_test_module_alters_no_served_code() {
    let added = format!("{PAGE}#[cfg(test)]\nmod more {{\n  fn check() {{}}\n}}\n");

    assert!(!alters_served_code(PAGE, &added).expect("both texts parse"));
  }

  #[test]
  fn a_text_that_does_not_parse_is_undecided() {
    assert!(alters_served_code(PAGE, "fn broken( {\n").is_err());
  }
}
