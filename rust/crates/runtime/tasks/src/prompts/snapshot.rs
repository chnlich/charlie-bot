//! The managed instruction snapshot: ordered blocks, the prompt hash, and the measured length
//! (`PromptBlock`, `PromptSnapshot` and `assemble_snapshot`).

use std::collections::HashMap;

use charliebot_core::text_repr::{self, JsonStyle, json_dumps, sha256_hex, str_repr, type_name};
use charliebot_services::turn::{
  SCOPE_BASE, SCOPE_GOAL, SCOPE_MEMORY, SCOPE_NODE, SCOPE_SUBTREE, SCOPE_TASTE,
};
use charliebot_store::control_events::SOURCE_SESSION_ID_FIELD;
use serde_json::{Map, Value, json};

use super::{PromptSource, RuleSegment, TaskPromptError};

/// The canonical text the prompt hash covers: sorted keys, non-ASCII unescaped, and the default separators.
const HASH_STYLE: JsonStyle = JsonStyle {
  ensure_ascii: false,
  sort_keys: true,
  item_separator: ", ",
  key_separator: ": ",
  indent: None,
};

/// The key of a stored snapshot's measured length (`PromptSnapshot::char_count`).
pub const CHAR_COUNT_FIELD: &str = "char_count";

/// One ordered managed block: its origins, the SHA-256 of its text, its delivery, and the text itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptBlock {
  pub sources: Vec<PromptSource>,
  pub body_ref: String,
  pub delivery: String,
  pub text: String,
}

/// The durable startup snapshot of one run: the blocks in injection order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptSnapshot {
  pub blocks: Vec<PromptBlock>,
}

impl PromptSnapshot {
  /// The joined instruction text the backend receives, blocks separated by a blank line.
  pub fn instructions_text(&self) -> String {
    self.blocks.iter().map(|block| block.text.as_str()).collect::<Vec<_>>().join("\n\n")
  }

  /// The code-point length of [`Self::instructions_text`].
  pub fn char_count(&self) -> usize {
    self.instructions_text().chars().count()
  }

  /// The SHA-256 of the canonical JSON of the blocks: their text, sources, delivery and body refs.
  pub fn prompt_hash(&self) -> String {
    let payload = json!({"blocks": self.blocks.iter().map(block_value).collect::<Vec<Value>>()});
    sha256_hex(&json_dumps(&payload, &HASH_STYLE))
  }

  /// The persisted form, with keys `blocks`, `prompt_hash` and `char_count` in that order.
  pub fn to_json_dict(&self) -> Value {
    json!({
      "blocks": self.blocks.iter().map(block_value).collect::<Vec<Value>>(),
      "prompt_hash": self.prompt_hash(),
      (CHAR_COUNT_FIELD): self.char_count(),
    })
  }

  /// Rebuilds a stored snapshot. A malformed file fails, and so does one whose recorded hash, length or body ref
  /// does not match its content.
  pub fn from_json_dict(data: &Value) -> Result<Self, TaskPromptError> {
    let blocks = parse_blocks(data).map_err(|reason| {
      TaskPromptError::new(format!("malformed stored prompt snapshot: {reason}"))
    })?;
    let snapshot = Self { blocks };
    let computed_hash = stored_content_hash(data);
    let stored_hash = data.get("prompt_hash");
    if stored_hash.and_then(Value::as_str) != Some(computed_hash.as_str()) {
      return Err(TaskPromptError::new(format!(
        "stored prompt snapshot hash mismatch: recorded {}, content hashes to {}",
        recorded_repr(stored_hash),
        str_repr(&computed_hash)
      )));
    }
    let measured = snapshot.char_count();
    let stored_count = data.get(CHAR_COUNT_FIELD);
    if !stored_count.is_some_and(|count| equals_count(count, measured)) {
      return Err(TaskPromptError::new(format!(
        "stored prompt snapshot char_count mismatch: recorded {}, content measures {measured}",
        recorded_repr(stored_count)
      )));
    }
    for block in &snapshot.blocks {
      let actual = sha256_hex(&block.text);
      if block.body_ref != actual {
        return Err(TaskPromptError::new(format!(
          "stored prompt snapshot body_ref mismatch: block hashes to {actual}, recorded {}",
          block.body_ref
        )));
      }
    }
    Ok(snapshot)
  }
}

fn source_value(source: &PromptSource) -> Value {
  json!({
    "scope": source.scope,
    "source_ref": source.source_ref,
    (SOURCE_SESSION_ID_FIELD): source.source_session_id,
  })
}

fn block_value(block: &PromptBlock) -> Value {
  json!({
    "sources": block.sources.iter().map(source_value).collect::<Vec<Value>>(),
    "body_ref": block.body_ref,
    "delivery": block.delivery,
    "text": block.text,
  })
}

/// The snapshot built from the ordered rule segments. Identical text dedups at its first position, and every source of
/// each repeat merges there in first-seen order. Only byte-identical text dedups; similar rules stay apart.
pub fn assemble_snapshot(segments: &[RuleSegment]) -> PromptSnapshot {
  let mut blocks: Vec<PromptBlock> = Vec::new();
  let mut by_text: HashMap<&str, usize> = HashMap::new();
  for segment in segments {
    if let Some(&index) = by_text.get(segment.text.as_str()) {
      let existing = &blocks[index];
      let mut sources = existing.sources.clone();
      for source in &segment.sources {
        if !sources.contains(source) {
          sources.push(source.clone());
        }
      }
      let merged = PromptBlock {
        sources,
        body_ref: existing.body_ref.clone(),
        delivery: existing.delivery.clone(),
        text: existing.text.clone(),
      };
      blocks[index] = merged;
      continue;
    }
    let mut sources: Vec<PromptSource> = Vec::new();
    for source in &segment.sources {
      if !sources.contains(source) {
        sources.push(source.clone());
      }
    }
    blocks.push(PromptBlock {
      sources,
      body_ref: sha256_hex(&segment.text),
      delivery: segment.delivery.clone(),
      text: segment.text.clone(),
    });
    by_text.insert(segment.text.as_str(), blocks.len() - 1);
  }
  PromptSnapshot { blocks }
}

/// How one snapshot differs from an earlier one, with each block named by its first source ([`block_label`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotChange {
  /// The blocks whose text the earlier snapshot did not hold: changed blocks and new ones.
  pub changed: Vec<String>,
  /// The blocks the earlier snapshot held whose source has no block in the later one.
  pub removed: Vec<String>,
}

/// The change from `previous` to `current`. Blocks compare by text, so a block that only gained or lost a source
/// appears in neither list. Blocks that share a label are named once: a dropped block whose label a current block
/// still carries counts as a change of that label.
pub fn snapshot_change(previous: &PromptSnapshot, current: &PromptSnapshot) -> SnapshotChange {
  let absent_from = |block: &PromptBlock, other: &PromptSnapshot| {
    other.blocks.iter().all(|held| held.text != block.text)
  };
  let current_labels = current.blocks.iter().map(block_label).collect::<Vec<_>>();
  let mut change = SnapshotChange::default();
  let blocks_not_in_previous = current.blocks.iter().filter(|block| absent_from(block, previous));
  for block in blocks_not_in_previous {
    push_once(&mut change.changed, block_label(block));
  }
  let blocks_not_in_current = previous.blocks.iter().filter(|block| absent_from(block, current));
  for block in blocks_not_in_current {
    let label = block_label(block);
    let list =
      if current_labels.contains(&label) { &mut change.changed } else { &mut change.removed };
    push_once(list, label);
  }
  change
}

fn push_once(labels: &mut Vec<String>, label: String) {
  if !labels.contains(&label) {
    labels.push(label);
  }
}

/// The name a changed-instructions note gives a block: the prompt file of a base block, and the kind of any other.
fn block_label(block: &PromptBlock) -> String {
  let Some(source) = block.sources.first() else {
    return "a block with no recorded source".to_string();
  };
  match source.scope.as_str() {
    SCOPE_BASE => format!("`{}`", source.source_ref),
    SCOPE_MEMORY => "the memory selection".to_string(),
    SCOPE_TASTE => "the taste index".to_string(),
    SCOPE_SUBTREE => "a subtree rule".to_string(),
    SCOPE_NODE => "this session's node rule".to_string(),
    SCOPE_GOAL => "the Goal block".to_string(),
    scope => format!("the {scope} block"),
  }
}

/// The SHA-256 of the blocks as they are stored, over the keys the writer writes and any key a newer release wrote into
/// a block or a source. The stored hash covers what its writer wrote, so a reader that drops an unknown key could not
/// verify it. A source without `source_session_id` hashes with the default the reader builds it with, None.
fn stored_content_hash(data: &Value) -> String {
  let blocks: Vec<Value> = data
    .get("blocks")
    .and_then(Value::as_array)
    .into_iter()
    .flatten()
    .map(|block| {
      let mut block = block.clone();
      if let Some(sources) = block.get_mut("sources").and_then(Value::as_array_mut) {
        for source in sources.iter_mut().filter_map(Value::as_object_mut) {
          source.entry(SOURCE_SESSION_ID_FIELD).or_insert(Value::Null);
        }
      }
      block
    })
    .collect();
  sha256_hex(&json_dumps(&json!({"blocks": blocks}), &HASH_STYLE))
}

/// The blocks stored in the snapshot data. A missing key reports the key quoted, and a value of the wrong shape names
/// its type.
fn parse_blocks(data: &Value) -> Result<Vec<PromptBlock>, String> {
  let blocks = subscript(data, "blocks")?;
  let items = blocks.as_array().ok_or_else(|| text_repr::not_iterable(type_name(blocks)))?;
  items.iter().map(parse_block).collect()
}

fn parse_block(value: &Value) -> Result<PromptBlock, String> {
  let sources = subscript(value, "sources")?;
  let sources = sources
    .as_array()
    .ok_or_else(|| text_repr::not_iterable(type_name(sources)))?
    .iter()
    .map(parse_source)
    .collect::<Result<Vec<PromptSource>, String>>()?;
  let body_ref = string_field(value, "body_ref")?;
  let delivery = string_field(value, "delivery")?;
  let text = string_field(value, "text")?;
  Ok(PromptBlock { sources, body_ref, delivery, text })
}

/// One source: `scope` and `source_ref` are required, and `source_session_id` defaults to None.
/// A key the reader does not name is read past, since a newer release may write one and a
/// rolled-back reader must still read the snapshot.
fn parse_source(value: &Value) -> Result<PromptSource, String> {
  let members: &Map<String, Value> = value.as_object().ok_or_else(|| {
    format!("PromptSource.__init__() argument after ** must be a mapping, not {}", type_name(value))
  })?;
  let missing: Vec<&str> =
    ["scope", "source_ref"].into_iter().filter(|key| !members.contains_key(*key)).collect();
  match missing.as_slice() {
    [] => {}
    [only] => {
      return Err(format!(
        "PromptSource.__init__() missing 1 required positional argument: '{only}'"
      ));
    }
    [first, second] => {
      return Err(format!(
        "PromptSource.__init__() missing 2 required positional arguments: '{first}' and '{second}'"
      ));
    }
    _ => unreachable!("two required keys"),
  }
  let session = match members.get(SOURCE_SESSION_ID_FIELD) {
    None | Some(Value::Null) => None,
    Some(Value::String(session)) => Some(session.clone()),
    Some(other) => {
      return Err(format!("source_session_id must be a string, not {}", type_name(other)));
    }
  };
  Ok(PromptSource {
    scope: string_field(value, "scope")?,
    source_ref: string_field(value, "source_ref")?,
    source_session_id: session,
  })
}

/// The lookup of *key* in a stored JSON value: an object by key, and each other type with its own error text.
fn subscript<'a>(value: &'a Value, key: &str) -> Result<&'a Value, String> {
  match value {
    Value::Object(members) => members.get(key).ok_or_else(|| format!("'{key}'")),
    Value::Array(_) => Err("list indices must be integers or slices, not str".to_string()),
    Value::String(_) => Err("string indices must be integers, not 'str'".to_string()),
    other => Err(text_repr::not_subscriptable(type_name(other))),
  }
}

fn string_field(value: &Value, key: &str) -> Result<String, String> {
  match subscript(value, key)? {
    Value::String(text) => Ok(text.clone()),
    other => Err(format!("{key} must be a string, not {}", type_name(other))),
  }
}

/// The text a stored JSON value renders as, which the mismatch messages print for a recorded value. A missing key
/// reads as `None`.
fn recorded_repr(value: Option<&Value>) -> String {
  value.map_or_else(|| "None".to_string(), text_repr::value_repr)
}

/// Whether a stored count equals the measured count: an integer, a float equal to it, or `true` or `false` as 1 or 0.
fn equals_count(value: &Value, measured: usize) -> bool {
  match value {
    Value::Number(number) if number.is_f64() => number.as_f64() == Some(measured as f64),
    Value::Number(number) => number.as_u64() == Some(measured as u64),
    Value::Bool(flag) => usize::from(*flag) == measured,
    _ => false,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_services::turn::DELIVERY_FULL;

  fn source(scope: &str, source_ref: &str, owner: Option<&str>) -> PromptSource {
    PromptSource {
      scope: scope.to_string(),
      source_ref: source_ref.to_string(),
      source_session_id: owner.map(String::from),
    }
  }

  fn segment(text: &str, sources: Vec<PromptSource>) -> RuleSegment {
    RuleSegment { text: text.to_string(), sources, delivery: DELIVERY_FULL.to_string() }
  }

  /// A changed-instructions note names a rewritten prompt file, a new block and a dropped one, and says nothing of a
  /// block whose text both snapshots hold.
  #[test]
  fn snapshot_change_names_the_changed_new_and_removed_blocks() {
    let previous = assemble_snapshot(&[
      segment("kept", vec![source(SCOPE_BASE, "prompts/kept.md", None)]),
      segment("rules v1", vec![source(SCOPE_BASE, "prompts/master.md", None)]),
      segment("memory one", vec![source(SCOPE_MEMORY, "memory/one.md", None)]),
      segment("memory two", vec![source(SCOPE_MEMORY, "memory/two.md", None)]),
      segment("subtree rule", vec![source(SCOPE_SUBTREE, "prompt_bodies/x.md", Some("root"))]),
      segment(
        "This session's Goal: not set",
        vec![source(SCOPE_GOAL, "metadata.json#web_status.goal", Some("node"))],
      ),
    ]);
    let current = assemble_snapshot(&[
      segment("kept", vec![source(SCOPE_BASE, "prompts/kept.md", None)]),
      segment("rules v2", vec![source(SCOPE_BASE, "prompts/master.md", None)]),
      segment("memory one", vec![source(SCOPE_MEMORY, "memory/one.md", None)]),
      segment("node rule", vec![source(SCOPE_NODE, "prompt_bodies/y.md", Some("node"))]),
      segment(
        "This session's Goal: ship",
        vec![source(SCOPE_GOAL, "metadata.json#web_status.goal", Some("node"))],
      ),
    ]);
    let change = snapshot_change(&previous, &current);
    assert_eq!(
      change.changed,
      ["`prompts/master.md`", "this session's node rule", "the Goal block", "the memory selection"]
    );
    assert_eq!(change.removed, ["a subtree rule"]);
    assert_eq!(snapshot_change(&current, &current), SnapshotChange::default());
  }

  #[test]
  fn identical_text_dedups_at_its_first_position_with_every_source() {
    let segments = [
      segment("shared", vec![source("base", "prompts/a.md", None)]),
      segment("other", vec![source("base", "prompts/b.md", None)]),
      segment(
        "shared",
        vec![
          source("subtree", "prompt_bodies/x.md", Some("root")),
          source("base", "prompts/a.md", None),
        ],
      ),
    ];
    let snapshot = assemble_snapshot(&segments);
    let texts: Vec<&str> = snapshot.blocks.iter().map(|block| block.text.as_str()).collect();
    assert_eq!(texts, ["shared", "other"]);
    assert_eq!(
      snapshot.blocks[0].sources,
      [source("base", "prompts/a.md", None), source("subtree", "prompt_bodies/x.md", Some("root"))]
    );
  }

  #[test]
  fn hash_and_length_measure_code_points_and_the_joined_text() {
    let snapshot = assemble_snapshot(&[
      segment("回答", vec![source("base", "prompts/a.md", None)]),
      segment("é", vec![source("base", "prompts/b.md", None)]),
    ]);
    assert_eq!(snapshot.char_count(), "回答\n\né".chars().count());
    let rebuilt = PromptSnapshot::from_json_dict(&snapshot.to_json_dict())
      .expect("a fresh snapshot round-trips");
    assert_eq!(rebuilt, snapshot);
  }

  #[test]
  fn a_stored_source_with_a_key_a_newer_release_wrote_and_hashed_still_reads() {
    // A newer release writes its key into the source, and its stored hash covers the key with the rest of the block.
    let segments = [segment("Manage the greeter.", vec![source("base", "prompts/a.md", None)])];
    let snapshot = assemble_snapshot(&segments);
    let mut data = snapshot.to_json_dict();
    data["blocks"][0]["sources"][0]["future_field"] = json!(true);
    data["prompt_hash"] =
      json!(sha256_hex(&json_dumps(&json!({"blocks": data["blocks"].clone()}), &HASH_STYLE)));
    assert_eq!(PromptSnapshot::from_json_dict(&data).expect("the stored snapshot reads"), snapshot);
  }

  #[test]
  fn a_stored_block_with_a_key_a_newer_release_wrote_and_hashed_still_reads() {
    // A newer release writes its key into the block, and its stored hash covers the key with the rest of the block.
    let segments = [segment("Manage the greeter.", vec![source("base", "prompts/a.md", None)])];
    let snapshot = assemble_snapshot(&segments);
    let mut data = snapshot.to_json_dict();
    data["blocks"][0]["future_field"] = json!(true);
    data["prompt_hash"] =
      json!(sha256_hex(&json_dumps(&json!({"blocks": data["blocks"].clone()}), &HASH_STYLE)));
    let read = PromptSnapshot::from_json_dict(&data).expect("the stored snapshot reads");
    assert_eq!(read, snapshot);

    // The known fields round-trip through a write and a second read; the unknown key is not written back.
    let written = read.to_json_dict();
    assert!(written["blocks"][0].get("future_field").is_none(), "{written}");
    assert_eq!(
      PromptSnapshot::from_json_dict(&written).expect("the written snapshot reads"),
      snapshot
    );
  }

  #[test]
  fn a_source_key_the_stored_hash_does_not_cover_is_refused() {
    let segments = [segment("Manage the greeter.", vec![source("base", "prompts/a.md", None)])];
    let mut data = assemble_snapshot(&segments).to_json_dict();
    data["blocks"][0]["sources"][0]["future_field"] = json!(true);
    let error = PromptSnapshot::from_json_dict(&data)
      .expect_err("an edit the stored hash does not cover is refused");
    assert!(error.to_string().contains("hash mismatch"), "{error}");
  }

  /// The hash is the SHA-256 of the exact canonical bytes and every stored snapshot rechecks it, so the canonical
  /// text is pinned here byte for byte. The expected values sort keys at every level, leave non-ASCII and DEL raw,
  /// and escape the control set.
  #[test]
  fn prompt_hash_pins_the_canonical_bytes() {
    let snapshot = assemble_snapshot(&[
      segment(
        "Manage the greeter. — ✅\n\nSecond line\u{7f}",
        vec![source(SCOPE_BASE, "prompts/a.md", None)],
      ),
      segment(
        "回答",
        vec![
          source(SCOPE_SUBTREE, "prompt_bodies/x.md", Some("root")),
          source(SCOPE_BASE, "prompts/b.md", None),
        ],
      ),
    ]);
    assert_eq!(
      json_dumps(&snapshot.to_json_dict(), &HASH_STYLE),
      concat!(
        r#"{"blocks": [{"body_ref": "b86e9a446933130a90bce54bb0c257590530f0c85af6f636f2563fecce5853ef", "#,
        r#""delivery": "full", "sources": [{"scope": "base", "source_ref": "prompts/a.md", "#,
        r#""source_session_id": null}], "text": "Manage the greeter. — ✅\n\nSecond line"#,
        "\u{7f}",
        r#""}, "#,
        r#"{"body_ref": "f3f512648742020fbd700fa8f0576babd8f7ec8e56d3dcd38e28be5b99287db3", "#,
        r#""delivery": "full", "sources": [{"scope": "subtree", "source_ref": "prompt_bodies/x.md", "#,
        r#""source_session_id": "root"}, {"scope": "base", "source_ref": "prompts/b.md", "#,
        r#""source_session_id": null}], "text": "回答"}], "char_count": 41, "prompt_hash": "#,
        r#""0184dbde7b1ef7ea17f64a8f3f9e3f2bc79666f3e9c4d212622cab146b6165ad"}"#,
      )
    );
    assert_eq!(
      snapshot.prompt_hash(),
      "0184dbde7b1ef7ea17f64a8f3f9e3f2bc79666f3e9c4d212622cab146b6165ad"
    );
  }
}
