//! The `mock-home` program's generator, run for real. One seed into one path gives byte-identical output, and the
//! non-reply event-log
//! sizes of a mid-size run follow the production shape. Every finished turn ends with a separator.
//! Each test writes its own output into a sandbox it owns. Release tests serve the generator against a trial server.
//!
//! The review task builder, `dev/improve/review-task.sh`, lists the images that the merge's check reads for.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use charliebot_shell_harness::{self as harness, Sandbox};
use charliebot_tasks::web_screenshots::named_screenshots;

fn mock_home() -> PathBuf {
  harness::built_binary("mock-home")
}

/// A `mock-home generate` run into `output`, which must be empty. The run must succeed.
fn generate(sandbox: &Sandbox, output: &Path, sessions: &str, seed: &str) {
  generate_with(sandbox, output, &["--sessions", sessions, "--seed", seed]);
}

/// A `mock-home generate` run into `output`, which must be empty, with the generator flags `flags`. The run must
/// succeed.
fn generate_with(sandbox: &Sandbox, output: &Path, flags: &[&str]) {
  let mut command = harness::command(mock_home(), &sandbox.env());
  command.arg("generate").arg(output).args(flags);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "{}", run.describe());
}

/// The lowercase hex SHA-256 of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
  use sha2::{Digest, Sha256};
  Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The session directories of a generated home: its visible directories. The default home's `.cron.d` is hidden, as the
/// seed copy of a trial skips it.
fn session_dirs(output: &Path) -> Vec<PathBuf> {
  fs::read_dir(output)
    .expect("the output directory")
    .map(|entry| entry.expect("a directory entry").path())
    .filter(|path| {
      path.is_dir() && !path.file_name().is_some_and(|name| name.to_string_lossy().starts_with('.'))
    })
    .collect()
}

/// Every regular file under `root`, keyed by its path relative to `root`.
fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
  let mut found = BTreeMap::new();
  let mut pending = vec![root.to_path_buf()];
  while let Some(dir) = pending.pop() {
    for entry in fs::read_dir(&dir).expect("a directory") {
      let path = entry.expect("a directory entry").path();
      if path.is_dir() {
        pending.push(path);
      } else {
        let relative = path.strip_prefix(root).expect("a path under the root").to_path_buf();
        found.insert(relative, fs::read(&path).expect("a file"));
      }
    }
  }
  found
}

/// The byte length of a pinned home's canonical output path. A card link embeds the output path, so the event-log bytes
/// and the manifest's counts follow the path's length, and the digests below hold at this length on every host.
const PINNED_OUTPUT_PATH_BYTES: usize = 200;

/// The output directory of a pinned home for `version`: a directory the sandbox pads, so that the canonical path of the
/// home is `PINNED_OUTPUT_PATH_BYTES` long whatever the sandbox root is.
fn pinned_output(sandbox: &Sandbox, version: &str) -> PathBuf {
  let root = fs::canonicalize(sandbox.root()).expect("the sandbox root");
  let padding = PINNED_OUTPUT_PATH_BYTES
    .checked_sub(root.as_os_str().len() + version.len() + 2)
    .expect("the sandbox root is shorter than the pinned output path");
  let output = sandbox.dir(&format!("{}/{version}", "p".repeat(padding)));
  let canonical = fs::canonicalize(&output).expect("the pinned output directory");
  assert_eq!(
    canonical.as_os_str().len(),
    PINNED_OUTPUT_PATH_BYTES,
    "the pinned output path length"
  );
  output
}

/// Versions 14 and 15 generate the manifests they generated before version 16 existed, for a serve home of 43
/// sessions at seed 6 and a pinned output path: each manifest's digest is pinned below. Version 14 holds no voice
/// recordings, and version 15 holds the recordings of three sessions. The digests come from the generator of each
/// version, version 14 at its own commit.
#[test]
#[ignore = "integration"]
fn test_versions_14_and_15_generate_the_manifests_they_generated_before_version_16() {
  let pinned = [
    ("14", "bea70dabb862632ff79aa9c22f6124cee16dea1ea570d11350ff25a95227a8d4", 0usize),
    ("15", "d7bb6967bbdc5edd1eec4d631c1da4cb7b3f0b0fb4c5604da0d35324067aa44e", 3usize),
  ];
  let sandbox = Sandbox::new();
  for (version, digest, voice_sessions) in pinned {
    let output = pinned_output(&sandbox, version);
    generate_with(
      &sandbox,
      &output,
      &["--data-version", version, "--shape", "serve-task-tree", "--sessions", "43", "--seed", "6"],
    );
    let manifest = fs::read(output.join("manifest.json")).expect("the manifest");
    assert_eq!(sha256_hex(&manifest), digest, "version {version}'s manifest digest");
    let with_voice = session_dirs(&output).iter().filter(|dir| dir.join("voice").is_dir()).count();
    assert_eq!(with_voice, voice_sessions, "version {version}'s sessions with voice recordings");
  }
}

#[test]
#[ignore = "integration"]
fn test_generate_one_seed_gives_byte_identical_output_twice() {
  let sandbox = Sandbox::new();
  let home = sandbox.dir("home");
  generate(&sandbox, &home, "2", "11");
  let first_files = files(&home);

  // A card link names the home's absolute path (the live `/absolute_filepath/` form), so the bytes depend on the
  // output path by design. The second run goes to the same path, so the guarantee is "one seed, one path".
  fs::remove_dir_all(&home).expect("removing the first home");
  fs::create_dir_all(&home).expect("recreating the home");
  generate(&sandbox, &home, "2", "11");

  let second_files = files(&home);
  assert_eq!(first_files.keys().collect::<Vec<_>>(), second_files.keys().collect::<Vec<_>>());
  for (path, bytes) in &first_files {
    assert_eq!(
      second_files.get(path),
      Some(bytes),
      "{} differs between two runs of one seed",
      path.display()
    );
  }
}

#[test]
#[ignore = "integration"]
fn test_generate_mid_size_non_reply_event_logs_follow_the_production_shape() {
  let sandbox = Sandbox::new();
  let output = sandbox.dir("mid-size");
  generate(&sandbox, &output, "100", "5");

  let mut sizes: Vec<f64> = session_dirs(&output)
    .into_iter()
    .map(|session| {
      let path = session.join("data/chat_events.jsonl");
      let log = fs::read_to_string(&path).expect("an event log");
      // v10 adds replies; keep this check on the prior log content.
      log
        .split_inclusive('\n')
        .filter(|line| {
          let event: serde_json::Value =
            serde_json::from_str(line).expect("one JSON event per line");
          event["type"] != "web_reply"
        })
        .map(str::len)
        .sum::<usize>() as f64
    })
    .collect();
  sizes.sort_by(f64::total_cmp);
  assert_eq!(sizes.len(), 100);
  let at = |quantile: f64| sizes[((sizes.len() - 1) as f64 * quantile).round() as usize];

  // A quantile of 100 sessions sits on one session, so each tolerance allows the error of that session's rank. The
  // maximum is the 144 MB knot, to within one event.
  assert_within("median", at(0.5), 1.7e3, 0.25);
  assert_within("p90", at(0.9), 1.4e6, 0.25);
  assert_within("p99", at(0.99), 1.7e7, 0.35);
  assert_within("maximum", at(1.0), 1.44e8, 0.01);
}

fn assert_within(name: &str, measured: f64, declared: f64, tolerance: f64) {
  let error = (measured - declared).abs() / declared;
  assert!(
    error <= tolerance,
    "{name}: measured {measured:.0} bytes, declared {declared:.0}, error {error:.3} > {tolerance}"
  );
}

/// Whether an event is a plain user message rather than a tool result.
fn is_plain_user(event: &serde_json::Value) -> bool {
  event.get("type").and_then(serde_json::Value::as_str) == Some("user")
    && event.get("content").is_some()
}

#[test]
#[ignore = "integration"]
fn test_generate_separates_every_finished_turn_with_a_master_done() {
  let sandbox = Sandbox::new();
  let output = sandbox.dir("turns");
  generate(&sandbox, &output, "12", "5");

  let mut separators = 0;
  for session in session_dirs(&output) {
    let text = fs::read_to_string(session.join("data/chat_events.jsonl")).expect("an event log");
    let events: Vec<serde_json::Value> = text
      .lines()
      .map(|line| serde_json::from_str(line).expect("one JSON event per line"))
      .collect();
    assert!(
      is_plain_user(events.last().expect("a log ends with an event")),
      "a log ends with its checkpoint"
    );
    let indexed_events = events.iter().enumerate();
    for (index, event) in indexed_events {
      if event.get("type").and_then(serde_json::Value::as_str) != Some("master_done") {
        continue;
      }
      separators += 1;
      assert!(
        index > 0 && !is_plain_user(&events[index - 1]),
        "a separator closes a turn with content"
      );
      assert!(
        events.get(index + 1).is_some_and(is_plain_user),
        "a separator is followed by the user message that opens the next turn"
      );
      assert_eq!(event["exit_code"], 0);
      assert_eq!(event["still_thinking"], false);
      assert!(event["thinking_seconds"].is_number());
      assert!(event["timestamp"].is_string());
    }
  }
  assert!(separators > 0, "the generated home holds no turn separator");
}

#[test]
#[ignore = "integration"]
fn test_generate_default_home_writes_cron_tasks_that_bind_manager_sessions() {
  let sandbox = Sandbox::new();
  for (sessions, expected_bound) in [("2", 2usize), ("40", 4usize)] {
    let output = sandbox.dir(&format!("cron-{sessions}"));
    generate(&sandbox, &output, sessions, "1");
    let manifest: serde_json::Value =
      serde_json::from_slice(&fs::read(output.join("manifest.json")).expect("the manifest"))
        .expect("the manifest is JSON");
    let tasks = manifest["cron_tasks"].as_array().expect("the manifest lists cron_tasks");
    let task_files = fs::read_dir(output.join(".cron.d")).expect("the cron directory").count();
    assert_eq!(task_files, tasks.len(), "the manifest lists every task file");
    let bound: BTreeSet<&str> =
      tasks.iter().map(|task| task["session_id"].as_str().expect("a session id")).collect();
    assert_eq!(bound.len(), expected_bound, "the fixture binds {expected_bound} sessions");
    for task in tasks {
      let name = task["name"].as_str().expect("a task name");
      let session_id = task["session_id"].as_str().expect("a session id");
      let body = fs::read_to_string(output.join(".cron.d").join(format!("{name}.yaml")))
        .expect("a task file");
      assert!(body.contains(&format!("session_id: {session_id}\n")), "{name} binds its session");
      let metadata: serde_json::Value = serde_json::from_slice(
        &fs::read(output.join(session_id).join("metadata.json"))
          .expect("the bound session's metadata"),
      )
      .expect("the metadata is JSON");
      assert_eq!(metadata["profile"], "manager", "{name} binds a manager");
    }
  }
}

#[test]
fn the_review_task_lists_each_image_that_the_merge_requires_a_read_of() {
  let sandbox = Sandbox::new();
  let launch = sandbox.dir("launch");
  let evidence = sandbox.dir("evidence");
  let body = "Demo: /tmp/demo-home.png, mock.html\n\
              - Before: `a-before.png` | ![after](https://example.invalid/x/a-after.png?raw=1).\n\
              - Again: evidence/a-before.png... not-an-image.pngx Upper.PNG caf\u{e9}-b.png\n";
  let body_file = sandbox.root().join("body.md");
  fs::write(&body_file, body).expect("the body file");
  let task = sandbox.root().join("task.md");
  let mut env = sandbox.env();
  env.insert("IMPROVE_LAUNCH_DIR".to_string(), launch.display().to_string());
  let mut command = harness::command(harness::repo_root().join("dev/improve/review-task.sh"), &env);
  command.arg(&task).arg("7").arg(&evidence).arg(&body_file);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "{}", run.describe());

  let prefix = format!("IMAGE: {}/", evidence.display());
  let text = fs::read_to_string(&task).expect("the task file");
  let listed: Vec<&str> = text.lines().filter_map(|line| line.strip_prefix(&prefix)).collect();
  assert_eq!(listed, named_screenshots(body));
}
