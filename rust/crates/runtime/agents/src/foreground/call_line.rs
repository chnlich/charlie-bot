//! The call line: the shell command that a hook writes for an agent's command, with the command hex-encoded so it passes
//! as one argument, and the decoder that the call entry runs on that argument.

use std::fmt::Write as _;

use crate::hook_commands::FOREGROUND_CALL_COMMAND;

/// The shell command a hook writes for `command`: the call entry with the command hex-encoded, so the command passes
/// as one argument whatever characters it holds.
pub fn call_command(command: &str) -> String {
  format!("{FOREGROUND_CALL_COMMAND} --cmd-hex {}", encode_hex(command))
}

/// The hex argument of a command that is a whole call line: the text `call_command` writes, followed by hex digits
/// alone. Shell syntax cannot sit in those digits, so a compound that names a call line never matches.
pub fn call_line_hex(line: &str) -> Option<&str> {
  line
    .strip_prefix(call_command("").as_str())
    .filter(|hex| hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// Hex-encode `text`, two lowercase digits for each byte.
pub fn encode_hex(text: &str) -> String {
  text.bytes().fold(String::with_capacity(text.len() * 2), |mut out, byte| {
    write!(out, "{byte:02x}").expect("writing to a String cannot fail");
    out
  })
}

/// Decode the hex text that `encode_hex` produced.
pub fn decode_hex(hex: &str) -> Result<String, String> {
  if !hex.len().is_multiple_of(2) {
    return Err(format!("the command hex has an odd length ({})", hex.len()));
  }
  let bytes = (0..hex.len())
    .step_by(2)
    .map(|index| {
      u8::from_str_radix(&hex[index..index + 2], 16)
        .map_err(|error| format!("the command hex has an invalid digit at {index}: {error}"))
    })
    .collect::<Result<Vec<u8>, String>>()?;
  String::from_utf8(bytes).map_err(|error| format!("the command hex is not UTF-8: {error}"))
}
