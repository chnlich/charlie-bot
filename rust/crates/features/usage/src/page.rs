//! `GET /token-usage`: per-model token usage read from the usage ledger as of the last
//! capture. Loading the page never captures. Its cards are the registered usage sources in registration order, then the
//! sources whose usage lives only in CharlieBot's own run logs.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use axum::Router;
use axum::extract::State;
use axum::response::Response;
use charliebot_compat::responses::Failure;
use charliebot_compat::{responses, routing};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::text_repr::{self, JsonStyle};
use charliebot_services::FeatureContext;
use charliebot_services::RuntimeHooks;
use charliebot_services::templating::STATIC_ASSET_VERSION_KEY;
use charliebot_services::usage::{
  SNAPSHOT_CACHE_READ_TOKENS, SNAPSHOT_CACHE_WRITE_TOKENS, UsageSource,
};
use http::request::Parts;
use jiff::Timestamp;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::calendar::{self, Week};
use crate::capture::host_name;
use crate::count::Count;
use crate::curves::Curves;
use crate::curves_view;
use crate::first_screen::{self, FirstScreen};
use crate::ledger::{LedgerRow, UsageLedger, default_ledger_path};
use crate::list_usd::{Listed, Unlisted, WindowUsd};
use crate::page_memo::{PageInputs, PageMemo, exception};
use crate::page_rows::{self, PageRow, compact, group_thousands};
use crate::page_snapshot::{self, SnapshotSource};
use crate::run_fields::CHARLIE_BOT_SOURCE;
use crate::usd::{self, UsdWeeks};
use charliebot_core::model_name::canonical_model;

const TEMPLATE: &str = "token_usage.html";

/// The template's series colours, `--series-1` to `--series-6`: one per usage source the server registers.
const SERIES_COUNT: usize = 6;

/// The rows payload the page's script reads its rows from.
const PAYLOAD_JSON: JsonStyle = JsonStyle {
  ensure_ascii: false,
  sort_keys: false,
  item_separator: ", ",
  key_separator: ": ",
  indent: None,
};

/// The router of the page's one route. The feature context is the route's state.
pub fn routes(features: &Arc<FeatureContext>) -> Router {
  Router::new()
    .route("/token-usage", routing::get_only(token_usage_viewer))
    .with_state(Arc::clone(features))
}

/// The paths the routes answer, for the trailing-slash redirect.
pub fn matches(path: &str) -> bool {
  path == "/token-usage"
}

/// The page's last finished body, kept while the ledger's version and the page's inputs hold their value.
static PAGE_MEMO: LazyLock<Mutex<PageMemo>> = LazyLock::new(|| Mutex::new(PageMemo::default()));

/// The page from the ledger's rows. The read and the render run off the async runtime, in a blocking thread. A
/// repeat view of the same ledger version answers with the body the memo holds.
async fn token_usage_viewer(
  State(features): State<Arc<FeatureContext>>,
  request: Parts,
) -> Response {
  let rendered = tokio::task::spawn_blocking(move || view(&features, &request))
    .await
    .expect("rendering the token usage page does not panic");
  match rendered {
    Ok(response) => response,
    Err(failure) => responses::internal_error(&failure.kind, failure.detail),
  }
}

/// One page response: the body the memo holds for this ledger version and these inputs, or a body this view renders
/// and the memo keeps for the next one.
fn view(features: &FeatureContext, request: &Parts) -> Result<Response, Failure> {
  let now = Timestamp::now();
  let this_week = Week::containing(now).map_err(exception)?;
  let templating = &features.services.templating;
  // The concurrency badge's script is the page's only static asset, so it carries the version that busts its cache.
  let asset_version = templating
    .static_asset_version()
    .map_err(|error| Failure::new("OSError", error.to_string()))?;
  let config = features.config.get().map_err(|error| exception(anyhow::Error::new(error)))?;
  let ledger_path = default_ledger_path(&config.charliebot_home);
  let inputs = PageInputs {
    host: host_name().map_err(exception)?,
    config: Arc::clone(&config),
    template_revision: templating.revision(),
    asset_version: asset_version.clone(),
    query: request.uri.query().unwrap_or("").to_string(),
  };
  let body = {
    let mut memo = PAGE_MEMO.lock().expect("the page memo mutex is not poisoned");
    memo
      .body(&ledger_path, inputs, |ledger| {
        let (read, source) = read_in_ledger(ledger, now, this_week, &config).map_err(exception)?;
        let rendering = Instant::now();
        let html = render_html(features, &read, request, &asset_version)?;
        tracing::info!(
          snapshot = source.name(),
          read_ms = read.elapsed.as_millis() as u64,
          render_ms = rendering.elapsed().as_millis() as u64,
          "usage_page_body_built"
        );
        Ok(html)
      })?
      .to_string()
  };
  Ok(templating.page_response(TEMPLATE, body, request))
}

/// What `read_ledger` returns: the all-time rows, the last calendar week and the week before it, this week up to the
/// last capture, each source's native start, and the last capture of this host. It also carries the instant of the
/// read, the time the read took, and the config the rows' charlie-bot accounts attribute against.
pub(crate) struct LedgerRead {
  pub now: Timestamp,
  pub week: Week,
  pub rows: Vec<LedgerRow>,
  pub week_rows: Vec<LedgerRow>,
  pub previous_week_rows: Vec<LedgerRow>,
  pub to_date: Week,
  pub to_date_rows: Vec<LedgerRow>,
  pub earlier_outputs: Vec<Count>,
  pub same_span_output: Count,
  pub usd: WindowUsd,
  pub curves: Option<Curves>,
  pub native_starts: BTreeMap<String, String>,
  pub last_capture: Option<OffsetDateTime>,
  pub elapsed: Duration,
  pub config: Arc<CharlieBotConfig>,
}

/// The rows and the last capture from the ledger alone, so the numbers survive the deletion of the logs
/// they were parsed from. A read error fails the request instead of rendering rows it could not read.
#[cfg(test)]
fn read_ledger(features: &FeatureContext) -> anyhow::Result<LedgerRead> {
  read_ledger_at(features, Timestamp::now())
}

/// `read_ledger` as of `now`: the weeks the page names are the calendar weeks of that instant.
#[cfg(test)]
fn read_ledger_at(features: &FeatureContext, now: Timestamp) -> anyhow::Result<LedgerRead> {
  let config = features.config.get()?;
  let mut ledger = UsageLedger::open(default_ledger_path(&config.charliebot_home))?;
  let (read, _) = read_in_ledger(&mut ledger, now, Week::containing(now)?, &config)?;
  ledger.close()?;
  Ok(read)
}

/// The page's read through a ledger connection the caller holds open: the stored snapshot, whose weeks are the ones the
/// page names. `this_week` is the calendar week the render falls in; it sets the weeks only of a snapshot computed here,
/// when the ledger stores none.
fn read_in_ledger(
  ledger: &mut UsageLedger,
  now: Timestamp,
  this_week: Week,
  config: &Arc<CharlieBotConfig>,
) -> anyhow::Result<(LedgerRead, SnapshotSource)> {
  let started = Instant::now();
  let (snapshot, source) = page_snapshot::for_page(ledger, this_week, &host_name()?)?;
  let read = LedgerRead {
    now,
    week: snapshot.week,
    rows: snapshot.rows,
    week_rows: snapshot.week_rows,
    previous_week_rows: snapshot.previous_week_rows,
    to_date: snapshot.to_date,
    to_date_rows: snapshot.to_date_rows,
    earlier_outputs: snapshot.earlier_outputs,
    same_span_output: snapshot.same_span_output,
    usd: snapshot.usd,
    curves: snapshot.curves,
    native_starts: snapshot.native_starts,
    last_capture: snapshot.last_capture,
    elapsed: started.elapsed(),
    config: Arc::clone(config),
  };
  Ok((read, source))
}

/// The page from one ledger read, rendered through the shared template engine.
#[cfg(test)]
fn render(
  features: &FeatureContext,
  read: &LedgerRead,
  request: &Parts,
) -> Result<Response, Failure> {
  let templating = &features.services.templating;
  let asset_version = templating
    .static_asset_version()
    .map_err(|error| Failure::new("OSError", error.to_string()))?;
  let html = render_html(features, read, request, &asset_version)?;
  Ok(templating.page_response(TEMPLATE, html, request))
}

/// The page's document from one ledger read, without its compressed form or its response headers.
fn render_html(
  features: &FeatureContext,
  read: &LedgerRead,
  request: &Parts,
  asset_version: &str,
) -> Result<String, Failure> {
  let mut context = token_usage_context(read, &features.hooks).map_err(exception)?;
  if let Some(object) = context.as_object_mut() {
    object.insert(STATIC_ASSET_VERSION_KEY.to_string(), Value::String(asset_version.to_string()));
  }
  let templating = &features.services.templating;
  templating
    .render_page_html(features, TEMPLATE, &context, request, &[])
    .map_err(|error| Failure::new(error.kind(), error.to_string()))
}

/// The registered sources in registration order, then the sources whose usage lives only in CharlieBot's run
/// logs.
pub(crate) fn cards(registry: &RuntimeHooks) -> Vec<&UsageSource> {
  let (mut cards, run_logs_only): (Vec<&UsageSource>, Vec<&UsageSource>) =
    registry.usage_sources().partition(|source| !source.run_logs_only);
  cards.extend(run_logs_only);
  cards
}

/// The template context of one ledger read. `payload` is the JSON the page's script reads its
/// rows from, and the other keys are the figures and stamps the template prints.
pub(crate) fn token_usage_context(
  read: &LedgerRead,
  registry: &RuntimeHooks,
) -> anyhow::Result<Value> {
  let cards = cards(registry);
  ensure!(
    cards.len() <= SERIES_COUNT,
    "the usage page has {SERIES_COUNT} series colours for {} sources",
    cards.len()
  );
  let tot = Totals::of(&read.rows)?;
  let week_tot = Totals::of(&read.week_rows)?;
  let previous = Totals::of(&read.previous_week_rows)?;
  let merged = page_rows::merge(&read.rows, &read.usd.all, &read.config, registry, &cards)?;
  let week_merged =
    page_rows::merge(&read.week_rows, &read.usd.week, &read.config, registry, &cards)?;
  let previous_merged =
    page_rows::merge(&read.previous_week_rows, &read.usd.previous, &read.config, registry, &cards)?;
  let to_date_merged =
    page_rows::merge(&read.to_date_rows, &read.usd.to_date, &read.config, registry, &cards)?;
  let usd_weeks = UsdWeeks::of(&week_merged, &previous_merged)?;
  let rows = Value::Array(merged.iter().map(PageRow::to_json).collect());
  let week_rows = Value::Array(week_merged.iter().map(week_row_json).collect());
  let to_date_rows = Value::Array(to_date_merged.iter().map(week_row_json).collect());
  let (window_first, window_last) = window(&read.rows)?;
  let week_top = page_rows::first_max_by(week_merged.as_slice(), |row| row.output);
  let per_src = per_source(read, registry, &cards, &tot)?;
  let ctx = json!({
    "rows": rows.clone(),
    "out_compact": compact(tot.output),
    "out_exact": group_thousands(tot.output),
    "per_src": per_src,
    "usage_sources": cards.iter().map(|card| card.name).collect::<Vec<_>>(),
    "tot_calls": tot.calls_text(),
    "week": week_context(read, &week_tot, &previous, &tot, week_merged.len(), week_top, &usd_weeks)?,
    "to_date": to_date_context(read, to_date_merged.len())?,
    "first": first_screen_context(read, &week_tot, &previous, &to_date_merged)?,
    "elapsed_s": read.elapsed.as_secs_f64(),
    "config_file": read.config.config_file_name(),
  });
  Ok(json!({
    "ctx": ctx,
    "payload": text_repr::json_dumps(
      &json!({
        "rows": rows,
        "week": week_rows,
        "to_date": to_date_rows,
        "curves": read.curves.as_ref().map(curves_view::context).transpose()?,
      }),
      &PAYLOAD_JSON,
    ),
    "window": [window_first, window_last],
    // Null for a ledger with no tokens, so the summary states the cache-read share only when there is one.
    "cache_share": (tot.total.as_f64() != 0.0).then(|| percent(tot.cache_read, tot.total)),
    "generated": calendar::stamp(read.now)?,
    "as_of": as_of(read.last_capture)?,
    "zone": charliebot_core::instance_zone::current(),
  }))
}

/// The first screen: this week to date beside the weeks before it.
fn first_screen_context(
  read: &LedgerRead,
  week_tot: &Totals,
  previous: &Totals,
  models: &[PageRow],
) -> anyhow::Result<Value> {
  let tot = Totals::of(&read.to_date_rows)?;
  let recent = [previous.output, week_tot.output, tot.output];
  first_screen::context(FirstScreen {
    monday: read.to_date.monday,
    weeks: read.earlier_outputs.iter().copied().chain(recent).collect(),
    total: tot.total,
    change: change(tot.output, read.same_span_output),
    captured: read.to_date.end != read.to_date.start,
    models,
  })
}

/// The hero shows the last calendar week's figures. They are its totals in compact and exact form, its share of all
/// time, its change from the week before, and its API list-price equivalent. A change is null when the week before has
/// no tokens to measure against.
fn week_context(
  read: &LedgerRead,
  week_tot: &Totals,
  previous: &Totals,
  tot: &Totals,
  models: usize,
  top: Option<&PageRow>,
  usd_weeks: &UsdWeeks,
) -> anyhow::Result<Value> {
  Ok(json!({
    "label": read.week.label()?,
    "models": models,
    "calls": week_tot.calls_text(),
    "total": compact(week_tot.total),
    "total_exact": group_thousands(week_tot.total),
    "output": compact(week_tot.output),
    "output_exact": group_thousands(week_tot.output),
    "share": percent(week_tot.total, tot.total),
    "fresh": compact(week_tot.in_fresh),
    (SNAPSHOT_CACHE_WRITE_TOKENS): compact(week_tot.cache_write),
    (SNAPSHOT_CACHE_READ_TOKENS): compact(week_tot.cache_read),
    "unsplit": compact(week_tot.in_unsplit),
    "previous_total": compact(previous.total),
    "previous_output": compact(previous.output),
    "wow_total": change(week_tot.total, previous.total),
    "wow_output": change(week_tot.output, previous.output),
    "usd": usd::text(usd_weeks.last.usd),
    "usd_previous": usd::text(usd_weeks.previous.usd),
    "usd_change": usd_weeks.change().map(usd::signed_text),
    "usd_change_pct": usd_weeks.change_percent(),
    "usd_left_out": group_thousands(usd_weeks.last.left_out_tokens),
    "usd_unlisted": unlisted_json(&read.usd.week.unlisted),
    "usd_previous_unlisted": unlisted_json(&read.usd.previous.unlisted),
    "top_model": top.map_or("", |row| row.model.as_str()),
    "top_output": top.map_or_else(|| "0".to_string(), |row| compact(row.output)),
  }))
}

/// The to-date view's window and model count. The window runs from this week's Monday midnight to the last capture,
/// both in instance time, as two separate stamps so the page can break the range between them. A host with no capture
/// yet names no end, and so does one whose last capture predates this Monday, which leaves the window empty.
fn to_date_context(read: &LedgerRead, models: usize) -> anyhow::Result<Value> {
  let end = match read.last_capture {
    None => "no capture yet".to_string(),
    Some(moment) => {
      let instant = calendar::instant_of(moment)?;
      if read.to_date.end == read.to_date.start {
        "no records this week yet".to_string()
      } else {
        calendar::stamp(instant)?
      }
    }
  };
  Ok(json!({
    "start": calendar::stamp(read.to_date.start)?,
    "end": end,
    "models": models,
    "usd_unlisted": unlisted_json(&read.usd.to_date.unlisted),
  }))
}

/// A row of a week (last week or this week to date) as the page's script reads it: its token fields, and its
/// list-price equivalent in USD, which is null when the row carries `usd_reason` instead.
fn week_row_json(row: &PageRow) -> Value {
  let mut value = row.to_json();
  let price = usd::price_row(row);
  value["usd"] = json!(price.usd());
  value["usd_reason"] = json!(price.reason());
  value
}

/// The rows a window keeps out of its total, as the page's not-counted lines read them: the count and USD of the whole, then
/// of each kind.
fn unlisted_json(unlisted: &Unlisted) -> Value {
  let total = unlisted.total();
  json!({
    "rows": group_thousands(Count::Int(total.rows)),
    "usd": usd::text(total.usd),
    "unknown_split": listed_json(unlisted.unknown_split),
    "tiered_whole": listed_json(unlisted.tiered_whole),
    "kept_whole": listed_json(unlisted.kept_whole),
    "no_price": unlisted
      .no_price
      .iter()
      .map(|(model, rows)| json!({"model": model, "rows": group_thousands(Count::Int(*rows))}))
      .collect::<Vec<_>>(),
  })
}

fn listed_json(listed: Listed) -> Value {
  json!({"rows": group_thousands(Count::Int(listed.rows)), "usd": usd::text(listed.usd)})
}

/// The percent change from `previous` to `current`, or null when `previous` is zero.
fn change(current: Count, previous: Count) -> Value {
  if previous.as_f64() == 0.0 {
    Value::Null
  } else {
    json!((current.as_f64() - previous.as_f64()) / previous.as_f64() * 100.0)
  }
}

/// The tiles of `token_usage_context`: each card's attributed total, distinct models and share of the page total, and
/// its source's native start. An account attributes to the card that ran its call, so every token lands in one tile.
fn per_source(
  read: &LedgerRead,
  registry: &RuntimeHooks,
  cards: &[&UsageSource],
  tot: &Totals,
) -> anyhow::Result<Map<String, Value>> {
  let mut sums: BTreeMap<&str, Bucket> =
    cards.iter().map(|card| (card.name, Bucket::default())).collect();
  for row in &read.rows {
    let canonical = canonical_model(&row.model);
    for account in &row.accounts {
      let (source, _) = page_rows::account_source(row, &account.name, &read.config, registry)?;
      let bucket = sums
        .get_mut(source.as_str())
        .with_context(|| format!("usage source {source:?} is not a card of the page"))?;
      bucket.total = bucket.total.add(account.total, "usage source total")?;
      bucket.models.insert(canonical.clone());
    }
  }
  let mut per_src = Map::new();
  for card in cards {
    let bucket = &sums[card.name];
    // CharlieBot's own rows are all native usage of the run-logs-only cards, so their native start is the charlie-bot
    // span.
    let ledger_source = if card.run_logs_only { CHARLIE_BOT_SOURCE } else { card.name };
    per_src.insert(
      card.name.to_string(),
      json!({
        "total": page_rows::count_json(bucket.total),
        "t_comp": compact(bucket.total),
        "models": bucket.models.len(),
        "share": percent(bucket.total, tot.total),
        "native_start": read.native_starts.get(ledger_source).map_or("", String::as_str),
      }),
    );
  }
  Ok(per_src)
}

/// The sums of one card's tile.
#[derive(Default)]
struct Bucket {
  total: Count,
  models: BTreeSet<String>,
}

/// The totals of every row, before the rows merge.
#[derive(Default)]
struct Totals {
  in_fresh: Count,
  cache_write: Count,
  cache_read: Count,
  in_unsplit: Count,
  output: Count,
  total: Count,
  calls: i64,
  lower_bound: bool,
}

impl Totals {
  fn calls_text(&self) -> String {
    let prefix = if self.lower_bound { "≥" } else { "" };
    format!("{prefix}{}", group_thousands(Count::Int(self.calls)))
  }

  fn of(rows: &[LedgerRow]) -> anyhow::Result<Totals> {
    let mut tot = Totals::default();
    for row in rows {
      tot.in_fresh = tot.in_fresh.add(row.in_fresh, "page total in-fresh")?;
      tot.cache_write = tot.cache_write.add(row.cache_write, "page total cache-write")?;
      tot.cache_read = tot.cache_read.add(row.cache_read, "page total cache-read")?;
      tot.in_unsplit = tot.in_unsplit.add(row.in_unsplit, "page total in-unsplit")?;
      tot.output = tot.output.add(row.output, "page total output")?;
      tot.total = tot.total.add(row.total, "page total total")?;
      tot.calls += row.calls;
      tot.lower_bound |= row.accounts.iter().any(|a| a.unknown_runs > 0);
    }
    Ok(tot)
  }
}

/// The page's window: the earliest first stamp and the latest last stamp, or two empty strings when no row has a first
/// stamp. An empty stamp set fails the page, and so does this.
fn window(rows: &[LedgerRow]) -> anyhow::Result<(String, String)> {
  if !rows.iter().any(|row| !row.first.is_empty()) {
    return Ok((String::new(), String::new()));
  }
  let first = rows.iter().map(|row| row.first.as_str()).filter(|stamp| !stamp.is_empty()).min();
  let last = rows.iter().map(|row| row.last.as_str()).filter(|stamp| !stamp.is_empty()).max();
  let first = first.expect("a row has a first stamp");
  let last = last.context("max() arg is an empty sequence")?;
  Ok((first.to_string(), last.to_string()))
}

/// `part / whole * 100`, or `0.0` when the whole is zero.
fn percent(part: Count, whole: Count) -> f64 {
  ratio(part, whole) * 100.0
}

/// `part / whole`, or `0.0` when the whole is zero.
fn ratio(part: Count, whole: Count) -> f64 {
  let whole = whole.as_f64();
  if whole == 0.0 { 0.0 } else { part.as_f64() / whole }
}

/// The last capture's finish in instance time, or that none has run.
fn as_of(last_capture: Option<OffsetDateTime>) -> anyhow::Result<String> {
  match last_capture {
    None => Ok("no capture yet".to_string()),
    Some(moment) => Ok(format!("as of {}", calendar::stamp(calendar::instant_of(moment)?)?)),
  }
}

#[cfg(test)]
#[path = "page_tests.rs"]
mod tests;
