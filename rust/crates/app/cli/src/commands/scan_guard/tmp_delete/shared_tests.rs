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
    "rm -rf /home/user/scripts",
    "D=/home/user/scripts; rm -rf $D",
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
fn a_host_without_roots_keeps_the_fixed_folders() {
  let bare =
    || Host::new("/home/user".to_string(), || HostFolders { profile: None, roots: Vec::new() });
  assert!(refusal_on(&bare(), RECORDED, "/home/user").is_some());
  assert!(refusal_on(&bare(), "find /home/user/scripts -delete", "/home/user").is_none());
}
