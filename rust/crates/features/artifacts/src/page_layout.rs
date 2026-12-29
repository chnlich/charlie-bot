//! The two assertions on a page that renders broken: `tag-structure` reads the source for unpaired tags, and
//! `page-layout` judges what the probe of `height_report` found when it laid the page out at a wide and a phone width.

use std::cell::OnceCell;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::artifact_genre::Genre;
use charliebot_html::tag_balance;

use crate::assertion_outcome::{AssertionOutcome, outcome};
use crate::headless_render::{self, RendererSlot};
use crate::height_report::{self, Measured};
use crate::layout_probe::LAYOUT_WIDTHS_PX;

pub(crate) const PAGE_HEIGHT: &str = "page-height";
pub(crate) const PAGE_LAYOUT: &str = "page-layout";
pub(crate) const TAG_STRUCTURE: &str = "tag-structure";
/// The most layout faults one failure lists for one width.
const LISTED_FAULTS_PER_WIDTH: usize = 4;

/// The page load of `artifact` on `renderer`. The inner error says why the page is not measured.
pub(crate) fn measure(
  renderer: &RendererSlot,
  chrome_bin: &str,
  artifact: &Path,
) -> anyhow::Result<Result<Measured, String>> {
  if chrome_bin.is_empty() {
    return Ok(Err("headless_chrome_bin is not configured".to_owned()));
  }
  let chrome_bin = PathBuf::from(chrome_bin);
  if !chrome_bin.exists() {
    return Ok(Err(format!(
      "configured headless_chrome_bin path does not exist: {}",
      chrome_bin.display()
    )));
  }
  Ok(height_report::parse_marker(height_report::measure(renderer, &chrome_bin, artifact)?))
}

/// The `page-layout` outcome of a page load. A page that could not be measured passes and says why.
pub(crate) fn layout_outcome(measured: &Result<Measured, String>) -> AssertionOutcome {
  let faults = match measured {
    Ok(measured) => &measured.layout,
    Err(message) => return outcome(PAGE_LAYOUT, true, format!("not measured: {message}")),
  };
  if faults.is_empty() {
    return outcome(PAGE_LAYOUT, true, "");
  }
  let mut listed = Vec::new();
  for width in LAYOUT_WIDTHS_PX {
    let at_width = faults.iter().filter(|fault| fault.width == width).collect::<Vec<_>>();
    listed.extend(at_width.iter().take(LISTED_FAULTS_PER_WIDTH).map(|fault| fault.describe()));
    if at_width.len() > LISTED_FAULTS_PER_WIDTH {
      listed.push(format!("and {} more at {width} px", at_width.len() - LISTED_FAULTS_PER_WIDTH));
    }
  }
  outcome(PAGE_LAYOUT, false, listed.join("; "))
}

/// The `tag-structure` outcome of the page at `artifact`.
pub(crate) fn check_tags(artifact: &Path) -> anyhow::Result<Vec<AssertionOutcome>> {
  let source = fs::read_to_string(artifact)
    .with_context(|| format!("could not read artifact {}", artifact.display()))?;
  let fault = tag_balance::tag_fault(&source)?;
  Ok(vec![outcome(TAG_STRUCTURE, fault.is_none(), fault.unwrap_or_default())])
}

/// One page load, made on the first read, which `page-height` and `page-layout` share.
pub(crate) struct PageLoad<'a> {
  renderer: &'a RendererSlot,
  chrome_bin: &'a str,
  artifact: &'a Path,
  measured: OnceCell<Result<Measured, String>>,
}

impl<'a> PageLoad<'a> {
  pub(crate) fn new(renderer: &'a RendererSlot, chrome_bin: &'a str, artifact: &'a Path) -> Self {
    Self { renderer, chrome_bin, artifact, measured: OnceCell::new() }
  }

  fn measured(&self) -> anyhow::Result<&Result<Measured, String>> {
    if let Some(measured) = self.measured.get() {
      return Ok(measured);
    }
    let measured = measure(self.renderer, self.chrome_bin, self.artifact)?;
    Ok(self.measured.get_or_init(|| measured))
  }

  pub(crate) fn height(&self) -> anyhow::Result<Vec<AssertionOutcome>> {
    Ok(vec![outcome(PAGE_HEIGHT, true, height_report::detail(self.measured()?))])
  }

  pub(crate) fn layout(&self) -> anyhow::Result<Vec<AssertionOutcome>> {
    Ok(vec![layout_outcome(self.measured()?)])
  }
}

/// Fails a wrap whose page has unpaired tags or renders broken. The page stays written, so the lines and blocks that
/// the failure names are there to read.
pub(crate) fn refuse_broken_page(page: &Path, chrome_bin: &str) -> Result<(), CliExit> {
  // The slot closes its browser when it drops.
  let outcomes = assertions(&RendererSlot::new(), chrome_bin, page)
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  let failures = outcomes
    .iter()
    .filter(|outcome| !outcome.passed)
    .map(|outcome| format!("FAIL {}: {}", outcome.name, outcome.detail))
    .collect::<Vec<_>>();
  if failures.is_empty() {
    return Ok(());
  }
  Err(CliExit::error(failures.join("\n")))
}

/// Both assertions on the page at `page`, loaded on `renderer`.
pub(crate) fn assertions(
  renderer: &RendererSlot,
  chrome_bin: &str,
  page: &Path,
) -> anyhow::Result<Vec<AssertionOutcome>> {
  let mut outcomes = check_tags(page)?;
  outcomes.push(layout_outcome(&measure(renderer, chrome_bin, page)?));
  Ok(outcomes)
}

/// The delivery gate the registry hands the sharing paths: each failing line of a genre page as a name and detail
/// pair, and nothing for any other file. A server keeps its renderer warm; a command's renderer closes with the call.
pub(crate) fn registered_page_gate(
  page: &Path,
  chrome_bin: &str,
  keep_warm: bool,
) -> anyhow::Result<Vec<(String, String)>> {
  let genre_page = page.extension().is_some_and(|extension| extension == "html")
    && page.file_name().and_then(|name| name.to_str()).is_some_and(|name| {
      Genre::ALL.into_iter().any(|genre| name.starts_with(genre.file_prefix()))
    });
  if !genre_page || !page.is_file() {
    return Ok(Vec::new());
  }
  let own = RendererSlot::new();
  let renderer = if keep_warm { headless_render::server_renderer() } else { &own };
  let outcomes = assertions(renderer, chrome_bin, page)?;
  own.close()?;
  Ok(
    outcomes
      .into_iter()
      .filter(|outcome| !outcome.passed)
      .map(|outcome| (outcome.name, outcome.detail))
      .collect(),
  )
}

#[cfg(test)]
#[path = "page_layout_tests.rs"]
mod tests;
