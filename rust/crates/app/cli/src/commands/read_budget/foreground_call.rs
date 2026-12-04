//! The foreground call line, as the read-budget hook reads it. The foreground cap rewrites each Bash command into
//! `charliebot foreground-call --cmd-hex <hex>` before the hook sees the call, and the call runs the decoded command.
//! A call line that is the whole command decodes to the command the agent wrote, so the exemption rules judge that
//! command, as they judge the original form.

use std::borrow::Cow;

use charliebot_agents::foreground::{call_command, decode_hex};
use charliebot_cli_common::exit::CliExit;
use charliebot_core::event_types::SHELL_TOOL;
use serde_json::{Map, Value};

/// The tool input that the exemption judges. A Bash command that is a call line is replaced by the command it carries,
/// and every other input is judged as it is.
pub(super) fn judged_input<'a>(
  tool_name: &str,
  tool_input: &'a Map<String, Value>,
) -> Result<Cow<'a, Map<String, Value>>, CliExit> {
  let command = match tool_input.get("command").and_then(Value::as_str) {
    Some(command) if tool_name == SHELL_TOOL => command,
    _ => return Ok(Cow::Borrowed(tool_input)),
  };
  match decode_call_line(command)? {
    Some(written) => {
      let mut judged = tool_input.clone();
      judged.insert("command".to_string(), Value::String(written));
      Ok(Cow::Owned(judged))
    }
    None => Ok(Cow::Borrowed(tool_input)),
  }
}

/// The command that a call line carries, or `None` when the command is not a call line. The call line is the text
/// `call_command` writes, followed by hex digits alone. Shell syntax cannot sit in those digits, so a compound that
/// names a call line never matches and is judged as written.
fn decode_call_line(command: &str) -> Result<Option<String>, CliExit> {
  let prefix = call_command("");
  let Some(hex) = command.strip_prefix(prefix.as_str()) else {
    return Ok(None);
  };
  if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
    return Ok(None);
  }
  let written =
    decode_hex(hex).map_err(|error| CliExit::usage(format!("the foreground call line is not valid: {error}")))?;
  Ok(Some(written))
}

#[cfg(test)]
mod tests;
