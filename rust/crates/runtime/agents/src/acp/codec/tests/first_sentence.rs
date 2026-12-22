//! The codec's early row for the first sentence of each prompt's answer.

use charliebot_core::config::BackendsConfig;
use charliebot_store::aggregator::MessageAggregator;

use super::*;

fn continued(text: &str) -> Value {
  let mut event = make_text_event(text);
  event[event_types::CONTINUES_TEXT] = json!(true);
  event
}

fn thought(text: &str) -> Value {
  update(json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": text}}))
}

/// The committed messages of the frames that the events give, fed with or without stream frames, and the streamed text.
fn messages(events: &[Value], live: bool) -> (Vec<Value>, String) {
  let mut aggregator = MessageAggregator::new(0, live, BackendsConfig::default());
  let mut frames = Vec::new();
  for event in events {
    frames.extend(aggregator.feed(event).unwrap());
  }
  frames.extend(aggregator.flush_pending());
  let mut messages: Vec<Value> = Vec::new();
  let mut streamed = String::new();
  for frame in frames {
    match frame["type"].as_str() {
      Some("message") => messages.push(frame["message"].clone()),
      Some("message_update") => {
        let id = &frame["message"]["id"];
        let position = messages.iter().position(|message| &message["id"] == id).unwrap();
        messages[position] = frame["message"].clone();
      }
      _ => streamed.push_str(frame["append"].as_str().unwrap_or_default()),
    }
  }
  (messages, streamed)
}

const CHUNKS: [&str; 3] = ["The first sentence. ", "The second one. ", "The third one."];

fn three_sentence_rows() -> Vec<Value> {
  let mut codec = codec();
  codec.encode_prompt("Answer").unwrap();
  let mut events = Vec::new();
  for text in CHUNKS {
    events.extend(codec.observe(&chunk(text.trim_end())).unwrap().events);
  }
  events.extend(codec.observe(&response(4, usage(1, 1, 0))).unwrap().events);
  events.pop();
  events
}

/// The two rows of one answer are one chat message, live and on a reload.
#[test]
fn an_answer_in_two_rows_is_one_message() {
  let rows = three_sentence_rows();
  assert_eq!(rows.len(), 2);
  assert_eq!(rows[1][event_types::CONTINUES_TEXT], true);
  let whole: String = CHUNKS.iter().map(|text| text.trim_end()).collect();

  let (live, streamed) = messages(&rows, true);
  assert_eq!(streamed, whole);
  let (reloaded, _) = messages(&rows, false);
  let (one_row, _) = messages(&[make_text_event(&whole)], false);
  for found in [&live, &reloaded] {
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["content"], one_row[0]["content"]);
  }
  assert_eq!(reloaded[0]["id"], "legacy:1", "the id rule of a draft: the newest row names it");
}

/// A user message between the rows commits the first one early, and the rest joins that message. A history slice that
/// starts between the rows keeps the rest as a message of its own.
#[test]
fn a_continued_row_joins_a_committed_message_and_survives_a_cut_history() {
  let rows = three_sentence_rows();
  let user = json!({"type": "user", "content": "and also this"});
  let events = [rows[0].clone(), user, rows[1].clone()];
  let whole: String = CHUNKS.iter().map(|text| text.trim_end()).collect();
  for live in [true, false] {
    let (found, _) = messages(&events, live);
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found[0]["content"], whole.as_str());
    assert_eq!(found[1]["role"], "user");
  }
  let (cut, _) = messages(&rows[1..], false);
  assert_eq!(cut[0]["content"], rows[1]["message"]["content"][0]["text"]);
}

/// A tool call or a thought between the first sentence and the later text leaves every row unmarked.
#[test]
fn a_row_after_a_tool_call_or_a_thought_carries_no_mark() {
  for between in [tool_call("call-1"), thought("hm")] {
    let mut codec = codec();
    codec.encode_prompt("Check").unwrap();
    let mut events = codec.observe(&chunk("I will check.")).unwrap().events;
    events.extend(codec.observe(&between).unwrap().events);
    events.extend(codec.observe(&chunk("The answer")).unwrap().events);
    events.extend(codec.observe(&response(4, usage(1, 1, 0))).unwrap().events);
    assert!(events.iter().all(|event| event.get(event_types::CONTINUES_TEXT).is_none()));
    let texts: Vec<Value> =
      events.iter().filter(|event| event["type"] == event_types::ASSISTANT).cloned().collect();
    assert_eq!(texts, [make_text_event("I will check."), make_text_event("The answer")]);
  }
}

/// The first sentence of a prompt's answer is a row as soon as the chunk that ends it arrives — before the
/// `usage_update` and `tool_call` that follow, which then emit no second text row.
#[test]
fn the_first_sentence_is_a_row_before_the_updates_that_follow_it() {
  let mut codec = codec();
  codec.encode_prompt("Check").unwrap();
  assert!(codec.observe(&chunk("I will ")).unwrap().events.is_empty());
  let sentence = codec.observe(&chunk("check the codec.")).unwrap();
  assert_eq!(sentence.events, vec![make_text_event("I will check the codec.")]);
  let usage =
    codec.observe(&update(json!({"sessionUpdate": "usage_update", "used": 1, "size": 2}))).unwrap();
  assert!(usage.events.is_empty());
  let call = codec.observe(&tool_call("call-1")).unwrap();
  assert_eq!(call.events.len(), 1);
  assert_eq!(call.events[0]["type"], event_types::TOOL_USE);
}

/// A long answer without a tool call stores the first sentence and the rest as two rows; the joined rows are the
/// joined chunks and the result keeps the whole answer.
#[test]
fn a_long_answer_is_the_first_sentence_and_the_rest() {
  let mut codec = codec();
  codec.encode_prompt("Answer").unwrap();
  let first = codec.observe(&chunk("The first sentence ends here.")).unwrap();
  assert_eq!(first.events, vec![make_text_event("The first sentence ends here.")]);
  codec.observe(&chunk(" The rest of the answer ")).unwrap();
  codec.observe(&chunk("keeps going without a tool call.")).unwrap();
  let ended = codec.observe(&response(4, usage(1, 1, 0))).unwrap();
  assert_eq!(
    ended.events[0],
    continued(" The rest of the answer keeps going without a tool call.")
  );
  assert_eq!(ended.events[1]["type"], event_types::RESULT);
  assert_eq!(
    ended.events[1]["result"],
    "The first sentence ends here. The rest of the answer keeps going without a tool call."
  );
}

/// Sentence ends in Chinese and in English, and a line break at the end of the held text ends one too.
#[test]
fn the_first_sentence_end_reads_cjk_latin_and_line_breaks() {
  for (chunks, row) in [
    (vec!["我先看一下。"], "我先看一下。"),
    (vec!["Done!"], "Done!"),
    (vec!["Really?"], "Really?"),
    (vec!["First line\n"], "First line\n"),
  ] {
    let mut codec = codec();
    codec.encode_prompt("Check").unwrap();
    let mut events = Vec::new();
    for text in chunks {
      events.extend(codec.observe(&chunk(text)).unwrap().events);
    }
    assert_eq!(events, vec![make_text_event(row)]);
  }
}

/// A period that a number, a list marker, an abbreviation or a file name owns does not end the first sentence, and a
/// first text with no end mark keeps today's closing rule.
#[test]
fn the_first_sentence_end_skips_non_sentence_periods() {
  for text in [
    "It is version 1.5 of the codec",
    "The steps are\n1. Check the codec",
    "Tools like e.g. this one help",
    "Edit memo.md and its config",
    "No end mark here",
  ] {
    let mut codec = codec();
    codec.encode_prompt("Check").unwrap();
    assert!(codec.observe(&chunk(text)).unwrap().events.is_empty());
    let ended = codec.observe(&tool_call("call-1")).unwrap();
    assert_eq!(ended.events[0], make_text_event(text), "{text}");
  }
}

/// A second prompt in the same turn gets its own early first sentence, even when it was written while the first
/// prompt's answer was still streaming.
#[test]
fn each_prompts_first_sentence_is_a_row() {
  let mut codec = codec();
  codec.encode_prompt("First").unwrap();
  codec.encode_input("m2", "Second").unwrap().unwrap();
  let first = codec.observe(&chunk("Checking the first.")).unwrap();
  assert_eq!(first.events, vec![make_text_event("Checking the first.")]);
  codec.observe(&tool_call("call-1")).unwrap();
  codec.observe(&response(4, usage(1, 1, 0))).unwrap();
  let second = codec.observe(&chunk("Now the second.")).unwrap();
  assert_eq!(second.events, vec![make_text_event("Now the second.")]);
  codec.observe(&chunk(" Rest of the second answer.")).unwrap();
  let ended = codec.observe(&response(5, usage(1, 1, 0))).unwrap();
  assert_eq!(ended.events[0], continued(" Rest of the second answer."));
  assert_eq!(ended.events[1]["result"], "Now the second. Rest of the second answer.");
}

/// A codec resumed inside the first sentence emits the whole held text once the sentence completes; resumed right at
/// or after it, the replayed run does not emit again.
#[test]
fn a_codec_resumed_inside_at_and_after_the_first_sentence_stores_each_chunk_once() {
  let session_answer =
    json!({"jsonrpc": "2.0", "id": SESSION_ID, "result": {"sessionId": "session-1"}});
  for (before_chunks, after_chunks, rows, marked) in [
    (
      vec![chunk("I will ")],
      vec![chunk("check the codec."), tool_call("call-1")],
      vec!["I will check the codec."],
      false,
    ),
    (
      vec![chunk("I will check the codec.")],
      vec![chunk(" Next step."), response(4, usage(1, 1, 0))],
      vec![" Next step."],
      true,
    ),
    (
      vec![chunk("I will check the codec."), tool_call("call-1")],
      vec![chunk("The answer is fine."), response(4, usage(1, 1, 0))],
      vec!["The answer is fine."],
      false,
    ),
  ] {
    let dir = tempfile::tempdir().unwrap();
    let before = std::iter::once(&session_answer)
      .chain(before_chunks.iter())
      .map(|line| format!("{line}\n"))
      .collect::<String>();
    std::fs::write(dir.path().join(RAW_LOG_NAME), &before).unwrap();

    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let mut codec = AcpCodec::new(session);
    codec.resume(&["4".to_string()], dir.path(), before.len() as u64).unwrap();
    let mut texts = Vec::new();
    for notification in after_chunks {
      for event in codec.observe(&notification).unwrap().events {
        if event["type"] == event_types::ASSISTANT {
          assert_eq!(event.get(event_types::CONTINUES_TEXT).is_some(), marked, "{event}");
          texts.push(event["message"]["content"][0]["text"].as_str().unwrap().to_string());
        }
      }
    }
    assert_eq!(texts, rows);
  }
}
