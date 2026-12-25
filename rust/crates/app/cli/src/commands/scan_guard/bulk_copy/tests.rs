use super::*;

const ID: &str = "0f0f0f0f-1111-2222-3333-444444444444";

fn refused(command: &str) -> bool {
  let homes = Homes { user: "/home/u".to_string(), profile: "/home/u/.charliebot".to_string() };
  refusal_in(&command.replace("ID", ID), "/srv/work", &homes).is_some()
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
