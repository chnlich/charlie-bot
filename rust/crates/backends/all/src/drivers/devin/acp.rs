//! The Devin ACP dialect and translator: how Devin's `session/update` notifications read into CharlieBot events and
//! usage, and how a run's raw log mixes live protocol lines with a recovered capture's stored events.
//!
//! The protocol facts come from the live probe of CLI 3000.17.20 (the task's evidence file):
//!
//! - `tool_call` carries no top-level `name`: the tool name is `_meta."cognition.ai/inferenceToolName"`, with `name`,
//!   `title` and `kind` as fallbacks. Its input is `rawInput` and its id `toolCallId`.
//! - A tool's output arrives in `content[].content.text` of `in_progress` `tool_call_update`s; the `completed` update
//!   carries none. The dialect caches the latest text and emits it with the result, so the output is not lost.
//! - A command's exit code arrives in `_meta.terminal_exit.exit_code` of an update that can precede the final one,
//!   and a non-zero exit still ends `completed`.
//! - `_meta."cognition.ai/background"` of an `in_progress` update says the agent moved the call to the background.
//!   Such a call can end `completed` with exit code `-1`, for example when the agent kills its shell: the command has
//!   no exit code.
//! - `rawInput.command` of an `exec` call is the input after the foreground-cap hook rewrote it, a call line. The
//!   dialect stores the command that the line carries, so readers and checks see which command ran.
//! - `usage_update` reports each model inference twice — once bare and once with
//!   `_meta."cognition.ai/subagent_context"` — with identical counts, and the prompt response's `usage` covers only
//!   the final inference. The dialect counts each distinct signature once across consecutive `usage_update`s, so the
//!   pair counts one inference while a genuinely different inference, subagent usage included, still counts.
//!
//! [`DevinTranslate`] is the run's translator: a line with the JSON-RPC `jsonrpc` member goes through the delivery
//! state's codec, and any other line is an event a pre-ACP capture materialized into the raw log, which passes through
//! unchanged so a recovered print-mode turn still delivers its events.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use charliebot_agents::acp::codec::{AcpDialect, Continuation, DialectOutput};
use charliebot_agents::acp::{tool_call_input, tool_call_raw_output};
use charliebot_agents::foreground::{call_line_hex, decode_hex};
use charliebot_agents::provider_refusal::{
  MAX_AUTOMATIC_RETRIES, MAX_WAIT, MAX_WAIT_ALONE, MAX_WAITS_ALONE, stated_reset,
};
use charliebot_agents::transport::silence::TURN_SILENCE_LIMIT;
use charliebot_core::event_types;
use charliebot_services::acp_update::{TOOL_CALL, TOOL_CALL_UPDATE, USAGE_UPDATE, update_kind};
use charliebot_services::acp_usage::{InferenceUpdates, Usage};
use charliebot_services::backend::Translate;
use charliebot_services::midturn_delivery::DeliveryState;
use serde_json::{Value, json};
use time::OffsetDateTime;

/// The `_meta` key Devin puts the inference's tool name under.
const TOOL_NAME_META: &str = "cognition.ai/inferenceToolName";
/// The `_meta` key Devin sets on a call it moved to the background.
const BACKGROUND_META: &str = "cognition.ai/background";
/// The exit code Devin gives a background call that has none.
const NO_EXIT_CODE: i64 = -1;

/// One tool call's state: its name, the best output seen so far, and the announcement and result it already sent.
#[derive(Default)]
struct ToolCall {
  name: String,
  output: Option<String>,
  /// The latest exit code of the call's command, which an update before the final one can report.
  exit_code: Option<i64>,
  /// Whether the agent moved the call to the background.
  background: bool,
  announced: bool,
  result_sent: bool,
}

/// The Devin reading of `session/update`: tool calls with cached in-progress output, and per-inference usage.
pub struct DevinDialect {
  tools: HashMap<String, ToolCall>,
  /// The signature of the latest `usage_update` counted or skipped: the second row of a pair repeats it.
  updates: InferenceUpdates,
  /// Whether the run waits a rate limit out on its own session: no other pool member can take its input, so the
  /// free model's longer resets and longer streaks of refusals are waited out too.
  alone: bool,
}

impl DevinDialect {
  pub fn new() -> Self {
    Self { tools: HashMap::new(), updates: InferenceUpdates::default(), alone: false }
  }

  /// The dialect of a run on its own session, whose rate-limit waits take the longer bounds.
  pub fn waits_alone(mut self, alone: bool) -> Self {
    self.alone = alone;
    self
  }
}

impl AcpDialect for DevinDialect {
  fn update(&mut self, update: &Value) -> Option<DialectOutput> {
    match update_kind(update) {
      Some(TOOL_CALL) => Some(self.tool_call(update)),
      Some(TOOL_CALL_UPDATE) => Some(self.tool_update(update)),
      Some(USAGE_UPDATE) => Some(DialectOutput {
        events: Vec::new(),
        usage: self.updates.observe(update).unwrap_or_default(),
        failed: false,
      }),
      _ => None,
    }
  }

  /// The prompt response's `usage` covers only the final inference; `usage_update` already counted every inference.
  fn counts_response_usage(&self) -> bool {
    false
  }

  /// A turn the model ended without a response keeps its session, which takes `continue` at once. A rate limit keeps
  /// it too, and takes `continue` after a wait: a random time of 1 minute to `MAX_WAIT` for the request limit, and the
  /// stated reset plus up to a minute for a free model's limit whose reset is within the run's bound — `MAX_WAIT`, or
  /// `MAX_WAIT_ALONE` for a run on its own session. The structured error data decides; the JSON-RPC code differs
  /// between CLI builds.
  fn continuation(&self, error: &Value, now: SystemTime, draw: f64) -> Option<Continuation> {
    let data = error.get("data")?;
    if data.get("cognition.ai/retryable").and_then(Value::as_bool) != Some(true) {
      return None;
    }
    let message = error.get("message").and_then(Value::as_str).unwrap_or_default();
    match data.get("cognition.ai/errorKind").and_then(Value::as_str) {
      Some("empty_response") => Some(Continuation::Once),
      Some("unavailable") => match RateLimit::of(message)? {
        RateLimit::Request => Some(Continuation::Wait {
          limit: "request rate limit",
          until: now + REQUEST_WAIT_MIN + (MAX_WAIT - REQUEST_WAIT_MIN).mul_f64(draw),
          cools_until: None,
        }),
        RateLimit::FreeModel => {
          let reset = stated_reset(message, OffsetDateTime::from(now))?;
          let bound = if self.alone { MAX_WAIT_ALONE } else { MAX_WAIT };
          (reset.after <= bound).then(|| Continuation::Wait {
            limit: "free model rate limit",
            until: now + reset.after + FREE_MODEL_JITTER.mul_f64(draw),
            cools_until: Some(reset.resets_at.into()),
          })
        }
      },
      _ => None,
    }
  }

  /// A run on its own session waits a longer streak of rate-limit refusals in a row.
  fn max_waits(&self) -> usize {
    if self.alone { MAX_WAITS_ALONE } else { MAX_AUTOMATIC_RETRIES }
  }
}

/// The shortest wait after the request rate limit: refused requests stay in the limit's 60-second window.
const REQUEST_WAIT_MIN: Duration = Duration::from_secs(60);
/// The longest random time added to a free model's stated reset, so that runs do not all return at once.
const FREE_MODEL_JITTER: Duration = Duration::from_secs(60);

// A run on its own waits out the longest reset plus its jitter, and that wait must end before the silence check does.
const _: () = assert!(
  MAX_WAIT_ALONE.as_secs() + FREE_MODEL_JITTER.as_secs() < TURN_SILENCE_LIMIT.as_secs(),
  "a run on its own must finish its longest rate-limit wait inside TURN_SILENCE_LIMIT"
);

/// The rate limits that a run waits out on its own session.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RateLimit {
  Request,
  FreeModel,
}

impl RateLimit {
  /// The limit that a refusal's text names.
  pub(super) fn of(text: &str) -> Option<Self> {
    if text.contains("Reached request rate limit") {
      Some(Self::Request)
    } else if text.contains("Reached free model rate limit") {
      Some(Self::FreeModel)
    } else {
      None
    }
  }
}

impl DevinDialect {
  /// The `tool_call` notification: the call's announcement, once per `toolCallId`.
  fn tool_call(&mut self, update: &Value) -> DialectOutput {
    let Some(id) = update.get("toolCallId").and_then(Value::as_str).map(str::to_string) else {
      return DialectOutput::default();
    };
    if self.tools.get(&id).is_some_and(|call| call.announced) {
      return DialectOutput::default();
    }
    let name = tool_name(update);
    let mut input = tool_call_input(update);
    if let Some(command) = input.get_mut("command")
      && let Some(written) =
        command.as_str().and_then(call_line_hex).and_then(|hex| decode_hex(hex).ok())
    {
      *command = Value::String(written);
    }
    let call = self.tools.entry(id.clone()).or_default();
    if !name.is_empty() {
      call.name = name.clone();
    }
    call.announced = true;
    DialectOutput {
      events: vec![json!({
        "type": event_types::TOOL_USE,
        "id": id,
        "name": name,
        "input": input,
      })],
      usage: Usage::default(),
      failed: false,
    }
  }

  /// The `tool_call_update` notification: caches the best output, and emits the result once on `completed`/`failed`.
  fn tool_update(&mut self, update: &Value) -> DialectOutput {
    let Some(id) = update.get("toolCallId").and_then(Value::as_str).map(str::to_string) else {
      return DialectOutput::default();
    };
    let call = self.tools.entry(id.clone()).or_default();
    if call.name.is_empty() {
      call.name = tool_name(update);
    }
    if let Some(text) = output_text(update).filter(|text| !text.is_empty()) {
      call.output = Some(text);
    }
    if let Some(code) = update.pointer("/_meta/terminal_exit/exit_code").and_then(Value::as_i64) {
      call.exit_code = Some(code);
    }
    if update.get("_meta").and_then(|meta| meta.get(BACKGROUND_META)).and_then(Value::as_bool)
      == Some(true)
    {
      call.background = true;
    }
    let status = update.get("status").and_then(Value::as_str).unwrap_or_default();
    if !matches!(status, "completed" | "failed") || call.result_sent {
      return DialectOutput::default();
    }
    call.result_sent = true;
    let exit_code = call.exit_code.filter(|code| !(call.background && *code == NO_EXIT_CODE));
    let output = call.output.clone().unwrap_or_else(|| tool_call_raw_output(update).to_string());
    DialectOutput {
      events: vec![json!({
        "type": event_types::TOOL_RESULT,
        (event_types::TOOL_USE_ID): id,
        (event_types::TOOL_NAME): call.name.clone(),
        "content": output,
        // Devin reports a command that exited non-zero as `completed`.
        (event_types::IS_ERROR): status == "failed" || exit_code.is_some_and(|code| code != 0),
      })],
      usage: Usage::default(),
      failed: false,
    }
  }
}

/// The tool name of one notification: Devin's inference name, then the standard fields, then the ACP kind.
fn tool_name(update: &Value) -> String {
  update
    .get("_meta")
    .and_then(|meta| meta.get(TOOL_NAME_META))
    .and_then(Value::as_str)
    .or_else(|| update.get("name").and_then(Value::as_str))
    .or_else(|| update.get("title").and_then(Value::as_str))
    .or_else(|| update.get("kind").and_then(Value::as_str))
    .unwrap_or_default()
    .to_string()
}

/// The text output of one update's `content` blocks: each `content` item's `text`, joined.
fn output_text(update: &Value) -> Option<String> {
  let text = update
    .get("content")?
    .as_array()?
    .iter()
    .filter_map(|item| {
      let content = item.get("content")?;
      (content.get("type").and_then(Value::as_str) == Some("text"))
        .then(|| content.get("text").and_then(Value::as_str))
        .flatten()
    })
    .collect::<Vec<_>>()
    .join("");
  (!text.is_empty()).then_some(text)
}

/// The translator of one Devin run: protocol lines through the delivery codec, materialized capture events through.
pub struct DevinTranslate {
  state: Arc<DeliveryState>,
}

impl DevinTranslate {
  pub fn new(state: Arc<DeliveryState>) -> Self {
    Self { state }
  }
}

impl Translate for DevinTranslate {
  fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>> {
    if raw.get("jsonrpc").is_none() {
      return Ok(vec![raw]);
    }
    self.state.observe(&raw)
  }
}

#[cfg(test)]
mod tests {
  use charliebot_agents::acp::codec::{AcpCodec, SESSION_ID, SharedSession};
  use charliebot_services::acp_usage::{FIRST_PROMPT_ID, Usage};
  use charliebot_services::midturn_delivery::{MidturnCodec, MidturnSignal};
  use charliebot_store::run_records::RAW_LOG_NAME;
  use serde_json::json;
  use std::pin::Pin;
  use std::sync::atomic::{AtomicBool, Ordering};
  use std::sync::{Arc, Mutex};
  use std::task::{Context, Poll};
  use tempfile::TempDir;
  use tokio::io::AsyncWrite;

  use super::*;

  /// One `session/update` notification carrying `fields` merged into its `update` object.
  fn update(kind: &str, fields: Value) -> Value {
    let mut update = json!({"sessionUpdate": kind});
    update.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    json!({"jsonrpc": "2.0", "method": "session/update",
      "params": {"sessionId": "session-1", "update": update}})
  }

  fn dialect() -> DevinDialect {
    DevinDialect::new()
  }

  /// One `usage_update` notification's `_meta` counts, bare or with the subagent context the probe pairs it with.
  fn usage_row(input: i64, output: i64, cache_read: i64, subagent: bool) -> Value {
    let mut meta = json!({
      "cognition.ai/inputTokens": input,
      "cognition.ai/outputTokens": output,
      "cognition.ai/cachedReadTokens": cache_read,
      "cognition.ai/cachedWriteTokens": 0,
    });
    if subagent {
      meta["cognition.ai/subagent_context"] = json!({"parentAgentId": "root"});
    }
    update("usage_update", json!({"used": input + output, "size": 262144, "_meta": meta}))
  }

  #[test]
  fn a_tool_call_reads_its_name_from_meta_and_input_from_raw_input() {
    let mut dialect = dialect();
    let notification = update(
      "tool_call",
      json!({
        "toolCallId": "call-1",
        "title": "Ran charliebot",
        "kind": "execute",
        "rawInput": {"command": "ls", "timeout": 1000},
        "_meta": {"cognition.ai/inferenceToolName": "exec"},
      }),
    );
    let output = dialect.update(&notification["params"]["update"]).unwrap();
    assert_eq!(
      output.events,
      vec![json!({
        "type": "tool_use",
        "id": "call-1",
        "name": "exec",
        "input": {"command": "ls", "timeout": 1000},
      })]
    );
  }

  #[test]
  fn a_call_line_is_stored_as_the_command_it_carries() {
    let written = "cd /tmp && echo 'é'";
    let line = charliebot_agents::foreground::call_command(written);
    // An odd length, a shell suffix and a multi-byte character after the prefix are no call line.
    let malformed = ["abc", "6c73 && ls", "aéb"]
      .map(|tail| format!("charliebot foreground-call --cmd-hex {tail}"));
    let cases = std::iter::once((line, written.to_string()))
      .chain(malformed.map(|command| (command.clone(), command)));
    for (reported, stored) in cases {
      let notification = update(
        "tool_call",
        json!({"toolCallId": "call-1", "rawInput": {"command": reported, "timeout": 5}}),
      );
      let output = dialect().update(&notification["params"]["update"]).unwrap();
      assert_eq!(output.events[0]["input"], json!({"command": stored, "timeout": 5}));
    }
  }

  #[test]
  fn a_tool_result_carries_the_output_an_in_progress_update_reported() {
    let mut dialect = dialect();
    dialect
      .update(
        &update(
          "tool_call",
          json!({
            "toolCallId": "call-1",
            "rawInput": {"command": "printf hi"},
            "_meta": {"cognition.ai/inferenceToolName": "exec"},
          }),
        )["params"]["update"],
      )
      .unwrap();
    // The in-progress update carries the output; the completed one carries none.
    dialect
      .update(
        &update(
          "tool_call_update",
          json!({
            "toolCallId": "call-1",
            "status": "in_progress",
            "content": [{"type": "content", "content": {"type": "text", "text": "hi"}}],
          }),
        )["params"]["update"],
      )
      .unwrap();
    let completed = dialect
      .update(
        &update(
          "tool_call_update",
          json!({
            "toolCallId": "call-1",
            "status": "completed",
          }),
        )["params"]["update"],
      )
      .unwrap();
    assert_eq!(
      completed.events,
      vec![json!({
        "type": "tool_result",
        "tool_use_id": "call-1",
        "tool_name": "exec",
        "content": "hi",
        "is_error": false,
      })]
    );
    // A repeated completion emits nothing.
    assert!(
      dialect
        .update(
          &update(
            "tool_call_update",
            json!({
              "toolCallId": "call-1",
              "status": "completed",
            })
          )["params"]["update"]
        )
        .unwrap()
        .events
        .is_empty()
    );
  }

  #[test]
  fn a_non_zero_exit_code_in_an_earlier_update_marks_the_result_an_error() {
    let mut dialect = dialect();
    for (id, code, is_error) in [("call-1", 1, true), ("call-2", 0, false)] {
      let exit = json!({"toolCallId": id, "status": "in_progress",
        "_meta": {"terminal_exit": {"exit_code": code}}});
      dialect.update(&update("tool_call_update", exit)["params"]["update"]).unwrap();
      let done = json!({"toolCallId": id, "status": "completed"});
      let result = dialect.update(&update("tool_call_update", done)["params"]["update"]).unwrap();
      assert_eq!(result.events[0]["is_error"], json!(is_error), "exit code {code}");
    }
  }

  #[test]
  fn a_hook_notice_is_stored_with_an_empty_input() {
    let notice = json!({"toolCallId": "hook-1", "title": "Hook block: scan-guard (pre_tool)",
      "status": "completed", "_meta": {"cognition.ai/eventType": "hook_execution"}});
    let output = dialect().update(&update("tool_call", notice)["params"]["update"]).unwrap();
    assert_eq!(output.events[0]["input"], json!({}));
  }

  #[test]
  fn a_background_call_is_an_error_only_with_an_exit_code_of_its_own_or_a_failure() {
    let mut dialect = dialect();
    for (id, code, status, is_error) in [
      ("call-1", -1, "completed", false),
      ("call-2", 2, "completed", true),
      ("call-3", -1, "failed", true),
    ] {
      let moved = json!({"toolCallId": id, "status": "in_progress",
        "_meta": {"cognition.ai/background": true}});
      dialect.update(&update("tool_call_update", moved)["params"]["update"]).unwrap();
      let done = json!({"toolCallId": id, "status": status,
        "_meta": {"terminal_exit": {"exit_code": code, "signal": null}}});
      let result = dialect.update(&update("tool_call_update", done)["params"]["update"]).unwrap();
      assert_eq!(result.events[0]["is_error"], json!(is_error), "{id}");
    }
  }

  #[test]
  fn a_failed_tool_call_marks_its_result_an_error() {
    let mut dialect = dialect();
    dialect
      .update(
        &update(
          "tool_call",
          json!({
            "toolCallId": "call-9",
            "_meta": {"cognition.ai/inferenceToolName": "write"},
          }),
        )["params"]["update"],
      )
      .unwrap();
    let failed = dialect
      .update(
        &update(
          "tool_call_update",
          json!({
            "toolCallId": "call-9",
            "status": "failed",
            "content": [{"type": "content", "content": {"type": "text", "text": "denied"}}],
          }),
        )["params"]["update"],
      )
      .unwrap();
    assert_eq!(failed.events[0]["is_error"], json!(true));
    assert_eq!(failed.events[0]["content"], "denied");
  }

  /// The probe's two inferences, each reported bare and with `subagent_context`: the golden counts of a tool turn.
  #[test]
  fn paired_usage_updates_count_each_inference_once() {
    let mut dialect = dialect();
    let mut total = Usage::default();
    for notification in [
      usage_row(14788, 191, 10624, false),
      usage_row(14788, 191, 10624, true),
      usage_row(15009, 16, 10752, false),
      usage_row(15009, 16, 10752, true),
    ] {
      total.add(&dialect.update(&notification["params"]["update"]).unwrap().usage);
    }
    assert_eq!(total.input, 29797);
    assert_eq!(total.output, 207);
    assert_eq!(total.cache_read, 21376);
    assert_eq!(total.cache_creation, 0);
  }

  #[test]
  fn a_later_inference_with_different_counts_still_counts() {
    let mut dialect = dialect();
    let mut total = Usage::default();
    for notification in [
      usage_row(10, 1, 0, false),
      usage_row(10, 1, 0, true),
      usage_row(20, 2, 0, false),
      usage_row(20, 2, 0, true),
    ] {
      total.add(&dialect.update(&notification["params"]["update"]).unwrap().usage);
    }
    assert_eq!(total.input, 30);
    assert_eq!(total.output, 3);
  }

  #[test]
  fn the_response_usage_does_not_count_besides_the_updates() {
    assert!(!DevinDialect::new().counts_response_usage());
  }

  /// The codec with the Devin dialect sums the probe's usage exactly once and keeps the dialect's events.
  #[test]
  fn the_codec_counts_the_probes_usage_once_and_ignores_the_response_usage() {
    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let mut codec = AcpCodec::with_dialect(session, Some(Box::new(DevinDialect::new())));
    codec
      .observe(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "session-1"}}))
      .unwrap();
    codec.encode_prompt("run the probe").unwrap();
    for notification in [
      usage_row(14788, 191, 10624, false),
      usage_row(14788, 191, 10624, true),
      usage_row(15009, 16, 10752, false),
      usage_row(15009, 16, 10752, true),
    ] {
      codec.observe(&notification).unwrap();
    }
    let ended = codec
      .observe(&json!({"jsonrpc": "2.0", "id": FIRST_PROMPT_ID, "result": {
        "stopReason": "end_turn",
        "usage": {"inputTokens": 15009, "outputTokens": 16, "cachedReadTokens": 10752},
      }}))
      .unwrap();
    let result = ended.events.iter().find(|event| event["type"] == "result").unwrap();
    assert_eq!(result["usage"][event_types::USAGE_INPUT_TOKENS], 29797);
    assert_eq!(result["usage"][event_types::USAGE_OUTPUT_TOKENS], 207);
    assert_eq!(result["usage"][event_types::USAGE_CACHE_READ_INPUT_TOKENS], 21376);
  }

  /// The result of a Devin turn is the text after its last tool call. The dialect claims the tool call itself, and the
  /// codec still ends the preamble before it.
  #[test]
  fn a_devin_result_is_the_text_after_its_last_tool_call() {
    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let mut codec = AcpCodec::with_dialect(session, Some(Box::new(DevinDialect::new())));
    codec
      .observe(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "session-1"}}))
      .unwrap();
    codec.encode_prompt("check the codec").unwrap();
    codec
      .observe(&update(
        "agent_message_chunk",
        json!({"content": {"type": "text", "text": "I will check."}}),
      ))
      .unwrap();
    codec
      .observe(&update(
        "tool_call",
        json!({"toolCallId": "call-1", "rawInput": {"command": "ls"},
          "_meta": {"cognition.ai/inferenceToolName": "exec"}}),
      ))
      .unwrap();
    codec
      .observe(&update(
        "agent_message_chunk",
        json!({"content": {"type": "text", "text": "It is fine."}}),
      ))
      .unwrap();
    let ended = codec
      .observe(
        &json!({"jsonrpc": "2.0", "id": FIRST_PROMPT_ID, "result": {"stopReason": "end_turn"}}),
      )
      .unwrap();
    let result = ended.events.iter().find(|event| event["type"] == "result").unwrap();
    assert_eq!(result["result"], "It is fine.");
  }

  /// A Devin codec with the initial prompt written, and the rejection of request `id` with `data`.
  fn prompted() -> AcpCodec {
    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let mut codec = AcpCodec::with_dialect(session, Some(Box::new(DevinDialect::new())));
    codec
      .observe(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "session-1"}}))
      .unwrap();
    codec.encode_prompt("run the turn").unwrap();
    codec
  }

  fn rejection(id: u64, data: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {
      "code": -32021, "message": "The model ended its turn without a response.", "data": data}})
  }

  fn empty_response(id: u64) -> Value {
    rejection(
      id,
      json!({"cognition.ai/errorKind": "empty_response", "cognition.ai/retryable": true}),
    )
  }

  #[test]
  fn an_empty_response_owes_one_continuation_and_a_second_one_fails_the_turn() {
    let mut codec = prompted();
    let first = codec.observe(&empty_response(4)).unwrap();
    assert!(first.signals.is_empty());
    assert!(first.events.iter().all(|event| event["type"] == event_types::SYSTEM));
    assert!(!codec.turn_may_end());
    let written = codec.take_system_input().unwrap().expect("a continuation is owed");
    let line: Value = serde_json::from_slice(&written.line).unwrap();
    assert_eq!(line["params"]["prompt"][0]["text"], "continue");
    assert!(codec.take_system_input().unwrap().is_none());

    let second = codec.observe(&empty_response(5)).unwrap();
    assert_eq!(second.signals, vec![MidturnSignal::TurnEnded { succeeded: false }]);
    assert!(second.events.iter().any(|event| event["type"] == event_types::ERROR));
    assert!(codec.take_system_input().unwrap().is_none());
  }

  #[test]
  fn an_answered_continuation_makes_the_turn_succeed() {
    let mut codec = prompted();
    codec.observe(&empty_response(4)).unwrap();
    codec.take_system_input().unwrap().unwrap();
    let answered = codec.observe(&json!({"jsonrpc": "2.0", "id": 5, "result": {}})).unwrap();
    assert_eq!(answered.signals, vec![MidturnSignal::TurnEnded { succeeded: true }]);
    assert_eq!(answered.events[0][event_types::IS_ERROR], Value::Null);
  }

  #[test]
  fn only_a_retryable_empty_response_is_continued() {
    for data in [
      json!({"cognition.ai/errorKind": "unavailable", "cognition.ai/retryable": true}),
      json!({"cognition.ai/errorKind": "empty_response", "cognition.ai/retryable": false}),
      Value::Null,
    ] {
      let mut codec = prompted();
      let observed = codec.observe(&rejection(4, data)).unwrap();
      assert_eq!(observed.signals, vec![MidturnSignal::TurnEnded { succeeded: false }]);
      assert!(codec.take_system_input().unwrap().is_none());
    }
  }

  /// A restarted server reads the rejection again. The input log holds the continuation, so it is not written twice.
  #[test]
  fn a_logged_continuation_is_not_owed_again_after_a_restart() {
    let mut codec = prompted();
    codec.restore_system_input("5").unwrap();
    codec.observe(&empty_response(4)).unwrap();
    assert!(codec.take_system_input().unwrap().is_none());
  }

  /// The request-limit refusal of request `id`.
  fn request_limit(id: u64) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32010,
      "message": "Reached request rate limit. Your limit will reset in 15 seconds (at 05:40 UTC).",
      "data": {"cognition.ai/errorKind": "unavailable", "cognition.ai/retryable": true}}})
  }

  fn free_limit(reset: &str) -> Value {
    json!({"code": -32010,
      "message": format!("Reached free model rate limit. Your limit will reset in {reset}."),
      "data": {"cognition.ai/errorKind": "unavailable", "cognition.ai/retryable": true}})
  }

  /// Ends the running wait and writes the continuation.
  fn resume_after_wait(codec: &mut AcpCodec) {
    assert!(codec.take_system_input().unwrap().is_none(), "nothing goes out during the wait");
    assert!(!codec.turn_may_end());
    codec.end_system_input_wait();
    codec.take_system_input().unwrap().expect("a continuation is owed");
  }

  #[test]
  fn each_rate_limit_waits_its_own_time() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let wait = |error: &Value, draw| match dialect().continuation(error, now, draw) {
      Some(Continuation::Wait { until, .. }) => Some(until.duration_since(now).unwrap().as_secs()),
      _ => None,
    };
    let request = &request_limit(4)["error"];
    assert_eq!(wait(request, 0.0), Some(60));
    assert_eq!(wait(request, 0.5), Some(180));
    assert_eq!(wait(&free_limit("22 seconds"), 0.5), Some(52));
    assert_eq!(wait(&free_limit("1 hour 6 minutes"), 0.5), None);
  }

  /// The dialect of a run on its own waits resets of up to 55 minutes; every other run keeps 5 minutes.
  #[test]
  fn a_run_on_its_own_waits_a_far_reset() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let waits = |alone, reset: &str| {
      let dialect = DevinDialect::new().waits_alone(alone);
      dialect.continuation(&free_limit(reset), now, 0.5).is_some()
    };
    assert!(waits(true, "31 minutes"));
    assert!(waits(true, "55 minutes"));
    assert!(!waits(true, "56 minutes"));
    assert!(!waits(true, "1 hour 6 minutes"));
    assert!(!waits(false, "31 minutes"));
  }

  #[test]
  fn an_empty_response_to_another_prompt_cannot_shorten_a_wait() {
    let mut codec = prompted();
    codec.encode_input("m1", "also this").unwrap().unwrap();
    codec.observe(&request_limit(4)).unwrap();
    codec.observe(&empty_response(5)).unwrap();
    resume_after_wait(&mut codec);
    assert!(codec.take_system_input().unwrap().is_none());
  }

  #[test]
  fn replay_counts_one_wait_for_two_prompts_covered_by_one_continuation() {
    let mut codec = prompted();
    codec.encode_input("m1", "also this").unwrap().unwrap();
    codec.restore_system_input("6").unwrap();
    codec.observe(&request_limit(4)).unwrap();
    codec.observe(&request_limit(5)).unwrap();
    assert!(codec.system_input_wait().is_none());
    assert!(codec.take_system_input().unwrap().is_none());
  }

  #[test]
  fn a_tool_call_starts_the_wait_count_again_before_usage_arrives() {
    let mut codec = prompted();
    for id in 4..6 {
      codec.observe(&request_limit(id)).unwrap();
      resume_after_wait(&mut codec);
    }
    codec.observe(&update("tool_call", json!({"toolCallId": "call-1"}))).unwrap();
    for id in 6..9 {
      codec.observe(&request_limit(id)).unwrap();
      resume_after_wait(&mut codec);
    }
    let answer = codec.observe(&json!({"id": 9, "result": {"stopReason": "end_turn"}})).unwrap();
    assert_eq!(answer.signals, vec![MidturnSignal::TurnEnded { succeeded: true }]);
  }

  #[test]
  fn three_waits_in_a_row_are_taken_and_an_answer_starts_the_count_again() {
    let mut codec = prompted();
    let mut id = FIRST_PROMPT_ID;
    for _ in 0..2 {
      codec.observe(&request_limit(id)).unwrap();
      resume_after_wait(&mut codec);
      id += 1;
    }
    // An answered inference starts the count again.
    codec.observe(&usage_row(10, 1, 0, false)).unwrap();
    for _ in 0..3 {
      codec.observe(&request_limit(id)).unwrap();
      resume_after_wait(&mut codec);
      id += 1;
    }
    let refused = codec.observe(&request_limit(id)).unwrap();
    assert_eq!(refused.signals, vec![MidturnSignal::TurnEnded { succeeded: false }]);
    assert!(refused.events.iter().any(|event| event["type"] == event_types::ERROR));
  }

  /// A codec rebuilt during a wait owes the continuation, counted from the output's time, and one rebuilt after the
  /// write owes nothing.
  #[test]
  fn a_restarted_codec_keeps_its_wait_and_writes_one_continuation() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(RAW_LOG_NAME), format!("{}\n", request_limit(4))).unwrap();
    for written in [false, true] {
      let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
      let mut codec = AcpCodec::with_dialect(session, Some(Box::new(DevinDialect::new())));
      let mut keys = vec!["4".to_string()];
      if written {
        keys.push("5".to_string());
        codec.restore_system_input("5").unwrap();
      }
      codec.resume(&keys, dir.path(), 0).unwrap();
      codec.observe(&request_limit(4)).unwrap();
      assert_eq!(codec.system_input_wait().is_some(), !written);
      codec.end_system_input_wait();
      assert_eq!(codec.take_system_input().unwrap().is_some(), !written);
    }
  }

  /// A codec rebuilt during a 31-minute wait of a run on its own sends `continue` once.
  #[test]
  fn a_restarted_codec_of_a_run_on_its_own_continues_once_after_a_long_wait() {
    let dir = tempfile::tempdir().unwrap();
    let refusal = json!({"jsonrpc": "2.0", "id": 4, "error": free_limit("31 minutes")});
    std::fs::write(dir.path().join(RAW_LOG_NAME), format!("{refusal}\n")).unwrap();
    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let dialect = DevinDialect::new().waits_alone(true);
    let mut codec = AcpCodec::with_dialect(session, Some(Box::new(dialect)));
    codec.resume(&["4".to_string()], dir.path(), 0).unwrap();
    codec.observe(&refusal).unwrap();
    resume_after_wait(&mut codec);
    assert!(codec.take_system_input().unwrap().is_none());
  }

  /// A writer that keeps each line it is given.
  #[derive(Clone, Default)]
  struct Lines(Arc<Mutex<Vec<u8>>>);

  impl AsyncWrite for Lines {
    fn poll_write(
      self: Pin<&mut Self>,
      _cx: &mut Context<'_>,
      buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
      self.0.lock().unwrap().extend_from_slice(buf);
      Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
      Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
      Poll::Ready(Ok(()))
    }
  }

  impl Lines {
    fn prompts(&self) -> Vec<String> {
      String::from_utf8(self.0.lock().unwrap().clone())
        .unwrap()
        .lines()
        .map(|line| {
          let line: Value = serde_json::from_str(line).unwrap();
          line["params"]["prompt"][0]["text"].as_str().unwrap().to_string()
        })
        .collect()
    }
  }

  /// A message offered during a wait goes out once, after the continuation; a process that exited takes neither. A run
  /// on its own waiting out a free model's 31 minutes behaves the same.
  #[tokio::test(start_paused = true)]
  async fn a_wait_holds_a_message_until_it_ends_and_an_exited_process_takes_nothing() {
    for (exits, alone) in [(false, false), (true, false), (false, true), (true, true)] {
      let dir = tempfile::tempdir().unwrap();
      let mut codec = prompted_codec();
      let mut refusal = request_limit(4);
      let mut wait = MAX_WAIT;
      if alone {
        let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
        let dialect = DevinDialect::new().waits_alone(true);
        codec = AcpCodec::with_dialect(session, Some(Box::new(dialect)));
        codec.observe(&json!({"id": 2, "result": {"sessionId": "session-1"}})).unwrap();
        refusal["error"] = free_limit("31 minutes");
        wait = Duration::from_secs(32 * 60);
      }
      let state = DeliveryState::new("run-wait", Box::new(codec));
      state.set_run_dir(dir.path()).unwrap();
      let lines = Lines::default();
      let exited = Arc::new(AtomicBool::new(false));
      let probe = Arc::clone(&exited);
      state
        .write_prompt(
          Box::new(lines.clone()),
          Arc::new(move || probe.load(Ordering::SeqCst)),
          "task",
        )
        .await
        .unwrap();
      state.observe(&refusal).unwrap();
      state.settle_turn().await.unwrap();

      let message = vec![("m1".to_string(), "also this".to_string())];
      assert!(state.offer(message.clone()).await.unwrap().is_empty());
      assert!(state.offer(message).await.unwrap().is_empty());
      assert_eq!(lines.prompts(), ["task"]);
      exited.store(exits, Ordering::SeqCst);
      tokio::time::sleep(wait + Duration::from_secs(1)).await;

      let expected: &[&str] = if exits { &["task"] } else { &["task", "continue", "also this"] };
      assert_eq!(lines.prompts(), expected);
    }
  }

  fn prompted_codec() -> AcpCodec {
    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let mut codec = AcpCodec::with_dialect(session, Some(Box::new(DevinDialect::new())));
    codec
      .observe(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "session-1"}}))
      .unwrap();
    codec
  }

  /// A codec rebuilt for a taken-over run: no launch session, and a raw log that starts with a `session/load`
  /// answer naming no session id while its `session/update` lines carry `params.sessionId`.
  fn taken_over_codec() -> (TempDir, AcpCodec) {
    let dir = tempfile::tempdir().unwrap();
    let session_update = |text: &str| {
      json!({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": "devin-sess", "update": {"sessionUpdate": "agent_message_chunk",
          "content": {"type": "text", "text": text}}}})
    };
    let before = [
      json!({"jsonrpc": "2.0", "id": SESSION_ID, "result": {"modes": {}}}),
      session_update("working"),
      session_update("on it"),
    ]
    .iter()
    .map(|line| format!("{line}\n"))
    .collect::<String>();
    std::fs::write(dir.path().join(RAW_LOG_NAME), &before).unwrap();
    let session: SharedSession = Arc::new(Mutex::new(None));
    let mut codec = AcpCodec::with_dialect(session, Some(Box::new(DevinDialect::new())));
    codec.resume(&["4".to_string()], dir.path(), before.len() as u64).unwrap();
    (dir, codec)
  }

  /// The retryable rejection of a taken-over run continues the session its log names.
  #[test]
  fn a_taken_over_codec_continues_on_the_session_its_log_names() {
    let (_dir, mut codec) = taken_over_codec();
    codec.observe(&empty_response(4)).unwrap();
    let written = codec.take_system_input().unwrap().expect("a continuation is owed");
    let line: Value = serde_json::from_slice(&written.line).unwrap();
    assert_eq!(line["params"]["sessionId"], "devin-sess");
  }

  /// A mid-turn message of a taken-over run names the session its log holds.
  #[test]
  fn a_taken_over_codec_takes_a_mid_turn_message_on_the_session_its_log_names() {
    let (_dir, mut codec) = taken_over_codec();
    let written = codec.encode_input("m1", "also this").unwrap().expect("the turn takes input");
    let line: Value = serde_json::from_slice(&written.line).unwrap();
    assert_eq!(line["params"]["sessionId"], "devin-sess");
  }
}
