use super::check;

const ROOT: &str = "/synthetic/worktrees";
const CWD: &str = "/synthetic/workspace/repo";

/// The verdict for `command` run in the synthetic repository under the synthetic root.
fn verdict(command: &str) -> Option<String> {
  check(command, CWD, || Ok(ROOT.to_string())).expect("the command is read")
}

fn refused(command: &str) {
  let reason = verdict(command).unwrap_or_else(|| panic!("{command} is not refused"));
  assert!(reason.contains(ROOT), "{command}: {reason}");
}

fn allowed(command: &str) {
  assert_eq!(verdict(command), None, "{command}");
}

#[test]
fn a_worktree_add_outside_the_root_is_refused_and_the_refusal_names_the_root() {
  for command in [
    "git worktree add ../wt",
    "git -C ~/workspace/repo worktree add -b feat ~/workspace/wt",
    "git worktree add --detach /tmp/wt HEAD",
    "cd ~/workspace && git worktree add wt",
    "bash -c 'git worktree add /tmp/wt'",
    "git worktree add --lock --reason \"wip\" ../wt main",
    "git worktree add \"$(mktemp -d)\" HEAD",
    "env -C /synthetic/workspace/repo git worktree add ../wt",
    "git work\"tree\" add ../wt",
    "git worktree add /synthetic/worktrees",
    "git worktree add /synthetic/worktrees/../elsewhere/wt",
    "git -C /synthetic/worktrees worktree add ../../wt",
    "git worktree add -fb feat ../wt",
    "(cd /tmp) && git worktree add wt",
    "cd /synthetic/worktrees && cd - && git worktree add wt",
    "sh -c 'cd /tmp && git worktree add wt'",
  ] {
    refused(command);
  }
}

#[test]
fn a_worktree_add_without_a_literal_path_is_refused_because_xargs_or_git_may_supply_it() {
  for command in [
    "echo /tmp/wt | xargs git worktree add",
    "xargs git worktree add < paths.txt",
    "git worktree add",
    "git worktree add --",
    "git worktree add -b feat",
    "echo /tmp/wt | xargs git worktree add -b feat",
  ] {
    refused(command);
  }
}

#[test]
fn an_xargs_replacement_string_that_fills_the_path_is_refused() {
  for command in [
    "cd /synthetic/worktrees && echo /tmp/wt | xargs -I{} git worktree add {}",
    "cd /synthetic/worktrees && echo /tmp/wt | xargs -i git worktree add {}",
    "cd /synthetic/worktrees && echo /tmp/wt | xargs -I {} git worktree add {}",
    "cd /synthetic/worktrees && echo /tmp/wt | xargs --replace git worktree add {}",
    "cd /synthetic/worktrees && echo /tmp/wt | xargs -I{} sh -c 'git worktree add {}'",
    "cd /synthetic/worktrees && echo /tmp/wt | xargs -I@ bash -c 'git worktree add @'",
    "cd /synthetic/worktrees && echo /tmp | xargs -I{} sh -c 'cd {} && git worktree add x'",
  ] {
    refused(command);
  }
}

#[test]
fn a_worktree_add_under_the_root_and_the_other_git_subcommands_pass() {
  for command in [
    "git worktree add /synthetic/worktrees/my-wt",
    "git worktree add -b feat /synthetic/worktrees/sub/wt main",
    "git worktree add --lock --reason wip /synthetic/worktrees/locked",
    "git worktree add -- /synthetic/worktrees/dashed",
    "cd /synthetic/worktrees && git worktree add my-wt",
    "cd /synthetic/worktrees; (cd /tmp); git worktree add wt",
    "git -C /synthetic/worktrees/repo worktree add ../wt",
    "sh -c 'cd /synthetic/worktrees && git worktree add wt'",
    "git worktree list",
    "git worktree remove ../wt",
    "git worktree prune",
    "git worktree lock ../wt",
    "git worktree unlock ../wt",
    "git worktree move ../wt /synthetic/worktrees/wt",
    "git worktree repair",
    "git status --short",
    "scripts/release.sh",
    "scripts/switch-server.sh",
    "dev/improve/outside-round.sh",
  ] {
    allowed(command);
  }
}

#[test]
fn ordinary_shell_syntax_passes_and_a_heredoc_body_is_data() {
  for command in [
    "python - <<'PY'\nprint('git worktree add ../wt')\nPY",
    "case $x in a) echo 1;; *) echo 2;; esac",
    "echo $((1 + 2)) ${HOME:-x} \"it's\" 2>&1 | tee /dev/null",
    "for f in *.rs; do wc -l \"$f\"; done",
    "while read -r line; do echo \"$line\"; done < input.txt",
    "[[ -n $x ]] && echo ok || echo no",
    "f() { echo hi; }; f",
    "grep -n `date` file && printf '%s\\n' \"a b\"",
    "cat <<< 'hello' &> /dev/null",
    "(cd /synthetic/worktrees && ls) ; echo $(git rev-parse --show-toplevel)",
  ] {
    allowed(command);
  }
}

#[test]
fn a_command_the_guard_cannot_read_fails_closed() {
  let unknown_option =
    check("git worktree add --no-such-option /synthetic/worktrees/x", CWD, || Ok(ROOT.to_string()));
  let error = unknown_option.expect_err("an unknown option is not read");
  assert!(error.contains("--no-such-option"), "{error}");

  let unclosed = check("git worktree add 'wt", CWD, || Ok(ROOT.to_string()));
  assert!(unclosed.is_err(), "an unclosed quote is not read");
}

#[test]
fn quoted_home_literals_do_not_expand_in_assignments() {
  let root = charliebot_core::paths::expanduser("~/worktrees");
  for value in ["'~/worktrees/a'", "\"~/worktrees/a\"", "'$HOME/worktrees/a'"] {
    let command = format!("W={value}; git worktree add $W");
    assert!(check(&command, CWD, || Ok(root.clone())).unwrap().is_some());
  }
}

#[test]
fn a_target_in_a_variable_set_once_under_the_root_passes() {
  for command in [
    "W=/synthetic/worktrees/merge-pr1; git worktree add -q --detach $W main && cd $W",
    "W=/synthetic/worktrees\ngit worktree add \"$W/wt\" main",
    "cd /tmp && W='/synthetic/worktrees/wt' && git worktree add ${W}",
  ] {
    allowed(command);
  }
}

#[test]
fn a_target_variable_outside_the_root_or_without_one_known_value_is_refused() {
  for command in [
    "W=/synthetic/elsewhere/wt; git worktree add $W",
    "W=/synthetic/worktrees/wt; git worktree add $W/../../elsewhere",
    "W=/synthetic/worktrees/a; W=/synthetic/worktrees/b; git worktree add $W",
    "W=/synthetic/worktrees/a; read W; git worktree add $W",
    "W=/synthetic/worktrees/a; for W in /tmp/x; do git worktree add $W; done",
    "W=$(mktemp -d); git worktree add $W",
    "git worktree add $W",
    "W=/synthetic/worktrees/a; . ./env; git worktree add $W",
    "(true; W=/synthetic/worktrees/a); git worktree add $W",
    "echo '; W=/synthetic/worktrees/a'; git worktree add $W",
    "cat <<EOF\nW=/synthetic/worktrees/a\nEOF\ngit worktree add $W",
    "W=/synthetic/worktrees/a; sh -c 'git worktree add $W'",
  ] {
    refused(command);
  }
}
