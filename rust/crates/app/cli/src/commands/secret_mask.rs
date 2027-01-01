//! `charliebot secret-mask`: the post-tool hook that masks the secret values and token shapes in a tool's output
//! (`charliebot_core::secret_mask`). A shell command's output is already masked by the call entry; this hook covers the
//! file reads and the other tools.
//!
//! It answers three shapes. Claude Code takes the response in its own shape as `updatedToolOutput`, which also reaches
//! its run log and transcript, and names the file that holds a long output. Devin (`--devin`) takes one string. agy,
//! whose event carries `toolCall`, takes `overwriteResult`. An output without a value or a token gets no answer (agy:
//! an empty object). A successful call alone can be changed: Claude Code ignores a replacement for a failed one.

use std::ffi::OsString;
use std::fs::Permissions;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use charliebot_agents::hook_commands::{SECRET_MASK_COMMAND, SECRET_MASK_SUBCOMMAND};
use charliebot_cli_common::args::with_infer_long_args;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::home;
use charliebot_core::hooks::POST_TOOL_USE_HOOK_EVENT;
use charliebot_core::secret_mask::SecretMask;
use clap::{CommandFactory, FromArgMatches, Parser};
use serde_json::{Value, json};

use super::hook_io;

const UPDATED_OUTPUT_FIELD: &str = "updatedToolOutput";
const RESPONSE_FIELD: &str = "tool_response";

#[derive(Parser)]
#[command(name = SECRET_MASK_SUBCOMMAND, about = "Mask stored secret values in a tool's output")]
struct SecretMaskCli {
  /// Answer in the shape the Devin CLI reads
  #[arg(long)]
  devin: bool,
}

pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let command = with_infer_long_args(SecretMaskCli::command());
  let argv = std::iter::once(OsString::from(SECRET_MASK_COMMAND)).chain(args.iter().cloned());
  let matches = match command.try_get_matches_from(argv) {
    Ok(matches) => matches,
    Err(error) => error.exit(),
  };
  let cli = SecretMaskCli::from_arg_matches(&matches)
    .expect("try_get_matches_from validated the arguments");
  let home = home::charliebot_home_dir()
    .map_err(|error| CliExit::usage(format!("could not resolve the CharlieBot home: {error}")))?;
  let (mask, fault) = SecretMask::load_partial(&home);
  if let Some(error) = fault {
    // The token shapes mask whatever the broken source cannot load, so the answer always matters
    // more than the status: a failed hook's answer is dropped.
    eprintln!("secret-mask: {error}");
  }
  report_uncovered(SECRET_MASK_SUBCOMMAND, &mask);
  run(&mut std::io::stdin().lock(), &mask, cli.devin, &mut std::io::stdout().lock())
}

fn run(
  input: &mut impl Read,
  mask: &SecretMask,
  devin: bool,
  output: &mut impl Write,
) -> Result<(), CliExit> {
  let mut event = hook_io::read_event(input).map_err(CliExit::usage)?;
  let answer = if event.get("toolCall").is_some() {
    Some(agy_answer(mask, &event))
  } else if devin {
    devin_answer(mask, &event)
  } else {
    mask_tool_response(mask, &mut event)?.then(|| replace_decision(&event))
  };
  if let Some(answer) = answer {
    hook_io::write_decision(output, &answer).map_err(CliExit::usage)?;
  }
  Ok(())
}

/// The mask of the profile at `home`, for a caller that goes on without a complete one: a source that cannot be read
/// is reported under `command` and masks nothing, since it is often what the agent is there to repair.
pub fn load_or_report(command: &str, home: &Path) -> SecretMask {
  let (mask, fault) = SecretMask::load_partial(home);
  if let Some(error) = fault {
    eprintln!("{command}: {error}");
  }
  report_uncovered(command, &mask);
  mask
}

/// Name on stderr each entry whose value the mask cannot cover.
pub fn report_uncovered(command: &str, mask: &SecretMask) {
  for entry in mask.uncovered() {
    eprintln!("{command}: not masked: {entry}");
  }
}

/// Mask the event's `tool_response` in place, and the file that Claude Code saved a long output to when the response
/// names one. Whether the response changed.
pub fn mask_tool_response(mask: &SecretMask, event: &mut Value) -> Result<bool, CliExit> {
  let Some(response) = event.get_mut(RESPONSE_FIELD) else {
    return Ok(false);
  };
  if let Some(path) = response.get("persistedOutputPath").and_then(Value::as_str) {
    mask_file(mask, Path::new(path))?;
  }
  Ok(mask_value(mask, response))
}

/// The decision that puts the event's masked response in place of the tool's own.
fn replace_decision(event: &Value) -> Value {
  hook_io::hook_output(
    POST_TOOL_USE_HOOK_EVENT,
    [(UPDATED_OUTPUT_FIELD, event[RESPONSE_FIELD].clone())],
  )
}

/// A hook's `decision` for an event whose response `masked` says was changed: a decision that replaces the output with a
/// text of its own stays, one that carries no output joins the masked response, and no decision becomes the replacement.
pub fn carry_masked(decision: Option<Value>, masked: bool, event: &Value) -> Option<Value> {
  if !masked {
    return decision;
  }
  let Some(mut decision) = decision else {
    return Some(replace_decision(event));
  };
  let fields = decision
    .get_mut(charliebot_core::hooks::HOOK_SPECIFIC_OUTPUT_FIELD)
    .and_then(Value::as_object_mut)
    .expect("a hook decision carries a hookSpecificOutput object");
  fields.entry(UPDATED_OUTPUT_FIELD).or_insert_with(|| event[RESPONSE_FIELD].clone());
  Some(decision)
}

/// Mask every string of `value`; whether one changed.
fn mask_value(mask: &SecretMask, value: &mut Value) -> bool {
  match value {
    Value::String(text) => match mask.mask_str(text) {
      Some(masked) => {
        *text = masked;
        true
      }
      None => false,
    },
    Value::Array(items) => {
      items.iter_mut().fold(false, |changed, item| mask_value(mask, item) | changed)
    }
    Value::Object(map) => {
      map.values_mut().fold(false, |changed, item| mask_value(mask, item) | changed)
    }
    _ => false,
  }
}

/// Rewrite a saved output that holds a value, keeping its mode. A path that no longer exists has nothing to mask.
fn mask_file(mask: &SecretMask, path: &Path) -> Result<(), CliExit> {
  let failed = |error: std::io::Error| {
    CliExit::usage(format!("secret mask: cannot mask {}: {error}", path.display()))
  };
  let bytes = match std::fs::read(path) {
    Ok(bytes) => bytes,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
    Err(error) => return Err(failed(error)),
  };
  if let Some(masked) = mask.mask_bytes(&bytes) {
    let mode = std::fs::metadata(path).map_err(failed)?.permissions().mode();
    std::fs::write(path, masked).map_err(failed)?;
    std::fs::set_permissions(path, Permissions::from_mode(mode)).map_err(failed)?;
  }
  Ok(())
}

/// The text fields `keys` of `value`, joined by line ends and masked; `None` when none holds a value.
fn masked_fields(mask: &SecretMask, value: &Value, keys: [&str; 2]) -> Option<String> {
  let text: Vec<&str> = keys
    .iter()
    .filter_map(|key| value.get(*key).and_then(Value::as_str))
    .filter(|text| !text.is_empty())
    .collect();
  mask.mask_str(&text.join("\n"))
}

fn devin_answer(mask: &SecretMask, event: &Value) -> Option<Value> {
  let masked = masked_fields(mask, event.get(RESPONSE_FIELD)?, ["output", "error"])?;
  Some(hook_io::hook_output(POST_TOOL_USE_HOOK_EVENT, [(UPDATED_OUTPUT_FIELD, json!(masked))]))
}

fn agy_answer(mask: &SecretMask, event: &Value) -> Value {
  match masked_fields(mask, event, ["result", "error"]) {
    Some(masked) => json!({"overwriteResult": masked}),
    None => json!({}),
  }
}

#[cfg(test)]
mod tests {
  use charliebot_core::config::CREDENTIALS_FILENAME;

  use super::*;

  const ALPHA: &str = "synthetic-alpha-0123456789";
  const BETA: &str = "synthetic-beta-9876543210";
  const ALPHA_MASK: &str = "<masked: credentials.yaml linear.api_key>";

  fn mask(home: &Path) -> SecretMask {
    let text = format!("linear:\n  api_key: {ALPHA}\nchat:\n  bot_token: {BETA}\n");
    std::fs::write(home.join(CREDENTIALS_FILENAME), text).unwrap();
    SecretMask::load(home).unwrap()
  }

  fn answer(mask: &SecretMask, event: &Value, devin: bool) -> Option<Value> {
    let mut output = Vec::new();
    run(&mut event.to_string().as_bytes(), mask, devin, &mut output).unwrap();
    (!output.is_empty()).then(|| serde_json::from_slice(&output).unwrap())
  }

  fn post(tool: &str, response: Value) -> Value {
    json!({"hook_event_name": "PostToolUse", "tool_name": tool, "tool_response": response})
  }

  #[test]
  fn bash_and_read_outputs_keep_their_shape_with_each_value_masked() {
    let home = tempfile::tempdir().unwrap();
    let mask = mask(home.path());
    let bash = post(
      "Bash",
      json!({"stdout": format!("key={ALPHA};x {BETA}"), "stderr": "", "interrupted": false}),
    );
    assert_eq!(
      answer(&mask, &bash, false).unwrap()["hookSpecificOutput"]["updatedToolOutput"],
      json!({
        "stdout": format!("key={ALPHA_MASK};x <masked: credentials.yaml chat.bot_token>"),
        "stderr": "",
        "interrupted": false
      })
    );
    let read =
      post("Read", json!({"type": "text", "file": {"content": format!("a\n{ALPHA}\n"), "n": 3}}));
    assert_eq!(
      answer(&mask, &read, false).unwrap()["hookSpecificOutput"]["updatedToolOutput"]["file"],
      json!({"content": format!("a\n{ALPHA_MASK}\n"), "n": 3})
    );
    assert_eq!(answer(&mask, &post("Bash", json!({"stdout": "clean"})), false), None);
  }

  #[test]
  fn a_long_output_is_masked_in_the_file_it_was_saved_to() {
    let home = tempfile::tempdir().unwrap();
    let mask = mask(home.path());
    let saved = home.path().join("saved.txt");
    std::fs::write(&saved, format!("{}{ALPHA}\n", "x\n".repeat(40_000))).unwrap();
    let event =
      post("Bash", json!({"stdout": "x", "persistedOutputPath": saved.to_str().unwrap()}));
    assert_eq!(answer(&mask, &event, false), None, "the preview holds no value");
    let text = std::fs::read_to_string(&saved).unwrap();
    assert!(text.ends_with(&format!("x\n{ALPHA_MASK}\n")));
  }

  #[test]
  fn devin_and_agy_answers_carry_the_masked_text() {
    let home = tempfile::tempdir().unwrap();
    let mask = mask(home.path());
    let devin = post("read", json!({"success": true, "output": ALPHA, "error": null}));
    assert_eq!(
      answer(&mask, &devin, true).unwrap()["hookSpecificOutput"]["updatedToolOutput"],
      json!(ALPHA_MASK)
    );
    let agy =
      json!({"toolCall": {"name": "read_file"}, "result": format!("1: {ALPHA}"), "error": ""});
    assert_eq!(
      answer(&mask, &agy, false),
      Some(json!({"overwriteResult": format!("1: {ALPHA_MASK}")}))
    );
  }

  /// The escape forms a token can directly follow, as the output text carries them: the
  /// written escapes (`\n` and kin, `\xHH`, `\uHHHH`, the backslash itself escaped), terminal
  /// color and erase sequences as the raw ESC byte and in their written forms, and percent
  /// escapes.
  fn escape_forms() -> Vec<String> {
    vec![
      "\\n".to_string(),
      "\\t".to_string(),
      "\\r".to_string(),
      "\\b".to_string(),
      "\\f".to_string(),
      "\\v".to_string(),
      "\\0".to_string(),
      "\\x20".to_string(),
      "\\u0020".to_string(),
      "\\\\n".to_string(),
      "\\\\x20".to_string(),
      "\u{1b}[32m".to_string(),
      "\u{1b}[2K".to_string(),
      "\\u001b[32m".to_string(),
      "\\x1b[32m".to_string(),
      "\\033[32m".to_string(),
      "\\\\u001b[32m".to_string(),
      "%20".to_string(),
      "%3D".to_string(),
    ]
  }

  /// The token forms and the mask text each becomes, built from repeated characters.
  fn token_forms() -> Vec<(String, &'static str)> {
    let run = |ch: char, n: usize| std::iter::repeat_n(ch, n).collect::<String>();
    let jwt = format!("eyJ{}.eyJ{}.{}", run('a', 57), run('b', 811), run('c', 342));
    let jwe = format!(
      "eyJ{}.eyJ{}.{iv}.{ct}.{tag}",
      run('a', 173),
      run('d', 19),
      iv = run('e', 16),
      ct = run('f', 1914),
      tag = run('g', 22),
    );
    vec![
      (jwt.clone(), "<masked: JWT>"),
      (jwe, "<masked: JWE>"),
      (format!("dapi{}-1", run('0', 8) + run('a', 24).as_str()), "<masked: Databricks token>"),
      (
        format!("github_pat_{}", run('a', 40) + run('_', 20).as_str() + run('b', 22).as_str()),
        "<masked: GitHub token>",
      ),
      (format!("ghp_{}", run('a', 20) + run('B', 16).as_str()), "<masked: GitHub token>"),
      (format!("gho_{}", run('c', 36)), "<masked: GitHub token>"),
      (format!("ghu_{}", run('d', 36)), "<masked: GitHub token>"),
      (format!("ghr_{}", run('e', 36)), "<masked: GitHub token>"),
      (format!("ghs_1234567890_{jwt}"), "<masked: GitHub token>"),
      (
        format!("ya29.{}.{}.{}", run('a', 20), run('b', 20), run('c', 20)),
        "<masked: Google OAuth token>",
      ),
      (
        format!("IQoJb3JpZ2lu{}{}{}==", run('a', 80), run('+', 60), run('/', 70)),
        "<masked: AWS session token>",
      ),
    ]
  }

  #[test]
  fn each_token_shape_is_masked_in_the_claude_devin_and_agy_answers() {
    let home = tempfile::tempdir().unwrap();
    // No credentials.yaml: the shapes need no stored value.
    let mask = SecretMask::load(home.path()).unwrap();
    for (token, text) in token_forms() {
      let output = format!("got {token} end");
      let masked = format!("got {text} end");
      let bash = post("Bash", json!({"stdout": output, "stderr": "", "interrupted": false}));
      assert_eq!(
        answer(&mask, &bash, false).unwrap()["hookSpecificOutput"]["updatedToolOutput"]["stdout"],
        json!(masked),
        "claude {text}"
      );
      let devin = post("exec", json!({"success": true, "output": output, "error": null}));
      assert_eq!(
        answer(&mask, &devin, true).unwrap()["hookSpecificOutput"]["updatedToolOutput"],
        json!(masked),
        "devin {text}"
      );
      let agy = json!({"toolCall": {"name": "run"}, "result": output, "error": ""});
      assert_eq!(
        answer(&mask, &agy, false),
        Some(json!({"overwriteResult": masked})),
        "agy {text}"
      );
    }
  }

  /// Each escape form before each token shape: the hook masks the token and leaves the escape
  /// text itself unchanged, in the Claude, Devin and agy answers.
  #[test]
  fn each_escape_form_before_a_token_shape_is_masked_in_the_answers() {
    let home = tempfile::tempdir().unwrap();
    // No credentials.yaml: the shapes need no stored value.
    let mask = SecretMask::load(home.path()).unwrap();
    for escape in escape_forms() {
      for (token, text) in token_forms() {
        let output = format!("got {escape}{token} end");
        let masked = format!("got {escape}{text} end");
        let bash = post("Bash", json!({"stdout": output, "stderr": "", "interrupted": false}));
        assert_eq!(
          answer(&mask, &bash, false).unwrap()["hookSpecificOutput"]["updatedToolOutput"]["stdout"],
          json!(masked),
          "claude {escape} {text}"
        );
        let devin = post("exec", json!({"success": true, "output": output, "error": null}));
        assert_eq!(
          answer(&mask, &devin, true).unwrap()["hookSpecificOutput"]["updatedToolOutput"],
          json!(masked),
          "devin {escape} {text}"
        );
        let agy = json!({"toolCall": {"name": "run"}, "result": output, "error": ""});
        assert_eq!(
          answer(&mask, &agy, false),
          Some(json!({"overwriteResult": masked})),
          "agy {escape} {text}"
        );
      }
    }
  }
}
