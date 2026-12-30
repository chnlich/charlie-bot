use std::fs::{File, Permissions};

use super::shared::{HostFolders, with_parents};
use super::*;

fn host() -> Host<'static> {
  Host::new("/home/user".to_string(), || HostFolders {
    profile: Some("/home/user/.profile".to_string()),
    roots: with_parents(
      ["/tmp", "/home/user/scripts", "/home/user/improve/perf/evidence"].map(String::from).to_vec(),
      "/home/user",
    ),
  })
}

fn refused(command: &str) -> bool {
  refusal_on(&host(), command, "/home/user/work").is_some()
}

/// The command of 2026-12-20, with a synthetic home.
const RECORDED: &str = r#"cat > /tmp/manual_tmp_delete.sh <<'EOF'
#!/bin/bash
for root in /tmp /home/user/scripts /home/user/improve/perf/evidence; do
  [ -d "$root" ] || continue
  find "$root" -type f -mmin +1440 -delete 2>/dev/null
  echo "$root done"
done
EOF
nohup bash /tmp/manual_tmp_delete.sh > /tmp/manual_sweep_result.txt 2>&1 &"#;

#[test]
fn the_recorded_delete_refuses_as_a_script_and_typed_out() {
  assert!(refused(RECORDED));
  assert!(refused(
    "for root in /home/user/scripts /x; do find \"$root\" -type f -mmin +1440 -delete; done"
  ));
  assert!(refused(&RECORDED.replace(
    "nohup bash /tmp/manual_tmp_delete.sh",
    "chmod +x /tmp/manual_tmp_delete.sh && /tmp/manual_tmp_delete.sh",
  )));
}

#[test]
fn every_way_to_write_and_start_a_script_is_read() {
  let body = "find /home/user/scripts -mmin +60 -delete";
  for command in [
    format!("cat <<'EOF' > s.sh\n{body}\nEOF\nbash -eu s.sh"),
    format!("tee s.sh >/dev/null <<'EOF'\n{body}\nEOF\nsh s.sh"),
    format!("cat <<'EOF' | tee s.sh\n{body}\nEOF\n. ./s.sh"),
    format!("echo '{body}' > /tmp/s.sh; bash < /tmp/s.sh"),
    format!("printf '#!/bin/sh\\n%s\\n' '{body}' > s.sh && chmod +x s.sh && ./s.sh"),
    "D=/home/user/scripts; cat > s.sh <<EOF\nrm -rf $D/*\nEOF\nbash s.sh".to_string(),
    "export D=/home/user/scripts; echo 'rm -rf $D/*' > s.sh; bash s.sh".to_string(),
  ] {
    assert!(refused(&command), "{command}");
  }
  for command in [
    format!("cat > s.sh <<'EOF'\n{body}\nEOF"),
    format!("cat > s.sh <<'EOF'\n{body}\nEOF\ncat s.sh"),
    format!("cat > s.sh <<'EOF'\necho '{body}'\nEOF\nbash s.sh"),
    format!("cat > s.py <<'EOF'\n#!/usr/bin/env python3\n{body}\nEOF\n./s.py"),
    format!("cat > s.sh <<'EOF'\n{body}\nEOF\nssh host bash s.sh"),
  ] {
    assert!(!refused(&command), "{command}");
  }
}

#[test]
fn shared_folders_refuse_deletes_by_pattern_and_age() {
  for command in [
    "find /home/user/scripts -mtime +1 -delete",
    "find /home/user/improve -type f -exec rm {} +",
    "rm -rf /home/user/scripts/*",
    "rm -rf /home/user/improve/perf/a*/b",
    "cd /home/user/scripts && rm -rf 2026*",
    "find /home/user/.profile -delete",
    "find /home/user/.profile/sessions -delete",
    "rm ~/scripts/*.log",
    "rm $HOME/scripts/*",
    "D=/tmp; rm -rf $D/*",
    "D=/home/user; rm -rf \"${D:?}/scripts\"/*",
    "D=/home/user/scripts; cd \"$D\" && find . -delete",
    "for f in /tmp/*; do rm -rf \"$f\"; done",
    "R='/x /tmp'; find $R -delete",
  ] {
    assert!(refused(command), "{command}");
  }
}

#[test]
fn own_folders_exact_paths_and_unknown_folders_pass() {
  for command in [
    "D=/home/user/scripts/20260101_x; rm -rf $D/*",
    "D=/tmp/mine; rm -rf $D/*",
    "D=/tmp/mine; cd $D && rm -f *.log",
    "D=$(mktemp -d); rm -rf $D/*",
    "D=$(mktemp -d); cd $D && find . -delete",
    "clean() { find \"$1\" -delete; }",
    "find $SCRATCH -delete",
    "find /home/user/scripts/20260101_x -delete",
    "find /home/user/.profile/sessions/a -delete",
    "rm -rf /home/user/improve/perf/evidence/run1/*",
    "(D=/tmp); rm -rf $D/*",
    "cat > /tmp/mine/s.sh <<'EOF'\nrm -rf /tmp/mine/out/*\nEOF\nbash /tmp/mine/s.sh",
  ] {
    assert!(!refused(command), "{command}");
  }
}

#[test]
fn a_delete_from_home_or_above_refuses_without_config() {
  let bare =
    || Host::new("/home/user".to_string(), || HostFolders { profile: None, roots: Vec::new() });
  let check = |command: &str| refusal_on(&bare(), command, "/home/user/work").is_some();
  for command in [
    "rm -rf /home/user/*",
    "rm -rf ~/*",
    "rm -rf $HOME/*",
    "rm -rf /home/*",
    "rm -rf /*",
    "rm -rf ~/../*",
    "cd ~ && rm -rf *",
    "find ~ -maxdepth 4 -name '*.log' -mtime +3 -delete",
    "charliebot scan-run -- find ~ -maxdepth 4 -name '*.log' -mtime +3 -delete",
  ] {
    assert!(check(command), "{command}");
  }
  for command in [
    "rm -rf ~/scripts/20261225_x",
    "rm -rf ~/workspace/foo/target",
    "rm -rf /home/user/work/out/*",
    "rm -rf /home/other/*",
    "charliebot scan-run -- find ~ -maxdepth 4 -name '*.log'",
  ] {
    assert!(!check(command), "{command}");
  }
}

#[test]
fn a_host_without_roots_keeps_the_fixed_folders() {
  let bare =
    || Host::new("/home/user".to_string(), || HostFolders { profile: None, roots: Vec::new() });
  assert!(refusal_on(&bare(), RECORDED, "/home/user").is_some());
  assert!(refusal_on(&bare(), "find /home/user/scripts/a -delete", "/home/user").is_none());
}

#[test]
fn a_direct_child_of_home_is_shared() {
  for command in [
    "find ~/tools -delete",
    "find /home/user/.cache -mtime +1 -delete",
    "rm -rf ~/tools/*",
    "rm ~/.hidden/*.log",
  ] {
    assert!(refused(command), "{command}");
  }
}

#[test]
fn a_recursive_rm_of_a_whole_folder_refuses() {
  for command in [
    "rm -rf ~/demo",
    "rm -rf ~/.hidden",
    "rm -r ~",
    "rm -R $HOME",
    "rm --recursive ${HOME}/demo",
    "rm --rec /home/user/demo",
    "rm -fr /home/user/demo/",
    "rm -vRf /home/user/./demo",
    "rm /home/user/demo -rf",
    "rm -f -r -- /home/user/demo",
    "rm -rf /home/user/demo/sub/..",
    "rm -rf /home/user",
    "rm -rf /home",
    "rm -rf /",
    "rm -rf /tmp",
    "rm -rf /tmp/",
    "rm -rf /var/tmp",
    "rm -rf ~/.profile",
    "rm -rf ~/.profile/sessions",
    "rm -rf \"$CHARLIEBOT_HOME/logs\"",
    "cd ~ && rm -rf demo",
    "pushd ~ && rm -rf demo",
    "cd ~ && cd /tmp/own && cd - && rm -rf demo",
    "HOME=/home/user; cd && rm -rf demo",
    "cd /home/user/work/.. && rm -rf ./demo",
    "D=~/demo; rm -rf \"$D\"",
    "D=/home/user; rm -rf \"${D:?}/demo\"",
    "F=-rf; rm $F ~/demo",
    "for d in one two; do rm -rf ~/$d; done",
    "rm -rf ~/work/a ~/demo",
    "sudo rm -rf ~/demo",
    "xargs rm -rf -- ~/demo",
    "bash -c 'rm -rf ~/demo'",
    "bash -c 'rm -rf \"$1\"' x ~/demo",
    "echo $(rm -rf ~/demo)",
    "cat > /tmp/w.sh <<'EOF'\nrm -rf ~/demo\nEOF\nbash /tmp/w.sh",
    "bash <<'EOF'\nrm -rf ~/demo\nEOF",
    "ssh host 'rm -rf ~/demo'",
    "ssh host 'rm -rf demo'",
    "ssh host bash -s <<'EOF'\nrm -rf \"$HOME/demo\"\nEOF",
  ] {
    let reason = refusal_on(&host(), command, "/home/user/work");
    assert!(reason.is_some_and(|text| text.contains("as a whole")), "{command}");
  }
}

#[test]
fn a_named_path_below_a_whole_folder_and_unfixed_operands_pass() {
  for command in [
    "rm -rf ~/scripts/20250101_x",
    "rm -rf /home/user/improve/perf",
    "rm -rf /home/user/.profile/sessions/a",
    "rm -rf /tmp/own",
    "cd /tmp && rm -rf own",
    "rm -rf build",
    "rm ~/notes.txt",
    "rm -f /home/user/notes.txt",
    "rm --force ~/notes.txt",
    "rm -- -r ~/notes.txt",
    "HOME=$(mktemp -d); rm -rf \"$HOME\"",
    "export HOME=\"$(mktemp -d)\"; bash -c 'rm -rf \"$HOME\"'",
    "HOME=$(mktemp -d) bash -c 'rm -rf \"$HOME\"'",
    "HOME=\"$(mktemp -d)\" bash -c 'rm -rf \"$HOME\"'",
    "export CHARLIEBOT_HOME=$(mktemp -d); bash -c 'rm -rf \"$CHARLIEBOT_HOME\"'",
    "HOME=/tmp/fake; rm -rf \"$HOME\"",
    "HOME=$(mktemp -d); rm -rf ~/demo ~",
    "export HOME=/tmp/fake; rm -rf ~/demo",
    "D=$(mktemp -d); rm -rf \"$D\"",
    "D=''; rm -rf \"$D\"",
    "cd \"$D\" && rm -rf out",
    "cd ~ && pushd /tmp/own && rm -rf out",
    "cd ~ && popd && rm -rf out",
    "D=~/scripts; D+=/own; rm -rf \"$D\"",
    "cd /tmp/own && cd ~ && cd - && rm -rf out",
    "cd ~ && cd - && rm -rf out",
    "export HOME=$(mktemp -d); cd && rm -rf demo",
    "export HOME=$(mktemp -d); cd ~ && rm -rf demo",
    "HOME=/tmp/fake; cd ~ && rm -rf demo",
    "rm -rf \"$SCRATCH\"",
    "rm -rf ~/$(cat name)",
    "cd ~ && ls | xargs -I{} rm -rf {}",
    "echo 'rm -rf ~/demo'",
    "cat > /tmp/w.sh <<'EOF'\nrm -rf ~/demo\nEOF",
  ] {
    assert!(!refused(command), "{command}");
  }
}

#[test]
fn only_a_session_prefix_with_a_child_scopes_a_delete() {
  for path in ["2b3c547b*/artifacts/*", "ABCDEF012*/file"] {
    assert!(!refused(&format!("rm -rf ~/.profile/sessions/{path}")));
  }
  for path in ["*/artifacts", "2b3c547*/a", "2b3c547b*", "2b3c547z*/a", "2b3c547b**/a"] {
    assert!(refused(&format!("rm -rf ~/.profile/sessions/{path}")));
  }
  assert!(refused("rm ~/.profile/logs/2b3c547b*/a"));
}

#[test]
fn server_logs_are_shared() {
  assert!(refused("rm $CHARLIEBOT_HOME/logs/server/*.log"));
  assert!(refused("find ~/.profile/logs/server -mtime +1 -delete"));
  assert!(refused("rm ~/.profile/logs/server/*.log"));
  assert!(!refused("rm ~/.profile/logs/server/one.log"));
  assert!(!refused("rm ~/.profile/logs/server/run/*.log"));
}

#[test]
fn local_scripts_follow_shell_scope_and_written_content_wins() {
  let dir = tempfile::tempdir().unwrap();
  let cwd = dir.path().to_str().unwrap();
  let check = |text: &str| refusal_on(&host(), text, cwd).is_some();
  let script = dir.path().join("clean");
  std::fs::write(&script, "#!/bin/sh\n./clean\nrm /tmp/*").unwrap();
  for call in ["./clean", "bash clean", "source clean", ". clean", "sh < clean"] {
    assert!(check(call), "{call}");
  }
  assert!(!check("git diff -- ./clean"));
  assert!(!check("echo true > clean; bash clean"));
  assert!(!check(&format!("ssh host bash {cwd}/clean")));
  std::fs::write(&script, "rm $root/*").unwrap();
  assert!(check("root=/tmp; source clean"));
  assert!(!check("root=/tmp; bash clean"));
  std::fs::write(&script, "#!/usr/bin/python\nrm /tmp/*").unwrap();
  assert!(!check("./clean"));
  std::fs::write(&script, "rm /tmp/private/*").unwrap();
  assert!(!check("sh clean"));
}

#[test]
fn only_a_script_on_disk_passes_when_the_guard_cannot_parse_it() {
  let dir = tempfile::tempdir().unwrap();
  let cwd = dir.path().to_str().unwrap();
  std::fs::write(dir.path().join("broken"), "echo 'open").unwrap();
  assert!(refusal_on(&host(), "bash broken", cwd).is_none());
  assert!(refusal_on(&host(), "bash broken; rm /tmp/*", cwd).is_some());
  let written = "cat > new <<'EOF'\necho 'open\nEOF\nbash new";
  assert!(refusal_on(&host(), written, cwd).is_some());
}

#[test]
fn unreadable_and_non_text_scripts_pass() {
  use std::os::unix::fs::PermissionsExt;

  let dir = tempfile::tempdir().unwrap();
  let script = dir.path().join("clean");
  let check = || refusal_on(&host(), "bash clean", dir.path().to_str().unwrap()).is_some();
  assert!(!check());
  for bytes in [b"rm /tmp/*\n\0", b"rm /tmp/*\n\xff"] {
    std::fs::write(&script, bytes).unwrap();
    assert!(!check());
  }
  let prefix = "rm /tmp/*\n#";
  let text = prefix.to_owned() + &" ".repeat(256 * 1024 - prefix.len());
  std::fs::write(&script, format!("{text} ")).unwrap();
  assert!(!check());
  std::fs::write(&script, text).unwrap();
  assert!(check());
  std::fs::set_permissions(&script, Permissions::from_mode(0o000)).unwrap();
  if File::open(&script).is_err() {
    assert!(!check());
  }
}
