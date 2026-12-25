//! The checks before the program posts to Slack by itself: the draft that the send path sends, and the interim sentence.
//! Only an internal burst classified for a reply can get the sentence, from 35 minutes until the hour.
//! Each check reads Slack again, and the config and the cron task are read fresh. The already-posted check reads first,
//! whatever the switches say, because it only records a draft that Slack holds. The switches come next, through
//! `automatic_allowed`. The daily count reads no conversation: it takes the run's operator-posts search (`posts`).

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, anyhow, bail};
use charliebot_core::reply_to::{Place, ReplyTo};
use charliebot_services::draft::DraftSent;
use charliebot_services::draft::{AutomaticSendCheck, RegisteredDraft, Verdict};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::super::burst::MessageGone;
use super::super::burst_read::{self, Burst};
use super::super::fixed_text::{self, Language};
use super::super::message::{self, MessageRef};
use super::super::operator_answer;
use super::super::ts::SlackTs;
use super::context::Run;
use super::place;
use super::policy::{AUTOMATIC_PER_DAY, INTERIM_AFTER_SECS, SEND_WITHIN_SECS};
use super::posts;
use crate::platforms::slack::config;
use crate::platforms::slack::posted_form::is_posted_body;

/// The check of a draft that the program sends by itself. The send path calls it under the draft's lock.
pub struct AutoSend<'r, 'a> {
  run: &'r Run<'a>,
  /// Set when the check returns a send. A send that finds the draft already posted returns the same outcome as one
  /// that posts it, so the caller counts a post only when this is set.
  returned_send: AtomicBool,
  /// Set when the check's hold is final for the draft. See `Checked`.
  settled: AtomicBool,
}

impl<'r, 'a> AutoSend<'r, 'a> {
  pub fn new(run: &'r Run<'a>) -> Self {
    Self { run, returned_send: AtomicBool::new(false), settled: AtomicBool::new(false) }
  }

  /// Whether the check let the draft through to the platform.
  pub(super) fn returned_send(&self) -> bool {
    self.returned_send.load(Ordering::SeqCst)
  }

  /// Whether the check's hold is final for the draft.
  pub(super) fn settled(&self) -> bool {
    self.settled.load(Ordering::SeqCst)
  }
}

impl AutomaticSendCheck for AutoSend<'_, '_> {
  fn check<'a>(
    &'a self,
    draft: &'a RegisteredDraft,
    reply_to: &'a ReplyTo,
  ) -> BoxFuture<'a, anyhow::Result<Verdict>> {
    Box::pin(async move {
      let checked = check_draft(self.run, draft, reply_to).await?;
      self.returned_send.store(matches!(checked.verdict, Verdict::Send), Ordering::SeqCst);
      self.settled.store(checked.settled, Ordering::SeqCst);
      Ok(checked.verdict)
    })
  }
}

/// A send check's verdict. `settled` marks a hold that no later run can lift: the draft's message is gone or its text
/// changed, or the operator answered its burst. The send path then records the draft as held, so no later run reads
/// Slack for it. Every other hold depends on the switches or the day's count, which a later run reads again.
struct Checked {
  verdict: Verdict,
  settled: bool,
}

impl Checked {
  fn open(verdict: Verdict) -> Self {
    Self { verdict, settled: false }
  }

  fn settled(verdict: Verdict) -> Self {
    Self { verdict, settled: true }
  }
}

/// Whether the cron task that binds the handler is still enabled.
fn enabled(run: &Run<'_>) -> Result<bool> {
  Ok(super::sessions::handler_sessions(run.features)?.iter().any(|session| session == run.session))
}

fn places(run: &Run<'_>) -> Result<Vec<Place>> {
  let cfg = run.features.config.get()?;
  Ok(config::auto_send_places(&cfg))
}

/// Whether the program may send drafts of `place` by itself now: the cron task is enabled and the place is in
/// `slack.auto_send_places`. The send check and the interim sentence both rest on it, and a caller starts no automatic
/// send for a place that fails it.
pub(super) fn automatic_allowed(run: &Run<'_>, place: Place) -> Result<bool> {
  Ok(enabled(run)? && places(run)?.contains(&place))
}

/// Whether a post is the interim sentence as it is posted in `operator`'s name, in either language.
pub fn is_interim(text: &str, operator: &str) -> bool {
  [Language::English, Language::Chinese]
    .into_iter()
    .any(|language| text == fixed_text::marked(fixed_text::checking(language), operator))
}

/// The verdict on a draft that the send path would send now. A draft that Slack already holds is recorded as sent
/// whatever the switches say, so that a later send never posts it twice. Slack holds it when an operator's post is what
/// Slack returns for the body the send path posts, unchanged: `posted_form::is_posted_body`.
async fn check_draft(
  run: &Run<'_>,
  draft: &RegisteredDraft,
  reply_to: &ReplyTo,
) -> Result<Checked> {
  let thread = thread_of(&draft.target)?;
  let Some(burst) = anchor_of(run, reply_to, thread).await? else {
    return Ok(Checked::settled(Verdict::Hold(
      "the message is gone or its text changed".to_string(),
    )));
  };
  let posts = operator_answer::operator_posts_after(
    run.pipeline.slack(),
    run.pipeline.operator_id(),
    &burst,
    place::direct(reply_to.place),
    |_| Ok(true),
  )
  .await?;
  if let Some((ts, _)) = posts.iter().find(|(_, text)| is_posted_body(text, &draft.body)) {
    let url = run.pipeline.slack().permalink(&reply_to.channel, *ts).await?;
    let sent = DraftSent { sender: run.pipeline.operator_id().to_string(), url };
    return Ok(Checked::open(Verdict::AlreadyPosted(sent)));
  }
  if !automatic_allowed(run, reply_to.place)? {
    return Ok(Checked::open(Verdict::Hold(
      "the cron task is disabled or the place is not in slack.auto_send_places".to_string(),
    )));
  }
  let operator_name = run.pipeline.operator_display_name();
  if operator_answer::reacted(run.pipeline.operator_id(), &burst)?
    || posts.iter().any(|(_, text)| !is_interim(text, operator_name))
  {
    return Ok(Checked::settled(Verdict::Hold(
      "the operator answered after the burst".to_string(),
    )));
  }
  let today = automatic_today(run, &reply_to.channel).await?;
  if today >= AUTOMATIC_PER_DAY {
    return Ok(Checked::open(Verdict::Hold(format!(
      "{today} automatic replies went out here today"
    ))));
  }
  Ok(Checked::open(Verdict::Send))
}

/// After classification calls for a reply to an internal sender, post at most once before the hour.
/// Slack remains the source for duplicate checks. The caller reports a successful post in the run.
pub async fn post_interim(
  run: &Run<'_>,
  burst: &Burst,
  place: Place,
  language: Language,
) -> Result<bool> {
  let sentence =
    fixed_text::marked(fixed_text::checking(language), run.pipeline.operator_display_name());
  if run.age_now(burst.last.ts)? >= SEND_WITHIN_SECS
    || !interim_may_post(run, burst, place).await?
    || run.age_now(burst.last.ts)? >= SEND_WITHIN_SECS
  {
    return Ok(false);
  }
  let target = json!({
    "channel": burst.channel,
    "thread": burst.last.thread_ts.map(|thread| thread.to_string()),
  });
  let platform = run.features.hooks.draft_ops()?.platform(run.features, config::NAME)?;
  let sent = platform
    .send(&target, &sentence)
    .await
    .map_err(|failure| anyhow!("the interim sentence failed: {failure:?}"))?;
  posts::note_interim(run, sent.url);
  Ok(true)
}

/// Whether the interim sentence may go out now: the place allows automatic sends, the burst still reads as it did, the
/// operator has put no emoji on it, no post of the operator would hold the answer in `check_draft`, the sentence is not
/// already posted, and the conversation has room under the daily cap. The sentence does not count toward the cap.
async fn interim_may_post(run: &Run<'_>, burst: &Burst, place: Place) -> Result<bool> {
  if !automatic_allowed(run, place)? {
    return Ok(false);
  }
  let slack = run.pipeline.slack();
  let Some(fresh) = burst_read::read(slack, &burst.last, run.now, place::direct(place)).await?
  else {
    return Ok(false);
  };
  if fresh.text()? != burst.text()? || operator_answer::reacted(run.pipeline.operator_id(), &fresh)?
  {
    return Ok(false);
  }
  // A burst's own sentence is never posted before the burst reaches the interim age, so an earlier one at channel level
  // was for another burst. The minute allows for the gap between this host's clock and Slack's. A run handles a burst
  // once, so a sentence that this run posted was for another burst too.
  let earliest_own = burst.last.ts.plus_secs(INTERIM_AFTER_SECS - 60);
  let operator_name = run.pipeline.operator_display_name();
  // Every post that is not an interim sentence holds, as in `check_draft`. An interim sentence in a thread or a direct
  // message holds too; at channel level only this burst's own does.
  let posts = operator_answer::operator_posts_after(
    slack,
    run.pipeline.operator_id(),
    &fresh,
    place::direct(place),
    |post| {
      Ok(
        !is_interim(message::text(post)?, operator_name)
          || (message::ts(post)? >= earliest_own
            && !post["ts"]
              .as_str()
              .is_some_and(|ts| posts::is_run_interim(run, &burst.channel, ts))),
      )
    },
  )
  .await?;
  if !posts.is_empty() {
    return Ok(false);
  }
  Ok(automatic_today(run, &burst.channel).await? < AUTOMATIC_PER_DAY)
}

/// The burst of a draft as Slack holds it now, read from the draft's last covered message in the draft's thread when it
/// has one, or None when that message is gone or the burst's text changed. The burst's own place, not the thread the
/// reply goes into, decides where its answers are looked for: a top-level burst that ends in a reply to its own message
/// is read as a top-level burst.
async fn anchor_of(
  run: &Run<'_>,
  reply_to: &ReplyTo,
  thread: Option<SlackTs>,
) -> Result<Option<Burst>> {
  let last = last_covered(reply_to)?;
  let reference = MessageRef { channel: reply_to.channel.clone(), ts: last, thread_ts: thread };
  let burst = match burst_read::read(
    run.pipeline.slack(),
    &reference,
    run.now,
    place::direct(reply_to.place),
  )
  .await
  {
    Err(error) if error.is::<MessageGone>() => return Ok(None),
    read => read?,
  };
  let Some(burst) = burst else {
    return Ok(None);
  };
  if burst.last.ts != last || burst.text()? != reply_to.text {
    return Ok(None);
  }
  Ok(Some(burst))
}

/// The newest of the messages a draft covers: the burst's last message, which the draft's record time may not be.
fn last_covered(reply_to: &ReplyTo) -> Result<SlackTs> {
  reply_to
    .covered
    .iter()
    .map(|ts| ts.parse::<SlackTs>())
    .collect::<Result<Vec<_>, _>>()?
    .into_iter()
    .max()
    .ok_or_else(|| anyhow!("the draft at {} covers no message", reply_to.ts))
}

/// The automatic replies this conversation holds today: the operator's labelled posts in the channel since the start of
/// the local day, other than the interim sentence, from the run's operator-posts search. Replies that the run posted
/// are not in that search, so they are added. The search is taken before the run's first automatic post, so no post is
/// counted twice. A thread reply counts as a post in its channel, whatever its thread's parent's day.
async fn automatic_today(run: &Run<'_>, channel: &str) -> Result<usize> {
  let start = posts::local_day_start(run)?;
  let operator = run.pipeline.operator_id();
  let mut automatic = BTreeSet::new();
  for post in posts::operator_posts(run).await? {
    let ts = message::ts(post)?;
    if post.pointer("/channel/id").and_then(Value::as_str) == Some(channel)
      && ts >= start
      && is_automatic(post, operator, run.pipeline.operator_display_name())?
    {
      automatic.insert(ts);
    }
  }
  Ok(automatic.len() + posts::posted_in(run, channel))
}

/// Whether the day's cap already holds every automatic reply of `channel` today. The count is the run's search, so the
/// check reads no conversation.
pub(super) async fn cap_reached(run: &Run<'_>, channel: &str) -> Result<bool> {
  Ok(automatic_today(run, channel).await? >= AUTOMATIC_PER_DAY)
}

/// Whether a message is an automatic reply of the operator's: the operator's, labelled, and not the interim sentence.
fn is_automatic(message: &Value, operator: &str, operator_name: &str) -> Result<bool> {
  if message::user(message) != Some(operator) {
    return Ok(false);
  }
  let text = message::text(message)?;
  Ok(fixed_text::is_ai_reply(text) && !is_interim(text, operator_name))
}

/// The thread a draft's target names: its thread parent's time, or None for a top-level target.
fn thread_of(target: &Value) -> Result<Option<SlackTs>> {
  match target.get("thread") {
    None | Some(Value::Null) => Ok(None),
    Some(Value::String(thread)) => Ok(Some(thread.parse()?)),
    Some(other) => bail!("a draft target's thread is not a time: {other}"),
  }
}
