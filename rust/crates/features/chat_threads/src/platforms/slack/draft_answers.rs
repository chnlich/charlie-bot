//! The `--answers` rule of `slack draft`. A body that starts with the auto-reply prefix names the message it answers, and
//! no other body may name one. `draft` applies the rule before it registers, so a refused command registers nothing.

use charliebot_cli_common::draft::AI_AUTO_REPLY_PREFIX;
use charliebot_cli_common::exit::CliExit;

use super::auto_reply::ts::SlackTs;

/// The message an auto-reply answers: its ts is required for a body that starts with the auto-reply prefix, and no
/// other body may name one.
pub fn answers_of(answers: Option<&str>, body: &str) -> Result<Option<String>, CliExit> {
  let auto_reply = body.starts_with(AI_AUTO_REPLY_PREFIX);
  match (answers, auto_reply) {
    (None, false) => Ok(None),
    (None, true) => Err(CliExit::usage(
      "--answers is required when the body starts with [AI auto reply]: name the earliest message that it answers",
    )),
    (Some(_), false) => {
      Err(CliExit::usage("--answers applies only to a body that starts with [AI auto reply]"))
    }
    (Some(answers), true) => {
      answers.parse::<SlackTs>().map_err(|error| CliExit::usage(format!("--answers: {error}")))?;
      Ok(Some(answers.to_string()))
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn usage_text(error: &CliExit) -> &str {
    error.body["error"].as_str().expect("a usage error names its message")
  }

  #[test]
  fn an_auto_reply_body_must_name_the_message_it_answers() {
    let auto_reply = "[AI auto reply] the reply";

    let missing = answers_of(None, auto_reply).unwrap_err();
    assert_eq!(missing.code, 2, "the command stops before it registers");
    assert!(usage_text(&missing).contains("--answers"), "{}", usage_text(&missing));

    let not_a_ts = answers_of(Some("noon"), auto_reply).unwrap_err();
    assert_eq!(not_a_ts.code, 2);
    assert!(usage_text(&not_a_ts).contains("--answers"), "{}", usage_text(&not_a_ts));

    let named = answers_of(Some("1700000000.000100"), auto_reply).unwrap();
    assert_eq!(named.as_deref(), Some("1700000000.000100"));
  }

  #[test]
  fn a_body_without_the_prefix_names_no_message() {
    assert_eq!(answers_of(None, "the body").unwrap(), None);

    let named = answers_of(Some("1700000000.000100"), "the body").unwrap_err();
    assert_eq!(named.code, 2);
    assert!(usage_text(&named).contains("--answers"), "{}", usage_text(&named));
  }
}
