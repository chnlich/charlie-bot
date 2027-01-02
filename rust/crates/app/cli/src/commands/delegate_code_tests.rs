//! `lint_task_spec_code` cases for backslashes: inside an open inline code span a backslash is literal and cannot
//! escape the closing backtick, while outside a span it still escapes the next character.

use super::lint_task_spec_code;

#[test]
fn when_is_refused_with_the_flags_its_start_cannot_carry() {
  use clap::CommandFactory;
  use clap::error::ErrorKind;
  for flag in [["--force-push-branch", "b"], ["--bound-task", "t"]] {
    let argv = ["charliebot delegate", "--when", "true", flag[0], flag[1]];
    let error = super::DelegateCli::command().try_get_matches_from(argv).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{flag:?}");
  }
}

#[test]
fn a_backslash_inside_an_inline_span_is_literal() {
  for content in
    ["Use `\\` for continuation and `x`.", "`C:\\` and `<<\\EOF` keep their backslashes."]
  {
    lint_task_spec_code(content)
      .expect("a backslash inside a span does not escape the closing backtick");
  }
}

#[test]
fn an_escaped_backtick_outside_a_span_opens_none() {
  lint_task_spec_code("Write \\` for a literal backtick and `ok` for a span.")
    .expect("an escaped backtick outside a span stays literal");
}

#[test]
fn an_indented_line_does_not_hide_a_closing_backtick() {
  lint_task_spec_code("Open `one\n    two` end.")
    .expect("an indented continuation still closes the open span");
}

#[test]
fn unbalanced_code_is_still_refused() {
  for (content, message) in [
    ("Open `span", "inline code span"),
    ("Open `one\n\nnext", "inline code span"),
    ("```\nfn main() {}\n## still inside", "code fence"),
  ] {
    let error = lint_task_spec_code(content).expect_err("unbalanced code is refused");
    assert!(error.body["error"].as_str().unwrap().contains(message), "{error:?}");
  }
}
