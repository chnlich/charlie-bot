//! The page-height check. The probe loads a page at the probe width in headless Chrome and writes a marker with the
//! page's height. The report reads the marker against the 2000 px soft target. A page over the target reports `ok` with
//! its overage and its tallest open blocks, so no height blocks a share, a plan registration or a status set. The same
//! page load then runs the layout probe of `layout_probe`, which adds its faults to the marker.

use std::fs;
use std::path::Path;

use anyhow::anyhow;
use serde::Deserialize;
use url::Url;
use uuid::Uuid;

use crate::headless_render::RendererSlot;
use crate::layout_probe::{self, LayoutFault};

/// The height a page should stay within, in CSS pixels. A taller page still passes, and the report names the overage.
const PAGE_HEIGHT_TARGET: i32 = 2000;
/// The width the probe lays the page out at, in CSS pixels.
const PAGE_PROBE_WIDTH_PX: usize = 1280;
/// The number of open blocks the report names for a page over the target, tallest first.
const TALLEST_BLOCK_COUNT: usize = 3;

/// The probe page. It writes the `page-height` marker once the artifact loads: the plain height for a page at or under
/// the target with no layout fault, and otherwise a JSON report with the height, the tallest open top-level blocks and
/// the layout faults. A block is open when no closed
/// `details` holds it. Its label is the nearest preceding `h2` number, when there is one, with its tag and first class.
///
/// The script precedes the iframe, and the iframe's `onload` attribute binds the handler when the parser creates the
/// element, before the artifact starts loading. Chrome can deliver the probe file in more than one chunk; a listener
/// attached by a script after the iframe can then arrive after the artifact has loaded, and no marker is ever written.
const PAGE_PROBE_TEMPLATE: &str = r##"<!doctype html>
<html><head><meta charset="utf-8">
<style>html,body{margin:0;padding:0}iframe{width:{width}px;border:0;display:block}</style>
</head><body>
<script>
  function measure(frame) {
    const doc = frame.contentDocument;
    for (const mark of doc.querySelectorAll('.revbadge,.revnote')) mark.style.display = 'none';
    const height = doc.documentElement.scrollHeight;
    const marker = document.createElement('pre');
    marker.id = 'page-height';
    const top = height > {target} ? tallestOpenBlocks(doc) : [];
    const layout = layoutFaults(frame);
    marker.textContent = height > {target} || layout.length ? JSON.stringify({height, top, layout}) : String(height);
    document.body.appendChild(marker);
  }
{layout_probe}
  function tallestOpenBlocks(doc) {
    const heads = [...doc.querySelectorAll('h2')];
    const candidates = [...doc.querySelectorAll('main > *, section > *, .card, table, div.fork')]
      .filter((block) => !['MAIN', 'SECTION', 'H2'].includes(block.tagName));
    const outermost = candidates.filter(
      (block) => !candidates.some((other) => other !== block && other.contains(block))
    );
    const label = (block) => {
      let head = null;
      for (const candidate of heads) {
        if (candidate.compareDocumentPosition(block) & Node.DOCUMENT_POSITION_FOLLOWING) head = candidate;
      }
      const number = head?.querySelector('.n')?.textContent.trim();
      const kind = block.tagName.toLowerCase() + (block.classList.length ? '.' + block.classList[0] : '');
      return number ? `${number} · ${kind}` : kind;
    };
    return outermost
      .filter((block) => !block.closest('details:not([open])'))
      .map((block) => ({label: label(block), px: Math.round(block.getBoundingClientRect().height)}))
      .sort((a, b) => b.px - a.px)
      .slice(0, {top});
  }
</script>
<iframe id="artifact" src="{src}" onload="measure(this)"></iframe>
</body></html>
"##;

/// The probe's JSON report, written for a page over the target.
#[derive(Deserialize)]
struct HeightReport {
  height: i32,
  top: Vec<OpenBlock>,
  #[serde(default)]
  layout: Vec<LayoutFault>,
}

/// One open top-level block: its label and its height in CSS pixels.
#[derive(Deserialize)]
struct OpenBlock {
  label: String,
  px: i32,
}

/// Loads the page at `artifact` through the probe in headless Chrome on the renderer slot `renderer`, and returns the
/// probe's marker text. The inner error is a renderer failure, which the report states as not measured. Any other
/// error, such as a probe that cannot be written, propagates and fails the check run. The server passes its own slot;
/// a test passes a slot of its own, so its renderer never reaches one that another test or the server lifecycle holds.
pub(crate) fn measure(
  renderer: &RendererSlot,
  chrome_bin: &Path,
  artifact: &Path,
) -> anyhow::Result<Result<String, String>> {
  let probe = artifact
    .parent()
    .expect("an artifact path has a parent")
    .join(format!(".page-height-probe-{}.html", Uuid::new_v4().simple()));
  let artifact_uri = Url::from_file_path(fs::canonicalize(artifact)?)
    .map_err(|()| anyhow!("could not build a file URL for artifact {}", artifact.display()))?;
  fs::write(&probe, probe_page(&artifact_uri).as_bytes())?;
  let result = render_probe(renderer, chrome_bin, &probe);
  fs::remove_file(&probe)?;
  result
}

/// The probe page that loads the artifact at `artifact_uri`.
fn probe_page(artifact_uri: &Url) -> String {
  PAGE_PROBE_TEMPLATE
    .replace("{layout_probe}", &layout_probe::probe_script())
    .replace("{width}", &PAGE_PROBE_WIDTH_PX.to_string())
    .replace("{target}", &PAGE_HEIGHT_TARGET.to_string())
    .replace("{top}", &TALLEST_BLOCK_COUNT.to_string())
    .replace("{src}", artifact_uri.as_str())
}

fn render_probe(
  renderer: &RendererSlot,
  chrome_bin: &Path,
  probe: &Path,
) -> anyhow::Result<Result<String, String>> {
  let probe_uri = Url::from_file_path(fs::canonicalize(probe)?)
    .map_err(|()| anyhow!("could not build a file URL for probe {}", probe.display()))?;
  Ok(renderer.render_marker(chrome_bin, probe_uri.as_str()))
}

/// What one page load measured.
pub(crate) struct Measured {
  height: i32,
  top: Vec<OpenBlock>,
  pub(crate) layout: Vec<LayoutFault>,
}

/// The outcome detail of the page-height check for a measurement. A height at or under the target reports the target.
/// A height over it names the overage and the tallest open blocks, which the report omits when the probe found none.
/// A page that could not be measured reports why.
pub(crate) fn detail(measured: &Result<Measured, String>) -> String {
  let Measured { height, top, .. } = match measured {
    Ok(measured) => measured,
    Err(message) => return format!("not measured: {message}"),
  };
  let height = *height;
  if height <= PAGE_HEIGHT_TARGET {
    return format!("{height} px (target {PAGE_HEIGHT_TARGET})");
  }
  let overage = format!(
    "{height} px: {} px over the {PAGE_HEIGHT_TARGET} px soft target; fold secondary material if open blocks remain",
    height - PAGE_HEIGHT_TARGET
  );
  if top.is_empty() {
    return overage;
  }
  let tallest = top
    .iter()
    .map(|block| format!("{} {} px", block.label, block.px))
    .collect::<Vec<_>>()
    .join(", ");
  format!("{overage} (tallest open: {tallest})")
}

/// The measurement in a marker: the JSON report when the marker starts with `{`, else the plain height. The error is
/// the renderer's, or says why the marker does not parse.
pub(crate) fn parse_marker(marker: Result<String, String>) -> Result<Measured, String> {
  let raw = marker?;
  if raw.starts_with('{') {
    let report: HeightReport = serde_json::from_str(&raw)
      .map_err(|error| format!("the page-height report is not valid JSON: {error}"))?;
    return Ok(Measured { height: report.height, top: report.top, layout: report.layout });
  }
  let height = raw
    .parse::<i32>()
    .map_err(|error| format!("the page-height marker is not a pixel count: {error}"))?;
  Ok(Measured { height, top: Vec::new(), layout: Vec::new() })
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use serde_json::Value;

  use super::*;

  fn detail_of(marker: Result<String, String>) -> String {
    detail(&parse_marker(marker))
  }

  #[test]
  fn a_height_at_or_under_the_target_reports_the_target() {
    assert_eq!(detail_of(Ok("2000".to_owned())), "2000 px (target 2000)");
    assert_eq!(detail_of(Ok("1967".to_owned())), "1967 px (target 2000)");
  }

  #[test]
  fn a_height_over_the_target_names_the_overage_and_the_tallest_open_blocks() {
    let report = concat!(
      r#"{"height":2600,"top":[{"label":"5 · div.fork","px":812},"#,
      r#"{"label":"2 · table","px":640},{"label":"3 · p","px":120}]}"#
    );
    assert_eq!(
      detail_of(Ok(report.to_owned())),
      concat!(
        "2600 px: 600 px over the 2000 px soft target; fold secondary material if open blocks remain ",
        "(tallest open: 5 · div.fork 812 px, 2 · table 640 px, 3 · p 120 px)"
      )
    );
  }

  #[test]
  fn a_plain_height_over_the_target_omits_the_tallest_open_blocks() {
    let overage =
      "2600 px: 600 px over the 2000 px soft target; fold secondary material if open blocks remain";
    assert_eq!(detail_of(Ok("2600".to_owned())), overage);
    assert_eq!(detail_of(Ok(r#"{"height":2600,"top":[]}"#.to_owned())), overage);
  }

  #[test]
  fn a_failed_measurement_or_an_unreadable_marker_reports_why_it_is_not_measured() {
    assert_eq!(
      detail_of(Err("headless renderer timed out".to_owned())),
      "not measured: headless renderer timed out"
    );
    assert!(
      detail_of(Ok("tall".to_owned()))
        .starts_with("not measured: the page-height marker is not a pixel count")
    );
  }

  /// Open content of 3,300 px whose tallest block is the fork in section 5, and a closed details of 3,000 px. The
  /// second section is a bare `section`, as a sitrep's sections are, and its 1,100 px chart ranks second. The closed
  /// body is not laid out, so the probe must skip it and report the open blocks alone.
  const PROBE_PAGE: &str = concat!(
    r#"<html><body><main>"#,
    r#"<section class="plan-section"><h2><span class="n">1</span> Goal</h2>"#,
    r#"<p>Short.</p><div class="card"><div style="height:1000px"></div></div></section>"#,
    r#"<section class="plan-section"><h2><span class="n">5</span> Trade-offs</h2>"#,
    r#"<div class="fork"><div style="height:1200px"></div></div>"#,
    r#"<details class="details-layer"><summary>Closed</summary><div style="height:3000px"></div></details>"#,
    r#"</section>"#,
    r#"<section><h2><span class="n">2</span> Changes</h2>"#,
    r#"<figure class="chart"><div style="height:1100px"></div></figure></section>"#,
    r#"</main></body></html>"#,
  );

  #[test]
  #[ignore = "integration"]
  fn the_probe_names_the_tallest_open_block_and_skips_the_closed_details() {
    let chrome = PathBuf::from(
      std::env::var_os("CHARLIEBOT_TEST_CHROME_BIN").expect("a headless Chrome path is set"),
    );
    let directory = tempfile::tempdir().unwrap();
    let page = directory.path().join("plan.html");
    fs::write(&page, PROBE_PAGE).unwrap();
    let renderer = RendererSlot::new();
    let raw = measure(&renderer, &chrome, &page).unwrap().expect("the probe measures the page");
    renderer.close().unwrap();
    let report: Value =
      serde_json::from_str(&raw).expect("a page over the target writes the JSON report");
    assert!(report["height"].as_i64().unwrap() > i64::from(PAGE_HEIGHT_TARGET), "{raw}");
    let blocks = report["top"].as_array().unwrap();
    assert_eq!(blocks[0]["label"], "5 · div.fork", "{raw}");
    assert_eq!(blocks[1]["label"], "2 · figure.chart", "{raw}");
    assert!(
      blocks.iter().all(|block| !block["label"].as_str().unwrap().contains("details")),
      "{raw}"
    );
    assert!(blocks[0]["px"].as_i64().unwrap() >= 1200, "{raw}");
  }

  /// The size of the comment the chunked-delivery test puts on each side of the probe's iframe. Chrome hands a file
  /// this large to the parser in many chunks, so the artifact can finish loading before the probe has been parsed.
  const CHUNKING_COMMENT_BYTES: usize = 32 << 20;

  #[test]
  #[ignore = "integration"]
  fn the_probe_measures_the_page_when_the_probe_arrives_in_chunks() {
    let chrome = PathBuf::from(
      std::env::var_os("CHARLIEBOT_TEST_CHROME_BIN").expect("a headless Chrome path is set"),
    );
    let directory = tempfile::tempdir().unwrap();
    let page = directory.path().join("page.html");
    fs::write(&page, "<html><body><p>line</p></body></html>").unwrap();
    let artifact_uri = Url::from_file_path(fs::canonicalize(&page).unwrap()).unwrap();
    let comment = format!("<!--{}-->", "x".repeat(CHUNKING_COMMENT_BYTES));
    let padded_before =
      probe_page(&artifact_uri).replacen("<iframe", &format!("{comment}<iframe"), 1);
    let chunked = padded_before.replacen("</iframe>", &format!("</iframe>{comment}"), 1);
    let probe = directory.path().join("probe.html");
    fs::write(&probe, chunked).unwrap();
    let renderer = RendererSlot::new();
    let measured = render_probe(&renderer, &chrome, &probe).unwrap();
    renderer.close().unwrap();
    measured
      .expect("the probe measures the page although its iframe loads before the probe is parsed");
  }

  #[test]
  #[ignore = "integration"]
  fn test_warm_renderer_measures_real_page_height() {
    let chrome = PathBuf::from(
      std::env::var_os("CHARLIEBOT_TEST_CHROME_BIN").expect("a headless Chrome path is set"),
    );
    let directory = tempfile::tempdir().unwrap();
    let lines = (0..200).map(|index| format!("<p>line {index}</p>")).collect::<String>();
    let page = directory.path().join("page.html");
    fs::write(&page, format!("<html><body>{lines}</body></html>")).unwrap();
    let renderer = RendererSlot::new();
    let first = measure(&renderer, &chrome, &page);
    let second = measure(&renderer, &chrome, &page);
    renderer.close().unwrap();
    let first = first.unwrap().unwrap();
    let second = second.unwrap().unwrap();
    assert!(
      first == second,
      "the warm render must be deterministic for identical bytes: {first} {second}"
    );
  }
}
