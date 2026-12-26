use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Context;
use charliebot_core::list_price::TokenCounts;
use charliebot_core::run_kind::RunKind;
use charliebot_store::metadata::{TaskProfile, TaskType};
use jiff::Timestamp;
use serde_json::{Map, Value, json};

use super::report::totals_json;
use super::run_logs::{RunLogSummary, ToolClass, ToolResult, ToolUse};
use super::scheduled::Table;
use super::types::{
  Analysis, ExtractedData, RunMeta, UsageCall, Window, median, percentage, price_parts, ratio,
  ratio_value, run_in_window,
};

const TOKENS_PER_TOOL_CHARACTER: f64 = 0.541;
const TOKENS_PER_LAUNCH_CHARACTER: f64 = 0.4;
const CONTINUING_PROMPT_TOKENS: f64 = 49_000.0;
const MAX_NEW_PROMPT_TOKENS: f64 = 80_000.0;

#[derive(Clone)]
struct ObservedCall {
  id: String,
  run_id: String,
  session_id: String,
  model: String,
  kind: RunKind,
  timestamp: Timestamp,
  day: String,
  counts: TokenCounts,
  usd: f64,
  prompt_tokens: f64,
  native_key: String,
  subagent: bool,
  tools: Vec<ToolUse>,
  launch_prompt_chars: Option<usize>,
  prompt_snapshot_chars: Option<f64>,
  segment: usize,
}

#[derive(Clone)]
struct Example {
  session: String,
  run: String,
  usd: f64,
  detail: String,
}

#[derive(Default)]
struct PatternEvents {
  values: Vec<Example>,
}

impl PatternEvents {
  fn push(&mut self, session: &str, run: &str, usd: f64, detail: impl Into<String>) {
    self.values.push(Example {
      session: session.to_string(),
      run: run.to_string(),
      usd,
      detail: detail.into(),
    });
  }

  /// Folds from +0.0: `Sum` over an empty f64 iterator yields -0.0, which the JSON snapshot keeps.
  fn cost(&self) -> f64 {
    self.values.iter().fold(0.0, |total, event| total + event.usd)
  }

  fn count(&self) -> usize {
    self.values.len()
  }

  fn to_json(&self, total_usd: f64) -> Value {
    let cost = self.cost();
    let mut top = self.values.clone();
    top.sort_by(|left, right| right.usd.total_cmp(&left.usd));
    let top = top
      .into_iter()
      .take(5)
      .map(|event| {
        json!({
          "session": event.session,
          "run": event.run,
          "usd": event.usd,
          "count": 1,
          "detail": event.detail,
        })
      })
      .collect::<Vec<_>>();
    let mut sessions = BTreeMap::<String, (f64, usize)>::new();
    for event in &self.values {
      let entry = sessions.entry(event.session.clone()).or_default();
      entry.0 += event.usd;
      entry.1 += 1;
    }
    let mut sessions = sessions.into_iter().collect::<Vec<_>>();
    sessions.sort_by(|left, right| right.1.0.total_cmp(&left.1.0));
    let sessions = sessions
      .into_iter()
      .take(5)
      .map(|(session, (usd, count))| json!({"session": session, "usd": usd, "count": count}))
      .collect::<Vec<_>>();
    json!({
      "count": self.count(),
      "list_usd": cost,
      "share_pct": percentage(cost, total_usd),
      "sessions": sessions,
      "top": top,
    })
  }
}

#[derive(Clone, Copy, Default)]
struct DailyRate {
  numerator: f64,
  denominator: f64,
}

#[derive(Default)]
struct RateEvents {
  metric: &'static str,
  numerator: f64,
  denominator: f64,
  daily: BTreeMap<String, DailyRate>,
  samples: BTreeMap<String, Vec<f64>>,
}

impl RateEvents {
  fn ratio(metric: &'static str) -> Self {
    Self { metric, ..Self::default() }
  }

  fn add_ratio(&mut self, day: &str, numerator: f64, denominator: f64) {
    self.numerator += numerator;
    self.denominator += denominator;
    let daily = self.daily.entry(day.to_string()).or_default();
    daily.numerator += numerator;
    daily.denominator += denominator;
  }

  fn add_sample(&mut self, day: &str, value: f64) {
    self.numerator += value;
    self.denominator += 1.0;
    self.samples.entry(day.to_string()).or_default().push(value);
  }

  fn value(&self) -> Option<f64> {
    if !self.samples.is_empty() {
      return Some(median(
        &self.samples.values().flat_map(|values| values.iter().copied()).collect::<Vec<_>>(),
      ));
    }
    ratio_value(self.numerator, self.denominator, self.metric)
  }

  fn to_json(&self, dates: &[String]) -> Value {
    let daily = dates
      .iter()
      .map(|date| {
        if let Some(samples) = self.samples.get(date) {
          return json!({
            "date": date,
            "value": median(samples),
            "numerator": samples.iter().sum::<f64>(),
            "denominator": samples.len(),
          });
        }
        let values = self.daily.get(date).copied().unwrap_or_default();
        json!({
          "date": date,
          "value": ratio_value(values.numerator, values.denominator, self.metric),
          "numerator": values.numerator,
          "denominator": values.denominator,
        })
      })
      .collect::<Vec<_>>();
    json!({
      "metric": self.metric,
      "value": self.value(),
      "numerator": self.numerator,
      "denominator": self.denominator,
      "daily": daily,
    })
  }
}

#[derive(Clone, Copy, Default)]
struct ToolCarry {
  usd: f64,
  carried_calls: usize,
}

pub(crate) fn analyze(
  data: &ExtractedData,
  logs: &[RunLogSummary],
  window: &Window,
  caller_session_id: Option<&str>,
  gemini_daily_alert_usd: Option<f64>,
) -> anyhow::Result<Analysis> {
  let ledger_calls = data.calls.as_slice();
  let observed = observed_calls(data, logs, ledger_calls, window)?;
  let log_by_id = logs.iter().map(|log| (log.run_id.as_str(), log)).collect::<HashMap<_, _>>();
  let window_runs = data.runs.values().filter(|run| run_in_window(run, window)).collect::<Vec<_>>();
  let run_costs = costs_by_run(ledger_calls, window);
  let mut patterns = BTreeMap::<String, PatternEvents>::new();
  for id in ["E", "D", "D1", "H", "G", "F", "P", "Q", "C", "K", "L", "M"] {
    patterns.insert(id.to_string(), PatternEvents::default());
  }
  let mut rates = BTreeMap::<String, RateEvents>::from([
    ("E".to_string(), RateEvents::ratio("extra USD per >=1h resume")),
    ("C".to_string(), RateEvents::ratio("median new manager start-prompt tokens")),
    ("D1".to_string(), RateEvents::ratio("memo cost share in >50K-character contexts")),
    ("D".to_string(), RateEvents::ratio(">=10K tool outputs per 100 calls")),
    ("F".to_string(), RateEvents::ratio("no-action manager turns per manager turn")),
    ("G".to_string(), RateEvents::ratio("held status/reply retries per manager turn")),
    ("H".to_string(), RateEvents::ratio("polling calls per 100 calls")),
  ]);
  let mut e_cost_by_run = BTreeMap::<String, f64>::new();
  let mut compactions_by_native = HashMap::<String, Vec<Timestamp>>::new();
  let mut compaction_count = 0usize;
  for log in logs {
    let run = data.runs.get(&log.run_id).context("run-log summary has no run metadata")?;
    let times = compactions_by_native.entry(native_key_of(run)).or_default();
    for timestamp in &log.compactions {
      match timestamp.or(run.started_at) {
        Some(timestamp) => {
          if timestamp >= window.start && timestamp < window.end {
            compaction_count += 1;
          }
          times.push(timestamp);
        }
        None if run_in_window(run, window) => compaction_count += 1,
        None => {}
      }
    }
  }
  for times in compactions_by_native.values_mut() {
    times.sort();
  }
  let mut sequences = HashMap::<String, Vec<ObservedCall>>::new();
  for call in observed.iter().filter(|call| !call.subagent) {
    sequences.entry(call.native_key.clone()).or_default().push(call.clone());
  }
  for sequence in sequences.values_mut() {
    sequence
      .sort_by(|left, right| left.timestamp.cmp(&right.timestamp).then(left.id.cmp(&right.id)));
    if let Some(first) = sequence.first() {
      let compactions =
        compactions_by_native.get(&first.native_key).map(Vec::as_slice).unwrap_or(&[]);
      assign_segments(sequence, compactions);
      scan_sequence(sequence, window, &mut patterns, &mut rates, &mut e_cost_by_run);
    }
  }
  let by_run =
    observed.iter().fold(BTreeMap::<String, Vec<&ObservedCall>>::new(), |mut grouped, call| {
      grouped.entry(call.run_id.clone()).or_default().push(call);
      grouped
    });
  let mut scheduled = Table::default();
  for run in &window_runs {
    if run.kind != RunKind::ManagerTurn {
      continue;
    }
    let day = run_day(run, window)?;
    let run_calls = by_run.get(&run.id).map(Vec::as_slice).unwrap_or(&[]);
    let mut failed_submissions = HashSet::<ToolClass>::new();
    let mut retries = 0usize;
    for call in run_calls.iter().filter(|call| call.in_window(window)) {
      for tool in &call.tools {
        for family in &tool.classes {
          let label = match family {
            ToolClass::StatusSet => "status submission after a held or failed status result",
            ToolClass::ReplySet => "reply submission after a held or failed reply result",
            _ => continue,
          };
          if failed_submissions.contains(family) {
            retries += 1;
            patterns.get_mut("G").expect("G pattern exists").push(
              &call.session_id,
              &call.run_id,
              call.usd,
              label,
            );
          }
          let held_or_failed = tool.result.as_ref().is_some_and(is_held_or_failed);
          if held_or_failed {
            failed_submissions.insert(*family);
          } else if tool.result.is_some() {
            failed_submissions.remove(family);
          }
        }
      }
    }
    rates.get_mut("G").expect("G rate exists").add_ratio(&day, retries as f64, 1.0);
    let log = log_by_id.get(run.id.as_str());
    let schedule = log.and_then(|log| log.schedule);
    let outward_action = run_calls
      .iter()
      .flat_map(|call| &call.tools)
      .any(|tool| tool.action.is_outward(schedule.is_some()));
    let user_wake = log.is_some_and(|log| log.user_wake);
    let no_action = no_action_turn(user_wake, outward_action);
    rates.get_mut("F").expect("F rate exists").add_ratio(
      &day,
      if no_action { 1.0 } else { 0.0 },
      1.0,
    );
    let run_usd = run_costs.get(&run.id).copied().unwrap_or(0.0);
    let quiet_usd =
      no_action.then(|| (run_usd - e_cost_by_run.get(&run.id).copied().unwrap_or(0.0)).max(0.0));
    if let Some(kind) = schedule {
      scheduled.add(run, kind, run_usd, quiet_usd);
    }
    if let Some(adjusted_usd) = quiet_usd {
      patterns.get_mut("F").expect("F pattern exists").push(
        &run.session_id,
        &run.id,
        adjusted_usd,
        "manager wake without an outward action, excluding E",
      );
    }
  }
  for run in &window_runs {
    let cost = run_costs.get(&run.id).copied().unwrap_or(0.0);
    let errored = error_ended(
      run.exit_code,
      log_by_id.get(run.id.as_str()).is_some_and(|log| log.result_error),
    );
    if errored {
      patterns.get_mut("K").expect("K pattern exists").push(
        &run.session_id,
        &run.id,
        cost,
        "error-ended run",
      );
    }
    if retry_run(run.retry_of.as_deref()) {
      patterns.get_mut("L").expect("L pattern exists").push(
        &run.session_id,
        &run.id,
        cost,
        "retry run",
      );
    }
  }
  for call in observed.iter().filter(|call| call.in_window(window)) {
    if all_tool_results_error(&call.tools) {
      patterns.get_mut("M").expect("M pattern exists").push(
        &call.session_id,
        &call.run_id,
        call.usd,
        "every tool result in the call ended in an error",
      );
    }
  }
  set_call_denominators(&mut rates, ledger_calls, &window.dates);
  let error_runs = patterns.get("K").expect("K pattern exists").count();
  let retry_runs = patterns.get("L").expect("L pattern exists").count();
  let implementation_runs = window_runs
    .iter()
    .filter(|run| {
      run.kind == RunKind::Work
        && data.sessions.get(&run.session_id).and_then(|session| session.task_type.as_deref())
          == Some(TaskType::Implement.as_str())
    })
    .count();
  let review_runs =
    window_runs.iter().filter(|run| run.kind == RunKind::Review && run.review_of.is_some()).count();
  let guardrails = json!({
    "error_runs": error_runs,
    "error_run_pct": percentage(error_runs as f64, window_runs.len() as f64),
    "retry_runs": retry_runs,
    "retry_run_pct": percentage(retry_runs as f64, window_runs.len() as f64),
    "review_rounds_per_impl": ratio(review_runs as f64, implementation_runs as f64),
    "compactions": compaction_count,
  });
  let totals = totals_json(ledger_calls, data, window, caller_session_id, gemini_daily_alert_usd)?;
  let total_usd = totals["list_usd"].as_f64().unwrap_or(0.0);
  let pattern_json = patterns
    .iter()
    .map(|(id, events)| (id.clone(), events.to_json(total_usd)))
    .collect::<Map<_, _>>();
  let rate_json = rates
    .iter()
    .map(|(id, events)| (id.clone(), events.to_json(&window.dates)))
    .collect::<Map<_, _>>();
  Ok(Analysis {
    scheduled: serde_json::to_value(scheduled.rows(data, window))?,
    totals,
    patterns: Value::Object(pattern_json),
    rates: Value::Object(rate_json),
    guardrails,
  })
}

impl ObservedCall {
  fn in_window(&self, window: &Window) -> bool {
    self.timestamp >= window.start && self.timestamp < window.end
  }
}

fn set_call_denominators(
  rates: &mut BTreeMap<String, RateEvents>,
  calls: &[UsageCall],
  dates: &[String],
) {
  let daily_calls = daily_call_counts(calls, dates);
  for id in ["D", "H"] {
    let events = rates.get_mut(id).expect("call rate exists");
    let numerators = events
      .daily
      .iter()
      .map(|(day, value)| (day.clone(), value.numerator))
      .collect::<BTreeMap<_, _>>();
    events.daily.clear();
    events.numerator = 0.0;
    events.denominator = 0.0;
    for date in dates {
      let numerator = numerators.get(date).copied().unwrap_or(0.0);
      let denominator = daily_calls.get(date).copied().unwrap_or(0) as f64;
      events.daily.insert(date.clone(), DailyRate { numerator, denominator });
      events.numerator += numerator;
      events.denominator += denominator;
    }
  }
}

fn observed_calls(
  data: &ExtractedData,
  logs: &[RunLogSummary],
  ledger_calls: &[UsageCall],
  window: &Window,
) -> anyhow::Result<Vec<ObservedCall>> {
  let mut ledger_by_call = HashMap::<String, &UsageCall>::new();
  for call in ledger_calls {
    if let Some(id) = call.call_id.as_ref() {
      ledger_by_call.insert(id.clone(), call);
    }
  }
  let mut observed = Vec::new();
  for log in logs {
    let run = data.runs.get(&log.run_id).context("run-log summary has no run metadata")?;
    let session = data.sessions.get(&run.session_id);
    let native_key = native_key_of(run);
    for logged in &log.calls {
      let ledger = ledger_by_call.get(&logged.id).copied();
      let timestamp =
        logged.timestamp.or_else(|| ledger.map(|call| call.timestamp)).or(run.started_at);
      let Some(timestamp) = timestamp else { continue };
      if timestamp < window.lookback_start || timestamp >= window.end {
        continue;
      }
      let counts = ledger.map_or(logged.counts, |call| call.counts);
      let parts = ledger.map_or(logged.parts, |call| call.parts);
      let model = ledger.map_or(logged.model.as_str(), |call| call.model.as_str()).to_string();
      let id = ledger.map_or_else(|| logged.id.clone(), |call| call.record_id.clone());
      observed.push(ObservedCall {
        id,
        run_id: run.id.clone(),
        session_id: run.session_id.clone(),
        model,
        kind: run.kind,
        timestamp,
        day: window.date_of(timestamp)?,
        counts,
        usd: parts.total(),
        prompt_tokens: counts.input + counts.cache_read + counts.cache_write,
        native_key: native_key.clone(),
        subagent: logged.subagent
          || session.is_some_and(|item| item.profile == TaskProfile::Worker.as_str()),
        tools: logged.tools.clone(),
        launch_prompt_chars: log.launch_prompt_chars,
        prompt_snapshot_chars: log.prompt_snapshot_chars,
        segment: 0,
      });
    }
  }
  observed.sort_by(|left, right| left.timestamp.cmp(&right.timestamp).then(left.id.cmp(&right.id)));
  Ok(observed)
}

fn native_key_of(run: &RunMeta) -> String {
  run.native_session_id.clone().unwrap_or_else(|| run.session_id.clone())
}

fn assign_segments(sequence: &mut [ObservedCall], compactions: &[Timestamp]) {
  let mut segment = 0usize;
  let mut compaction_index = 0usize;
  for index in 0..sequence.len() {
    if index > 0 {
      let previous = &sequence[index - 1];
      let current = &sequence[index];
      while compaction_index < compactions.len()
        && compactions[compaction_index] <= current.timestamp
      {
        if compactions[compaction_index] > previous.timestamp {
          segment += 1;
        }
        compaction_index += 1;
      }
      if previous.prompt_tokens > 30_000.0 && current.prompt_tokens < previous.prompt_tokens * 0.6 {
        segment += 1;
      }
    }
    sequence[index].segment = segment;
  }
}

fn scan_sequence(
  sequence: &[ObservedCall],
  window: &Window,
  patterns: &mut BTreeMap<String, PatternEvents>,
  rates: &mut BTreeMap<String, RateEvents>,
  e_cost_by_run: &mut BTreeMap<String, f64>,
) {
  let mut memo_cost = BTreeMap::<(String, usize, String), f64>::new();
  let mut large_memo_cost = BTreeMap::<(String, usize, String), f64>::new();
  let mut seen_reads = HashMap::<u64, usize>::new();
  for (index, call) in sequence.iter().enumerate() {
    if !call.in_window(window) {
      continue;
    }
    if let Some(previous) = index.checked_sub(1).and_then(|previous| sequence.get(previous))
      && let Some(rewritten) = idle_rewrite_tokens(
        call.timestamp.as_second() - previous.timestamp.as_second(),
        previous.prompt_tokens,
        call.counts.cache_write,
        previous.segment == call.segment,
      )
    {
      let write_cost = token_cost(&call.model, rewritten, true);
      let read_cost = token_cost(&call.model, rewritten, false);
      let extra_usd = (write_cost - read_cost).max(0.0);
      patterns.get_mut("E").expect("E pattern exists").push(
        &call.session_id,
        &call.run_id,
        extra_usd,
        "cache rewrite after at least one idle hour",
      );
      *e_cost_by_run.entry(call.run_id.clone()).or_default() += extra_usd;
      rates.get_mut("E").expect("E rate exists").add_ratio(&call.day, extra_usd, 1.0);
    }
    let first_run_call = index == 0 || sequence[index - 1].run_id != call.run_id;
    // A call without recorded usage (a Codex run-log item) has no start prompt to measure.
    if call.kind == RunKind::ManagerTurn && first_run_call && call.prompt_tokens > 0.0 {
      let prompt_tokens = fixed_start_prompt_tokens(
        call.prompt_tokens,
        call.counts.cache_read,
        call.prompt_snapshot_chars,
        call.launch_prompt_chars,
      );
      let prompt_usd = start_prompt_usd(&call.model, prompt_tokens, call.counts);
      patterns.get_mut("C").expect("C pattern exists").push(
        &call.session_id,
        &call.run_id,
        prompt_usd,
        format!("estimated {prompt_tokens:.0} fixed start-prompt tokens"),
      );
      rates.get_mut("C").expect("C rate exists").add_sample(&call.day, prompt_tokens);
    }
    if is_polling_call(&call.tools) {
      patterns.get_mut("H").expect("H pattern exists").push(
        &call.session_id,
        &call.run_id,
        call.usd,
        "sleep, CI, or queue polling call",
      );
      rates.get_mut("H").expect("H rate exists").add_ratio(&call.day, 1.0, 0.0);
    }
    for tool in &call.tools {
      let Some(result) = tool.result.as_ref() else { continue };
      if result.chars == 0 {
        continue;
      }
      let carry = tool_carry(sequence, index, result.chars);
      if is_large_carried_output(result.chars, carry.carried_calls) {
        patterns.get_mut("D").expect("D pattern exists").push(
          &call.session_id,
          &call.run_id,
          carry.usd,
          format!(
            "{}-character tool output carried through {} later calls",
            result.chars, carry.carried_calls
          ),
        );
        rates.get_mut("D").expect("D rate exists").add_ratio(&call.day, 1.0, 0.0);
      }
      if tool.classes.iter().any(|class| matches!(class, ToolClass::MemoRead)) {
        let key = (call.native_key.clone(), call.segment, call.day.clone());
        *memo_cost.entry(key.clone()).or_default() += carry.usd;
        patterns.get_mut("D1").expect("D1 pattern exists").push(
          &call.session_id,
          &call.run_id,
          carry.usd,
          format!("memo.md read with {} output characters", result.chars),
        );
        if is_large_memo(result.chars) {
          *large_memo_cost.entry(key).or_default() += carry.usd;
        }
      }
      if tool.classes.iter().any(|class| matches!(class, ToolClass::Read | ToolClass::MemoRead))
        && result.chars >= 1_500
      {
        if let Some(pattern) =
          duplicate_read_pattern(seen_reads.get(&result.hash).copied(), call.segment)
        {
          patterns.get_mut(pattern).expect("duplicate-read pattern exists").push(
            &call.session_id,
            &call.run_id,
            carry.usd,
            if pattern == "P" {
              "duplicate read in the same context"
            } else {
              "duplicate read after compaction"
            },
          );
        }
        seen_reads.insert(result.hash, call.segment);
      }
    }
  }
  for (key, denominator) in memo_cost {
    let numerator = large_memo_cost.get(&key).copied().unwrap_or(0.0);
    rates.get_mut("D1").expect("D1 rate exists").add_ratio(&key.2, numerator, denominator);
  }
}

fn tool_carry(sequence: &[ObservedCall], index: usize, chars: usize) -> ToolCarry {
  let source = &sequence[index];
  let tokens = chars as f64 * TOKENS_PER_TOOL_CHARACTER;
  let mut carry = ToolCarry::default();
  for later in sequence.iter().skip(index + 1).take_while(|call| call.segment == source.segment) {
    let cached = later.counts.cache_read.min(tokens);
    let written = (tokens - cached).min(later.counts.cache_write);
    let cost = token_cost(&later.model, cached, false) + token_cost(&later.model, written, true);
    if cost > 0.0 {
      carry.usd += cost;
      carry.carried_calls += 1;
    }
  }
  carry
}

/// The start prompt priced as the call paid it: the part its cache read served at the
/// cache-read rate, the part it wrote at the cache-write rate, and the rest of its uncached input
/// at the input rate (a provider that records no cache writes bills a new context there).
fn start_prompt_usd(model: &str, prompt_tokens: f64, counts: TokenCounts) -> f64 {
  let cached = prompt_tokens.min(counts.cache_read);
  let written = (prompt_tokens - cached).min(counts.cache_write);
  let uncached = (prompt_tokens - cached - written).min(counts.input);
  let input = TokenCounts { input: uncached, ..Default::default() };
  token_cost(model, cached, false)
    + token_cost(model, written, true)
    + price_parts(model, input, 0.0, false).map_or(0.0, |(parts, _)| parts.total())
}

fn token_cost(model: &str, tokens: f64, cache_write: bool) -> f64 {
  let mut counts = TokenCounts::default();
  if cache_write {
    counts.cache_write = tokens;
  } else {
    counts.cache_read = tokens;
  }
  price_parts(model, counts, 0.0, false).map_or(0.0, |(parts, _)| parts.total())
}

fn idle_rewrite_tokens(
  gap_seconds: i64,
  previous_prompt: f64,
  cache_write: f64,
  same_context: bool,
) -> Option<f64> {
  (same_context && gap_seconds >= 3_600 && previous_prompt >= 20_000.0 && cache_write > 0.0)
    .then_some(cache_write.min(previous_prompt))
}

fn is_large_carried_output(chars: usize, carried_calls: usize) -> bool {
  chars >= 10_000 && carried_calls > 0
}

fn is_large_memo(chars: usize) -> bool {
  chars > 50_000
}

fn is_polling_call(tools: &[ToolUse]) -> bool {
  tools.iter().any(|tool| {
    tool.classes.iter().any(|class| {
      matches!(class, ToolClass::Sleep | ToolClass::CiPolling | ToolClass::QueuePolling)
    })
  })
}

fn is_held_or_failed(result: &ToolResult) -> bool {
  result.is_error || (result.held && !result.done)
}

fn no_action_turn(user_wake: bool, outward_action: bool) -> bool {
  !user_wake && !outward_action
}

fn duplicate_read_pattern(
  previous_segment: Option<usize>,
  current_segment: usize,
) -> Option<&'static str> {
  previous_segment.map(|previous| if previous == current_segment { "P" } else { "Q" })
}

fn fixed_start_prompt_tokens(
  prompt_tokens: f64,
  cache_read: f64,
  prompt_snapshot_chars: Option<f64>,
  launch_prompt_chars: Option<usize>,
) -> f64 {
  if cache_read > prompt_tokens * 0.5 || prompt_tokens > MAX_NEW_PROMPT_TOKENS {
    CONTINUING_PROMPT_TOKENS
  } else if let Some(chars) = prompt_snapshot_chars {
    (chars * TOKENS_PER_TOOL_CHARACTER).min(MAX_NEW_PROMPT_TOKENS)
  } else {
    (prompt_tokens - launch_prompt_chars.unwrap_or_default() as f64 * TOKENS_PER_LAUNCH_CHARACTER)
      .clamp(0.0, MAX_NEW_PROMPT_TOKENS)
  }
}

fn error_ended(exit_code: Option<i32>, result_error: bool) -> bool {
  exit_code.is_some_and(|code| code != 0) || result_error
}

fn retry_run(retry_of: Option<&str>) -> bool {
  retry_of.is_some()
}

fn all_tool_results_error(tools: &[ToolUse]) -> bool {
  !tools.is_empty()
    && tools.iter().all(|tool| tool.result.as_ref().is_some_and(|result| result.is_error))
}

fn costs_by_run(calls: &[UsageCall], window: &Window) -> BTreeMap<String, f64> {
  let mut costs = BTreeMap::new();
  for call in calls.iter().filter(|call| call.is_in_window(window)) {
    if let Some(run_id) = &call.run_id {
      *costs.entry(run_id.clone()).or_default() += call.usd();
    }
  }
  costs
}

fn run_day(run: &RunMeta, window: &Window) -> anyhow::Result<String> {
  let timestamp = run.started_at.or(run.ended_at).context("run has no timestamp")?;
  window.date_of(timestamp)
}

fn daily_call_counts(calls: &[UsageCall], dates: &[String]) -> BTreeMap<String, usize> {
  let allowed = dates.iter().map(String::as_str).collect::<HashSet<_>>();
  let mut counts = BTreeMap::new();
  for call in calls {
    if allowed.contains(call.day.as_str()) {
      *counts.entry(call.day.clone()).or_default() += 1;
    }
  }
  counts
}

#[cfg(test)]
mod tests {
  use super::super::run_logs::Action;
  use super::*;

  #[test]
  fn e_counts_only_idle_rewrites_of_large_contexts() {
    assert_eq!(idle_rewrite_tokens(3_600, 40_000.0, 50_000.0, true), Some(40_000.0));
    assert_eq!(idle_rewrite_tokens(3_599, 40_000.0, 50_000.0, true), None);
    assert_eq!(idle_rewrite_tokens(3_600, 19_999.0, 50_000.0, true), None);
    assert_eq!(idle_rewrite_tokens(3_600, 40_000.0, 50_000.0, false), None);
  }

  #[test]
  fn d_and_d1_apply_their_output_size_boundaries() {
    assert!(!is_large_carried_output(9_999, 1));
    assert!(!is_large_carried_output(10_000, 0));
    assert!(is_large_carried_output(10_000, 1));
    assert!(!is_large_memo(50_000));
    assert!(is_large_memo(50_001));
  }

  #[test]
  fn h_detects_polling_tools_and_ignores_reads() {
    let polling =
      ToolUse { classes: vec![ToolClass::QueuePolling], action: Action::None, result: None };
    let reading = ToolUse { classes: vec![ToolClass::Read], action: Action::None, result: None };
    assert!(is_polling_call(&[polling]));
    assert!(!is_polling_call(&[reading]));
  }

  #[test]
  fn g_requires_a_held_or_failed_result_and_f_excludes_wakes_with_actions() {
    assert!(is_held_or_failed(&ToolResult {
      chars: 1,
      hash: 0,
      is_error: false,
      held: true,
      done: false
    }));
    assert!(!is_held_or_failed(&ToolResult {
      chars: 1,
      hash: 0,
      is_error: false,
      held: true,
      done: true
    }));
    assert!(is_held_or_failed(&ToolResult {
      chars: 1,
      hash: 0,
      is_error: true,
      held: false,
      done: false
    }));
    assert!(no_action_turn(false, false));
    assert!(!no_action_turn(true, false));
    assert!(!no_action_turn(false, true));
  }

  #[test]
  fn p_and_q_separate_same_context_and_post_compaction_duplicates() {
    assert_eq!(duplicate_read_pattern(None, 0), None);
    assert_eq!(duplicate_read_pattern(Some(0), 0), Some("P"));
    assert_eq!(duplicate_read_pattern(Some(0), 1), Some("Q"));
  }

  #[test]
  fn c_uses_fixed_prompt_estimates_for_new_and_continuing_turns() {
    assert_eq!(fixed_start_prompt_tokens(50_000.0, 0.0, Some(20_000.0), None), 10_820.0);
    assert_eq!(
      fixed_start_prompt_tokens(50_000.0, 30_000.0, Some(20_000.0), None),
      CONTINUING_PROMPT_TOKENS
    );
    assert_eq!(fixed_start_prompt_tokens(100_000.0, 0.0, None, None), CONTINUING_PROMPT_TOKENS);
  }

  #[test]
  fn c_prices_the_start_prompt_by_what_the_call_paid() {
    let model = "claude-sonnet-5-6";
    // A continuing turn whose cache read covers the estimate pays the cache-read rate.
    let continuing = TokenCounts {
      input: 300.0,
      cache_read: 180_000.0,
      cache_write: 2_000.0,
      cache_write_1h: 0.0,
      output: 400.0,
    };
    let prompt_tokens = fixed_start_prompt_tokens(
      continuing.input + continuing.cache_read + continuing.cache_write,
      continuing.cache_read,
      None,
      None,
    );
    assert_eq!(prompt_tokens, CONTINUING_PROMPT_TOKENS);
    assert_eq!(
      start_prompt_usd(model, prompt_tokens, continuing),
      token_cost(model, CONTINUING_PROMPT_TOKENS, false)
    );
    // A new context pays the cache-write rate.
    let fresh = TokenCounts { cache_write: 70_000.0, ..Default::default() };
    let prompt_tokens = fixed_start_prompt_tokens(
      fresh.input + fresh.cache_read + fresh.cache_write,
      fresh.cache_read,
      None,
      None,
    );
    assert_eq!(prompt_tokens, 70_000.0);
    assert_eq!(start_prompt_usd(model, prompt_tokens, fresh), token_cost(model, 70_000.0, true));
    // A provider that records no cache writes pays the input rate for a new context.
    let uncached = TokenCounts { input: 70_000.0, ..Default::default() };
    let usd = start_prompt_usd("gpt-6.2-sol", 70_000.0, uncached);
    assert!((usd - 0.14).abs() < 1e-9, "{usd}");
  }

  #[test]
  fn k_l_and_m_classify_run_and_call_failures() {
    assert!(error_ended(Some(1), false));
    assert!(error_ended(Some(0), true));
    assert!(!error_ended(Some(0), false));
    assert!(retry_run(Some("prior")));
    assert!(!retry_run(None));
    let failed = ToolUse {
      classes: Vec::new(),
      action: Action::None,
      result: Some(ToolResult { chars: 1, hash: 0, is_error: true, held: false, done: false }),
    };
    assert!(all_tool_results_error(&[failed]));
    assert!(!all_tool_results_error(&[]));
  }

  #[test]
  fn daily_rate_series_aggregates_counts_and_keeps_empty_days_null() {
    let mut rate = RateEvents::ratio("events per 100 calls");
    rate.add_ratio("day-a", 2.0, 4.0);
    let series = rate.to_json(&["day-a".to_string(), "day-b".to_string()]);
    assert_eq!(series["value"], 50.0);
    assert_eq!(series["daily"][0]["value"], 50.0);
    assert!(series["daily"][1]["value"].is_null());
  }
}
