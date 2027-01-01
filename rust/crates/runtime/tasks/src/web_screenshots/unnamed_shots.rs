//! Refusals of a PR body's screenshot coverage that name the window-sized PNGs left out in the evidence directory.

use std::path::{Path, PathBuf};

use anyhow::Context;

/// Enriches `refusal` when `dir` holds PNG files of a required window size that neither `demos` nor `named` covers.
pub(super) fn enrich_short_size_refusal(
  refusal: anyhow::Error,
  dir: &Path,
  demos: &[PathBuf],
  named: &[PathBuf],
  is_window_png: impl Fn(&Path) -> bool,
  is_single_token: impl Fn(&str) -> bool,
) -> anyhow::Error {
  let unnamed = match unnamed_window_shots(dir, demos, named, is_window_png, is_single_token) {
    Ok(names) => names,
    Err(err) => return err,
  };
  let Some(first) = unnamed.first() else {
    return refusal;
  };
  anyhow::anyhow!(
    "{refusal}. The evidence directory {} holds PNG files of a required size that the body does not name: {}. The \
     body names a screenshot by writing its file name in full, such as `{first}`; a pattern or a placeholder names no \
     file",
    dir.display(),
    unnamed.join(", ")
  )
}

/// The file names, sorted, of the PNG files of `dir` that have a window size and that are neither in `demos` nor in
/// `named`, and whose name a body can write.
fn unnamed_window_shots(
  dir: &Path,
  demos: &[PathBuf],
  named: &[PathBuf],
  is_window_png: impl Fn(&Path) -> bool,
  is_single_token: impl Fn(&str) -> bool,
) -> anyhow::Result<Vec<String>> {
  let cannot_read = || format!("cannot read screenshot directory {}", dir.display());
  let mut names = Vec::new();
  for entry in std::fs::read_dir(dir).with_context(cannot_read)? {
    let path = entry.with_context(cannot_read)?.path();
    if !is_window_png(&path) || demos.contains(&path) || named.contains(&path) {
      continue;
    }
    let name = path.file_name().and_then(|name| name.to_str());
    // Only a name that the body's reading takes whole is one the body can name.
    names.extend(name.filter(|name| is_single_token(name)).map(str::to_string));
  }
  names.sort();
  Ok(names)
}

#[cfg(test)]
mod tests {
  use super::super::tests::{answers, write_png, write_window_shots};
  use super::super::{check_pr_body_with, window_sizes};

  #[test]
  fn a_refusal_for_a_short_size_names_the_screenshots_the_body_leaves_out() {
    let dir = tempfile::tempdir().expect("temporary directory is available");
    let first = window_sizes()[0];
    write_png(dir.path(), "demo.png", first.width, first.height);
    write_window_shots(dir.path(), 0, 1);
    write_png(dir.path(), "extra.png", 10, 10);
    let body = "Demo: demo.png\nView: /plans\nshot-0.png";
    let refusal =
      check_pr_body_with(Some(body), Some(dir.path()), &answers(200)).unwrap_err().to_string();
    let left_out: Vec<String> =
      (1..window_sizes().len()).map(|index| format!("shot-{index}.png")).collect();
    assert!(refusal.contains(&format!("does not name: {}.", left_out.join(", "))), "{refusal}");
    assert!(refusal.contains("writing its file name in full"), "{refusal}");
  }
}
