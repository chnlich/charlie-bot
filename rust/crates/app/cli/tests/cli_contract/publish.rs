//! `charliebot publish` on the command lane: the arguments after `--` reach the program, and a home without a
//! publish section is refused before any request.

use super::stub::start_stub;
use super::support::{Sandbox, run};

#[test]
#[ignore = "integration"]
fn test_arguments_after_double_dash_reach_the_program_unchanged() {
  let sandbox = Sandbox::new();
  let page = sandbox.home().join("page.html");
  let publisher = sandbox.home().join("bin/publisher");
  sandbox.write("home/page.html", "<p>hello</p>");
  // The program exits 9 unless it receives exactly the page, then `--reader <addr>`, then `--`, then `--group staff`.
  sandbox.write_executable(
    "home/bin/publisher",
    &format!(
      "#!/bin/sh\n[ \"$#\" -eq 6 ] || exit 9\n[ \"$1\" = \"{page}\" ] || exit 9\n[ \"$2\" = \"--reader\" ] || exit 9\n\
       [ \"$3\" = \"reader@example.com\" ] || exit 9\n[ \"$4\" = \"--\" ] || exit 9\n[ \"$5\" = \"--group\" ] || exit 9\n\
       [ \"$6\" = \"staff\" ] || exit 9\nprintf '%s\\n' 'https://reader.example/page.html'\n",
      page = page.display(),
    ),
  );
  sandbox
    .write("home/config.yaml", &format!("publish:\n  command:\n    - {}\n", publisher.display()));

  let finished = run(&mut sandbox.charliebot(&[
    "publish",
    page.to_str().expect("a UTF-8 path"),
    "--",
    "--reader",
    "reader@example.com",
    "--",
    "--group",
    "staff",
  ]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(finished.stdout.trim(), "https://reader.example/page.html");
}

#[test]
#[ignore = "integration"]
fn test_home_without_a_publish_section_exits_one_naming_publish_dir() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[]);
  sandbox.configure(stub.port, "");
  sandbox.write("home/page.html", "<p>hello</p>");
  let page = sandbox.home().join("page.html");

  let finished = run(&mut sandbox.charliebot(&["publish", page.to_str().expect("a UTF-8 path")]));

  assert_eq!(finished.code, 1, "{}", finished.stderr);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  let refusal = finished.stderr_json();
  assert!(
    refusal["error"].as_str().expect("an error message").contains("publish.dir"),
    "{refusal}"
  );
  assert!(stub.sent().is_empty(), "the refusal sends no request");
}
