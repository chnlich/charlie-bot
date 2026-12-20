//! The synthetic plan registries of the manager sessions. A selected session holds `plans.json`, the registry that the
//! server's plan routes read, and the `plan_<slug>_v<n>.html` pages that its versions name. The registry is written by
//! `charliebot_artifacts::plans::write_registry`, the server's own writer, and each page is the plan template
//! (`prompts/plan_template.html`) filled with synthetic prose, as an understanding page is (`artifact_pages`).
//!
//! A session is selected by its rank among the manager sessions in plan order. `PLAN_SESSION_PERCENT` of each hundred
//! ranks are selected, spread at even steps, and rank 0 is always selected, so a home of one manager session holds a
//! plan. A selected session's lineages and versions draw from streams of their own, so the rest of the home keeps its
//! bytes.
//!
//! The Problem / Goal section keeps its words in every version of a lineage, as the server's amend refuses a change to
//! it (`plan_verbs::enforce_section1_freeze`). A later version refills one anchor section and some of the others, so
//! `plan diff` has changed sections to render.

use std::fs::{self, File};
use std::io::Write;
use std::ops::Range;
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use charliebot_artifacts::plans::{self, PLANS_FILE, PlanCloseMode};
use charliebot_core::timefmt;
use charliebot_html::{assemble_page, template_body};
use charliebot_store::metadata::TaskProfile;
use charliebot_tasks::prompts::PLAN_TEMPLATE;
use chrono::{NaiveDateTime, TimeDelta};
use serde_json::{Value, json};

use crate::Language;
use crate::artifact_cards::{ARTIFACTS_DIR, SLUG_WORDS};
use crate::page_fill::fill_body;
use crate::replies::fnv1a;
use crate::rng::Rng;
use crate::text;

/// The prose scales of a lineage's pages, as (scale, cumulative share out of 100) rungs. A page's sentence prose is the
/// scale times the template's prose length, so scale 1 gives the shortest pages. The rungs follow the live store's
/// version files: of the 5,787 version entries in its manager sessions' registries, the 2,508 that name a file on disk,
/// counted on 2026-12-01, have median 26,904 B, p90 59,988 B, p95 76,859 B and max 189,984 B. The live store's version
/// files have a long tail, which the top rungs keep.
const PROSE_SCALES: [(usize, u64); 12] = [
  (1, 10),
  (2, 30),
  (3, 56),
  (4, 64),
  (5, 70),
  (7, 78),
  (9, 85),
  (11, 93),
  (15, 96),
  (22, 98),
  (26, 99),
  (40, 100),
];
/// The share of manager sessions that hold plans, in percent: 770 of the 2,738 manager sessions of the live store hold a
/// `plans.json`, measured on 2026-12-01 (28.1 %).
const PLAN_SESSION_PERCENT: u64 = 28;
/// The most lineages a plan session holds, drawn from 1 to 3. The live store's 770 plan sessions hold 1,512 lineages, 1.96
/// on average, counted on 2026-12-01.
const MAX_LINEAGES: u64 = 3;
/// The versions a lineage holds, as (versions, cumulative share out of 100) rungs. The rungs follow the lineages of the
/// live store's manager sessions, 1,512 of them, counted on 2026-12-01: median 3 versions, p90 7, max 33, mean 3.83.
const VERSION_RUNGS: [(u64, u64); 13] = [
  (1, 12),
  (2, 36),
  (3, 59),
  (4, 75),
  (5, 83),
  (6, 88),
  (7, 91),
  (8, 94),
  (9, 96),
  (10, 97),
  (12, 98),
  (16, 99),
  (33, 100),
];
/// The lineage shares, as cumulative counts out of 100, from the live store's 1,512 manager-session lineages: approved
/// 71.5 %, awaiting approval 9.7 %, closed as superseded 11.2 %, abandoned 2.5 % and completed 5.2 %, counted on
/// 2026-12-01.
const APPROVED_BELOW: u64 = 71;
const AWAITING_BELOW: u64 = 81;
const SUPERSEDED_BELOW: u64 = 92;
const ABANDONED_BELOW: u64 = 95;
/// The share of lineages that record a base, in percent: 1,440 of the live store's 1,512 lineages record one on their
/// initial version (95.2 %), counted on 2026-12-01.
const BASE_PERCENT: u64 = 95;
/// The share of later versions that a feedback round triggers, in percent. The rest are auto amendments: the live store
/// holds 2,718 feedback and 1,557 auto-amend versions after the first (63.6 % feedback), counted on 2026-12-01.
const FEEDBACK_PERCENT: u64 = 64;
/// The base that every lineage records, a synthetic repository on its default branch.
const BASE_REPO: &str = "workspace/synthetic";
const BASE_BRANCH: &str = "main";
/// The length of a base's commit id, which is a SHA-1 in hex.
const SHA_HEX_CHARS: usize = 40;
/// The template's plan sections, in order. The first is the Problem / Goal section.
const SECTIONS: usize = 6;
const GOAL_SECTION: usize = 0;
/// The markup that opens and closes each plan section of the template. A plan section does not nest in another, and
/// the opening carries any attributes the template gives the section.
const SECTION_OPEN: &str = r#"<section class="plan-section""#;
const SECTION_CLOSE: &str = "</section>";
/// The genre of the understanding page: the template is the plan template, as `artifact_pages` maps it.
const PAGE_GENRE: &str = "understanding";
/// The file-name genre of a plan page, which `artifact check` maps to the plan assertions.
const FILE_GENRE: &str = "plan";

/// A session of a home being written, as the plan pass reads it.
pub(crate) struct PlanNode<'a> {
  /// The session id, which seeds the session's streams.
  pub(crate) id: &'a str,
  pub(crate) profile: TaskProfile,
  pub(crate) started_at: NaiveDateTime,
  /// The session directory in the home being written: `plans.json` and `artifacts/` go here.
  pub(crate) staged: &'a Path,
}

/// The plan pass over one home. It counts the manager sessions in plan order and writes the registry of each selected one.
pub(crate) struct PlanPass {
  language: Language,
  managers: u64,
}

impl PlanPass {
  pub(crate) fn new(language: Language) -> Self {
    Self { language, managers: 0 }
  }

  /// Writes the registry and the version pages of `node` when it is selected. Only manager sessions count toward the
  /// selection.
  pub(crate) fn add_to_node(&mut self, node: &PlanNode) -> Result<()> {
    if node.profile != TaskProfile::Manager {
      return Ok(());
    }
    let rank = self.managers;
    self.managers += 1;
    if !is_plan_session(rank) {
      return Ok(());
    }
    let lineages = lineages(node.id, node.started_at, self.language)?;
    let dir = node.staged.join(ARTIFACTS_DIR);
    fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let mut entries = Vec::with_capacity(lineages.len());
    for lineage in lineages {
      for page in lineage.pages {
        let path = dir.join(&page.name);
        let mut file =
          File::create_new(&path).with_context(|| format!("cannot create {}", path.display()))?;
        file
          .write_all(page.html.as_bytes())
          .with_context(|| format!("cannot write {}", path.display()))?;
      }
      entries.push(lineage.entry);
    }
    plans::write_registry(&node.staged.join(PLANS_FILE), &entries)
  }
}

/// One lineage of a plan session: its registry entry, and the pages that its versions name.
pub(crate) struct Lineage {
  pub(crate) entry: Value,
  pub(crate) pages: Vec<Page>,
}

/// A version's page: its file name in `artifacts/`, and its HTML.
pub(crate) struct Page {
  pub(crate) name: String,
  pub(crate) html: String,
}

/// Whether the manager session at `rank` in plan order holds plans. The selected count rounds up at each rank, so rank 0 is
/// selected and the selected ranks fall at even steps.
fn is_plan_session(rank: u64) -> bool {
  let selected_through = |count: u64| (count * PLAN_SESSION_PERCENT).div_ceil(100);
  selected_through(rank + 1) > selected_through(rank)
}

/// The lineages of the plan session `session`, which started at `started_at`, in registry order.
pub(crate) fn lineages(
  session: &str,
  started_at: NaiveDateTime,
  language: Language,
) -> Result<Vec<Lineage>> {
  let count = Rng::new(fnv1a(format!("{session}/plans").as_bytes())).range(1, MAX_LINEAGES);
  (1..=count).map(|number| lineage(session, number, started_at, language)).collect()
}

/// The state of a lineage, drawn from the live store's shares.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Share {
  Approved,
  Awaiting,
  Closed(PlanCloseMode),
}

fn share_of(draw: u64) -> Share {
  match draw {
    below if below < APPROVED_BELOW => Share::Approved,
    below if below < AWAITING_BELOW => Share::Awaiting,
    below if below < SUPERSEDED_BELOW => Share::Closed(PlanCloseMode::Superseded),
    below if below < ABANDONED_BELOW => Share::Closed(PlanCloseMode::Abandoned),
    _ => Share::Closed(PlanCloseMode::Completed),
  }
}

/// The value of the rung whose cumulative share holds `draw`, out of 100. The last rung's share is 100, so every draw
/// below 100 finds one.
fn rung_of<T: Copy>(rungs: &[(T, u64)], draw: u64) -> T {
  rungs
    .iter()
    .find(|(_, below)| draw < *below)
    .map(|(value, _)| *value)
    .expect("the rungs cover every draw below 100")
}

/// Lineage `number` of the session: its title, its versions and their pages, and its state. Its versions are written
/// one after another, each a little later than the one before. Its pages share one prose scale, drawn from a stream of
/// its own, so the lineage's counts, states and triggers draw as they did before the scales.
fn lineage(
  session: &str,
  number: u64,
  started_at: NaiveDateTime,
  language: Language,
) -> Result<Lineage> {
  let mut rng = Rng::new(fnv1a(format!("{session}/plan/{number}").as_bytes()));
  let title = text::title(&mut rng, language);
  let slug = format!("{}-{}", rng.choose(&SLUG_WORDS), rng.choose(&SLUG_WORDS));
  // The first lineage names its pages `plan_<slug>`, and each later one `plan<number>_<slug>`, as the live store does, so
  // two lineages of one session never share a file name.
  let prefix = if number == 1 { FILE_GENRE.to_string() } else { format!("{FILE_GENRE}{number}") };
  let version_count = rung_of(&VERSION_RUNGS, rng.below(100));
  let base = if rng.below(100) < BASE_PERCENT { base_of(&mut rng) } else { Value::Null };
  let share = share_of(rng.below(100));
  let scale = rung_of(
    &PROSE_SCALES,
    Rng::new(fnv1a(format!("{session}/plan/{number}/length").as_bytes())).below(100),
  );
  let body =
    template_body(PLAN_TEMPLATE).map_err(anyhow::Error::msg).context("the plan template")?;

  let mut moment = started_at + TimeDelta::minutes(rng.range(0, 3 * 24 * 60) as i64);
  let mut versions = Vec::with_capacity(version_count as usize);
  let mut pages = Vec::with_capacity(version_count as usize);
  // The first version's filled body is the frame: the head, the gaps between the sections and the foot keep its bytes.
  let mut frame = String::new();
  let mut spans: Vec<Range<usize>> = Vec::new();
  let mut sections: Vec<String> = Vec::new();
  for version in 1..=version_count {
    let mut fill_rng = Rng::new(fnv1a(format!("{session}/plan/{number}/v{version}").as_bytes()));
    let filled = fill_body(body, &mut fill_rng, language, scale)?;
    let fresh = section_spans(&filled)?;
    if version == 1 {
      sections = fresh.iter().map(|span| filled[span.clone()].to_string()).collect();
      spans = fresh;
      frame = filled;
    } else {
      let indexed_fresh_spans = fresh.iter().enumerate();
      for (index, span) in indexed_fresh_spans {
        if refills(index, version, &mut rng) {
          sections[index] = filled[span.clone()].to_string();
        }
      }
    }
    let html = assemble_page(PAGE_GENRE, PLAN_TEMPLATE, &assemble_body(&frame, &spans, &sections))
      .map_err(anyhow::Error::msg)
      .with_context(|| format!("the plan page of version {version}"))?;

    let name = format!("{prefix}_{slug}_v{version}.html");
    let (trigger, note) = if version == 1 {
      ("initial", Value::Null)
    } else {
      let trigger = if rng.below(100) < FEEDBACK_PERCENT { "feedback" } else { "auto_amend" };
      (trigger, Value::String(text::phrase(&mut rng, language).to_string()))
    };
    let file = format!("{ARTIFACTS_DIR}/{name}");
    versions.push(plans::version_entry(
      json!(version),
      &file,
      &stamp_of(moment),
      trigger,
      base.clone(),
      note,
    ));
    pages.push(Page { name, html });
    moment += TimeDelta::minutes(rng.range(30, 2 * 24 * 60) as i64);
  }

  let mut entry = plans::lineage_entry(json!(number), &title, versions);
  settle(&mut entry, share, version_count, moment);
  Ok(Lineage { entry, pages })
}

/// Sets the takeoff and closed marks of a lineage by its share, at `moment`, which follows its last version. An approval
/// takes the last version; a completed plan is approved and then closed a minute later.
fn settle(entry: &mut Value, share: Share, last_version: u64, moment: NaiveDateTime) {
  let decided = stamp_of(moment);
  let approve =
    |entry: &mut Value| entry["takeoff"] = plans::takeoff_entry(json!(last_version), &decided);
  match share {
    Share::Approved => approve(entry),
    Share::Awaiting => {}
    Share::Closed(PlanCloseMode::Completed) => {
      approve(entry);
      entry["closed"] =
        plans::closed_entry(PlanCloseMode::Completed, &stamp_of(moment + TimeDelta::minutes(1)));
    }
    Share::Closed(mode) => entry["closed"] = plans::closed_entry(mode, &decided),
  }
}

/// The base that a lineage records: a synthetic repository, its branch and a commit id drawn from the lineage's stream.
fn base_of(rng: &mut Rng) -> Value {
  let sha: String = (0..SHA_HEX_CHARS)
    .map(|_| char::from_digit(rng.below(16) as u32, 16).expect("a hexadecimal digit"))
    .collect();
  json!({"repo": BASE_REPO, "branch": BASE_BRANCH, "sha": sha})
}

/// Whether section `index` of version `version` takes the version's new text. The goal section never does. Each other
/// section takes it with chance one in three, and the anchor section, which the version number rotates through, always
/// does, so every later version differs from the one before it.
fn refills(index: usize, version: u64, rng: &mut Rng) -> bool {
  if index == GOAL_SECTION {
    return false;
  }
  let anchor = 1 + (version as usize - 2) % (SECTIONS - 1);
  index == anchor || rng.below(3) == 0
}

/// The byte ranges of the template's plan sections in a filled body. A body that holds another count fails, since the
/// pass refills sections by their position.
fn section_spans(filled: &str) -> Result<Vec<Range<usize>>> {
  let mut spans = Vec::with_capacity(SECTIONS);
  let mut cursor = 0;
  while let Some(open) = filled[cursor..].find(SECTION_OPEN) {
    let start = cursor + open;
    let Some(close) = filled[start..].find(SECTION_CLOSE) else {
      bail!("the plan template holds a section that does not close");
    };
    cursor = start + close + SECTION_CLOSE.len();
    spans.push(start..cursor);
  }
  if spans.len() != SECTIONS {
    bail!("the plan template holds {} sections, not {SECTIONS}", spans.len());
  }
  Ok(spans)
}

/// The body of a version: `frame` with each section span replaced by the version's text for that section. The bytes
/// between the spans keep `frame`'s bytes.
fn assemble_body(frame: &str, spans: &[Range<usize>], sections: &[String]) -> String {
  let mut body = String::with_capacity(frame.len());
  let mut cursor = 0;
  let span_sections = spans.iter().zip(sections);
  for (span, section) in span_sections {
    body.push_str(&frame[cursor..span.start]);
    body.push_str(section);
    cursor = span.end;
  }
  body.push_str(&frame[cursor..]);
  body
}

/// The registry's stamp of `moment`, in the form the server writes its own times.
fn stamp_of(moment: NaiveDateTime) -> String {
  let seconds = moment.and_utc().timestamp() as u64;
  timefmt::iso_from_system_time(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::session::first_session_time;

  #[test]
  fn the_selected_ranks_hold_the_share_and_start_with_rank_zero() {
    let selected: Vec<u64> = (0..1000).filter(|rank| is_plan_session(*rank)).collect();
    assert_eq!(selected.first(), Some(&0));
    assert_eq!(selected.len(), 280, "28 of every 100 manager sessions hold plans");
  }

  /// The goal section keeps its bytes in every version, and each later version differs from the one before it. The
  /// first of twenty lineages of the session that holds three versions or more is the one checked.
  #[test]
  fn later_versions_keep_the_goal_section_and_change_other_sections() {
    let started_at = first_session_time();
    let lineage = (1..=20)
      .map(|number| {
        lineage("session-plan-shape", number, started_at, Language::Mixed).expect("a lineage")
      })
      .find(|lineage| lineage.pages.len() >= 3)
      .expect("a lineage of three versions");
    let sections: Vec<Vec<String>> = lineage
      .pages
      .iter()
      .map(|page| {
        let spans = section_spans(&page.html).expect("a page holds its six sections");
        spans.into_iter().map(|span| page.html[span].to_string()).collect()
      })
      .collect();
    for pair in sections.windows(2) {
      assert_eq!(pair[0][GOAL_SECTION], pair[1][GOAL_SECTION], "the goal section keeps its words");
      assert_ne!(pair[0], pair[1], "a later version changes a section");
    }
  }
}
