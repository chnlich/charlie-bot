//! Terminal control sequences: the escape codes a login CLI wraps around its text, such as a colour or an OSC 8
//! hyperlink. Login output is matched as its plain text, so every reader of that output strips the sequences first.

use std::sync::LazyLock;

use regex::Regex;

/// One control sequence: a CSI sequence, an OSC sequence closed by BEL or by ESC backslash, or any other ESC sequence.
/// An OSC sequence does not span a line break, so an unclosed one cannot remove the lines after it.
static CONTROL_SEQUENCE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b\n]*(?:\x07|\x1b\\)|\x1b[ -/]*[0-~]")
    .expect("the built-in control-sequence pattern compiles")
});

/// The text with its terminal control sequences removed. A control byte outside a sequence stays in the text.
pub fn strip_control_sequences(text: &str) -> String {
  CONTROL_SEQUENCE.replace_all(text, "").into_owned()
}

#[cfg(test)]
mod tests {
  use regex::Regex;

  use super::*;

  const LINK: &str = "https://device.sso.us-east-1.amazonaws.com/?user_code=7f3c9d21";

  #[test]
  fn an_osc_8_hyperlink_leaves_its_text_whichever_terminator_closes_it() {
    let with_bel = format!("\x1b]8;;{LINK}\x07{LINK}\x1b]8;;\x07");
    let with_st = format!("\x1b]8;;{LINK}\x1b\\{LINK}\x1b]8;;\x1b\\");
    assert_eq!(strip_control_sequences(&with_bel), LINK);
    assert_eq!(strip_control_sequences(&with_st), LINK);
  }

  #[test]
  fn a_csi_colour_and_other_escape_sequences_are_removed_around_the_text() {
    assert_eq!(strip_control_sequences("\x1b[1;31mred\x1b[0m \x1b(Bplain\x1b7"), "red plain");
  }

  #[test]
  fn a_bare_url_pattern_captures_the_plain_link_from_an_osc_8_line() {
    let line = format!("Open: \x1b]8;;{LINK}\x07{LINK}\x1b]8;;\x07");
    let pattern = Regex::new(r"https://\S+").expect("the pattern compiles");
    let plain = strip_control_sequences(&line);
    assert_eq!(pattern.find(&plain).map(|found| found.as_str()), Some(LINK));
  }
}
