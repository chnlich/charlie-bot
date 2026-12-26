//! The `--answers` and `--asked-by` rule of `slack draft`. A body that starts with the auto-reply prefix names the
//! message it answers or the operator's request for it, and no other body may name one. `draft` applies the rule before
//! it registers, so a refused command registers nothing. clap refuses the two flags together.

use charliebot_cli_common::exit::CliExit;
use charliebot_core::event_types::AI_AUTO_REPLY_PREFIX;

use super::auto_reply::ts::SlackTs;

/// The message an auto-reply answers, or `None` for a body that names none. A body that starts with the auto-reply
/// prefix takes `--answers` or `--asked-by`, and no other body may take either.
pub fn answers_of(
  answers: Option<&str>,
  asked_by: Option<u64>,
  body: &str,
) -> Result<Option<String>, CliExit> {
  if !body.starts_with(AI_AUTO_REPLY_PREFIX) {
    if answers.is_some() || asked_by.is_some() {
      return Err(CliExit::usage(format!(
        "--answers and --asked-by apply only to a body that starts with {AI_AUTO_REPLY_PREFIX}"
      )));
    }
    return Ok(None);
  }
  match answers {
    Some(answers) => {
      answers.parse::<SlackTs>().map_err(|error| CliExit::usage(format!("--answers: {error}")))?;
      Ok(Some(answers.to_string()))
    }
    None if asked_by.is_some() => Ok(None),
    None => Err(CliExit::usage(format!(
      "a body that starts with {AI_AUTO_REPLY_PREFIX} takes --answers or --asked-by: name the earliest message that it \
       answers, or the event in which the operator asked for it"
    ))),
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

    let missing = answers_of(None, None, auto_reply).unwrap_err();
    assert_eq!(missing.code, 2, "the command stops before it registers");
    for flag in ["--answers", "--asked-by"] {
      assert!(usage_text(&missing).contains(flag), "{}", usage_text(&missing));
    }

    let not_a_ts = answers_of(Some("noon"), None, auto_reply).unwrap_err();
    assert_eq!(not_a_ts.code, 2);
    assert!(usage_text(&not_a_ts).contains("--answers"), "{}", usage_text(&not_a_ts));

    let named = answers_of(Some("1700000000.000100"), None, auto_reply).unwrap();
    assert_eq!(named.as_deref(), Some("1700000000.000100"));
  }

  #[test]
  fn a_body_without_the_prefix_names_no_message() {
    assert_eq!(answers_of(None, None, "the body").unwrap(), None);

    let named = answers_of(Some("1700000000.000100"), None, "the body").unwrap_err();
    assert_eq!(named.code, 2);
    assert!(usage_text(&named).contains("--answers"), "{}", usage_text(&named));
  }
}
