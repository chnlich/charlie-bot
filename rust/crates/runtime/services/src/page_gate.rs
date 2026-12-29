//! The delivery gate on a linked page's markup and layout, which `features/artifacts` registers. Every path that
//! sends a page to a reader asks it, so a page that renders broken stays back.

use std::path::{Path, PathBuf};

/// The failing checks of one page, each as `(assertion name, detail)`; empty for a page that passes and for a file
/// that is no genre page. `keep_warm` renders on the server's warm renderer; a command passes `false`.
pub type PageGateFn =
  fn(page: &Path, chrome_bin: &str, keep_warm: bool) -> anyhow::Result<Vec<(String, String)>>;

/// The reason the first broken page of `pages` may not be delivered, or `None` when every page passes. It renders, so
/// an async caller runs it on the blocking pool.
pub fn refusal(
  gate: PageGateFn,
  chrome_bin: &str,
  keep_warm: bool,
  pages: &[PathBuf],
) -> anyhow::Result<Option<String>> {
  for page in pages {
    let failures = gate(page, chrome_bin, keep_warm)?;
    if !failures.is_empty() {
      let listed = failures
        .iter()
        .map(|(name, detail)| format!("{name}: {detail}"))
        .collect::<Vec<_>>()
        .join("\n");
      return Ok(Some(format!("{} may not be delivered yet:\n{listed}", page.display())));
    }
  }
  Ok(None)
}
