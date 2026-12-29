//! The usage strip's first paint: the folded summary row and the payload that `ext_usage.js` paints from.
//!
//! `GET /` renders both from one `Panel::annotated` call, so the strip has its final height before the script runs. The
//! summary mirrors `ext_usage.js`: `_summarySegments`, `_summaryReading`, `_isHealthyLogin`, `_poolReading`,
//! `_appendPoolReading`, `_buildSummaryRow` and the Claude quota bar, `_appendQuotaBar`. The quota's calculation lives in
//! `quota_line.rs`, which both sides read from. A change to either side changes the other.

use std::cmp::Ordering;

use charliebot_core::instance_zone;
use charliebot_core::str_methods::group_thousands;
use charliebot_html::{EscapeContext, escape};
use charliebot_services::FeatureContext;
use charliebot_services::templating::TemplateValue;
use charliebot_services::usage::{
  BarTone, CLAUDE_PROVIDER_ID, FIVE_HOUR_WINDOW_MINUTES, PANEL_BAR_TONE, PANEL_COOLDOWNS,
  PANEL_EXPIRED, PANEL_LOGIN_REQUIRED, PANEL_PLAN_TYPE, PANEL_PROVIDER, PANEL_PROVIDER_LABEL,
  PANEL_RESERVED_PCT, PANEL_UTILIZATION, PANEL_WINDOW_MINUTES, PANEL_WINDOWS,
};
use charliebot_store::metadata::UtcDateTime;
use jiff::Timestamp;
use serde_json::{Map, Value, json};

use crate::ext_usage::{Panel, panel};
use crate::quota_line;
use crate::quota_line::Quota;

/// The strip's first paint: the summary row's markup, and the `{"providers": ...}` payload as JSON for
/// `#ext-usage-initial`.
pub(crate) struct InitialStrip {
  pub(crate) summary: String,
  pub(crate) payload: String,
}

/// The template global `ext_usage_initial`. It is registered live, so each `GET /` reads the panel again: `none` when
/// the panel holds no provider (the strip stays hidden), else `{summary, json}`. The strip is an enhancement of the
/// page, so a failed read hides it and never fails `GET /`.
pub(crate) fn ext_usage_initial(_features: &FeatureContext) -> Result<TemplateValue, String> {
  Ok(initial_value(initial_strip(panel(), UtcDateTime::now())))
}

/// The template value of one first-paint read: the strip's payload, or `none` (hidden) when the panel holds no
/// provider or the read failed. A failure is logged with its real error text.
fn initial_value(strip: Result<Option<InitialStrip>, String>) -> TemplateValue {
  match strip {
    Ok(None) => TemplateValue::from(()),
    Ok(Some(strip)) => {
      TemplateValue::from_serialize(json!({"summary": strip.summary, "json": strip.payload}))
    }
    Err(error) => {
      tracing::error!(error = %error, "ext_usage_initial_failed");
      TemplateValue::from(())
    }
  }
}

/// The first paint for the panel's providers at `now`, or `None` when the panel holds none.
pub(crate) fn initial_strip(
  panel: &Panel,
  now: UtcDateTime,
) -> Result<Option<InitialStrip>, String> {
  let providers = panel.annotated(now).map_err(|error| format!("{error:#}"))?;
  render(&providers, now)
}

fn render(
  providers: &Map<String, Value>,
  now: UtcDateTime,
) -> Result<Option<InitialStrip>, String> {
  if providers.is_empty() {
    return Ok(None);
  }
  let quota = quota_line::read(providers, now).map_err(|error| format!("{error:#}"))?;
  Ok(Some(InitialStrip {
    summary: summary_row(providers, quota.as_ref(), now)?,
    payload: payload_json(providers, quota.as_ref())?,
  }))
}

/// The JSON unicode escapes of the three characters that could end or split the `<script>` element. A JSON parser reads
/// each one back as its character, so the payload keeps no bare one of them.
const SCRIPT_ESCAPES: [(char, &str); 3] =
  [('<', concat!("\\", "u003c")), ('>', concat!("\\", "u003e")), ('&', concat!("\\", "u0026"))];

/// The payload as JSON that is safe inside a `<script>` element. JSON writes `<`, `>` and `&` only inside strings, so
/// their `\u` escapes change no value, and no `</script>` in a value can end the element.
fn payload_json(providers: &Map<String, Value>, quota: Option<&Quota>) -> Result<String, String> {
  let quota = quota.map_or(Value::Null, Quota::to_json);
  let mut text = serde_json::to_string(&json!({"providers": providers, "quota": quota}))
    .map_err(|error| error.to_string())?;
  for (character, escape) in SCRIPT_ESCAPES {
    text = text.replace(character, escape);
  }
  Ok(text)
}

/// One account's folded reading: its words, and for a percentage the percentage and its bar tone.
#[derive(Clone)]
struct Reading<'a> {
  text: String,
  pct: Option<i64>,
  tone: Option<&'a str>,
}

impl Reading<'_> {
  fn words(text: String) -> Self {
    Reading { text, pct: None, tone: None }
  }
}

/// A multi-account provider's folded reading: its healthy logins out of all of them, and the healthy login with the
/// lowest 5-hour use.
struct Pool<'a> {
  healthy: usize,
  total: usize,
  lowest: Option<Lowest<'a>>,
}

struct Lowest<'a> {
  utilization: f64,
  tone: Option<&'a str>,
  label: String,
}

/// One account of a provider group, as `_summarySegments` collects it.
struct Account<'a> {
  key: &'a str,
  data: &'a Map<String, Value>,
  reading: Reading<'a>,
}

enum Body<'a> {
  Pool(Pool<'a>),
  Account { reading: Reading<'a>, count: usize },
  Quota(&'a Quota),
}

/// One summary segment: a pool, or the account that stands for its provider's group.
struct Segment<'a> {
  key: String,
  data: &'a Map<String, Value>,
  pct: Option<i64>,
  body: Body<'a>,
}

/// The summary row: one segment per provider, tightest reading first (`_buildSummaryRow`).
fn summary_row(
  providers: &Map<String, Value>,
  quota: Option<&Quota>,
  now: UtcDateTime,
) -> Result<String, String> {
  let now_ms = (now.into_inner().unix_timestamp_nanos() / 1_000_000) as i64;
  let mut html = String::from(r#"<div class="flex items-center gap-1.5" data-field="summary">"#);
  for (index, segment) in summary_segments(providers, quota)?.iter().enumerate() {
    if index > 0 {
      html.push_str(r#"<span class="text-slate-400">·</span>"#);
    }
    html.push_str(&format!(
      r#"<span class="inline-flex items-center gap-1.5" data-summary-account="{}">"#,
      escape(&segment.key, EscapeContext::QuotedAttribute)
    ));
    html.push_str(&provider_pill(segment.data)?);
    match &segment.body {
      Body::Quota(quota) => quota_html(&mut html, quota, now_ms)?,
      Body::Pool(pool) => pool_html(&mut html, pool)?,
      Body::Account { reading, count } => {
        let name = text(segment.data, "account").unwrap_or(segment.key.as_str());
        html.push_str(&format!(
          r#"<span class="text-slate-300 font-medium">{}</span>"#,
          escape(name, EscapeContext::Text)
        ));
        if *count > 1 {
          html.push_str(&format!(
            r#"<span class="text-slate-400" data-field="summary-count">×{count}</span>"#
          ));
        }
        let class = match reading.pct {
          None => "text-slate-400",
          Some(_) => tone_text_class(reading.tone)?,
        };
        html.push_str(&format!(
          r#"<span class="{class}" data-field="summary-pct">{}</span>"#,
          escape(&reading.text, EscapeContext::Text)
        ));
      }
    }
    html.push_str("</span>");
  }
  html.push_str("</div>");
  Ok(html)
}

/// The segments of `_summarySegments`: the Claude logins fold into the quota line; any other provider with several
/// accounts and a window folds into its pool reading; any other provider keeps its account with the highest percentage.
/// Array#sort is stable, so ties keep payload order.
fn summary_segments<'a>(
  providers: &'a Map<String, Value>,
  quota: Option<&'a Quota>,
) -> Result<Vec<Segment<'a>>, String> {
  let mut groups: Vec<(&str, Vec<Account<'_>>)> = Vec::new();
  for (key, value) in providers {
    let data =
      value.as_object().ok_or_else(|| format!("ext_usage: entry {key} is not an object"))?;
    let provider = text(data, PANEL_PROVIDER).unwrap_or(key.as_str());
    let account = Account { key: key.as_str(), data, reading: summary_reading(data) };
    match groups.iter_mut().find(|(name, _)| *name == provider) {
      Some((_, accounts)) => accounts.push(account),
      None => groups.push((provider, vec![account])),
    }
  }

  let mut segments = Vec::new();
  for (provider, accounts) in &groups {
    if *provider == CLAUDE_PROVIDER_ID {
      let quota = quota.ok_or("ext_usage: a Claude login has no quota line")?;
      segments.push(Segment {
        key: format!("{provider}:pool"),
        data: accounts[0].data,
        // The sort key is the tightness of the quota: the percentage used, which is 100 less the quota left.
        pct: quota.percent.map(|left| 100 - left),
        body: Body::Quota(quota),
      });
      continue;
    }
    if accounts.len() > 1 && accounts.iter().any(|account| has_windows(account.data)) {
      let pool = pool_reading(accounts);
      segments.push(Segment {
        key: format!("{provider}:pool"),
        data: accounts[0].data,
        pct: pool_sort_pct(&pool),
        body: Body::Pool(pool),
      });
      continue;
    }
    let mut kept = &accounts[0];
    for account in accounts {
      let Some(pct) = account.reading.pct else { continue };
      if kept.reading.pct.is_none_or(|kept_pct| pct > kept_pct) {
        kept = account;
      }
    }
    segments.push(Segment {
      key: kept.key.to_string(),
      data: kept.data,
      pct: kept.reading.pct,
      body: Body::Account { reading: kept.reading.clone(), count: accounts.len() },
    });
  }
  segments.sort_by(|first, second| match (first.pct, second.pct) {
    (None, None) => Ordering::Equal,
    (None, Some(_)) => Ordering::Greater,
    (Some(_), None) => Ordering::Less,
    (Some(first_pct), Some(second_pct)) => second_pct.cmp(&first_pct),
  });
  Ok(segments)
}

/// `_summaryReading`: the account's words, and its worst live reading across every window it reported.
fn summary_reading(data: &Map<String, Value>) -> Reading<'_> {
  if truthy(data.get("pending")) {
    return Reading::words("loading".to_string());
  }
  if truthy(data.get("error")) {
    return Reading::words("error".to_string());
  }
  let plan = text(data, PANEL_PLAN_TYPE).map_or(String::new(), |plan| format!(" · {plan}"));
  let windows = array_field(data, PANEL_WINDOWS);
  if windows.is_empty() {
    if credits_metered(data) {
      let balance = data.get("credits").and_then(|credits| credits.get("balance"));
      return Reading::words(format!("cr {}{plan}", credits_text(balance)));
    }
    return Reading::words(format!("no cap{plan}"));
  }
  let mut worst: Option<(&Value, f64)> = None;
  for window in windows {
    if is_expired(window) {
      continue;
    }
    let Some(utilization) = utilization(window) else { continue };
    if worst.is_none_or(|(_, known)| utilization > known) {
      worst = Some((window, utilization));
    }
  }
  let Some((window, utilization)) = worst else {
    return Reading::words(format!("—{plan}"));
  };
  let pct = js_round(utilization);
  Reading {
    text: format!("{pct}%{plan}"),
    pct: Some(pct),
    tone: window.get(PANEL_BAR_TONE).and_then(Value::as_str),
  }
}

/// `_poolReading`: the healthy logins out of all of them, and the healthy login with the lowest 5-hour use.
fn pool_reading<'a>(accounts: &[Account<'a>]) -> Pool<'a> {
  let healthy: Vec<&Account<'a>> =
    accounts.iter().filter(|account| is_healthy_login(account.data)).collect();
  let mut lowest: Option<Lowest<'a>> = None;
  for account in &healthy {
    let Some(window) = five_hour_window(account.data) else { continue };
    let Some(utilization) = utilization(window) else { continue };
    if lowest.as_ref().is_none_or(|known| utilization < known.utilization) {
      lowest = Some(Lowest {
        utilization,
        tone: window.get(PANEL_BAR_TONE).and_then(Value::as_str),
        label: text(account.data, "account").unwrap_or(account.key).to_string(),
      });
    }
  }
  Pool { healthy: healthy.len(), total: accounts.len(), lowest }
}

/// `_poolSortPct`: an empty pool is the tightest, and otherwise its lowest healthy 5-hour use stands for it.
fn pool_sort_pct(pool: &Pool<'_>) -> Option<i64> {
  if pool.healthy == 0 {
    return Some(100);
  }
  pool.lowest.as_ref().map(|lowest| js_round(lowest.utilization))
}

/// `_appendPoolReading`: "N/M ok" in the tone of the lowest healthy login, then "· lowest U%" and its label.
fn pool_html(html: &mut String, pool: &Pool<'_>) -> Result<(), String> {
  let healthy_text = format!("{}/{} ok", pool.healthy, pool.total);
  if pool.healthy == 0 {
    html.push_str(&format!(
      r#"<span class="text-red-400" data-field="summary-pct">{healthy_text}</span>"#
    ));
    return Ok(());
  }
  let tone = tone_text_class(pool.lowest.as_ref().map_or(Some("ok"), |lowest| lowest.tone))?;
  html.push_str(&format!(r#"<span class="{tone}" data-field="summary-pct">{healthy_text}</span>"#));
  let Some(lowest) = &pool.lowest else { return Ok(()) };
  html.push_str(r#"<span class="text-slate-400">· lowest</span>"#);
  html.push_str(&format!(
    r#"<span class="{tone}" data-field="summary-lowest">{}%</span>"#,
    js_round(lowest.utilization)
  ));
  html.push_str(&format!(
    r#"<span class="text-slate-500" data-field="summary-label">({})</span>"#,
    escape(&lowest.label, EscapeContext::Text)
  ));
  Ok(())
}

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// `_appendQuotaBar`: the Claude logins' overall quota left as one bar, or "no data" when no login is readable. The fill
/// runs from the left to the quota left, and the earliest reset's clock time stands at the right end. The statement
/// carries the full reading for the hover text and the accessible name.
fn quota_html(html: &mut String, quota: &Quota, now_ms: i64) -> Result<(), String> {
  let statement = quota_statement(quota, now_ms)?;
  let statement = escape(&statement, EscapeContext::QuotedAttribute);
  let Some(percent) = quota.percent else {
    html.push_str(&format!(
      r#"<span class="text-slate-400" data-field="summary-pct" title="{statement}">no data</span>"#
    ));
    return Ok(());
  };
  let tone = quota.tone().ok_or("ext_usage: a quota with a percentage has no tone")?;
  html.push_str(&format!(
    r#"<span class="quota-bar" role="img" aria-label="{statement}" title="{statement}" data-field="summary-quota">"#
  ));
  html.push_str(&format!(
    r#"<span class="quota-fill quota-{tone}" style="width:{percent}%"></span>"#
  ));
  html.push_str(&format!(r#"<span class="quota-pct">{percent}% left</span>"#));
  if let Some(next) = &quota.next {
    html.push_str(&format!(r#"<span class="quota-at">{}</span>"#, clock_text(next.at_ms, now_ms)?));
  }
  html.push_str("</span>");
  Ok(())
}

/// The bar's statement in English, as `ext_usage.js` writes it: the percent left, the earliest reset with its clock time
/// and the login or logins that reset then, and the logins without a reading. The statement ends with a period.
fn quota_statement(quota: &Quota, now_ms: i64) -> Result<String, String> {
  let mut statement = match quota.percent {
    Some(percent) => format!("{percent}% left"),
    None => "no data".to_string(),
  };
  if let Some(next) = &quota.next {
    let verb = if next.who.len() > 1 { "reset" } else { "resets" };
    statement.push_str(&format!(
      " until {}, when {} {verb}",
      clock_text(next.at_ms, now_ms)?,
      next.who.join(", ")
    ));
  }
  if !quota.unread.is_empty() {
    statement.push_str(&format!("; {} unread", quota.unread.join(", ")));
  }
  statement.push('.');
  Ok(statement)
}

/// The HH:MM of an epoch-millisecond instant in the instance zone, the zone the server's first paint shows. An instant
/// 24 hours or more ahead of `now_ms` is preceded by its weekday, since a bare clock reads as today.
fn clock_text(at_ms: i64, now_ms: i64) -> Result<String, String> {
  let zone = instance_zone::zone().map_err(|error| error.to_string())?;
  let moment = Timestamp::from_millisecond(at_ms).map_err(|error| error.to_string())?;
  let zoned = moment.to_zoned(zone);
  let clock = format!("{:02}:{:02}", zoned.hour(), zoned.minute());
  if at_ms - now_ms < DAY_MS {
    return Ok(clock);
  }
  Ok(format!("{} {clock}", zoned.strftime("%a")))
}

/// `_isHealthyLogin`: a live reading that no refusal, whole-login cooldown, near-full window or 5-hour-plus-reserved
/// share has taken out of service.
fn is_healthy_login(data: &Map<String, Value>) -> bool {
  if truthy(data.get("pending"))
    || truthy(data.get("error"))
    || truthy(data.get(PANEL_LOGIN_REQUIRED))
  {
    return false;
  }
  if array_field(data, PANEL_COOLDOWNS)
    .iter()
    .any(|cooldown| cooldown.get("scope").and_then(Value::as_str) == Some("*"))
  {
    return false;
  }
  let near_full = array_field(data, PANEL_WINDOWS).iter().any(|window| {
    window.get(PANEL_BAR_TONE).and_then(Value::as_str) == Some(BarTone::NearFull.as_str())
  });
  if near_full {
    return false;
  }
  let five_hour_pct = five_hour_window(data).and_then(utilization).unwrap_or(0.0);
  let reserved = data.get(PANEL_RESERVED_PCT).and_then(Value::as_f64).unwrap_or(0.0);
  five_hour_pct + reserved < 100.0
}

/// `_fiveHourWindow`: a 300-minute window with a number that has not expired.
fn five_hour_window(data: &Map<String, Value>) -> Option<&Value> {
  array_field(data, PANEL_WINDOWS).iter().find(|window| {
    window.get(PANEL_WINDOW_MINUTES).and_then(Value::as_f64)
      == Some(FIVE_HOUR_WINDOW_MINUTES as f64)
      && !is_expired(window)
      && utilization(window).is_some()
  })
}

/// The text class of a bar tone, as `_TONE_TEXT_CLASS` maps it; an unknown tone fails as `_toneClass` throws.
fn tone_text_class(tone: Option<&str>) -> Result<&'static str, String> {
  match tone.and_then(BarTone::from_name) {
    Some(BarTone::Ok) => Ok("text-green-400"),
    Some(BarTone::Warn) => Ok("text-yellow-400"),
    Some(BarTone::NearFull) => Ok("text-red-400"),
    Some(BarTone::ImminentReset) => Ok("text-imminent-reset"),
    None => Err(format!("ext_usage: unknown {PANEL_BAR_TONE} {}", tone.unwrap_or("undefined"))),
  }
}

fn provider_pill(data: &Map<String, Value>) -> Result<String, String> {
  let provider = data
    .get(PANEL_PROVIDER)
    .and_then(Value::as_str)
    .ok_or("ext_usage: an entry has no provider")?;
  let label = data
    .get(PANEL_PROVIDER_LABEL)
    .and_then(Value::as_str)
    .ok_or("ext_usage: an entry has no provider_label")?;
  Ok(format!(
    r#"<span class="provider-pill provider-{}">{}</span>"#,
    escape(provider, EscapeContext::QuotedAttribute),
    escape(label, EscapeContext::Text)
  ))
}

/// A string field that JavaScript reads as truthy: present and not empty.
fn text<'a>(data: &'a Map<String, Value>, field: &str) -> Option<&'a str> {
  data.get(field).and_then(Value::as_str).filter(|value| !value.is_empty())
}

/// A field's truthiness under JavaScript's rules: null, false, zero and the empty string are false.
fn truthy(value: Option<&Value>) -> bool {
  match value {
    None | Some(Value::Null) => false,
    Some(Value::Bool(flag)) => *flag,
    Some(Value::String(string)) => !string.is_empty(),
    Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
    Some(Value::Array(_) | Value::Object(_)) => true,
  }
}

fn array_field<'a>(data: &'a Map<String, Value>, field: &str) -> &'a [Value] {
  data.get(field).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn has_windows(data: &Map<String, Value>) -> bool {
  !array_field(data, PANEL_WINDOWS).is_empty()
}

fn credits_metered(data: &Map<String, Value>) -> bool {
  data.get("credits").and_then(|credits| credits.get("unlimited")) == Some(&Value::Bool(false))
}

fn utilization(window: &Value) -> Option<f64> {
  window.get(PANEL_UTILIZATION).and_then(Value::as_f64)
}

fn is_expired(window: &Value) -> bool {
  window.get(PANEL_EXPIRED) == Some(&Value::Bool(true))
}

/// `_formatCreditsBalance`: the balance rounded and grouped in thousands, or a dash when it is not a number.
fn credits_text(balance: Option<&Value>) -> String {
  match balance.and_then(Value::as_f64) {
    Some(value) => group_thousands(js_round(value)),
    None => "—".to_string(),
  }
}

/// `Math.round`: a half rounds up, so 2.5 is 3.
fn js_round(value: f64) -> i64 {
  (value + 0.5).floor() as i64
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_services::usage::{PANEL_PROVIDER, PANEL_PROVIDER_LABEL, QuotaAccount};
  use futures_util::future::BoxFuture;
  use serde_json::json;

  use super::*;

  /// The summary row's text with its tags removed, as the reader sees it.
  fn visible(html: &str) -> String {
    let mut text = String::new();
    let mut in_tag = false;
    for c in html.chars() {
      match c {
        '<' => in_tag = true,
        '>' => in_tag = false,
        other if !in_tag => text.push(other),
        _ => {}
      }
    }
    text
  }

  fn now() -> UtcDateTime {
    UtcDateTime::parse("2026-12-17T00:00:00Z").unwrap()
  }

  fn render_summary(providers: Value) -> String {
    let providers = providers.as_object().unwrap();
    render(providers, now()).unwrap().expect("the providers render").summary
  }

  fn window(minutes: i64, utilization: f64, resets_at: Option<&str>) -> Value {
    json!({"window_minutes": minutes, "utilization": utilization, "resets_at": resets_at})
  }

  fn pool_account(account: &str, windows: Value) -> Value {
    json!({
      "provider": "antigravity",
      "provider_label": "Antigravity",
      "account": account,
      "plan_type": "pro",
      "reserved_pct": 0,
      "windows": windows,
    })
  }

  fn claude(account: &str, windows: Value) -> Value {
    json!({
      "provider": "claude",
      "provider_label": "Claude",
      "account": account,
      "plan_type": "max",
      "reserved_pct": 0,
      "windows": windows,
    })
  }

  fn five_hour(utilization: f64, bar_tone: &str) -> Value {
    json!({"window_minutes": 300, "utilization": utilization, "bar_tone": bar_tone})
  }

  #[test]
  fn a_pool_of_another_provider_folds_into_healthy_count_and_lowest_five_hour_use() {
    let summary = render_summary(json!({
      "antigravity:ext-1": pool_account("ext-1", json!([five_hour(64.0, "warn")])),
      "antigravity:ext-2": pool_account("ext-2", json!([five_hour(21.0, "ok")])),
      "antigravity:ext-3": pool_account("ext-3", json!([five_hour(95.0, "near_full")])),
    }));

    assert_eq!(visible(&summary), "Antigravity2/3 ok· lowest21%(ext-2)");
    assert!(summary.contains(r#"data-summary-account="antigravity:pool""#));
    assert!(
      summary.contains(r#"<span class="text-green-400" data-field="summary-pct">2/3 ok</span>"#)
    );
    assert!(
      summary.contains(r#"<span class="text-green-400" data-field="summary-lowest">21%</span>"#)
    );
    assert!(
      summary.contains(r#"<span class="text-slate-500" data-field="summary-label">(ext-2)</span>"#)
    );
  }

  #[test]
  fn a_pool_of_another_provider_with_no_healthy_login_reads_red_zero() {
    let summary = render_summary(json!({
      "antigravity:ext-1": pool_account("ext-1", json!([five_hour(97.0, "near_full")])),
      "antigravity:ext-2": pool_account("ext-2", json!([five_hour(99.0, "near_full")])),
    }));

    assert_eq!(visible(&summary), "Antigravity0/2 ok");
    assert!(
      summary.contains(r#"<span class="text-red-400" data-field="summary-pct">0/2 ok</span>"#)
    );
  }

  #[test]
  fn a_claude_group_reads_the_quota_bar_with_its_reset_and_clock() {
    instance_zone::install("America/Los_Angeles");
    // north: min(50, 9 x 40) = 50 left; south: min(80, 9 x 60) = 80 left. The mean is 65. Both 5-hour resets fall at
    // 00:30 UTC, which is 16:30 in the instance zone, and restore 70 in all: 35 over the two logins.
    let summary = render_summary(json!({
      "claude:north": claude("north", json!([
        window(300, 50.0, Some("2026-12-17T00:30:00Z")),
        window(10_080, 60.0, Some("2026-12-20T00:00:00Z")),
      ])),
      "claude:south": claude("south", json!([
        window(300, 20.0, Some("2026-12-17T00:30:00Z")),
        window(10_080, 40.0, Some("2026-12-21T00:00:00Z")),
      ])),
    }));

    assert_eq!(visible(&summary), "Claude65% left16:30");
    assert!(summary.contains(r#"data-summary-account="claude:pool""#));
    assert!(summary.contains(
      r#"aria-label="65% left until 16:30, when north, south reset." title="65% left until 16:30, when north, south reset.""#
    ));
    assert!(summary.contains(r#"class="quota-fill quota-ok" style="width:65%""#));
  }

  #[test]
  fn a_login_whose_two_windows_reset_together_is_named_once() {
    instance_zone::install("America/Los_Angeles");
    // 5-hour used 50 and 7-day used 95 leave 45 left; both resets at 00:30 UTC make the login 100.
    let summary = render_summary(json!({
      "claude:north": claude("north", json!([
        window(300, 50.0, Some("2026-12-17T00:30:00Z")),
        window(10_080, 95.0, Some("2026-12-17T00:30:00Z")),
      ])),
    }));

    assert_eq!(visible(&summary), "Claude45% left16:30");
    assert!(summary.contains(r#"title="45% left until 16:30, when north resets.""#));
  }

  #[test]
  fn a_run_out_forecast_before_every_reset_shows_the_earliest_reset_without_a_mark() {
    instance_zone::install("America/Los_Angeles");
    // ext-4 has 74 of its 5-hour window used, so 26 is left. At the pace of that use it would run out near 16:40, before
    // its 19:00 reset. The bar names the reset, and no run-out or "≈" mark.
    let providers = json!({
      "claude:ext-4": claude("ext-4", json!([
        window(300, 74.0, Some("2026-12-18T03:00:00Z")),
        window(10_080, 0.0, Some("2026-12-24T00:00:00Z")),
      ])),
    });
    let now = UtcDateTime::parse("2026-12-17T23:56:00Z").unwrap();
    let summary = render(providers.as_object().unwrap(), now).unwrap().expect("providers").summary;

    assert_eq!(visible(&summary), "Claude26% left19:00");
    assert!(summary.contains(r#"title="26% left until 19:00, when ext-4 resets.""#));
    assert!(!summary.contains('≈'));
  }

  #[test]
  fn a_claude_group_with_no_known_reset_shows_the_percent_alone() {
    instance_zone::install("America/Los_Angeles");
    let summary = render_summary(json!({
      "claude:delta": claude("delta", json!([
        window(300, 30.0, None),
        window(10_080, 10.0, None),
      ])),
    }));

    assert_eq!(visible(&summary), "Claude70% left");
    assert!(summary.contains(r#"title="70% left.""#));
    assert!(!summary.contains("quota-at"));
  }

  #[test]
  fn a_claude_group_with_no_readable_login_reads_no_data_and_names_the_unread() {
    let summary = render_summary(json!({
      "claude:north": {"provider": "claude", "provider_label": "Claude", "account": "north", "pending": true},
      "claude:south": {"provider": "claude", "provider_label": "Claude", "account": "south", "pending": true},
    }));

    assert_eq!(visible(&summary), "Claudeno data");
    assert!(summary.contains(r#"title="no data; north, south unread.""#));
  }

  /// The quota-bar cases that the client paints too (`web/tests/quota_bar_parity.json`). Each case gives the providers,
  /// the `quota` the server computes for them, and the bar's percent, clock and hover: the first paint and the client
  /// must draw the same bar from the same data.
  const QUOTA_BAR_PARITY: &str = include_str!("../../../../../web/tests/quota_bar_parity.json");

  #[test]
  fn the_first_paint_draws_each_shared_quota_bar_case() {
    instance_zone::install("America/Los_Angeles");
    let fixture: Value = serde_json::from_str(QUOTA_BAR_PARITY).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
      let name = case["name"].as_str().unwrap();
      let now = UtcDateTime::parse(case["now"].as_str().unwrap()).unwrap();
      let providers = case["providers"].as_object().unwrap();
      let quota = quota_line::read(providers, now).unwrap().expect("a Claude login");
      assert_eq!(quota.to_json(), case["quota"], "{name}: the quota the server sends");

      let strip = render(providers, now).unwrap().expect("the providers render");
      let bar = &case["bar"];
      let pct = bar["pct"].as_str().unwrap();
      let hover = bar["hover"].as_str().unwrap();
      assert!(
        strip.summary.contains(&format!(r#"<span class="quota-pct">{pct}</span>"#)),
        "{name}: percent"
      );
      assert!(
        strip.summary.contains(&format!(r#"aria-label="{hover}" title="{hover}""#)),
        "{name}: hover"
      );
      match bar["clock"].as_str() {
        Some(clock) => assert!(
          strip.summary.contains(&format!(r#"<span class="quota-at">{clock}</span>"#)),
          "{name}: clock"
        ),
        None => assert!(!strip.summary.contains("quota-at"), "{name}: no clock"),
      }
    }
  }

  #[test]
  fn a_codex_group_reads_its_first_account_with_a_count_and_its_credits() {
    let summary = render_summary(json!({
      "codex:main": {
        "provider": "codex",
        "provider_label": "Codex",
        "account": "main",
        "plan_type": "plus",
        "credits": {"unlimited": false, "balance": 1234.4},
        "windows": [],
      },
      "codex:side": {"provider": "codex", "provider_label": "Codex", "account": "side", "pending": true},
    }));

    assert_eq!(visible(&summary), "Codexmain×2cr 1,234 · plus");
    assert!(
      summary.contains(r#"<span class="text-slate-400" data-field="summary-count">×2</span>"#)
    );
    assert!(
      summary.contains(
        r#"<span class="text-slate-400" data-field="summary-pct">cr 1,234 · plus</span>"#
      )
    );
  }

  #[test]
  fn a_provider_with_no_windows_reads_no_cap() {
    let summary = render_summary(json!({
      "antigravity:main": {
        "provider": "antigravity",
        "provider_label": "Antigravity",
        "account": "main",
        "plan_type": "pro",
        "windows": [],
      },
    }));

    assert_eq!(visible(&summary), "Antigravitymainno cap · pro");
  }

  #[test]
  fn the_payload_cannot_end_its_script_element() {
    let providers = json!({"claude:x</script><b>": {
      "provider": "claude", "provider_label": "</script>", "account": "x", "windows": [five_hour(10.0, "ok")],
    }});
    let strip = render(providers.as_object().unwrap(), now()).unwrap().unwrap();

    assert!(!strip.payload.contains('<'), "no raw angle bracket: {}", strip.payload);
    assert!(strip.payload.contains(concat!("\\", "u003c/script", "\\", "u003e")));
    let parsed: Value = serde_json::from_str(&strip.payload).unwrap();
    assert_eq!(parsed["providers"]["claude:x</script><b>"]["provider_label"], "</script>");
  }

  #[test]
  fn the_summary_escapes_account_names() {
    let summary = render_summary(json!({
      "claude:a&b": claude("a&b", json!([five_hour(10.0, "ok")])),
    }));

    assert!(summary.contains("a&amp;b"));
    assert!(!summary.contains("a&b"));
  }

  #[test]
  fn an_empty_panel_renders_no_strip() {
    assert!(render(&Map::new(), now()).unwrap().is_none());
  }

  #[test]
  fn an_unknown_bar_tone_fails_the_render() {
    let providers = json!({"antigravity:x": pool_account("x", json!([five_hour(10.0, "purple")]))});
    let error = render(providers.as_object().unwrap(), now()).err().expect("the render fails");

    assert_eq!(error, "ext_usage: unknown bar_tone purple");
  }

  #[test]
  fn a_failed_first_paint_read_hides_the_strip() {
    let strip = InitialStrip { summary: "row".to_string(), payload: "{}".to_string() };

    assert!(initial_value(Ok(None)).is_none(), "an empty panel hides the strip");
    assert!(!initial_value(Ok(Some(strip))).is_none(), "a populated panel shows the strip");
    assert!(
      initial_value(Err("ext_usage: a failed read".to_string())).is_none(),
      "a failed read hides the strip"
    );
  }

  /// A quota account with no fetch of its own: the test writes its readings into the panel directly.
  struct FixedAccount;

  impl QuotaAccount for FixedAccount {
    fn provider(&self) -> &str {
      "claude"
    }

    fn provider_label(&self) -> &str {
      "Claude"
    }

    fn label(&self) -> &str {
      "main"
    }

    fn last_error(&self) -> String {
      String::new()
    }

    fn fetch<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Option<Map<String, Value>>>> {
      Box::pin(async { Ok(None) })
    }
  }

  fn reading(utilization: f64) -> Map<String, Value> {
    json!({
      PANEL_PROVIDER: "claude",
      PANEL_PROVIDER_LABEL: "Claude",
      "windows": [
        {"window_minutes": 300, "utilization": utilization, "resets_at": "2999-01-01T00:00:00Z"},
        {"window_minutes": 10080, "utilization": 0.0, "resets_at": "2999-01-08T00:00:00Z"},
      ],
    })
    .as_object()
    .cloned()
    .unwrap()
  }

  #[test]
  fn each_call_reads_the_panel_as_it_is_then() {
    charliebot_core::instance_zone::install("America/Los_Angeles");
    let panel = Panel::default();
    let account: Arc<dyn QuotaAccount> = Arc::new(FixedAccount);
    panel.begin_round(&[Arc::clone(&account)]);
    panel.record_fetch(account.as_ref(), Some(reading(30.0)));
    let now = UtcDateTime::now();

    // 70% left; the 5-hour reset at 2999-01-01T00:00Z (16:00 Pacific) adds the 30 points used.
    let first = initial_strip(&panel, now).unwrap().expect("the panel holds a provider");
    assert_eq!(visible(&first.summary), "Claude70% leftMon 16:00");

    panel.record_fetch(account.as_ref(), Some(reading(95.0)));
    let second = initial_strip(&panel, now).unwrap().expect("the panel holds a provider");
    assert_eq!(visible(&second.summary), "Claude5% leftMon 16:00");
    assert!(
      second.payload.contains("95.0"),
      "the payload carries the new reading: {}",
      second.payload
    );
  }

  struct PanelReset;

  impl Drop for PanelReset {
    fn drop(&mut self) {
      panel().begin_round(&[]);
    }
  }

  #[test]
  #[ignore = "integration"]
  fn usage_templates_inline_styles_render_fresh_and_keep_script_tail_static() {
    use std::path::Path;

    use charliebot_services::RuntimeHooks;
    use charliebot_services::child_env::Env;
    use charliebot_services::test_home;
    use http::Request;

    let _reset = PanelReset;
    panel().begin_round(&[]);
    let home = tempfile::tempdir().expect("a temporary home");
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
    let mut hooks = RuntimeHooks::new();
    hooks.install_package("features.usage", crate::register).expect("the usage package registers");
    let features = test_home::features_at(home.path(), &repo_root, Env::new(), Arc::new(hooks));
    let (request, ()) = Request::new(()).into_parts();
    let context = json!({"static_asset_version": "test-v1"});
    let render = |template: &str| {
      features
        .services
        .templating
        .render_page_html(&features, template, &context, &request, &[])
        .unwrap()
    };

    let empty = render("usage/page_below_header.html");
    assert!(
      empty.contains("id='ext-usage-strip' class='hidden "),
      "empty panel hides strip: {empty}"
    );
    assert!(
      empty.contains("id=\"ext-usage-toggle\"\n                class=\"hidden "),
      "empty panel hides toggle"
    );
    assert!(!empty.contains("ext-usage-initial"), "empty panel omits inline payload");
    assert!(!empty.contains("<style>"), "empty panel omits usage.css");

    let account: Arc<dyn QuotaAccount> = Arc::new(FixedAccount);
    panel().begin_round(&[Arc::clone(&account)]);
    panel().record_fetch(account.as_ref(), Some(reading(30.0)));
    let first = render("usage/page_below_header.html");
    assert!(!first.contains("class='hidden "), "populated panel unhides strip");
    assert!(first.contains("collapsed'"), "populated panel starts collapsed");
    assert!(first.contains("<style>"), "populated panel inlines usage.css");
    assert!(first.contains("min-height: 49px;"), "inlined stylesheet carries strip geometry");
    assert!(
      !first.contains("<link rel=\"stylesheet\""),
      "populated panel does not emit an external link"
    );
    assert!(visible(&first).contains("Claude70% left"), "first render shows 70% left");
    assert!(first.contains("30.0"), "first render payload carries 30.0");

    panel().record_fetch(account.as_ref(), Some(reading(95.0)));
    let second = render("usage/page_below_header.html");
    assert!(
      visible(&second).contains("Claude5%"),
      "second render shows 5% left for the updated 95% reading"
    );
    assert!(second.contains("95.0"), "second render payload carries 95.0");

    let scripts = render("usage/page_scripts.html");
    assert!(
      scripts.contains("document.getElementById('ext-usage-initial')"),
      "scripts check DOM instead of global"
    );
    assert!(scripts.contains("loadPageStyles('ext-usage', ['/static/features/usage/usage.css'])"));
    assert!(
      scripts.contains("loadPageScripts('ext-usage', ['/static/features/usage/ext_usage.js'])")
    );
  }
}
