use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, bail};
use charliebot_core::instance_zone;
use charliebot_services::usage::{SNAPSHOT_CACHE_READ_TOKENS, SNAPSHOT_CACHE_WRITE_TOKENS};
use charliebot_store::metadata::SCHEMA_VERSION_FIELD;
use serde_json::{Map, Value, json};

use super::gemini::{self, GeminiTotals};
use super::types::{Analysis, ExtractedData, UsageCall, Window, median, percentage, run_in_window};

pub(crate) fn to_json(
  window: &Window,
  analysis: Analysis,
  baseline: Option<&Value>,
) -> anyhow::Result<Value> {
  let baseline_diff = baseline
    .map(|snapshot| compare(snapshot, &analysis.rates, &analysis.guardrails))
    .transpose()?;
  let mut snapshot = json!({
    "window": {
      "days": window.days,
      "timezone": instance_zone::current(),
      "start_date": window.start_date.to_string(),
      "end_date_exclusive": window.end_date.to_string(),
      "last_date": window.last_date.to_string(),
      "start_utc": window.start_utc(),
      "end_utc": window.end_utc(),
      "lookback_start_utc": window.lookback_utc(),
    },
    "totals": analysis.totals,
    "scheduled": analysis.scheduled,
    "patterns": analysis.patterns,
    "rates": analysis.rates,
    "guardrails": analysis.guardrails,
  });
  snapshot[SCHEMA_VERSION_FIELD] = json!(1);
  if let Some(diff) = baseline_diff {
    snapshot["baseline_diff"] = diff;
  }
  Ok(snapshot)
}

fn compare(
  baseline: &Value,
  current_rates: &Value,
  current_guardrails: &Value,
) -> anyhow::Result<Value> {
  if baseline[SCHEMA_VERSION_FIELD].as_u64() != Some(1) {
    bail!("baseline {SCHEMA_VERSION_FIELD} must be 1");
  }
  let baseline_rates = baseline["rates"].as_object().context("baseline has no rates object")?;
  let baseline_guardrails =
    baseline["guardrails"].as_object().context("baseline has no guardrails object")?;
  let current_rate_map = current_rates.as_object().context("current rates are not an object")?;
  let current_guardrail_map =
    current_guardrails.as_object().context("current guardrails are not an object")?;
  let mut rates = Map::new();
  for (name, current) in current_rate_map {
    let old = baseline_rates.get(name).with_context(|| format!("baseline has no rate {name}"))?;
    let baseline_value = optional_number(
      old.get("value").with_context(|| format!("baseline rate {name} has no value"))?,
      &format!("baseline rate {name}"),
    )?;
    let current_value = optional_number(
      current.get("value").with_context(|| format!("current rate {name} has no value"))?,
      &format!("current rate {name}"),
    )?;
    let old_daily = daily_values(old, name)?;
    let new_daily = daily_values(current, name)?;
    let old_min = old_daily.iter().copied().reduce(f64::min);
    let old_max = old_daily.iter().copied().reduce(f64::max);
    let new_min = new_daily.iter().copied().reduce(f64::min);
    let new_max = new_daily.iter().copied().reduce(f64::max);
    let old_half_range = old_min.zip(old_max).map(|(minimum, maximum)| (maximum - minimum) / 2.0);
    let new_half_range = new_min.zip(new_max).map(|(minimum, maximum)| (maximum - minimum) / 2.0);
    // The threshold is the wider of the two daily half-ranges, so one noisy side cannot hide a shift.
    let spread_threshold = old_half_range.zip(new_half_range).map(|(old, new)| old.max(new));
    let delta = current_value.zip(baseline_value).map(|(new, old)| new - old);
    let delta_pct = delta
      .zip(baseline_value)
      .and_then(|(change, old)| (old != 0.0).then_some(change / old * 100.0));
    let beyond_spread = match (delta, spread_threshold) {
      (Some(change), Some(threshold)) => Some(change.abs() > threshold),
      _ => None,
    };
    rates.insert(
      name.clone(),
      json!({
        "baseline_value": baseline_value,
        "current_value": current_value,
        "delta": delta,
        "delta_pct": delta_pct,
        "baseline_daily_min": old_min,
        "baseline_daily_max": old_max,
        "current_daily_min": new_min,
        "current_daily_max": new_max,
        "spread_threshold": spread_threshold,
        "beyond_spread": beyond_spread,
      }),
    );
  }
  let mut guardrails = Map::new();
  for (name, current) in current_guardrail_map {
    let old =
      baseline_guardrails.get(name).with_context(|| format!("baseline has no guardrail {name}"))?;
    let baseline_value = optional_number(old, &format!("baseline guardrail {name}"))?;
    let current_value = optional_number(current, &format!("current guardrail {name}"))?;
    let delta = current_value.zip(baseline_value).map(|(new, old)| new - old);
    guardrails.insert(
      name.clone(),
      json!({
        "baseline": baseline_value,
        "current": current_value,
        "delta": delta,
        "regression": delta.is_some_and(|change| change > 0.0),
      }),
    );
  }
  Ok(json!({"rates": rates, "guardrails": guardrails}))
}

fn optional_number(value: &Value, context: &str) -> anyhow::Result<Option<f64>> {
  if value.is_null() {
    return Ok(None);
  }
  value.as_f64().map(Some).with_context(|| format!("{context} value is not numeric"))
}

fn daily_values(rate: &Value, name: &str) -> anyhow::Result<Vec<f64>> {
  let daily = rate
    .get("daily")
    .and_then(Value::as_array)
    .with_context(|| format!("rate {name} has no daily series"))?;
  daily
    .iter()
    .map(|day| {
      let value =
        day.get("value").with_context(|| format!("rate {name} daily entry has no value"))?;
      if value.is_null() {
        return Ok(None);
      }
      value.as_f64().map(Some).with_context(|| format!("rate {name} daily value is not numeric"))
    })
    .collect::<anyhow::Result<Vec<_>>>()
    .map(|values| values.into_iter().flatten().collect())
}

pub(crate) fn markdown(snapshot: &Value) -> anyhow::Result<String> {
  if snapshot[SCHEMA_VERSION_FIELD].as_u64() != Some(1) {
    bail!("scan snapshot {SCHEMA_VERSION_FIELD} must be 1");
  }
  let window = &snapshot["window"];
  let totals = &snapshot["totals"];
  let patterns =
    snapshot["patterns"].as_object().context("scan snapshot has no patterns object")?;
  let rates = snapshot["rates"].as_object().context("scan snapshot has no rates object")?;
  let guardrails =
    snapshot["guardrails"].as_object().context("scan snapshot has no guardrails object")?;
  let mut lines = vec![
    format!(
      "# Usage scan: {} through {}",
      window["start_date"].as_str().unwrap_or(""),
      window["last_date"].as_str().unwrap_or("")
    ),
    String::new(),
    "## Totals".to_string(),
    format!(
      "- Spend: USD {} list across {} calls and {} runs.",
      usd_text(number(&totals["list_usd"])),
      integer(&totals["calls"]),
      integer(&totals["runs"])
    ),
    format!(
      "- Unattributed: USD {} ({:.2}% of spend).",
      usd_text(number(&totals["unattributed_usd"])),
      number(&totals["unattributed_share_pct"])
    ),
    format!(
      "- Daily list USD: min {}, median {}, max {}, max/min {}.",
      usd_text(number(&totals["daily_min_usd"])),
      usd_text(number(&totals["daily_median_usd"])),
      usd_text(number(&totals["daily_max_usd"])),
      optional_display(&totals["daily_max_min_ratio"])
    ),
  ];
  for (kind, value) in
    totals["token_kind_usd"].as_object().context("totals have no token_kind_usd object")?
  {
    lines.push(format!("- {kind}: USD {}.", usd_text(number(value))));
  }
  lines.push(format!("- Top models: {}.", top_names(&totals["top_models"], "name", 5)));
  lines.push(format!("- Top roles: {}.", top_names(&totals["top_roles"], "name", 5)));
  if let Some(caller_cost) = totals.get("calling_session_7d_usd") {
    lines
      .push(format!("- Calling session and descendants: USD {}.", usd_text(number(caller_cost))));
  }
  let gemini = serde_json::from_value::<GeminiTotals>(totals["gemini"].clone())
    .context("scan snapshot has no totals.gemini block")?;
  lines.extend(gemini::markdown_lines(&gemini));
  lines.extend([String::new(), "## Waste Patterns".to_string()]);
  lines.push(
    "F excludes E costs. Setting or cancelling a trigger counts as an outward action \
     unless only scheduled triggers started the turn."
      .to_string(),
  );
  for (id, pattern) in patterns {
    let cost = number(&pattern["list_usd"]);
    if cost == 0.0 && integer(&pattern["count"]) == 0 {
      continue;
    }
    let usd = usd_text(cost);
    lines.push(format!(
      "- {id}: {} events, USD {usd} ({:.2}% spend); top sessions: {}.",
      integer(&pattern["count"]),
      number(&pattern["share_pct"]),
      session_names(&pattern["sessions"], 3)
    ));
  }
  lines.extend([String::new(), "## Per-Event Rates vs Baseline".to_string()]);
  let baseline_diff = snapshot.get("baseline_diff").and_then(|value| value.get("rates"));
  for (id, rate) in rates {
    let current = optional_display(&rate["value"]);
    if let Some(diff) = baseline_diff.and_then(|value| value.get(id)) {
      let spread =
        diff["beyond_spread"].as_bool().map_or("", |flag| if flag { " beyond spread" } else { "" });
      lines.push(format!(
        "- {id}: {current}; baseline {}, delta {} ({}%), daily baseline {}..{}{}.",
        optional_display(&diff["baseline_value"]),
        optional_display(&diff["delta"]),
        optional_display(&diff["delta_pct"]),
        optional_display(&diff["baseline_daily_min"]),
        optional_display(&diff["baseline_daily_max"]),
        spread
      ));
    } else {
      lines.push(format!("- {id}: {current}."));
    }
  }
  lines.extend([String::new(), "## Rework & Regression Guardrails".to_string()]);
  for (name, value) in guardrails {
    lines.push(format!("- {name}: {}.", optional_display(value)));
  }
  if let Some(diff) = snapshot
    .get("baseline_diff")
    .and_then(|value| value.get("guardrails"))
    .and_then(Value::as_object)
  {
    for (name, value) in diff {
      if value["regression"].as_bool() == Some(true) {
        lines.push(format!(
          "- Regression: {name} increased by {}.",
          optional_display(&value["delta"])
        ));
      }
    }
  }
  lines.extend([String::new(), "## Stop-Condition Inputs".to_string()]);
  let total = number(&totals["list_usd"]);
  let material = patterns
    .iter()
    .filter(|(_, pattern)| total > 0.0 && number(&pattern["list_usd"]) / total >= 0.01)
    .map(|(id, pattern)| format!("{id} {:.2}%", number(&pattern["share_pct"])))
    .collect::<Vec<_>>();
  lines.push(format!(
    "- Patterns at or above 1% of spend: {}.",
    if material.is_empty() { "none".to_string() } else { material.join(", ") }
  ));
  if let Some(calling_session_cost) = totals.get("calling_session_7d_usd") {
    lines.push(format!("- Calling-session cost: USD {}.", usd_text(number(calling_session_cost))));
  }
  lines.push(format!(
    "- Guardrail regressions: {}.",
    snapshot
      .get("baseline_diff")
      .and_then(|value| value.get("guardrails"))
      .and_then(Value::as_object)
      .map(|values| {
        values
          .iter()
          .filter(|(_, value)| value["regression"].as_bool() == Some(true))
          .map(|(name, _)| name.as_str())
          .collect::<Vec<_>>()
          .join(", ")
      })
      .filter(|value| !value.is_empty())
      .unwrap_or_else(|| "none recorded".to_string())
  ));
  scheduled_table(&mut lines, &snapshot["scheduled"]);
  if lines.len() > 110 {
    bail!("scan Markdown summary has {} lines; the limit is 110", lines.len());
  }
  Ok(lines.join("\n") + "\n")
}

fn scheduled_table(lines: &mut Vec<String>, scheduled: &Value) {
  let Some(rows) = scheduled.as_array() else { return };
  lines.extend([
    String::new(),
    "## Scheduled jobs and watches".into(),
    String::new(),
    "| Session | Kind | Job | Turns | Quiet turns | Turn USD | Worker USD | Quiet USD (F) |".into(),
    "|---|---|---|---:|---:|---:|---:|---:|".into(),
  ]);
  let (shown, rest) = rows.split_at(rows.len().min(20));
  for row in shown {
    let cell = |key: &str| {
      row[key].as_str().unwrap_or_default().replace('|', "\\|").replace(['\r', '\n'], " ")
    };
    lines.push(format!(
      "| {} | {} | {} | {} | {} | {} | {} | {} |",
      cell("session"),
      cell("kind"),
      cell("job_name"),
      integer(&row["turns"]),
      integer(&row["quiet_turns"]),
      usd_text(number(&row["turn_usd"])),
      usd_text(number(&row["worker_usd"])),
      usd_text(number(&row["quiet_usd"]))
    ));
  }
  if !rest.is_empty() {
    let sum = |key: &str| usd_text(rest.iter().map(|row| number(&row[key])).sum());
    lines.push(format!(
      "| {} other rows | | | | | {} | {} | {} |",
      rest.len(),
      sum("turn_usd"),
      sum("worker_usd"),
      sum("quiet_usd")
    ));
  }
}

fn number(value: &Value) -> f64 {
  value.as_f64().unwrap_or(0.0)
}

/// Formats a USD amount to four decimals. Values that round to zero print as `0.0000`, never
/// `-0.0000`.
fn usd_text(value: f64) -> String {
  let rounded = (value * 10_000.0).round() / 10_000.0;
  format!("{:.4}", if rounded == 0.0 { 0.0 } else { rounded })
}

fn integer(value: &Value) -> usize {
  value.as_u64().unwrap_or(0) as usize
}

fn optional_display(value: &Value) -> String {
  value.as_f64().map_or("n/a".to_string(), |number| format!("{number:.4}"))
}

fn top_names(values: &Value, field: &str, count: usize) -> String {
  values
    .as_array()
    .into_iter()
    .flatten()
    .take(count)
    .filter_map(|value| value[field].as_str())
    .collect::<Vec<_>>()
    .join(", ")
}

fn session_names(values: &Value, count: usize) -> String {
  values
    .as_array()
    .into_iter()
    .flatten()
    .take(count)
    .filter_map(|value| {
      let session = value["session"].as_str()?;
      let prefix = session.chars().take(8).collect::<String>();
      Some(format!("{} (USD {})", prefix, usd_text(number(&value["usd"]))))
    })
    .collect::<Vec<_>>()
    .join(", ")
}

pub(crate) fn totals_json(
  calls: &[UsageCall],
  data: &ExtractedData,
  window: &Window,
  caller_session_id: Option<&str>,
  gemini_daily_alert_usd: Option<f64>,
) -> anyhow::Result<Value> {
  let in_window = calls.iter().filter(|call| call.is_in_window(window)).collect::<Vec<_>>();
  let mut models = BTreeMap::<String, f64>::new();
  let mut roles = BTreeMap::<String, f64>::new();
  let mut daily = window.dates.iter().map(|date| (date.clone(), 0.0)).collect::<BTreeMap<_, _>>();
  let mut token_kind = BTreeMap::<String, f64>::from([
    (SNAPSHOT_CACHE_READ_TOKENS.to_string(), 0.0),
    (SNAPSHOT_CACHE_WRITE_TOKENS.to_string(), 0.0),
    ("output".to_string(), 0.0),
    ("fresh".to_string(), 0.0),
  ]);
  let mut session_costs = BTreeMap::<String, f64>::new();
  let mut list_usd = 0.0;
  let mut unattributed_usd = 0.0;
  let mut unpriced_calls = 0usize;
  let mut unsplit_input_tokens = 0.0;
  for call in &in_window {
    let cost = call.usd();
    list_usd += cost;
    unpriced_calls += usize::from(!call.priced);
    unsplit_input_tokens += call.in_unsplit;
    *models.entry(call.model.clone()).or_default() += cost;
    *roles.entry(call.role.clone()).or_default() += cost;
    *daily.entry(call.day.clone()).or_default() += cost;
    *token_kind.get_mut("fresh").expect("fresh total exists") += call.parts.fresh;
    *token_kind.get_mut(SNAPSHOT_CACHE_READ_TOKENS).expect("cache-read total exists") +=
      call.parts.cache_read;
    *token_kind.get_mut(SNAPSHOT_CACHE_WRITE_TOKENS).expect("cache-write total exists") +=
      call.parts.cache_write;
    *token_kind.get_mut("output").expect("output total exists") += call.parts.output;
    if call.run_id.is_none() {
      unattributed_usd += cost;
    }
    if let Some(session_id) = &call.session_id {
      *session_costs.entry(session_id.clone()).or_default() += cost;
    }
  }
  let daily_values = daily.values().copied().collect::<Vec<_>>();
  let daily_min = daily_values.iter().copied().reduce(f64::min).unwrap_or(0.0);
  let daily_max = daily_values.iter().copied().reduce(f64::max).unwrap_or(0.0);
  let daily_median = median(&daily_values);
  let run_count = data.runs.values().filter(|run| run_in_window(run, window)).count();
  let gemini =
    serde_json::to_value(gemini::totals(&in_window, &window.dates, gemini_daily_alert_usd))?;
  let mut totals = json!({
    "gemini": gemini,
    "list_usd": list_usd,
    "calls": in_window.len(),
    "runs": run_count,
    "unattributed_usd": unattributed_usd,
    "unattributed_share_pct": percentage(unattributed_usd, list_usd),
    "unpriced_calls": unpriced_calls,
    "unsplit_input_tokens": unsplit_input_tokens,
    "token_kind_usd": token_kind,
    "top_models": top_costs(models, 10),
    "top_roles": top_costs(roles, 10),
    "daily": daily.iter().map(|(date, usd)| json!({"date": date, "list_usd": usd})).collect::<Vec<_>>(),
    "daily_min_usd": daily_min,
    "daily_median_usd": daily_median,
    "daily_max_usd": daily_max,
    "daily_max_min_ratio": if daily_min > 0.0 { Some(daily_max / daily_min) } else { None },
  });
  if let Some(caller) = caller_session_id {
    let mut descendants = BTreeSet::from([caller.to_string()]);
    loop {
      let prior_count = descendants.len();
      for session in data.sessions.values() {
        if session.parent_id.as_ref().is_some_and(|parent| descendants.contains(parent)) {
          descendants.insert(session.id.clone());
        }
      }
      if descendants.len() == prior_count {
        break;
      }
    }
    // An empty fold starts at +0.0; `Sum` over an empty f64 iterator yields -0.0.
    let cost = session_costs
      .iter()
      .filter(|(session, _)| descendants.contains(*session))
      .fold(0.0, |total, (_, cost)| total + cost);
    totals["calling_session_7d_usd"] = json!(cost);
  }
  Ok(totals)
}

fn top_costs(costs: BTreeMap<String, f64>, limit: usize) -> Vec<Value> {
  let mut costs = costs.into_iter().collect::<Vec<_>>();
  costs.sort_by(|left, right| right.1.total_cmp(&left.1));
  costs.into_iter().take(limit).map(|(name, usd)| json!({"name": name, "list_usd": usd})).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn baseline_flags_rate_changes_larger_than_daily_spread() {
    let baseline = json!({
      "schema_version": 1,
      "rates": {"E": {"value": 2.0, "daily": [{"value": 1.0}, {"value": 3.0}]}},
      "guardrails": {"error_runs": 0}
    });
    let current_rates = json!({"E": {"value": 5.0, "daily": [{"value": 5.0}]}});
    let diff = compare(&baseline, &current_rates, &json!({"error_runs": 1}))
      .expect("baseline comparison succeeds");
    assert_eq!(diff["rates"]["E"]["delta"], 3.0);
    assert_eq!(diff["rates"]["E"]["baseline_daily_min"], 1.0);
    assert_eq!(diff["rates"]["E"]["baseline_daily_max"], 3.0);
    assert_eq!(diff["rates"]["E"]["beyond_spread"], true);
    assert_eq!(diff["guardrails"]["error_runs"]["regression"], true);
  }

  #[test]
  fn usd_text_never_prints_negative_zero() {
    assert_eq!(usd_text(-0.0), "0.0000");
    assert_eq!(usd_text(-0.00001), "0.0000");
    assert_eq!(usd_text(0.0), "0.0000");
    assert_eq!(usd_text(12.345_67), "12.3457");
  }

  #[test]
  fn markdown_summary_stays_under_the_line_limit() {
    let mut patterns = Map::new();
    let mut rates = Map::new();
    let mut guardrails = Map::new();
    for name in ["E", "D", "D1", "H", "G", "F", "P", "Q", "C", "K", "L", "M"] {
      patterns.insert(
        name.to_string(),
        json!({"count": 1, "list_usd": 0.01, "share_pct": 1.0, "sessions": []}),
      );
    }
    for name in ["E", "C", "D1", "D", "F", "G", "H"] {
      rates.insert(name.to_string(), json!({"value": 1.0, "daily": []}));
    }
    for name in [
      "error_runs",
      "error_run_pct",
      "retry_runs",
      "retry_run_pct",
      "review_rounds_per_impl",
      "compactions",
    ] {
      guardrails.insert(name.to_string(), json!(0));
    }
    let mut snapshot = json!({
      "schema_version": 1,
      "window": {"start_date": "2026-01-01", "last_date": "2026-01-07"},
      "totals": {
        "list_usd": 1.0, "calls": 10, "runs": 4, "unattributed_usd": 0.0, "unattributed_share_pct": 0.0,
        "daily_min_usd": 0.0, "daily_median_usd": 0.1, "daily_max_usd": 0.2, "daily_max_min_ratio": null,
        "token_kind_usd": {"cache_read": 0.0, "cache_write": 0.0, "output": 0.0, "fresh": 0.0},
        "top_models": [], "top_roles": []
      },
      "scheduled": vec![json!({}); 21],
      "patterns": patterns,
      "rates": rates,
      "guardrails": guardrails
    });
    snapshot["totals"]["gemini"] =
      json!(gemini::totals(&[], &["2026-01-01".to_string()], Some(100.0)));
    let rendered = markdown(&snapshot).expect("summary renders");
    assert!(rendered.lines().count() <= 110);
  }
}
