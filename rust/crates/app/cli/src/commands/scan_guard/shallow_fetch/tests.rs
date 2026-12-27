use std::fs;
use std::path::Path;

use super::*;
use tempfile::TempDir;

/// A workspace with a clone and a worktree of it outside the workspace, a clone outside the workspace, and one in the
/// worktree dir.
struct Fixture {
  dir: TempDir,
}

impl Fixture {
  fn new() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for git_dir in ["ws/clone/.git", "elsewhere/clone/.git", "trees/own/.git"] {
      fs::create_dir_all(root.join(git_dir)).unwrap();
    }
    let linked = root.join("ws/clone/.git/worktrees/wt");
    fs::create_dir_all(&linked).unwrap();
    fs::write(linked.join("commondir"), "../..\n").unwrap();
    fs::create_dir_all(root.join("trees/wt/sub")).unwrap();
    fs::write(root.join("trees/wt/.git"), format!("gitdir: {}\n", linked.display())).unwrap();
    Fixture { dir }
  }

  fn root(&self) -> String {
    self.dir.path().canonicalize().unwrap().to_string_lossy().into_owned()
  }

  /// Whether `command` run in `cwd` is refused. `ROOT` in either stands for the fixture's root.
  fn refused(&self, command: &str, cwd: &str) -> bool {
    let root = self.root();
    let homes = Homes { user: root.clone(), profile: format!("{root}/.charliebot") };
    let roots =
      || Ok(Roots { workspaces: vec![format!("{root}/ws")], worktree: format!("{root}/trees") });
    let command = command.replace("ROOT", &root);
    refusal_in(&command, &cwd.replace("ROOT", &root), &homes, &roots).is_some()
  }
}

#[test]
fn cutting_options_are_refused_in_a_shared_clone_and_its_worktree() {
  let fixture = Fixture::new();
  for command in [
    "git fetch --depth 1",
    "git fetch --depth=1 origin main",
    "git pull --depth 1",
    "git fetch --shallow-since=2026-01-01",
    "git fetch --shallow-exclude v1",
    "git fetch --update-shallow",
    "git fetch --deepen=5",
    "timeout 60 git fetch -q --depth 1",
    "bash -c 'git fetch --depth 1'",
    "cat > /tmp/f.sh <<'EOF'\ngit fetch --depth 1\nEOF\nbash /tmp/f.sh",
  ] {
    for cwd in ["ROOT/ws/clone", "ROOT/trees/wt/sub"] {
      assert!(fixture.refused(command, cwd), "{command} in {cwd}");
    }
  }
  for command in [
    "git -C ROOT/ws/clone fetch --depth 1",
    "cd ROOT/ws/clone && git fetch --depth 1",
    "cd -- ROOT/ws/clone && git fetch --depth 1",
    "D=ROOT/ws/clone; git -C \"$D\" fetch --depth 1",
    "git --git-dir=ROOT/ws/clone/.git fetch --depth 1",
  ] {
    assert!(fixture.refused(command, "ROOT/elsewhere"), "{command}");
  }
}

#[test]
fn other_forms_and_other_clones_pass() {
  let fixture = Fixture::new();
  for command in [
    "git fetch",
    "git pull --ff-only",
    "git fetch --unshallow",
    "git clone --depth 1 url new",
    "git log --depth 1",
    "git fetch origin -- --depth",
    "ssh host 'git fetch --depth 1'",
    "cd \"$UNKNOWN\" && git fetch --depth 1",
  ] {
    assert!(!fixture.refused(command, "ROOT/ws/clone"), "{command}");
  }
  for cwd in ["ROOT/elsewhere/clone", "ROOT/trees/own", "ROOT/ws"] {
    assert!(!fixture.refused("git fetch --depth 1", cwd), "{cwd}");
  }
  fs::write(Path::new(&fixture.root()).join("ws/clone/.git/shallow"), "x\n").unwrap();
  assert!(!fixture.refused("git fetch --deepen 5", "ROOT/ws/clone"));
  assert!(fixture.refused("git fetch --deepen 5 --depth 1", "ROOT/ws/clone"));
}

#[test]
fn a_script_on_disk_is_judged() {
  let fixture = Fixture::new();
  fs::write(Path::new(&fixture.root()).join("elsewhere/fetch.sh"), "git fetch --depth 1\n")
    .unwrap();
  assert!(fixture.refused("bash ROOT/elsewhere/fetch.sh", "ROOT/ws/clone"));
}

#[test]
fn a_script_takes_the_clone_from_its_argument() {
  let fixture = Fixture::new();
  fs::write(
    Path::new(&fixture.root()).join("elsewhere/fetch.sh"),
    "git -C \"$1\" fetch --depth 1\n",
  )
  .unwrap();
  assert!(fixture.refused("bash ROOT/elsewhere/fetch.sh ROOT/ws/clone", "ROOT"));
  assert!(!fixture.refused("bash ROOT/elsewhere/fetch.sh ROOT/elsewhere/clone", "ROOT"));
}
