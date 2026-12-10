//! `github-post.sh pr-create` on a topic that moves a served page out of `web/`: the pre-review's path list names the
//! page's old path, so the change still needs its screenshots.

use std::path::PathBuf;

use charliebot_shell_harness::{Env, Sandbox};

use super::*;

/// A work clone whose topic moves the served page `web/static/app.js` to `dev/app.js`.
fn page_move_repo(sandbox: &Sandbox, env: &Env) -> PathBuf {
  let origin = sandbox.dir("origin.git");
  let clone = sandbox.dir("clone");
  git(env, sandbox.root(), &["init", "--bare", "-q", origin.to_str().unwrap()]);
  git(env, sandbox.root(), &["init", "-q", "-b", "main", clone.to_str().unwrap()]);
  git(env, &clone, &["remote", "add", "origin", origin.to_str().unwrap()]);
  std::fs::create_dir_all(clone.join("web/static")).unwrap();
  std::fs::write(clone.join("web/static/app.js"), "console.log(\"page\");\n").unwrap();
  git(env, &clone, &["add", "-A"]);
  git(env, &clone, &["commit", "-q", "-m", "seed commit"]);
  git(env, &clone, &["push", "-q", "origin", "main"]);
  git(env, &clone, &["switch", "-c", HEAD_BRANCH]);
  std::fs::create_dir_all(clone.join("dev")).unwrap();
  git(env, &clone, &["mv", "web/static/app.js", "dev/app.js"]);
  git(env, &clone, &["commit", "-q", "-m", "move the page out of web"]);
  clone
}

/// The pre-review lists the changed paths with renames off, so the page's old path is in the list and the page change
/// needs its screenshots. With renames on, the list would name only `dev/app.js`, which is no web page.
#[test]
#[ignore = "integration"]
fn a_pr_create_of_a_page_moved_out_of_web_lists_the_old_path_and_needs_its_screenshots() {
  let sandbox = Sandbox::new();
  let (env, gh_log, _home) = post(&sandbox);
  let clone = page_move_repo(&sandbox, &env);
  let body = body_file(&sandbox, "body.md", CLEAN_BODY);

  let run = pr_create(&env, &clone, &body);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("needs --evidence-dir"), "{}", run.describe());
  assert!(gh_log_lines(&gh_log).is_empty(), "a pull request was created");
}
