use super::*;

const ID: &str = "0f0f0f0f-1111-2222-3333-444444444444";

fn refused(command: &str) -> bool {
  judged(&command.replace("ID", ID))
}

/// Judges `command` as written, for one that holds a temporary file's path.
fn judged(command: &str) -> bool {
  let homes = Homes { user: "/home/u".to_string(), profile: "/home/u/.charliebot".to_string() };
  refusal_in(command, "/srv/work", &homes).is_some()
}

#[test]
fn unbounded_copies_of_session_data_are_refused() {
  for command in [
    "cp -r ~/.charliebot/sessions /tmp/s",
    "cp -a $CHARLIEBOT_HOME /tmp/s",
    "cp -R /home/u/.charliebot/sessions/ID /tmp/s",
    "cp -r ~/.charliebot/sessions/ID/* /tmp/s",
    "cp -r ~/.charliebot/sessions/* /tmp/s",
    "cp -rt /tmp/s ~/.charliebot/sessions/ID",
    "cd ~/.charliebot/sessions && cp -r ID /tmp/s",
    "S=~/.charliebot/sessions; for s in ID; do cp -r \"$S/$s\" /tmp/s; done",
    "rsync -a ~/.charliebot/ /tmp/s/",
    "rsync -a ~ /tmp/s/",
    "tar czf /tmp/s.tgz ~/.charliebot/sessions/ID",
    "tar -cf /tmp/s.tar -T /dev/null ~/.charliebot/sessions",
    "tar -C ~/.charliebot/sessions -cf /tmp/s.tar ID",
    "tar -cf /tmp/s.tar -C ~/.charliebot .",
    "timeout 60 cp -r ~/.charliebot/sessions/ID /tmp/s",
    "cat > /tmp/c.sh <<'EOF'\ncp -r ~/.charliebot/sessions/ID /tmp/s\nEOF\nbash /tmp/c.sh",
    "bash <<'EOF'\nrsync -r ~/.charliebot/sessions/ /tmp/s\nEOF",
    // The LR-18 copy that filled the disk.
    "rsync -a --max-size=4M --exclude='*key*' --exclude='*token*' --exclude='*cred*' --exclude='*auth*.json' \
     --exclude='*.env' /home/u/.charliebot/sessions/ /home/u/scripts/r3/home/sessions/",
    "rsync -a --max-size 4M ~/.charliebot /tmp/s",
    "rsync -a --max-size=4M ~/.charliebot/sessions/* /tmp/s",
    "rsync -a --include='*' --exclude='*' ~/.charliebot/sessions/ /tmp/s",
    "rsync -a --exclude='*' --include='*.md' ~/.charliebot/sessions/ /tmp/s",
  ] {
    assert!(refused(command), "{command}");
  }
}

#[test]
fn named_parts_bounded_copies_and_other_places_pass() {
  for command in [
    "cp ~/.charliebot/sessions/ID/metadata.json /tmp/m.json",
    "cp -r ~/.charliebot/sessions/ID/artifacts /tmp/a",
    "cp -r ~/.charliebot/sessions/ID/data/runs/r1/report.md /tmp/a",
    "cp -r /tmp/s ~/.charliebot/sessions/ID",
    "cp -al ~/.charliebot/sessions/ID /tmp/s",
    "rsync -a --max-size=10m ~/.charliebot/sessions/ID /tmp/s",
    "rsync -a --files-from=/tmp/list ~/.charliebot/sessions/ /tmp/s",
    "rsync -a --include='*/' --include=report.md --exclude='*' ~/.charliebot/sessions/ /tmp/s",
    "cp -t ~/.charliebot/sessions/ID /tmp/f",
    "cp -rt ~/.charliebot/sessions/ID /tmp/src",
    "cp -r --target-directory ~/.charliebot/sessions/ID /tmp/src",
    "rsync -an ~/.charliebot/sessions/ /tmp/s",
    "rsync -a ~/.charliebot/sessions/ID host:/tmp/s",
    "tar xzf /tmp/s.tgz -C ~/.charliebot",
    "tar tf /tmp/s.tar",
    "tar czf /tmp/s.tgz -C ~/.charliebot/sessions/ID artifacts",
    "cp -r ~/* /tmp/s",
    "cp -r /srv/sessions /tmp/s",
    "CHARLIEBOT_HOME=/tmp/h; cp -r $CHARLIEBOT_HOME/sessions /tmp/s",
    "cp -r \"$UNKNOWN/sessions\" /tmp/s",
    "ssh host 'cp -r ~/.charliebot /tmp/s'",
  ] {
    assert!(!refused(command), "{command}");
  }
}

#[test]
fn a_script_on_disk_is_judged() {
  let dir = tempfile::tempdir().unwrap();
  let script = dir.path().join("copy.sh");
  std::fs::write(&script, "cp -r ~/.charliebot/sessions/ID /tmp/s\n").unwrap();
  assert!(refused(&format!("bash {}", script.display())));
}

/// Writes `script` to a file and judges `call`, in which `S` names that file.
fn refused_script(script: &str, call: &str) -> bool {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("copy.sh");
  std::fs::write(&path, script).unwrap();
  judged(&call.replace('S', path.to_str().unwrap()))
}

#[test]
fn a_script_takes_the_arguments_of_its_call() {
  let one = "cp -r \"$1\" /tmp/s\n";
  let store = "~/.charliebot/sessions";
  for (script, call) in [
    (one, "bash S STORE"),
    (one, "S STORE"),
    (one, "source S STORE"),
    (one, "D=STORE; bash S \"$D\""),
    ("SRC=${1}\ncp -r \"$SRC/\" /tmp/s\n", "bash S STORE"),
    ("cp -r \"${1:-STORE}\" /tmp/s\n", "bash S"),
    ("cp -r \"${2-STORE}\" /tmp/s\n", "bash S x"),
    ("cp -r \"$@\"\n", "bash S STORE /tmp/s"),
    ("cp -r $* /tmp/s\n", "bash S /tmp/a STORE"),
    ("\"$@\"\n", "bash S cp -r STORE /tmp/s"),
    ("for s in \"$@\"; do cp -r \"$s\" /tmp/s; done\n", "bash S /tmp/a STORE"),
    ("bash -c 'cp -r \"$2\" /tmp/s' name \"$@\"\n", "bash S /tmp/a STORE"),
    ("bash -s \"$1\" <<'EOF'\ncp -r \"$1\" /tmp/s\nEOF\n", "bash S STORE"),
    ("log() {\n  echo \"$1\"\n}\ncp -r \"$1\" /tmp/s\n", "bash S STORE"),
  ] {
    let script = script.replace("STORE", store);
    assert!(refused_script(&script, &call.replace("STORE", store)), "{script}: {call}");
    let harmless = call.replace("STORE", "/tmp/a");
    if !script.contains("sessions") {
      assert!(!refused_script(&script, &harmless), "{script}: {harmless}");
    }
  }
  assert!(refused(
    "cat > /tmp/c.sh <<'EOF'\ncp -r \"$1\" /tmp/s\nEOF\nbash /tmp/c.sh ~/.charliebot"
  ));
  assert!(!refused("cat > /tmp/c.sh <<'EOF'\ncp -r \"$1\" /tmp/s\nEOF\nbash /tmp/c.sh /tmp/a"));
  assert!(refused("bash -c 'cp -r \"$1\" /tmp/s' name ~/.charliebot"));
  assert!(!refused("bash -c 'cp -r \"$1\" /tmp/s' name /tmp/a"));
  // A default stands in for no argument, not for one that is given.
  let default = "cp -r \"${1:-~/.charliebot}\" /tmp/s\n";
  assert!(!refused_script(default, "bash S /tmp/a"));
}

#[test]
fn an_argument_the_guard_cannot_know_stays_unknown() {
  for (script, call) in [
    ("cp -r \"$1\" /tmp/s\n", "bash S \"$UNKNOWN\""),
    ("cp -r \"${1:-~/.charliebot}\" /tmp/s\n", "bash S \"$(pwd)\""),
    ("cp -r \"$@\" /tmp/s\n", "bash S \"$UNKNOWN\""),
    ("shift\ncp -r \"$1\" /tmp/s\n", "bash S ~/.charliebot /tmp/a"),
    ("set -- /tmp/a\ncp -r \"$1\" /tmp/s\n", "bash S ~/.charliebot"),
    ("save() {\n  cp -r \"$1\" /tmp/s\n}\nsave /tmp/a\n", "bash S ~/.charliebot"),
  ] {
    assert!(!refused_script(script, call), "{script}: {call}");
  }
}

#[test]
fn a_glob_that_takes_every_session_is_the_store() {
  for glob in ["*", "*-*", "[0-9a-f]*", "?*", "*/", "*-*/*"] {
    let command = format!("rsync -a --max-size=4M ~/.charliebot/sessions/{glob} /tmp/s");
    assert!(refused(&command), "{command}");
  }
  assert!(!refused("rsync -a --max-size=4M ~/.charliebot/sessions/7bcea3a5* /tmp/s"));
}

/// The script and the launch command of LR-18, with the home and scratch folders renamed.
#[test]
fn the_lr18_script_is_refused_as_its_run_started_it() {
  let script = r#"#!/bin/sh
# Builds the round-4 scratch home.
#   make-home.sh <live home> <scratch home>
set -u
LIVE=$1
HOME_S=$2
echo "start $(date -u +%FT%TZ)"
mkdir -p "$HOME_S"
rsync -a \
  --exclude=sessions --exclude=browser-profiles --exclude=probe-* --exclude='*key*' --exclude='*.env' \
  "$LIVE/" "$HOME_S/"
echo "non-session copy rc=$? $(date -u +%FT%TZ)"
mkdir -p "$HOME_S/sessions"
rsync -a --max-size=4M \
  --exclude='*key*' --exclude='*token*' --exclude='*cred*' --exclude='*auth*.json' --exclude='*.env' \
  "$LIVE/sessions/" "$HOME_S/sessions/"
echo "session copy rc=$? $(date -u +%FT%TZ)"
awk '
  /^[a-zA-Z_]+:/ { skip = ($0 ~ /^(publish|slack):/) }
  !skip { print }
' "$LIVE/config.yaml" > "$HOME_S/config.yaml"
echo "done $(date -u +%FT%TZ)"
"#;
  let dir = tempfile::tempdir().unwrap();
  std::fs::write(dir.path().join("make-home.sh"), script).unwrap();
  let launch = |live: &str| {
    judged(&format!(
      "S={}; LIVE={live}; mkdir -p $S/home && cd /srv/wt; cgroup=$CHARLIEBOT_SESSION_CGROUP; nohup sh -c \"echo \\$\\$ > \
       $cgroup/cgroup.procs 2>/dev/null; exec sh $S/make-home.sh $LIVE $S/home\" > $S/make-home.log 2>&1 < /dev/null &",
      dir.path().display()
    ))
  };
  assert!(launch("/home/u/.charliebot"));
  assert!(!launch("/tmp/synthetic-home"));
}
