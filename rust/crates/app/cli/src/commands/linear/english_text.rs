//! English-only check for `charliebot linear request`. Linear text an agent writes (issue titles, issue
//! descriptions and comment bodies) is English, so a mutation whose GraphQL string literals or variables hold a CJK
//! character is refused before it reaches Linear. Reads pass unchanged, and so does a mutation without a CJK string.

use charliebot_cli_common::exit::CliExit;
use charliebot_core::ui_text::is_ui_text;
use serde_json::Value;

use super::graphql_lex::{GraphqlCursor, Token};

/// Refuses a mutation whose text holds a CJK character. The character set is the Han, kana and Hangul ranges that
/// core's product text already rejects (`ui_text::is_ui_text`), so Linear text and product text share one definition.
pub(super) fn refuse_cjk_in_write(request_value: &Value) -> Result<(), CliExit> {
  let Some(query) = request_value.get("query").and_then(Value::as_str) else {
    return Ok(());
  };
  if !query.contains("mutation") {
    return Ok(());
  }
  let mut cursor = GraphqlCursor::new(query);
  let mut is_write = false;
  let mut literal_has_cjk = false;
  while let Some(token) = cursor.next_token() {
    match token {
      Token::Name(name) if name == "mutation" => is_write = true,
      Token::Str(text) => literal_has_cjk |= text.chars().any(is_ui_text),
      _ => {}
    }
  }
  // A document the lexer could not read to its end may hide a CJK string after the failure, so it is refused.
  if !cursor.at_end() {
    return Err(CliExit::usage(
      "could not read the GraphQL document to its end, so the English-only check cannot verify this request",
    ));
  }
  if is_write && (literal_has_cjk || request_value.get("variables").is_some_and(has_cjk)) {
    return Err(CliExit::usage(
      "Linear text is English only (rule in skills/linear/SKILL.md): this write holds CJK characters in a title, \
       description or comment body. Rewrite that text in English and send the write again.",
    ));
  }
  Ok(())
}

/// Whether a string anywhere in a JSON value, at any depth, holds a CJK character.
fn has_cjk(value: &Value) -> bool {
  match value {
    Value::String(text) => text.chars().any(is_ui_text),
    Value::Array(items) => items.iter().any(has_cjk),
    Value::Object(fields) => fields.values().any(has_cjk),
    _ => false,
  }
}
