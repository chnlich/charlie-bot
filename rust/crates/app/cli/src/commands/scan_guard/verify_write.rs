//! The read-only boundary of a verify run: a run whose task is `verify` may write only to `/tmp` and `/dev/null`, and
//! may run only the read-only Git inspection commands. Every other write and every writing Git invocation is refused
//! before the tool runs. A run without a token, and a run of another task type, pass untouched; a token that does not
//! verify is an error, never a pass.

mod git;

use std::path::Path;
use std::sync::OnceLock;

use charliebot_core::git::GIT_PROGRAM;
use charliebot_core::paths::{self, realpath};
use charliebot_store::metadata::TaskType;
use charliebot_tasks::caller_identity;
use regex::Regex;
use serde_json::Value;

use super::command::{self, base_name, nested_text};
use super::metadata_write::{self, Roots, WriteRule, resolve};
use crate::commands::hook_io;
use crate::commands::shell_lexer::{self, SUBSTITUTION};

/// The refusal for a command the boundary cannot read.
const UNREADABLE: &str =
  "scan-guard could not read this command well enough to check it for a verify run's writes";

/// How deep a shell text may nest another shell text before the boundary refuses to read it.
const MAX_SHELL_DEPTH: usize = 8;

/// The refusal for a hook event under the verify boundary, or `None` when the call writes nothing refused.
pub(super) fn refusal(event: &Value) -> Result<Option<String>, String> {
  super::run_boundary::refusal(event, "verify", check)
}

/// `refusal` with the caller named directly: the token's home is `home`, its text is `token`.
fn check(event: &Value, home: &Path, token: &str) -> Result<Option<String>, String> {
  let caller = caller_identity::verify(home, token).map_err(|error| format!("{error:#}"))?;
  let task_type = caller.task.as_ref().and_then(|task| task.task_type);
  if task_type != Some(TaskType::Verify) {
    return Ok(None);
  }
  let rule = WriteRule { judge: &judge, probe: None, unreadable: UNREADABLE, for_loops: true };
  if let Some(reason) = metadata_write::refusal_with(event, &rule)? {
    return Ok(Some(reason));
  }
  match hook_io::bash_command(event)? {
    Some(command) => Ok(git_refusal(command, 0).unwrap_or_else(|error| {
      Some(metadata_write::unreadable_reason(UNREADABLE, command, &error))
    })),
    None => Ok(None),
  }
}

/// Judges one write target: `Some(reason)` unless it resolves inside `/tmp` or is `/dev/null`. A target the guard
/// cannot place is refused, so the boundary fails closed.
fn judge(text: &str, dir: Option<&str>, roots: &Roots) -> Option<String> {
  let Some(path) = resolve(text, dir, roots) else {
    return Some(format!(
      "scan-guard cannot read the path of this write target ({text}), so it refuses the write. Give a literal path in \
       a place this verify run may write, for example under /tmp."
    ));
  };
  let resolved = realpath(Path::new(&path));
  let allowed = paths::is_within(&resolved, &realpath(Path::new("/tmp")))
    || resolved == realpath(Path::new("/dev/null"));
  (!allowed).then(|| file_refusal(&path))
}

/// The refusal one blocked write target earns.
fn file_refusal(target: &str) -> String {
  format!(
    "scan-guard refuses this write: the call runs as a verify run, which is read-only and may write only to /tmp \
     and /dev/null; blocked target: {target}"
  )
}

/// The refusal for the first writing Git invocation in `text`, or `None`. A command substitution, a subshell and a
/// shell text that another command runs are read too. `Err` when the text does not lex or nests too deep.
fn git_refusal(text: &str, depth: usize) -> Result<Option<String>, String> {
  if depth > MAX_SHELL_DEPTH {
    return Err(format!("the shell text nests more than {MAX_SHELL_DEPTH} levels"));
  }
  for command in shell_lexer::commands(text)? {
    let invocation = command::unwrap(&command.words)?;
    let Some(first) = invocation.argv.first() else {
      continue;
    };
    if base_name(first) == GIT_PROGRAM {
      let args = &invocation.argv[1..];
      let subcommand = git::writing_subcommand(args)
        .or_else(|| hidden_hash_write(text, args).then(|| "hash-object".to_string()));
      if let Some(subcommand) = subcommand {
        return Ok(Some(format!(
          "scan-guard refuses this git command: a verify run is read-only, and `git {subcommand}` changes the \
           repository or writes a file. Read with `git show`, `git log`, `git status`, `git diff`, `git rev-parse` or \
           `git ls-remote`; a change belongs to the work run."
        )));
      }
    } else if let Some(nested) = nested_text(&invocation.argv)
      && let Some(reason) = git_refusal(&nested, depth + 1)?
    {
      return Ok(Some(reason));
    }
  }
  Ok(None)
}

/// Whether a `git hash-object` call may get `-w` from words the text does not show: an option word that a variable, a
/// substitution or a brace list completes, or such a word or `xargs` beside a `-w` that `text` spells somewhere.
fn hidden_hash_write(text: &str, args: &[String]) -> bool {
  static OPTION: OnceLock<Regex> = OnceLock::new();
  let option = OPTION.get_or_init(|| {
    Regex::new(r#"(?:^|[\s'"=({,])-[a-zA-Z]*w"#).expect("write option pattern is valid")
  });
  let expands = |arg: &String| arg.contains(['$', '{', SUBSTITUTION]);
  args.iter().any(|arg| arg == "hash-object")
    && (args.iter().any(|arg| arg.starts_with('-') && !arg.starts_with("--") && expands(arg))
      || (args.iter().any(expands) || text.contains("xargs")) && option.is_match(text))
}

#[cfg(test)]
mod tests {
  use charliebot_core::run_token::{self, RunTokenClaims};
  use charliebot_store::layout;
  use charliebot_store::run_records;
  use serde_json::json;
  use std::path::PathBuf;
  use tempfile::{Builder, TempDir};

  use super::*;

  const KEY: &str = "synthetic-key";
  const SESSION: &str = "s1";
  const RUN: &str = "r1";

  /// A synthetic profile home whose session runs one task of `task_type`. The fixture directories come from
  /// `tempfile::tempdir()`, so they land under the process temporary directory, inside an improve round's write
  /// boundary. The "outside" target is a symlink inside that temporary directory pointing at a unique path under
  /// `/var/tmp` the test never creates or writes: a write target through it resolves outside `/tmp`, so the
  /// boundary's `/tmp` allowance cannot mask a refusal, while the only setup write — the symlink — stays inside
  /// the temporary directory.
  struct Fixture {
    _home_dir: TempDir,
    _outside_dir: TempDir,
    home: PathBuf,
    outside: PathBuf,
    token: String,
  }

  impl Fixture {
    fn verify() -> Fixture {
      Self::build(Some(TaskType::Verify))
    }

    fn implement() -> Fixture {
      Self::build(Some(TaskType::Implement))
    }

    fn build(task_type: Option<TaskType>) -> Fixture {
      let home_dir = Builder::new().prefix("home-").tempdir().unwrap();
      let home = std::fs::canonicalize(home_dir.path()).unwrap();
      let outside_dir = Builder::new().prefix("out-").tempdir().unwrap();
      let outside_root = std::fs::canonicalize(outside_dir.path()).unwrap();
      // The negative target resolves under /var/tmp — outside the boundary's /tmp allowance — through a symlink
      // whose only setup write stays inside the temporary directory. The /var/tmp path itself is never created.
      let dangling = Path::new("/var/tmp").join(outside_root.file_name().unwrap());
      let outside = outside_root.join("out");
      std::os::unix::fs::symlink(&dangling, &outside).unwrap();
      std::fs::write(home.join("credentials.yaml"), format!("charliebot:\n  access_key: {KEY}\n"))
        .unwrap();
      let session_dir = home.join("sessions").join(SESSION);
      let run_dir = layout::runs_dir(&session_dir).join(RUN);
      std::fs::create_dir_all(&run_dir).unwrap();
      std::fs::write(
        run_dir.join(run_records::RUN_METADATA_NAME),
        json!({"id": RUN, "session_id": SESSION, "kind": "work"}).to_string(),
      )
      .unwrap();
      let task = task_type
        .map(|task_type| json!({"goal": "verify fixture", "task_type": serde_json::to_value(task_type).unwrap()}));
      let mut metadata = json!({"name": "synthetic", "profile": "worker"});
      if let Some(task) = task {
        metadata["task"] = task;
      }
      std::fs::write(layout::metadata_path(&session_dir), metadata.to_string()).unwrap();
      let token = run_token::sign_run_token(
        &RunTokenClaims {
          session_id: SESSION.to_string(),
          run_id: RUN.to_string(),
          agent: "worker".into(),
        },
        KEY,
      )
      .unwrap();
      Fixture { _home_dir: home_dir, _outside_dir: outside_dir, home, outside, token }
    }

    fn check(&self, event: &Value) -> Result<Option<String>, String> {
      check(event, &self.home, &self.token)
    }

    fn file_event(tool: &str, field: &str, path: &str) -> Value {
      json!({"tool_name": tool, "tool_input": {field: path}, "cwd": "/work"})
    }

    fn bash(command: &str) -> Value {
      json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": "/work"})
    }

    /// Assert one hook event passes the boundary.
    fn allowed(&self, event: &Value) {
      if let Some(reason) = self.check(event).unwrap() {
        panic!("expected {event} to pass, refused with {reason}");
      }
    }

    /// The refusal of one hook event that must be refused.
    fn refused(&self, event: &Value) -> String {
      self.check(event).unwrap().unwrap_or_else(|| panic!("expected a refusal for {event}"))
    }
  }

  #[test]
  fn verify_refuses_file_writes_outside_tmp_for_every_tool_form() {
    let fixture = Fixture::verify();
    let target = format!("{}/notes.txt", fixture.outside.display());
    for tool in ["Write", "Edit", "MultiEdit"] {
      let reason = fixture.refused(&Fixture::file_event(tool, "file_path", &target));
      assert!(reason.contains("verify run"), "{reason}");
    }
    fixture.refused(&Fixture::file_event("NotebookEdit", "notebook_path", &target));
    let patch = format!("*** Begin Patch\n*** Add File: {target}\n+x\n*** End Patch");
    fixture.refused(
      &json!({"tool_name": "apply_patch", "tool_input": {"command": patch}, "cwd": "/work"}),
    );
    for command in [
      format!("echo x > {target}"),
      format!("tee {target}"),
      format!("cp /tmp/a {target}"),
      format!("python3 -c \"open('{target}', 'w').write('x')\""),
    ] {
      fixture.refused(&Fixture::bash(&command));
    }
  }

  #[test]
  fn an_unreadable_target_asks_for_a_literal_path_and_a_forbidden_one_names_the_boundary() {
    let fixture = Fixture::verify();
    let unreadable = fixture.refused(&Fixture::bash("echo x > \"$OUT/x\""));
    assert!(unreadable.contains("cannot read the path"), "{unreadable}");
    let forbidden =
      fixture.refused(&Fixture::bash(&format!("echo x > {}/x", fixture.outside.display())));
    assert!(forbidden.contains("blocked target: "), "{forbidden}");
    fixture.allowed(&Fixture::bash("echo x > /tmp/verify-scratch.txt"));
  }

  #[test]
  fn verify_tells_a_text_replacement_from_a_file_move() {
    let fixture = Fixture::verify();
    let target = format!("{}/b", fixture.outside.display());
    for command in [
      "python3 -c \"print('a/b'.replace('/etc/a', 'x'))\"".to_string(),
      "python3 -c \"def f(text): return text.replace('/etc/a', 'x')\nf('s')\"".to_string(),
      "python3 -c \"import sys; s = sys.argv[1]; s.replace('/etc/a', 'x')\"".to_string(),
      "python3 <<'EOF'\ns = open('/tmp/in').read().replace(a, b, 1)\nEOF".to_string(),
    ] {
      fixture.allowed(&Fixture::bash(&command));
    }
    for script in [
      "Path('/tmp/a').replace('{t}')",
      "p.replace('{t}')",
      "p.replace('{t}', *rest)",
      "p.replace('{t}', # trailing comma\n)",
      "from pathlib import Path; Path.replace(Path('{t}'), '/tmp/b')",
      "import os\ndef f(m): m.replace('{t}', '/tmp/b')\nf(os)",
      "import os; os.replace('/tmp/a', '{t}')",
      "from os import replace; replace('/tmp/a', '{t}')",
      "import os as o; o.replace('/tmp/a', '{t}')",
      "import os as o; o.replace('{t}', '/tmp/a')",
      "import os as o; m = o; m.replace('/tmp/a', '{t}')",
      "import os; m = os; m.replace('/tmp/a', '{t}')",
    ] {
      let script = script.replace("{t}", &target);
      fixture.refused(&Fixture::bash(&format!("python3 -c \"{script}\"")));
    }
  }

  #[test]
  fn verify_allows_tmp_and_dev_null_writes() {
    let fixture = Fixture::verify();
    fixture.allowed(&Fixture::file_event("Write", "file_path", "/tmp/verify-scratch.txt"));
    fixture.allowed(&Fixture::bash("echo x > /tmp/verify-scratch.txt"));
    fixture.allowed(&Fixture::bash("git show HEAD 2>/dev/null"));
    fixture.allowed(&Fixture::bash("echo x > /dev/null"));
  }

  #[test]
  fn verify_refuses_git_fetch_standalone_and_in_compound_commands() {
    let fixture = Fixture::verify();
    for command in [
      "git fetch origin",
      "git -C /repo fetch origin && git show HEAD",
      "cd /repo; git fetch origin",
      "git status | git pull",
      "echo $(git fetch origin)",
      "bash -c 'git fetch origin'",
      "env GIT_TERMINAL_PROMPT=0 git fetch origin",
    ] {
      let reason = fixture.refused(&Fixture::bash(command));
      assert!(reason.contains("git"), "{command}: {reason}");
    }
  }

  #[test]
  fn verify_refuses_every_other_mutating_git_subcommand() {
    let fixture = Fixture::verify();
    for command in [
      "git checkout main",
      "git switch -c x",
      "git reset --hard",
      "git add .",
      "git commit -m x",
      "git merge topic",
      "git rebase main",
      "git cherry-pick abc",
      "git clean -fd",
      "git tag v1",
      "git branch newbranch",
      "git config user.name x",
      "git update-ref refs/x HEAD",
      "git gc",
      "git prune",
      "git push origin HEAD",
    ] {
      fixture.refused(&Fixture::bash(command));
    }
  }

  #[test]
  fn verify_allows_read_only_git_inspection() {
    let fixture = Fixture::verify();
    for command in [
      "git show HEAD",
      "git ls-remote origin",
      "git status --short",
      "git diff origin/main...HEAD",
      "git rev-parse HEAD",
      "git log --oneline -5",
      "git rev-list --count HEAD",
      "git merge-base main HEAD",
      "git -C /repo cat-file -p HEAD",
      "git branch --show-current",
      "git tag -l 'v*'",
    ] {
      fixture.allowed(&Fixture::bash(command));
    }
  }

  #[test]
  fn a_task_that_is_not_verify_passes_every_write_and_git_command() {
    let fixture = Fixture::implement();
    fixture.allowed(&Fixture::file_event(
      "Write",
      "file_path",
      &format!("{}/x.txt", fixture.outside.display()),
    ));
    fixture.allowed(&Fixture::bash("git fetch origin"));
  }

  #[test]
  fn a_forged_token_is_an_error() {
    let fixture = Fixture::verify();
    let event = Fixture::file_event("Write", "file_path", "/synthetic/anywhere");
    assert!(check(&event, &fixture.home, "forged").is_err());
  }

  #[test]
  fn a_for_loop_over_plain_words_writes_each_item_path() {
    let fixture = Fixture::verify();
    for command in [
      "for n in 11820 11821; do echo x > /tmp/pc_$n.md; done",
      "for n in a b; do echo x > /tmp/f$n.txt; done",
      "for n in a b; do echo x > /tmp/$n/f; done",
      "for n in sub/dir a; do echo x > /tmp/$n/f; done",
      "for n in a/../b; do echo x > /tmp/$n; done",
      "for v in a b; do for i in 1 2; do echo x > /tmp/$v$i; done; done",
      "for n in a; do echo x > /tmp/$n; done; for n in c d; do echo y > /tmp/$n; done",
      "for n in a b; do bash -c 'n=/etc/x'; echo y > /tmp/$n; done",
      "for n in a b; do ( n=/etc/x ); echo y > /tmp/$n; done",
      "for n in a b; do echo x > /tmp/${n:-d}.txt; done",
      "for n in a b; do IFS= read -r line; echo x > /tmp/$n; done",
      // A method call in a heredoc script is no shell function definition.
      "python3 - <<'E'\ns = open('/tmp/a').read()\nE\nfor n in a b; do echo x > /tmp/$n; done",
      // A directory change inside a subshell, a substitution or a background job reaches no iteration.
      "for n in a b; do ( cd /tmp ); echo x > /tmp/$n/f; done",
      "for n in a b; do cd /tmp & echo x > /tmp/$n/f; done",
      "for n in a b; do x=$(cd /tmp; pwd); echo y > /tmp/$n; done",
    ] {
      fixture.allowed(&Fixture::bash(command));
    }
  }

  #[test]
  fn a_for_loop_variable_the_text_sets_another_way_stays_refused() {
    let fixture = Fixture::verify();
    for command in [
      // An item word that is not plain.
      "for n in *; do echo x > /tmp/$n; done",
      "for n in {a,b}; do echo x > /tmp/$n; done",
      "for n in $x a; do echo x > /tmp/$n; done",
      "for n in $(echo a); do echo x > /tmp/$n; done",
      "for n in `echo a`; do echo x > /tmp/$n; done",
      // A target that edits the variable or names another unknown one.
      "for n in a b; do echo x > /tmp/${n//a/z}; done",
      "for n in a b; do echo x > /tmp/$n.$m; done",
      "for n; do echo x > /tmp/$n; done",
      "for n in; do echo x > /tmp/$n; done",
      // The loop variable set another way.
      "for n in a b; do n=/etc/x; echo y > /tmp/$n; done",
      "for n in a b; do n+=x; echo y > /tmp/$n; done",
      "for n in a b; do read n; echo y > /tmp/$n; done",
      "for n in a b; do printf -v n %s x; echo y > /tmp/$n; done",
      "for n in a b; do eval 'n=/etc/x'; echo y > /tmp/$n; done",
      "for n in a b; do . /tmp/f; echo y > /tmp/$n; done",
      "for n in a; do for n in x y; do echo z > /tmp/$n; done; done",
      "f() { n=/etc/x; }; for n in a b; do f; echo y > /tmp/$n; done",
      "for n in a b; do g() { n=/etc/x; }; g; echo y > /tmp/$n; done",
      "for n in a b; do trap 'n=/etc/x' DEBUG; echo y > /tmp/$n; done",
      "for n in a b; do export n=/etc/x; echo y > /tmp/$n; done",
      "for n in a b; do unset n; echo y > /tmp/$n; done",
      // An array element, a nameref, an expandable `eval`, a loaded builtin or a C-style `for` reaches the
      // variable without naming it plainly.
      "for n in a b; do n[0]=../x; echo y > /tmp/$n; done",
      "for n in a b; do n[i]+=x; echo y > /tmp/$n; done",
      "for n in a b; do declare 'n[0]=../x'; echo y > /tmp/$n; done",
      "for n in a b; do declare -n r=n; r=../x; echo y > /tmp/$n; done",
      "for n in a b; do printf -v 'n[0]' %s ../x; echo y > /tmp/$n; done",
      "for n in a b; do read 'n[0]' <<< x; echo y > /tmp/$n; done",
      "for n in a b; do eval \"$c\"; echo y > /tmp/$n; done",
      "for n in a b; do enable -f /tmp/x.so g; echo y > /tmp/$n; done",
      "f() { n[0]=../x; }; for n in a b; do f; echo y > /tmp/$n; done",
      "for n in a b; do for ((n=0;n<2;n++)); do echo y > /tmp/$n; done; done",
      // An item path that leaves /tmp, and a loop body that changes directory out of it.
      "for n in ../home/x a; do echo y > /tmp/$n; done",
      "for n in a/../../etc b; do echo y > /tmp/$n; done",
      "for n in a b; do cd /etc; echo y > $n/f; done",
      // A directory change in the loop's own shell reaches every later iteration, so no item's path is proved.
      "for n in a b; do cd /tmp; echo y > $n/f; done",
      "for n in a b; do echo y > $n/f; cd /tmp; done",
      "for n in a b; do pushd /tmp; echo y > $n/f; done",
      "for n in a b; do popd; echo y > $n/f; done",
      "for n in a b; do if true; then cd /tmp; fi; echo y > $n/f; done",
      "for n in a b; do for m in x y; do cd /tmp; done; echo y > $n/f; done",
      "for n in a b; do eval 'cd /tmp'; echo y > $n/f; done",
      "for n in a b; do eval 'eval \"cd /tmp\"'; echo y > $n/f; done",
      "for n in a b; do . /tmp/setup; echo y > $n/f; done",
      "f() { cd /tmp; }; for n in a b; do f; echo y > $n/f; done",
      "f() { g; }; g() { cd /tmp; }; for n in a b; do f; echo y > $n/f; done",
      "for n in a b; do $c /tmp; echo y > $n/f; done",
      // A literal `$n` is no reference, and a quoted item keeps its spaces.
      "for n in /tmp/x; do echo y > '$n'; done",
      "for n in /tmp/x; do echo y > \\$n; done",
      "for n in /tmp/x; do echo y > \"\\${n}\"; done",
      "for n in /tmp/x; do tee '$n'; done",
      "for n in \" /tmp/x\"; do echo y > \"$n\"; done",
      "for n in '' /tmp/x; do echo y > $n; done",
      "for n in '~/x'; do echo y > \"$n\"; done",
      "select n in /tmp/a; do echo y > $n/etc/x; done",
      // A change the per-command reading does not follow.
      "a(){ :; }; f() { n=x; }; for n in /tmp/a; do f; echo y > $n; done",
      "true; f() { cd /etc; }; for n in a; do f; echo y > $n/f; done",
      "for n in /tmp/a; do ((n=7)); echo y > $n; done",
      "for n in /tmp/a; do let n=7; echo y > $n; done",
      "for n in /tmp/a; do : $((n=7)); echo y > $n; done",
      "v=n; for n in /tmp/a; do printf -v \"$v\" x; echo y > $n; done",
      "v=n; for n in /tmp/a; do read \"$v\"; echo y > $n; done",
      "trap 'n=x' DEBUG; for n in /tmp/a; do echo y > $n; done",
      "declare -u n; for n in /tmp/a; do echo y > $n; done",
      "declare -n n; for n in a; do echo y > /tmp/$n; done",
      "IFS=a; for n in /tmp/aetc; do tee $n; done",
      "for n in /tmp/a; do wait -p n; echo y > $n; done",
      "for _ in /tmp/a; do true x; echo y > $_; done",
      "for RANDOM in /tmp/a; do echo y > r$RANDOM; done",
      "for n in /tmp/a; do true {n}>/dev/null; echo y > $n; done",
      "for n in /tmp/a; do coproc n { :; }; echo y > $n; done",
      "f()\n{ n=x; }\nfor n in /tmp/a; do f; echo y > $n; done",
      // A redirect of `done` expands before the loop sets the variable.
      "n=../etc/x; for n in a; do :; done > /tmp/$n",
      // A reserved word that bash runs as a command neither opens nor closes a loop.
      "for n in a b; do echo y > /tmp/$n; 'done'; n=../x; done",
      "for n in a b; do echo y > /tmp/$n; \\done; n=../x; done",
      "for n in a b; do echo y > /tmp/$n; >/dev/null done; n=../x; done",
      "n=/etc/x; 'for' n in /tmp/a; echo y > $n",
      "n=/etc/x; x=1 for n in /tmp/a; echo y > $n",
      "for n in a b; do echo y > /tmp/$n; bash <<'E'\ndone\nE\nn=../x; done",
      // A subshell sets the variable for its own commands, or loops around a directory change.
      "for n in /tmp/a; do ( n=/etc/x; echo y > $n ); done",
      "for n in /tmp/a; do ( read n <<< /etc/x; echo y > $n ); done",
      "for n in a; do ( for m in 1 2; do echo y > $n; cd /etc; done ); done",
      // Assignments the shell reads beside each other.
      "for n in a; do n+=/../../etc/x m=1; echo y > /tmp/$n; done",
      "for n in /tmp/a; do n=/etc/x m+=1; echo y > $n; done",
      // Builtins and computed words that set the variable.
      "for n in /tmp/a; do mapfile -t n <<< /etc/x; echo y > $n; done",
      "for n in /tmp/a; do readarray -t n <<< /etc/x; echo y > $n; done",
      "c=read; for n in /tmp/a; do $c n <<< /etc/x; echo y > $n; done",
      "v=n=/etc/x; for n in /tmp/a; do export $v; echo y > $n; done",
      "o=-v; for n in /tmp/a; do printf $o n /etc/x; echo y > $n; done",
      "for n in /tmp/a; do exec {n[0]}>/dev/null; echo y > $n; done",
      "f(\\\n){ n=/etc/x; }; for n in /tmp/a; do f; echo y > $n; done",
      "for n in /tmp/a; do while true; do echo y > $n; time for a in 1; do :; done; time for b in 1; do :; done; n=/etc/x; done; done",
      "o=-vn; for n in /tmp/a; do printf $o /etc/x; echo y > $n; done",
      // A changed `IFS` splits an item.
      "IFS+=p; for n in /tmp/pfoo; do tee $n; done",
      "read IFS <<< p; for n in /tmp/pfoo; do tee $n; done",
      "printf -v IFS p; for n in /tmp/pfoo; do tee $n; done",
      "for IFS in p; do for n in /tmp/pfoo; do tee $n; done; done",
      // An item that a command reads as an option, or whose base name `cp` takes.
      "for n in --target-directory=/etc; do cp /tmp/x $n /tmp/y; done",
      "for n in ../tmp/z; do cp /tmp/x/$n /etc/; done",
      // A quoted target with a space is one path.
      "cd /tmp/d1/d2/d3; for n in a; do echo y > \"/tmp/z $n/../../etc/f\"; done",
      // An option cluster that hides the name `read`, `mapfile` or `getopts` sets.
      "for n in /tmp/a; do read -ran <<< /etc/x; echo y > $n; done",
      "for n in /tmp/a; do mapfile -tu 0 n <<< /etc/x; echo y > $n; done",
      "for n in /tmp/a; do getopts -- a n -a; echo y > $n; done",
      // A `for` with a brace body ends at no `done`.
      "n=/etc/x; false && for n in /tmp/a; { :; }; echo y > $n",
      "n=/etc/x; ( for n in /tmp/a; { :; } ); echo y > $n",
      // An arithmetic context that assigns.
      "for n in /tmp/a; do [[ n=5 -eq 0 ]]; echo y > $n; done",
      "for n in /tmp/a; do : $[n=5]; echo y > $n; done",
      "for n in /tmp/a; do x[n=5]=1; echo y > $n; done",
      "for n in /tmp/a; do : ${x:n=5}; echo y > $n; done",
      "y=n=5; for n in /tmp/a; do a[y]=1; echo y > $n; done",
      "for n in /tmp/a; do SECONDS=n=5; echo y > $n; done",
      // A directory change in an outer loop, or by a brace-expanded `cd`.
      "cd /tmp; while true; do for n in a; do echo y > $n/f; done; cd /etc; done",
      "cd /tmp; for n in a; do {cd,/etc}; echo y > $n/f; done",
      // A `while`/`read` loop binds no plain-word list, so its variable stays unread.
      "while read n; do echo x > /tmp/$n; done",
    ] {
      fixture.refused(&Fixture::bash(command));
    }
  }

  #[test]
  fn a_hash_object_word_that_may_expand_to_the_write_option_is_refused() {
    let fixture = Fixture::verify();
    fixture.allowed(&Fixture::bash("for f in a b; do git hash-object --no-filters $f; done"));
    fixture.allowed(&Fixture::bash("git ls-files | xargs git hash-object"));
    for command in [
      "O=-w; git hash-object $O file",
      "git hash-object \"$(echo -w)\" file",
      "for o in -w; do git hash-object $o file; done",
      "f=w; git hash-object -$f file",
      "git hash-object {-w,file}",
      "echo -w file | xargs git hash-object",
    ] {
      fixture.refused(&Fixture::bash(command));
    }
  }
}
