//! The operator's posts that a run reads. The run searches them once, at its first need, and each reader takes that
//! snapshot: the seen check and the daily count. A search is not a read of a conversation. The first need comes before
//! the run's first automatic post, because every automatic post passes the daily count first. So the snapshot holds
//! only the posts that were there before the run, and the run's own automatic posts are counted from `note_posted`.

use anyhow::{Result, anyhow};
use chrono_tz::Tz;
use serde_json::Value;

use super::super::backfill::Range;
use super::super::reader::SearchSort;
use super::super::ts::SlackTs;
use super::context::Run;

/// The operator's posts are searched back to the last day, or to the start of the local day when that is earlier, so
/// that the daily count holds the whole local day under any offset.
const POSTS_BACK_SECS: i64 = 24 * 3600;

/// The operator's posts that the run searched, from its first need on. A later call in the same run reads no Slack.
pub(super) async fn operator_posts<'r>(run: &'r Run<'_>) -> Result<&'r [Value]> {
  let posts = run.searched.get_or_try_init(|| search(run)).await?;
  Ok(posts.as_slice())
}

/// The operator's posts of the window, from one paged search.
async fn search(run: &Run<'_>) -> Result<Vec<Value>> {
  let start = run.now.minus_secs(POSTS_BACK_SECS).min(local_day_start(run)?);
  let range = Range::between(start, run.now.plus_secs(1))?;
  let query = format!("from:<@{}> {}", run.pipeline.operator_id(), range.search_dates()?);
  let mut posts = Vec::new();
  let mut page = 1;
  loop {
    let (matches, pages) = run.pipeline.slack().search(&query, SearchSort::Timestamp, page).await?;
    posts.extend(matches);
    if page >= pages {
      return Ok(posts);
    }
    page += 1;
  }
}

/// The start of the run's local day, in the config's timezone.
pub(super) fn local_day_start(run: &Run<'_>) -> Result<SlackTs> {
  let cfg = run.features.config.get()?;
  let tz: Tz = cfg
    .timezone
    .parse()
    .map_err(|error| anyhow!("timezone {} is not known: {error}", cfg.timezone))?;
  SlackTs::start_of_day(run.now.local_date(tz)?, tz)
}

/// Records that this run posted an automatic reply in `channel`. The caller records a post only when the send made it.
pub(super) fn note_posted(run: &Run<'_>, channel: &str) {
  run.posted.lock().expect("the posted list is not poisoned").push(channel.to_string());
}

/// The automatic replies this run has posted in `channel`.
pub(super) fn posted_in(run: &Run<'_>, channel: &str) -> usize {
  run
    .posted
    .lock()
    .expect("the posted list is not poisoned")
    .iter()
    .filter(|posted| posted.as_str() == channel)
    .count()
}

/// Records the link of an interim sentence that this run posted.
pub(super) fn note_interim(run: &Run<'_>, link: String) {
  run.interims.lock().expect("the interim links are not poisoned").insert(link);
}

/// Whether the post at `ts` in `channel` is an interim sentence that this run posted.
pub(super) fn is_run_interim(run: &Run<'_>, channel: &str, ts: &str) -> bool {
  let link = charliebot_core::slack_permalink::message_link(channel, ts);
  run.interims.lock().expect("the interim links are not poisoned").contains(&link)
}
