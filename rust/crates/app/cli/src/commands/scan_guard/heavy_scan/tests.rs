use std::fs;

use super::*;

const HOME: &str = "/home/u";

fn verdict(command: &str) -> Option<String> {
  let roots = Roots::new(HOME.to_string(), format!("{HOME}/.charliebot"), || {
    Some(format!("{HOME}/worktrees"))
  });
  refusal_in(&roots, command, HOME)
}

/// The command is refused, and the form that the refusal gives passes.
fn refused_and_allowed_in_the_given_form(command: &str) {
  let reason = verdict(command).unwrap_or_else(|| panic!("not refused: {command}"));
  let start = reason.find("charliebot scan-run -- ").unwrap_or_else(|| panic!("no form: {reason}"));
  let end = reason.rfind("\n\nIt starts").expect("the form ends before the closing sentence");
  let form = &reason[start..end];
  assert_eq!(verdict(form), None, "{form}");
  // The older rules pass the form too.
  assert!(super::super::scan_forms(form, HOME).unwrap().is_empty(), "{form}");
}

#[test]
fn each_heavy_form_is_refused_and_passes_through_scan_run() {
  for command in [
    "du -sh /",
    "du -sh /home",
    "du -sh ~",
    "du -sh ~/* 2>/dev/null | sort -h",
    "du -d1 -h $HOME/.charliebot",
    "du -sh ~/.charliebot/sessions/*",
    "du -sh ~/worktrees",
    "du -sh ~/worktrees/charliebot-task-*",
    "cd ~ && du -sh",
    "S=~/.charliebot/sessions; du -sh $S",
    "sudo timeout 60 du -x /",
    "bash -c 'du -sh ~'",
    "rg -l X -g 'chat_events*.jsonl' ~/.charliebot/sessions",
    "grep -r --include=metadata.json X ~/.charliebot",
    "cd ~/.charliebot/sessions && rg -l X -g '*.md'",
    "find ~/.charliebot/sessions -maxdepth 2 -name metadata.json",
    "python3 -c \"import glob,os; print([open(f) for f in glob.glob(os.path.expanduser('~/.charliebot/sessions/*/metadata.json'))])\"",
    "python3 - <<'EOF'\nimport os\nroot = os.environ['CHARLIEBOT_HOME'] + '/sessions'\nfor e in os.scandir(root):\n  print(e.stat())\nEOF",
    "cat > /tmp/x.py <<'EOF'\nfrom pathlib import Path\nfor p in (Path.home() / '.charliebot' / 'sessions').iterdir():\n  print((p / 'metadata.json').read_text())\nEOF\npython3 /tmp/x.py",
    "node -e \"const fs=require('fs'); const s='/home/u/.charliebot/sessions'; fs.readdirSync(s).map(d=>fs.statSync(s+'/'+d))\"",
  ] {
    refused_and_allowed_in_the_given_form(command);
  }
}

#[test]
fn a_bounded_or_undecidable_command_passes() {
  for command in [
    "du -sh ~/.charliebot/sessions/95cad80e-2b8f-5cf0-8c88-c77db4ea3794",
    "du -sh ~/.charliebot/sessions/95cad80e*",
    "du -sh ~/.charliebot/logs",
    "du -sh ~/worktrees/charliebot-task-1798171895-40ea30f5",
    "du -sh $UNKNOWN",
    "du -sh ~/workspace/charlie-bot",
    "ls ~/.charliebot/sessions | wc -l",
    "find ~/.charliebot/sessions -maxdepth 1 -name '9*'",
    "find / -maxdepth 4 -name X",
    "find ~ -path '*/.charliebot/sessions' -prune -o -name X -print",
    "find ~/.charliebot/sessions/95cad80e-2b8f-5cf0-8c88-c77db4ea3794 -name '*.json'",
    "rg -n X ~/workspace/charlie-bot",
    "rg X ~/.charliebot/sessions/95cad80e-2b8f-5cf0-8c88-c77db4ea3794/data",
    "rg X ~ -g '!.charliebot/sessions/**'",
    "cat a | rg X",
    "grep -l X ~/.charliebot/sessions/*/metadata.json",
    "python3 -c \"import os; print(len(os.listdir('/home/u/.charliebot/sessions')))\"",
    "python3 -c \"import glob; print(glob.glob('/home/u/.charliebot/sessions/95cad80e-2b8f/data/runs/*'))\"",
    "python3 -c \"import os; s='/home/u/.charliebot/sessions'; print([open(f) for f in os.scandir(os.path.join(s, sid, 'data'))])\"",
    "python3 /no/such/file.py",
    "python3 -c \"import os; print([d.name for d in os.scandir('/home/u/.charliebot/sessions') if d.name.startswith('5f28f140-')])\"",
    "python3 -c \"import os,json; [json.load(open(e.path+'/metadata.json')) for e in os.scandir('/home/u/.charliebot/sessions') if e.name[:8] in ('4e6e5af8',)]\"",
    "python3 -c \"import os,re; b='/home/u/.charliebot/sessions/95cad80e-2b8f'; P=re.compile(r'\\.charliebot/sessions|x'); [open(f) for r,d,fs in os.walk(b) for f in fs]\"",
    "charliebot usage scan",
    "charliebot scan-run -- du -sh /",
    "ssh host 'du -sh ~'",
  ] {
    assert_eq!(verdict(command), None, "{command}");
  }
}

/// The shape of the weekly review: the entry point imports the module that walks the store.
#[test]
fn a_walk_in_an_imported_module_refuses_the_entry_point() {
  let dir = tempfile::tempdir().unwrap();
  fs::write(
    dir.path().join("count.py"),
    "\"\"\"Counts ~/.charliebot/state.\"\"\"\nimport os\nimport sys\nimport labels  # noqa\nimport scan  # noqa\nSTATE = os.path.expanduser('~/.charliebot/memory')\n",
  )
  .unwrap();
  fs::write(dir.path().join("labels.py"), "import json\n").unwrap();
  fs::write(
    dir.path().join("scan.py"),
    "import glob\nimport json\nimport os\nSESS = os.path.expanduser('~/.charliebot/sessions')\ndef scan():\n  for d in sorted(glob.glob(SESS + '/*/')):\n    json.load(open(d + 'metadata.json'))\n",
  )
  .unwrap();
  let entry = dir.path().join("count.py");
  refused_and_allowed_in_the_given_form(&format!("python3 -I {} --out /tmp/out", entry.display()));
  refused_and_allowed_in_the_given_form(&format!(
    "cd {} && python3 count.py",
    dir.path().display()
  ));
  assert_eq!(verdict(&format!("python3 {}/labels.py", dir.path().display())), None);
}

/// The shape of a one-off search tool: one file, `scandir` over the store's root held in a variable.
#[test]
fn a_one_off_scandir_tool_is_refused() {
  let dir = tempfile::tempdir().unwrap();
  fs::write(
    dir.path().join("find.py"),
    "import os,sys,mmap\nroot='/home/u/.charliebot/sessions'; CACHE='w.txt'\ndef one(p):\n  return open(p+'/metadata.json','rb').read()\ndirs=[e.path for e in os.scandir(root) if e.is_dir()]\n",
  )
  .unwrap();
  refused_and_allowed_in_the_given_form(&format!("python3 {}/find.py KEY", dir.path().display()));
}
