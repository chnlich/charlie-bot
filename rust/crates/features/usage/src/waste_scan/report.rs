use std::collections::BTreeMap;

use anyhow::{Context, bail};
use charliebot_services::usage::{SNAPSHOT_CACHE_READ_TOKENS, SNAPSHOT_CACHE_WRITE_TOKENS};
use charliebot_store::metadata::SCHEMA_VERSION_FIELD;
use serde_json::{Map, Value, json};

use super::gemini::{self, GeminiTotals};
use super::types::{
  CostParts, ExtractedData, UsageCall, Window, costs_by, median, percentage, ratio, run_in_window,
};

/// The change of each rate and guardrail since `baseline`, an earlier scan's snapshot.
pub(crate) fn compare(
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
  let mut rates = Map::new();
  for (name, current) in entries(current_rates) {
    // A rate's metric text changes with what it measures. A baseline without the worker figures also divided its D and
    // H rates by the calls of all runs.
    let group_rate = matches!(name.as_str(), "D" | "D_worker" | "H" | "H_worker");
    if group_rate && !baseline_rates.contains_key(&format!("{}_worker", &name[..1]))
      || baseline_rates.get(name).is_some_and(|old| old["metric"] != current["metric"])
    {
      let current_value = &current["value"];
      rates.insert(name.clone(), json!({"current_value": current_value, "comparable": false}));
      continue;
    }
    let old = baseline_rates.get(name).with_context(|| format!("baseline has no rate {name}"))?;
    let (baseline_value, old_min, old_max) = rate_values(old, name, "baseline")?;
    let (current_value, new_min, new_max) = rate_values(current, name, "current")?;
    let half_range = |min: Option<f64>, max: Option<f64>| Some((max? - min?) / 2.0);
    // The threshold is the wider of the two daily half-ranges, so one noisy side cannot hide a shift.
    let spread_threshold =
      half_range(old_min, old_max).zip(half_range(new_min, new_max)).map(|(old, new)| old.max(new));
    let delta = current_value.zip(baseline_value).map(|(new, old)| new - old);
    let delta_pct =
      delta.zip(baseline_value.filter(|old| *old != 0.0)).map(|(change, old)| change / old * 100.0);
    let beyond_spread =
      delta.zip(spread_threshold).map(|(change, threshold)| change.abs() > threshold);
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
  for (name, current) in entries(current_guardrails) {
    let old =
      baseline_guardrails.get(name).with_context(|| format!("baseline has no guardrail {name}"))?;
    let baseline_value = optional_number(old, &format!("baseline guardrail {name}"))?;
    let current_value = current.as_f64();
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

/// A rate's value and its least and greatest daily value. A value is null where the scan had no denominator.
fn rate_values(
  rate: &Value,
  name: &str,
  side: &str,
) -> anyhow::Result<(Option<f64>, Option<f64>, Option<f64>)> {
  let value = rate.get("value").with_context(|| format!("{side} rate {name} has no value"))?;
  let value = optional_number(value, &format!("{side} rate {name}"))?;
  let mut daily = Vec::new();
  for day in rate["daily"].as_array().with_context(|| format!("rate {name} has no daily series"))? {
    let value =
      day.get("value").with_context(|| format!("rate {name} daily entry has no value"))?;
    daily.extend(optional_number(value, &format!("rate {name} daily"))?);
  }
  let (min, max) = (daily.iter().copied().reduce(f64::min), daily.into_iter().reduce(f64::max));
  Ok((value, min, max))
}

fn optional_number(value: &Value, context: &str) -> anyhow::Result<Option<f64>> {
  if value.is_null() {
    return Ok(None);
  }
  value.as_f64().map(Some).with_context(|| format!("{context} value is not numeric"))
}

/// The summary of a snapshot that `analyze` built, at most 110 lines.
pub(crate) fn markdown(snapshot: &Value) -> anyhow::Result<String> {
  let window = &snapshot["window"];
  let totals = &snapshot["totals"];
  let usd = |value: &Value| usd_text(number(value));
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
      usd(&totals["list_usd"]),
      integer(&totals["calls"]),
      integer(&totals["runs"])
    ),
    format!(
      "- Unattributed: USD {} ({:.2}% of spend).",
      usd(&totals["unattributed_usd"]),
      number(&totals["unattributed_share_pct"])
    ),
    format!(
      "- Daily list USD: min {}, median {}, max {}, max/min {}.",
      usd(&totals["daily_min_usd"]),
      usd(&totals["daily_median_usd"]),
      usd(&totals["daily_max_usd"]),
      optional_display(&totals["daily_max_min_ratio"])
    ),
  ];
  for (kind, value) in entries(&totals["token_kind_usd"]) {
    lines.push(format!("- {kind}: USD {}.", usd(value)));
  }
  let name = |row: &Value| row["name"].as_str().map(str::to_string);
  lines.push(format!("- Top models: {}.", joined(&totals["top_models"], 5, name)));
  lines.push(format!("- Top roles: {}.", joined(&totals["top_roles"], 5, name)));
  let caller_cost = totals["calling_session_7d_usd"].as_f64().map(usd_text);
  if let Some(cost) = &caller_cost {
    lines.push(format!("- Calling session and descendants: USD {cost}."));
  }
  let gemini = serde_json::from_value::<GeminiTotals>(totals["gemini"].clone())
    .context("scan snapshot has no totals.gemini block")?;
  lines.extend(gemini::markdown_lines(&gemini));
  lines.extend([String::new(), "## Waste Patterns".to_string()]);
  lines.push(
    "F deducts the five-minute rewrite premium. The extra cost of one-hour writes can also appear in E. \
     Setting or cancelling a trigger counts as an outward action \
     unless only scheduled triggers started the turn. D and H count managers; D_worker and \
     H_worker count workers."
      .to_string(),
  );
  let session = |row: &Value| {
    let prefix = row["session"].as_str()?.chars().take(8).collect::<String>();
    Some(format!("{prefix} (USD {})", usd(&row["usd"])))
  };
  for (id, pattern) in entries(&snapshot["patterns"]) {
    let count = integer(&pattern["count"]);
    if count > 0 {
      lines.push(format!(
        "- {id}: {count} events, USD {} ({:.2}% spend); top sessions: {}.",
        usd(&pattern["list_usd"]),
        number(&pattern["share_pct"]),
        joined(&pattern["sessions"], 3, session)
      ));
    }
  }
  lines.extend([String::new(), "## Per-Event Rates vs Baseline".to_string()]);
  for (id, rate) in entries(&snapshot["rates"]) {
    let current = optional_display(&rate["value"]);
    let diff = &snapshot["baseline_diff"]["rates"][id];
    if diff.is_null() {
      lines.push(format!("- {id}: {current}."));
      continue;
    }
    if diff["comparable"] == false {
      lines.push(format!("- {id}: {current}; no comparable baseline."));
      continue;
    }
    lines.push(format!(
      "- {id}: {current}; baseline {}, delta {} ({}%), daily baseline {}..{}{}.",
      optional_display(&diff["baseline_value"]),
      optional_display(&diff["delta"]),
      optional_display(&diff["delta_pct"]),
      optional_display(&diff["baseline_daily_min"]),
      optional_display(&diff["baseline_daily_max"]),
      if diff["beyond_spread"] == true { " beyond spread" } else { "" }
    ));
  }
  lines.extend([String::new(), "## Rework & Regression Guardrails".to_string()]);
  for (name, value) in entries(&snapshot["guardrails"]) {
    lines.push(format!("- {name}: {}.", optional_display(value)));
  }
  let mut regressions = Vec::new();
  for (name, value) in entries(&snapshot["baseline_diff"]["guardrails"]) {
    if value["regression"] == true {
      let delta = optional_display(&value["delta"]);
      lines.push(format!("- Regression: {name} increased by {delta}."));
      regressions.push(name.as_str());
    }
  }
  lines.extend([String::new(), "## Stop-Condition Inputs".to_string()]);
  let total = number(&totals["list_usd"]);
  let material = entries(&snapshot["patterns"])
    .filter(|(_, pattern)| total > 0.0 && number(&pattern["list_usd"]) / total >= 0.01)
    .map(|(id, pattern)| format!("{id} {:.2}%", number(&pattern["share_pct"])))
    .collect::<Vec<_>>();
  let material = if material.is_empty() { "none".to_string() } else { material.join(", ") };
  lines.push(format!("- Patterns at or above 1% of spend: {material}."));
  if let Some(cost) = &caller_cost {
    lines.push(format!("- Calling-session cost: USD {cost}."));
  }
  let regressions =
    if regressions.is_empty() { "none recorded".to_string() } else { regressions.join(", ") };
  lines.push(format!("- Guardrail regressions: {regressions}."));
  scheduled_table(&mut lines, &snapshot["scheduled"]);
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

/// The entries of a JSON object, none for any other value.
fn entries(value: &Value) -> impl Iterator<Item = (&String, &Value)> {
  value.as_object().into_iter().flatten()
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

/// The text of the first `count` rows, separated by commas.
fn joined(rows: &Value, count: usize, text: impl Fn(&Value) -> Option<String>) -> String {
  let rows = rows.as_array().into_iter().flatten().take(count);
  rows.filter_map(text).collect::<Vec<_>>().join(", ")
}

/// The `totals` block of the snapshot, from the window's `calls`.
pub(crate) fn totals_json(
  calls: &[&UsageCall],
  data: &ExtractedData,
  window: &Window,
  caller_session_id: Option<&str>,
  gemini_daily_alert_usd: Option<f64>,
) -> anyhow::Result<Value> {
  let mut parts = CostParts::default();
  let mut list_usd = 0.0;
  let mut unattributed_usd = 0.0;
  let mut unsplit_input_tokens = 0.0;
  for call in calls {
    list_usd += call.usd();
    unsplit_input_tokens += call.in_unsplit;
    parts.fresh += call.parts.fresh;
    parts.cache_read += call.parts.cache_read;
    parts.cache_write += call.parts.cache_write;
    parts.output += call.parts.output;
    if call.run_id.is_none() {
      unattributed_usd += call.usd();
    }
  }
  let costs = costs_by(calls, |call| Some(&call.day));
  let daily = window
    .dates
    .iter()
    .map(|date| costs.get(date.as_str()).copied().unwrap_or(0.0))
    .collect::<Vec<_>>();
  let daily_min = daily.iter().copied().reduce(f64::min).unwrap_or(0.0);
  let daily_max = daily.iter().copied().reduce(f64::max).unwrap_or(0.0);
  let mut totals = json!({
    "gemini": gemini::totals(calls, &window.dates, gemini_daily_alert_usd),
    "list_usd": list_usd,
    "calls": calls.len(),
    "runs": data.runs.values().filter(|run| run_in_window(run, window)).count(),
    "unattributed_usd": unattributed_usd,
    "unattributed_share_pct": percentage(unattributed_usd, list_usd),
    "unpriced_calls": calls.iter().filter(|call| !call.priced).count(),
    "unsplit_input_tokens": unsplit_input_tokens,
    "token_kind_usd": {
      (SNAPSHOT_CACHE_READ_TOKENS): parts.cache_read,
      (SNAPSHOT_CACHE_WRITE_TOKENS): parts.cache_write,
      "fresh": parts.fresh,
      "output": parts.output,
    },
    "top_models": top_costs(costs_by(calls, |call| Some(&call.model))),
    "top_roles": top_costs(costs_by(calls, |call| Some(&call.role))),
    "daily": window.dates.iter().zip(&daily)
      .map(|(date, usd)| json!({"date": date, "list_usd": usd})).collect::<Vec<_>>(),
    "daily_min_usd": daily_min,
    "daily_median_usd": median(&daily),
    "daily_max_usd": daily_max,
    "daily_max_min_ratio": ratio(daily_max, daily_min),
  });
  if let Some(caller) = caller_session_id {
    let called = |id: &str| {
      std::iter::successors(Some(id), |id| data.sessions.get(*id)?.parent_id.as_deref())
        .any(|id| id == caller)
    };
    // An empty fold starts at +0.0; `Sum` over an empty f64 iterator yields -0.0.
    let cost = costs_by(calls, |call| call.session_id.as_deref())
      .iter()
      .filter(|(session, _)| called(session))
      .fold(0.0, |total, (_, cost)| total + cost);
    totals["calling_session_7d_usd"] = json!(cost);
  }
  Ok(totals)
}

fn top_costs(costs: BTreeMap<&str, f64>) -> Vec<Value> {
  let mut costs = costs.into_iter().collect::<Vec<_>>();
  costs.sort_by(|left, right| right.1.total_cmp(&left.1));
  costs.into_iter().take(10).map(|(name, usd)| json!({"name": name, "list_usd": usd})).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn usd_text_never_prints_negative_zero() {
    assert_eq!(usd_text(-0.0), "0.0000");
    assert_eq!(usd_text(-0.00001), "0.0000");
    assert_eq!(usd_text(0.0), "0.0000");
    assert_eq!(usd_text(12.345_67), "12.3457");
  }

  #[test]
  fn the_longest_markdown_summary_stays_under_the_line_limit() {
    let object = |names: &str, value: Value| -> Value {
      names.split(' ').map(|name| (name.to_string(), value.clone())).collect::<Map<_, _>>().into()
    };
    let guardrails = "error_runs error_run_pct retry_runs retry_run_pct review_rounds compactions";
    let snapshot = json!({
      "totals": {
        "token_kind_usd": object("cache_read cache_write output fresh", json!(1.0)),
        "calling_session_7d_usd": 1.0,
        "gemini": gemini::totals(&[], &["2026-01-01".to_string()], Some(100.0)),
      },
      "patterns": object("E D D_worker D1 H H_worker G F P Q C K L M", json!({"count": 1})),
      "rates": object("E C D1 D D_worker F G H H_worker", json!({"value": 1.0})),
      "guardrails": object(guardrails, json!(1)),
      "baseline_diff": {"guardrails": object(guardrails, json!({"regression": true}))},
      "scheduled": vec![json!({}); 60],
    });
    let lines = markdown(&snapshot).expect("the summary renders").lines().count();
    assert!((80..=110).contains(&lines), "{lines} lines");
  }
}
