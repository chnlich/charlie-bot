use std::collections::{BTreeMap, HashMap, HashSet};

use charliebot_core::instance_zone;
use charliebot_core::list_price::{self, TokenCounts};
use charliebot_core::run_kind::RunKind;
use charliebot_store::metadata::{SCHEMA_VERSION_FIELD, TaskProfile, TaskType};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::report::totals_json;
use super::run_logs::{RunLogSummary, ToolClass, ToolUse};
use super::scheduled::Table;
use super::types::{
  ExtractedData, RunMeta, Window, costs_by, median, percentage, price_parts, ratio, run_in_window,
};
use crate::calendar::Week;

const TOKENS_PER_TOOL_CHARACTER: f64 = 0.541;
const TOKENS_PER_LAUNCH_CHARACTER: f64 = 0.4;
const CONTINUING_PROMPT_TOKENS: f64 = 49_000.0;
const MAX_NEW_PROMPT_TOKENS: f64 = 80_000.0;

/// One model call of a run log, with its usage from the ledger when the ledger holds the call.
#[derive(Clone)]
struct ObservedCall<'a> {
  log: &'a RunLogSummary<'a>,
  id: &'a str,
  model: &'a str,
  timestamp: Timestamp,
  day: String,
  counts: TokenCounts,
  usd: f64,
  prompt_tokens: f64,
  /// A sub-agent call inside a run, which is no part of its run's sequence.
  subagent: bool,
  /// A call of a worker-profile session. Only D and H read these sequences, under their own ids.
  worker: bool,
  tools: &'a [ToolUse],
  /// The context of its native session: a compaction or a sharply shorter prompt starts the next.
  segment: usize,
}

struct Event<'a> {
  run: &'a RunMeta,
  usd: f64,
  detail: String,
}

/// Folds from +0.0: `Sum` over an empty f64 iterator yields -0.0, which the JSON snapshot keeps.
fn sum(values: impl Iterator<Item = f64>) -> f64 {
  values.fold(0.0, |total, value| total + value)
}

fn events_json(events: &[Event], total_usd: f64) -> Value {
  let cost = sum(events.iter().map(|event| event.usd));
  let mut top = events.iter().collect::<Vec<_>>();
  top.sort_by(|left, right| right.usd.total_cmp(&left.usd));
  let mut sessions = BTreeMap::<&str, (f64, usize)>::new();
  for event in events {
    let (usd, count) = sessions.entry(&event.run.session_id).or_default();
    *usd += event.usd;
    *count += 1;
  }
  let mut sessions = sessions.into_iter().collect::<Vec<_>>();
  sessions.sort_by(|left, right| right.1.0.total_cmp(&left.1.0));
  let sessions = sessions
    .iter()
    .take(5)
    .map(|(session, (usd, count))| json!({"session": session, "usd": usd, "count": count}))
    .collect::<Vec<_>>();
  let top = top
    .iter()
    .take(5)
    .map(|event| {
      json!({
        "session": event.run.session_id,
        "run": event.run.id,
        "usd": event.usd,
        "count": 1,
        "detail": event.detail,
      })
    })
    .collect::<Vec<_>>();
  json!({
    "count": events.len(),
    "list_usd": cost,
    "share_pct": percentage(cost, total_usd),
    "sessions": sessions,
    "top": top,
  })
}

/// One rate's events as `(day, numerator, denominator)`. A `median` metric takes the median of the numerators, and
/// any other metric divides their sum by the sum of the denominators.
struct RateEvents {
  metric: &'static str,
  events: Vec<(String, f64, f64)>,
}

impl RateEvents {
  fn ratio(metric: &'static str) -> Self {
    Self { metric, events: Vec::new() }
  }

  fn add_ratio(&mut self, day: &str, numerator: f64, denominator: f64) {
    self.events.push((day.to_string(), numerator, denominator));
  }

  /// The value, numerator and denominator over one day's events, or over all of them.
  fn totals(&self, day: Option<&str>) -> (Option<f64>, f64, Value) {
    let (numerators, denominators): (Vec<f64>, Vec<f64>) = self
      .events
      .iter()
      .filter(|event| day.is_none_or(|day| event.0 == day))
      .map(|event| (event.1, event.2))
      .unzip();
    let numerator = sum(numerators.iter().copied());
    let denominator = sum(denominators.into_iter());
    if self.metric.starts_with("median") && !numerators.is_empty() {
      // A day of samples stores its denominator as an integer count.
      let count = day.map_or(json!(denominator), |_| json!(numerators.len()));
      return (Some(median(&numerators)), numerator, count);
    }
    let scale = if self.metric.contains("per 100") { 100.0 } else { 1.0 };
    (ratio(numerator * scale, denominator), numerator, json!(denominator))
  }

  fn to_json(&self, dates: &[String]) -> Value {
    let daily = dates
      .iter()
      .map(|date| {
        let (value, numerator, denominator) = self.totals(Some(date));
        json!({"date": date, "value": value, "numerator": numerator, "denominator": denominator})
      })
      .collect::<Vec<_>>();
    let (value, numerator, denominator) = self.totals(None);
    json!({
      "metric": self.metric,
      "value": value,
      "numerator": numerator,
      "denominator": denominator,
      "daily": daily,
    })
  }
}

/// The events of every waste pattern and per-event rate, by id.
struct Findings<'a> {
  quiet_deductions: HashMap<&'a str, f64>,
  patterns: BTreeMap<&'static str, Vec<Event<'a>>>,
  rates: BTreeMap<&'static str, RateEvents>,
}

impl<'a> Findings<'a> {
  fn new() -> Self {
    let patterns =
      ["E", "D", "D_worker", "D1", "H", "H_worker", "G", "F", "P", "Q", "C", "K", "L", "M"];
    let rates = [
      ("E", "extra USD per >=1h resume at the paid write price"),
      ("C", "median new manager start-prompt tokens"),
      ("D1", "memo cost share in >50K-character contexts, first write included"),
      ("D", ">=10K tool outputs per 100 manager calls"),
      ("D_worker", ">=10K tool outputs per 100 worker calls"),
      ("F", "no-action manager turns per manager turn"),
      ("G", "held status/reply retries per manager turn"),
      ("H", "polling calls per 100 manager calls"),
      ("H_worker", "polling calls per 100 worker calls"),
    ];
    Self {
      quiet_deductions: HashMap::new(),
      patterns: patterns.into_iter().map(|id| (id, Vec::new())).collect(),
      rates: rates.into_iter().map(|(id, metric)| (id, RateEvents::ratio(metric))).collect(),
    }
  }

  fn waste(&mut self, id: &str, run: &'a RunMeta, usd: f64, detail: impl Into<String>) {
    let events = self.patterns.get_mut(id).expect("the pattern id is listed");
    events.push(Event { run, usd, detail: detail.into() });
  }

  fn rate(&mut self, id: &str, day: &str, numerator: f64, denominator: f64) {
    let rate = self.rates.get_mut(id).expect("the rate id is listed");
    rate.add_ratio(day, numerator, denominator);
  }
}

/// The scan's snapshot, which `report` renders and compares.
pub(crate) fn analyze(
  data: &ExtractedData,
  logs: &[RunLogSummary],
  window: &Window,
  caller_session_id: Option<&str>,
  gemini_daily_alert_usd: Option<f64>,
) -> anyhow::Result<Value> {
  let calls = data.calls.iter().filter(|call| call.is_in_window(window)).collect::<Vec<_>>();
  let observed = observed_calls(data, logs, window)?;
  let log_by_id = logs.iter().map(|log| (log.run.id.as_str(), log)).collect::<HashMap<_, _>>();
  let window_runs = data.runs.values().filter(|run| run_in_window(run, window)).collect::<Vec<_>>();
  let run_costs = costs_by(&calls, |call| call.run_id.as_deref());
  let mut found = Findings::new();
  let mut compactions = HashMap::<(Option<&str>, &str), Vec<Timestamp>>::new();
  for log in logs {
    let native = native_key_of(log.run);
    // Preserve the manager scan's native-session boundaries.
    compactions.entry((None, native)).or_default().extend(&log.compactions);
    if is_worker(data, &log.run.session_id) {
      let key = (Some(log.run.session_id.as_str()), native);
      compactions.entry(key).or_default().extend(&log.compactions);
    }
  }
  // A worker's sequence is keyed by its session too, so two workers never share one.
  let mut sequences = BTreeMap::<(Option<&str>, &str), Vec<ObservedCall>>::new();
  let mut by_run = HashMap::<&str, Vec<&ObservedCall>>::new();
  for call in &observed {
    by_run.entry(&call.log.run.id).or_default().push(call);
    if !call.subagent {
      let session = call.worker.then_some(call.log.run.session_id.as_str());
      sequences.entry((session, native_key_of(call.log.run))).or_default().push(call.clone());
    }
  }
  for (key, sequence) in &mut sequences {
    assign_segments(sequence, &compactions[key]);
    scan_sequence(sequence, window, &mut found);
  }
  let mut scheduled = Table::default();
  for run in window_runs.iter().copied() {
    let log = log_by_id.get(run.id.as_str());
    let run_usd = run_costs.get(run.id.as_str()).copied().unwrap_or(0.0);
    if run.exit_code.is_some_and(|code| code != 0) || log.is_some_and(|log| log.result_error) {
      found.waste("K", run, run_usd, "error-ended run");
    }
    if run.retry_of.is_some() {
      found.waste("L", run, run_usd, "retry run");
    }
    let (RunKind::ManagerTurn, Some(at)) = (run.kind, run.started_at.or(run.ended_at)) else {
      continue;
    };
    let day = window.date_of(at)?;
    let run_calls = by_run.get(run.id.as_str()).map_or(&[][..], Vec::as_slice);
    let mut failed_submissions = HashSet::<ToolClass>::new();
    let mut retries = 0.0;
    for call in run_calls.iter().filter(|call| window.contains(call.timestamp)) {
      for tool in call.tools {
        for family in &tool.classes {
          let label = match family {
            ToolClass::StatusSet => "status submission after a held or failed status result",
            ToolClass::ReplySet => "reply submission after a held or failed reply result",
            _ => continue,
          };
          if failed_submissions.contains(family) {
            retries += 1.0;
            found.waste("G", run, call.usd, label);
          }
          match &tool.result {
            Some(result) if result.is_error || result.held => failed_submissions.insert(*family),
            Some(_) => failed_submissions.remove(family),
            None => continue,
          };
        }
      }
    }
    found.rate("G", &day, retries, 1.0);
    let schedule = log.and_then(|log| log.schedule);
    let acted = run_calls
      .iter()
      .flat_map(|call| call.tools)
      .any(|tool| tool.action.is_outward(schedule.is_some()));
    let quiet = !acted && !log.is_some_and(|log| log.user_wake);
    found.rate("F", &day, f64::from(u8::from(quiet)), 1.0);
    let quiet_usd = quiet.then(|| {
      (run_usd - found.quiet_deductions.get(run.id.as_str()).copied().unwrap_or(0.0)).max(0.0)
    });
    if let Some(kind) = schedule {
      scheduled.add(run, kind, run_usd, quiet_usd);
    }
    if let Some(usd) = quiet_usd {
      found.waste(
        "F",
        run,
        usd,
        "manager wake without an outward action, less the five-minute rewrite premium",
      );
    }
  }
  for call in observed.iter().filter(|call| window.contains(call.timestamp)) {
    let failed = |tool: &ToolUse| tool.result.as_ref().is_some_and(|result| result.is_error);
    if !call.tools.is_empty() && call.tools.iter().all(failed) {
      let detail = "every tool result in the call ended in an error";
      found.waste("M", call.log.run, call.usd, detail);
    }
  }
  // A call without a session belongs to neither group.
  for day in &window.dates {
    let (mut manager_calls, mut worker_calls) = (0.0, 0.0);
    for call in calls.iter().filter(|call| call.day == *day) {
      match call.session_id.as_deref() {
        Some(session) if is_worker(data, session) => worker_calls += 1.0,
        Some(_) => manager_calls += 1.0,
        None => {}
      }
    }
    for (id, count) in [
      ("D", manager_calls),
      ("H", manager_calls),
      ("D_worker", worker_calls),
      ("H_worker", worker_calls),
    ] {
      found.rate(id, day, 0.0, count);
    }
  }
  let runs_of = |kind: RunKind| window_runs.iter().filter(move |run| run.kind == kind);
  let implementation_runs = runs_of(RunKind::Work)
    .filter_map(|run| data.sessions.get(&run.session_id)?.task_type.as_deref())
    .filter(|task_type| *task_type == TaskType::Implement.as_str())
    .count();
  let review_runs = runs_of(RunKind::Review).filter(|run| run.review_of.is_some()).count();
  let error_runs = found.patterns["K"].len();
  let retry_runs = found.patterns["L"].len();
  let compaction_count =
    logs.iter().flat_map(|log| &log.compactions).filter(|at| window.contains(**at)).count();
  let totals = totals_json(&calls, data, window, caller_session_id, gemini_daily_alert_usd)?;
  let total_usd = totals["list_usd"].as_f64().unwrap_or(0.0);
  let patterns = found.patterns.iter().map(|(id, events)| (*id, events_json(events, total_usd)));
  let rates = found.rates.iter().map(|(id, rate)| (*id, rate.to_json(&window.dates)));
  Ok(json!({
    "window": {
      "days": window.dates.len(),
      "timezone": instance_zone::current(),
      "start_date": window.dates.first(),
      "end_date_exclusive": window.end_date.to_string(),
      "last_date": window.dates.last(),
      "start_utc": Week::utc_text(window.start),
      "end_utc": Week::utc_text(window.end),
      "lookback_start_utc": Week::utc_text(window.lookback_start),
    },
    "totals": totals,
    "scheduled": scheduled.rows(data, window),
    "patterns": patterns.collect::<BTreeMap<_, _>>(),
    "rates": rates.collect::<BTreeMap<_, _>>(),
    "guardrails": {
      "error_runs": error_runs,
      "error_run_pct": percentage(error_runs as f64, window_runs.len() as f64),
      "retry_runs": retry_runs,
      "retry_run_pct": percentage(retry_runs as f64, window_runs.len() as f64),
      "review_rounds_per_impl": ratio(review_runs as f64, implementation_runs as f64),
      "compactions": compaction_count,
    },
    (SCHEMA_VERSION_FIELD): 1,
  }))
}

/// The run logs' calls from the lookback start to the window's end, in time order.
fn observed_calls<'a>(
  data: &'a ExtractedData,
  logs: &'a [RunLogSummary],
  window: &Window,
) -> anyhow::Result<Vec<ObservedCall<'a>>> {
  let ledger_by_call = data
    .calls
    .iter()
    .filter_map(|call| Some((call.call_id.as_deref()?, call)))
    .collect::<HashMap<_, _>>();
  let mut observed = Vec::new();
  for log in logs {
    let worker = is_worker(data, &log.run.session_id);
    for logged in &log.calls {
      let ledger = ledger_by_call.get(logged.id.as_str());
      let timestamp = logged.timestamp.or(ledger.map(|call| call.timestamp)).or(log.run.started_at);
      let Some(timestamp) = timestamp.filter(|at| window.lookback_start <= *at && *at < window.end)
      else {
        continue;
      };
      let (id, model, counts, parts) = match ledger {
        Some(call) => (&call.record_id, &call.model, call.counts, call.parts),
        None => {
          let (parts, _) = price_parts(&logged.model, logged.counts, 0.0, false)?;
          (&logged.id, &logged.model, logged.counts, parts)
        }
      };
      observed.push(ObservedCall {
        log,
        id,
        model,
        timestamp,
        day: window.date_of(timestamp)?,
        counts,
        usd: parts.total(),
        prompt_tokens: counts.input + counts.cache_read + counts.cache_write,
        subagent: logged.subagent,
        worker,
        tools: &logged.tools,
        segment: 0,
      });
    }
  }
  observed.sort_by(|left, right| left.timestamp.cmp(&right.timestamp).then(left.id.cmp(right.id)));
  Ok(observed)
}

fn is_worker(data: &ExtractedData, session_id: &str) -> bool {
  let session = data.sessions.get(session_id);
  session.is_some_and(|item| item.profile == TaskProfile::Worker.as_str())
}

fn native_key_of(run: &RunMeta) -> &str {
  run.native_session_id.as_deref().unwrap_or(&run.session_id)
}

fn assign_segments(sequence: &mut [ObservedCall], compactions: &[Timestamp]) {
  for index in 1..sequence.len() {
    let (previous, current) = (&sequence[index - 1], &sequence[index]);
    let compacted = compactions
      .iter()
      .filter(|at| previous.timestamp < **at && **at <= current.timestamp)
      .count();
    let shrunk =
      previous.prompt_tokens > 30_000.0 && current.prompt_tokens < previous.prompt_tokens * 0.6;
    sequence[index].segment = previous.segment + compacted + usize::from(shrunk);
  }
}

fn scan_sequence<'a>(sequence: &[ObservedCall<'a>], window: &Window, found: &mut Findings<'a>) {
  // The memo cost of each context and day: in outputs above 50,000 characters, and in all.
  let mut memo_costs = BTreeMap::<(usize, &str), (f64, f64)>::new();
  let mut seen_reads = HashMap::<u64, usize>::new();
  // What of each call's new input no tool output has paid for yet.
  let mut unclaimed = sequence.iter().map(|call| call.counts).collect::<Vec<_>>();
  for (index, call) in sequence.iter().enumerate() {
    if !window.contains(call.timestamp) {
      continue;
    }
    let run = call.log.run;
    let worker = call.worker;
    let previous = index.checked_sub(1).map(|previous| &sequence[previous]);
    if !worker
      && let Some(previous) = previous
      && let Some(rewritten) = idle_rewrite_tokens(
        call.timestamp.as_second() - previous.timestamp.as_second(),
        previous.prompt_tokens,
        call.counts.cache_write,
        previous.segment == call.segment,
      )
    {
      let extra_usd =
        (write_usd(call.model, rewritten, call.counts) - read_usd(call.model, rewritten)).max(0.0);
      // F keeps its historical deduction so quiet turns remain comparable across scans.
      let deduction =
        write_usd(call.model, rewritten, TokenCounts::default()) - read_usd(call.model, rewritten);
      *found.quiet_deductions.entry(&run.id).or_default() += deduction.max(0.0);
      found.waste("E", run, extra_usd, "cache rewrite after at least one idle hour");
      found.rate("E", &call.day, extra_usd, 1.0);
    }
    let first_run_call = previous.is_none_or(|previous| previous.log.run.id != run.id);
    // A call without recorded usage (a Codex run-log item) has no start prompt to measure.
    if !worker && run.kind == RunKind::ManagerTurn && first_run_call && call.prompt_tokens > 0.0 {
      let prompt_tokens = fixed_start_prompt_tokens(
        call.prompt_tokens,
        call.counts.cache_read,
        call.log.prompt_snapshot_chars,
        call.log.launch_prompt_chars,
      );
      let detail = format!("estimated {prompt_tokens:.0} fixed start-prompt tokens");
      found.waste("C", run, start_prompt_usd(call.model, prompt_tokens, call.counts), detail);
      found.rate("C", &call.day, prompt_tokens, 1.0);
    }
    if call.tools.iter().flat_map(|tool| &tool.classes).any(|class| {
      matches!(class, ToolClass::Sleep | ToolClass::CiPolling | ToolClass::QueuePolling)
    }) {
      let id = if worker { "H_worker" } else { "H" };
      found.waste(id, run, call.usd, "sleep, CI, or queue polling call");
      found.rate(id, &call.day, 1.0, 0.0);
    }
    for tool in call.tools {
      let Some(result) = tool.result.as_ref().filter(|result| result.chars > 0) else { continue };
      let chars = result.chars;
      let (carry_usd, carried_calls) = tool_carry(sequence, index, chars, &mut unclaimed);
      if chars >= 10_000 && carried_calls > 0 {
        let detail =
          format!("{chars}-character tool output carried through {carried_calls} later calls");
        let id = if worker { "D_worker" } else { "D" };
        found.waste(id, run, carry_usd, detail);
        found.rate(id, &call.day, 1.0, 0.0);
      }
      if worker {
        continue;
      }
      let memo_read = tool.classes.contains(&ToolClass::MemoRead);
      if memo_read {
        found.waste("D1", run, carry_usd, format!("memo.md read with {chars} output characters"));
        let (large, all) = memo_costs.entry((call.segment, &call.day)).or_default();
        *large += if chars > 50_000 { carry_usd } else { 0.0 };
        *all += carry_usd;
      }
      if (memo_read || tool.classes.contains(&ToolClass::Read)) && chars >= 1_500 {
        match seen_reads.insert(result.hash, call.segment) {
          Some(segment) if segment == call.segment => {
            found.waste("P", run, carry_usd, "duplicate read in the same context");
          }
          Some(_) => found.waste("Q", run, carry_usd, "duplicate read after compaction"),
          None => {}
        }
      }
    }
  }
  for ((_, day), (large, all)) in memo_costs {
    found.rate("D1", day, large, all);
  }
}

/// What the later calls of the context paid to carry a tool output of `chars`, and the number of cache carries.
fn tool_carry(
  sequence: &[ObservedCall],
  index: usize,
  chars: usize,
  unclaimed: &mut [TokenCounts],
) -> (f64, usize) {
  let tokens = chars as f64 * TOKENS_PER_TOOL_CHARACTER;
  let segment = sequence[index].segment;
  let (mut usd, mut calls) = (0.0, 0);
  let mut first = true;
  let later_calls = sequence.iter().zip(unclaimed).skip(index + 1);
  for (later, left) in later_calls.take_while(|(later, _)| later.segment == segment) {
    // D counts the same cache carries even when another output took the last write token.
    let cached = later.counts.cache_read.min(tokens);
    let rewrite = (tokens - cached).min(later.counts.cache_write);
    let read = read_usd(later.model, cached);
    if read + write_usd(later.model, rewrite, TokenCounts::default()) > 0.0 {
      calls += 1;
    }
    if later.counts.cache_write + later.counts.input + later.counts.cache_read == 0.0 {
      continue;
    }
    if first {
      usd += first_carry_usd(later, tokens, left);
      first = false;
    } else {
      let written = rewrite.min(left.cache_write);
      left.cache_write -= written;
      usd += read + write_usd(later.model, written, later.counts);
    }
  }
  (usd, calls)
}

/// A new output goes to the cache write, then to the uncached input (a provider that records no cache writes bills new
/// input there). The cache read carries only what neither covers: the call's read also holds the whole earlier context.
fn first_carry_usd(call: &ObservedCall, tokens: f64, left: &mut TokenCounts) -> f64 {
  let written = tokens.min(left.cache_write);
  let uncached = if call.counts.cache_write == 0.0 { tokens.min(left.input) } else { 0.0 };
  let cached = (tokens - written - uncached).min(call.counts.cache_read);
  left.cache_write -= written;
  left.input -= uncached;
  read_usd(call.model, cached)
    + write_usd(call.model, written, call.counts)
    + input_usd(call.model, uncached)
}

/// The start prompt priced as the call paid it: the part its cache read served at the
/// cache-read rate, the part it wrote at the cache-write rate, and the rest of its uncached input
/// at the input rate (a provider that records no cache writes bills a new context there).
fn start_prompt_usd(model: &str, prompt_tokens: f64, counts: TokenCounts) -> f64 {
  let cached = prompt_tokens.min(counts.cache_read);
  let written = (prompt_tokens - cached).min(counts.cache_write);
  let uncached = (prompt_tokens - cached - written).min(counts.input);
  read_usd(model, cached) + write_usd(model, written, counts) + input_usd(model, uncached)
}

fn input_usd(model: &str, tokens: f64) -> f64 {
  list_price::usd_of(model, TokenCounts { input: tokens, ..Default::default() }).unwrap_or(0.0)
}

fn read_usd(model: &str, tokens: f64) -> f64 {
  list_price::usd_of(model, TokenCounts { cache_read: tokens, ..Default::default() }).unwrap_or(0.0)
}

/// A cache write of `tokens`, split between the five-minute and one-hour prices as the call that `paid` it split its own.
fn write_usd(model: &str, tokens: f64, paid: TokenCounts) -> f64 {
  let one_hour_share =
    if paid.cache_write > 0.0 { paid.cache_write_1h / paid.cache_write } else { 0.0 };
  let counts = TokenCounts {
    cache_write: tokens,
    cache_write_1h: tokens * one_hour_share,
    ..Default::default()
  };
  list_price::usd_of(model, counts).unwrap_or(0.0)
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

#[cfg(test)]
mod tests {
  use std::path::Path;

  use super::super::run_logs::{Action, LoggedCall, ToolResult};
  use super::*;
  use jiff::Span;

  /// A call: its minute, cache-write and cache-read tokens, and its tool use as (class, result characters, outcome).
  type Call = (i64, f64, f64, Option<(ToolClass, usize, &'static str)>);

  fn logged((minute, cache_write, cache_read, tool): &Call, start: Timestamp) -> LoggedCall {
    let subagent = tool.is_some_and(|(_, _, outcome)| outcome == "subagent");
    let tool = tool.map(|(class, chars, outcome)| ToolUse {
      classes: vec![class],
      action: if outcome == "act" { Action::Outward } else { Action::None },
      result: Some(ToolResult {
        chars,
        hash: chars as u64,
        is_error: outcome == "error",
        held: outcome == "held",
      }),
    });
    LoggedCall {
      id: format!("call-{minute}"),
      model: "claude-sonnet-5-6".to_string(),
      timestamp: Some(start + Span::new().minutes(*minute)),
      counts: TokenCounts {
        cache_write: *cache_write,
        cache_read: *cache_read,
        ..Default::default()
      },
      subagent,
      tools: tool.into_iter().collect(),
    }
  }

  #[test]
  fn each_pattern_counts_only_past_its_boundary() {
    instance_zone::install("America/Los_Angeles");
    let now = "2026-12-16T12:00:00Z".parse().expect("the instant parses");
    let window = Window::ending_today(1, now).expect("the window is built");
    let run = RunMeta { started_at: Some(window.start), ..RunMeta::for_test(Path::new("")) };
    let data = ExtractedData {
      calls: Vec::new(),
      runs: BTreeMap::from([(run.id.clone(), run.clone())]),
      sessions: BTreeMap::new(),
    };
    let read = |chars| Some((ToolClass::Read, chars, ""));
    let memo = |chars| Some((ToolClass::MemoRead, chars, ""));
    let queue = |outcome| Some((ToolClass::QueuePolling, 1, outcome));
    let status = |outcome| Some((ToolClass::StatusSet, 9, outcome));
    let cases: &[(&str, f64, &[Call])] = &[
      ("/patterns/E/count", 1.0, &[(0, 2e4, 0.0, None), (60, 5e4, 0.0, None)]),
      ("/patterns/E/count", 0.0, &[(0, 2e4, 0.0, None), (59, 5e4, 0.0, None)]),
      ("/patterns/E/count", 0.0, &[(0, 19_999.0, 0.0, None), (60, 5e4, 0.0, None)]),
      ("/patterns/E/count", 0.0, &[(0, 1e5, 0.0, None), (60, 5e4, 0.0, None)]),
      // The first call is before the window, in its lookback.
      ("/patterns/E/count", 1.0, &[(-1_440, 2e4, 0.0, None), (0, 5e4, 0.0, None)]),
      ("/patterns/D/count", 1.0, &[(0, 4e4, 0.0, read(10_000)), (1, 0.0, 4e4, None)]),
      ("/patterns/D/count", 0.0, &[(0, 4e4, 0.0, read(9_999)), (1, 0.0, 4e4, None)]),
      ("/patterns/D/count", 0.0, &[(0, 4e4, 0.0, read(10_000))]),
      ("/rates/D1/value", 1.0, &[(0, 4e4, 0.0, memo(50_001)), (1, 0.0, 4e4, None)]),
      ("/rates/D1/value", 0.0, &[(0, 4e4, 0.0, memo(50_000)), (1, 0.0, 4e4, None)]),
      ("/patterns/H/count", 1.0, &[(0, 1.0, 0.0, queue(""))]),
      ("/patterns/H/count", 0.0, &[(0, 1.0, 0.0, queue("subagent"))]),
      ("/patterns/H/count", 0.0, &[(0, 1.0, 0.0, read(1))]),
      ("/patterns/G/count", 1.0, &[(0, 1.0, 0.0, status("held")), (1, 1.0, 0.0, status(""))]),
      ("/patterns/G/count", 1.0, &[(0, 1.0, 0.0, status("error")), (1, 1.0, 0.0, status(""))]),
      ("/patterns/G/count", 0.0, &[(0, 1.0, 0.0, status("")), (1, 1.0, 0.0, status("held"))]),
      (
        "/patterns/G/count",
        1.0,
        &[(0, 1.0, 0.0, status("held")), (1, 1.0, 0.0, status("")), (2, 1.0, 0.0, status(""))],
      ),
      ("/patterns/F/count", 1.0, &[(0, 1.0, 0.0, read(1))]),
      ("/patterns/F/count", 0.0, &[(0, 1.0, 0.0, read(1)), (1, 1.0, 0.0, status("act"))]),
      ("/patterns/P/count", 1.0, &[(0, 4e4, 0.0, read(1_500)), (1, 0.0, 4e4, read(1_500))]),
      ("/patterns/P/count", 0.0, &[(0, 4e4, 0.0, read(1_499)), (1, 0.0, 4e4, read(1_499))]),
      ("/patterns/Q/count", 1.0, &[(0, 4e4, 0.0, read(1_500)), (1, 1e4, 0.0, read(1_500))]),
      ("/patterns/M/count", 1.0, &[(0, 1.0, 0.0, status("error")), (1, 1.0, 0.0, None)]),
    ];
    for (path, expected, calls) in cases {
      let log = RunLogSummary {
        run: &run,
        calls: calls.iter().map(|call| logged(call, window.start)).collect(),
        compactions: Vec::new(),
        result_error: false,
        launch_prompt_chars: None,
        prompt_snapshot_chars: None,
        user_wake: false,
        schedule: None,
      };
      let snapshot = analyze(&data, &[log], &window, None, None).expect("the log is analyzed");
      assert_eq!(snapshot.pointer(path).and_then(Value::as_f64), Some(*expected), "{calls:?}");
    }
  }

  #[test]
  fn c_estimates_the_start_prompt_and_prices_it_as_the_call_paid_it() {
    let sonnet = "claude-sonnet-5-6";
    // The model, its input, cache-write and cache-read tokens, the snapshot and launch characters, then the result.
    for (model, [input, cache_write, cache_read], snapshot, launch, tokens, usd) in [
      (sonnet, [300.0, 2_000.0, 60_000.0], None, None, 49_000.0, 0.0049),
      (sonnet, [0.0, 100_000.0, 0.0], None, None, 49_000.0, 0.1225),
      (sonnet, [0.0, 70_000.0, 0.0], None, None, 70_000.0, 0.175),
      (sonnet, [0.0, 70_000.0, 0.0], None, Some(50_000), 50_000.0, 0.125),
      (sonnet, [0.0, 50_000.0, 0.0], Some(20_000.0), None, 10_820.0, 0.027_05),
      // A provider that records no cache writes pays the input rate for a new context.
      ("gpt-6.2-sol", [70_000.0, 0.0, 0.0], None, None, 70_000.0, 0.14),
    ] {
      let counts = TokenCounts { input, cache_write, cache_read, ..Default::default() };
      let prompt = input + cache_write + cache_read;
      assert_eq!(fixed_start_prompt_tokens(prompt, cache_read, snapshot, launch), tokens);
      let paid = start_prompt_usd(model, tokens, counts);
      assert!((paid - usd).abs() < 1e-9, "{paid} is not {usd}");
    }
  }

  #[test]
  fn a_tool_output_pays_its_first_write_then_its_reads() {
    instance_zone::install("America/Los_Angeles");
    let run = RunMeta::for_test(Path::new(""));
    let log = RunLogSummary {
      run: &run,
      calls: Vec::new(),
      compactions: Vec::new(),
      result_error: false,
      launch_prompt_chars: None,
      prompt_snapshot_chars: None,
      user_wake: false,
      schedule: None,
    };
    let call = |model, [input, cache_write, cache_write_1h, cache_read]: [f64; 4], segment| {
      let counts =
        TokenCounts { input, cache_write, cache_write_1h, cache_read, ..Default::default() };
      ObservedCall {
        log: &log,
        id: "call",
        model,
        timestamp: Timestamp::UNIX_EPOCH,
        day: String::new(),
        counts,
        usd: 0.0,
        prompt_tokens: 0.0,
        subagent: false,
        worker: true,
        tools: &[],
        segment,
      }
    };
    let (sonnet, sol) = ("claude-sonnet-5-6", "gpt-6.2-sol");
    // 10,000 tokens of output, to the nearest character.
    let chars = 18_484;
    // The model, the first later call's input, cache write, one-hour write and read, its segment, then the carry.
    for (model, first, segment, usd, paid) in [
      (sonnet, [0.0, 40_000.0, 40_000.0, 5e4], 0, 0.049, 10),
      (sonnet, [0.0, 40_000.0, 0.0, 5e4], 0, 0.034, 10),
      // No cache-write record: the new output is uncached input.
      (sol, [40_000.0, 0.0, 0.0, 5e4], 0, 0.029, 10),
      (sol, [40_000.0, 0.0, 0.0, 0.0], 0, 0.029, 9),
      // Half of the output was written, split equally between durations. The rest was read.
      (sonnet, [5e3, 5e3, 2_500.0, 5e4], 0, 0.02575, 10),
      // The output was already cached.
      (sonnet, [0.0, 0.0, 0.0, 5e4], 0, 0.01, 10),
      // A compaction right after the output: no later call holds it.
      (sonnet, [0.0, 40_000.0, 40_000.0, 5e4], 1, 0.0, 0),
    ] {
      let mut sequence = vec![call(model, [0.0; 4], 0), call(model, first, segment)];
      sequence.extend((0..9).map(|_| call(model, [0.0, 0.0, 0.0, 5e4], segment)));
      let mut unclaimed = sequence.iter().map(|call| call.counts).collect::<Vec<_>>();
      let (carry, calls) = tool_carry(&sequence, 0, chars, &mut unclaimed);
      assert!((carry - usd).abs() < 1e-5, "{carry} is not {usd}");
      assert_eq!(calls, paid);
    }
    // Two outputs share a write of 15,000 tokens: the second writes 5,000 and reads the rest.
    let first = [0.0, 15_000.0, 15_000.0, 5e4];
    let sequence = [call(sonnet, [0.0; 4], 0), call(sonnet, first, 0)];
    let mut unclaimed = sequence.iter().map(|call| call.counts).collect::<Vec<_>>();
    let mut carry = || tool_carry(&sequence, 0, chars, &mut unclaimed).0;
    let both = carry() + carry();
    assert!((both - 0.0605).abs() < 1e-5, "{both}");

    let read = call(sonnet, [0.0, 0.0, 0.0, 2e4], 0);
    let rewrite = call(sonnet, [0.0, 1e4, 1e4, 0.0], 0);
    let sequence = [call(sonnet, [0.0; 4], 0), read, rewrite];
    let mut unclaimed = sequence.iter().map(|call| call.counts).collect::<Vec<_>>();
    let mut carry = || tool_carry(&sequence, 0, chars, &mut unclaimed);
    let (a, b) = (carry(), carry());
    assert_eq!((a.1, b.1), (2, 2));
    assert!((a.0 + b.0 - 0.042).abs() < 1e-5);
  }

  #[test]
  fn daily_rate_series_aggregates_counts_and_keeps_empty_days_null() {
    let mut rate = RateEvents::ratio("events per 100 calls");
    rate.add_ratio("day-a", 2.0, 4.0);
    let series = rate.to_json(&["day-a".to_string(), "day-b".to_string()]);
    assert_eq!(series["value"], 50.0);
    assert_eq!(series["daily"][0]["value"], 50.0);
    assert!(series["daily"][1]["value"].is_null());
    let mut samples = RateEvents::ratio("median tokens");
    for tokens in [1.0, 10.0, 3.0] {
      samples.add_ratio("day-a", tokens, 1.0);
    }
    assert_eq!(samples.to_json(&[])["value"], 3.0);
  }
}
