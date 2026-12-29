//! The job source through the whole pipeline: a fake cluster's hosts behind the fake ssh, the
//! scripted model and the fake Slack. Each story names the job it reads, and what the model may and
//! may not see of that job's status and log. The reference message is at `REFERENCE_TS`, which is
//! 14:46:40.000100 UTC on 2025-12-15. A backfill decides a message at that time plus its delay, and
//! the job cutoff stays at the message's own time.

use std::fmt::Display;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use charliebot_agents::test_scripted::ScriptedCall;
use charliebot_tasks::prompts::SLACK_AUTO_REPLY_WRITE;
use serde_json::Value;

use super::{
  CALLS, COLLEAGUE, GUEST, GithubWorld, OPERATOR_NAME, OPTIONS, ORG, POOLS, PUBLIC_MARK,
  REFERENCE_TS, Script, base_world, connect_with_jobs, decided, github_world, json_block, message,
  reference_as_of, reference_ts, responder, scripted_host, serve_github, serve_slack,
  sources_world, writer_call,
};
use crate::platforms::slack::auto_reply::decision::{Decision, Kind, SourceKind};
use crate::platforms::slack::auto_reply::fixed_text::{self, Language, Unread};
use crate::platforms::slack::auto_reply::job_fake::{FakeCluster, FakeHost};
use crate::platforms::slack::auto_reply::message::MessageRef;
use crate::platforms::slack::auto_reply::pipeline::Timing;

/// The tests whose fake cluster sits in `/tmp` itself (`FakeCluster::in_shared_tmp`).
#[path = "job_tests_boundary_refused.rs"]
mod boundary_refused;

const JOB: &str = "1234567";
const TASK: &str = "1234567_17";
const ENDED_BEFORE: &str = "2025-12-15T12:00:00";
/// The whole second of the reference message, 14:46:40 UTC.
const REFERENCE_SECS: u64 = 1_765_810_000;
const LOG_MARK: &str = "JOB_LOG_MARK";
/// The status item's text holds this phrase, and no log does.
const STATUS_MARK: &str = "state COMPLETED";
/// In each file that is not the job's own readable log. No command may print it.
const HIDDEN_MARK: &str = "HIDDEN_BYTES_MARK";
const CLUSTER_A: &str = "cluster-a";
const CLUSTER_B: &str = "cluster-b";
const ANSWER: &str = "Job 1234567 completed.";

/// One message to decide, and the hosts the job source reads for it.
#[derive(Clone, Copy)]
struct Ask {
  text: &'static str,
  channel: &'static str,
  sender: &'static str,
  hosts: &'static [&'static str],
  timing: Timing,
  /// The text of the item that the writer cites.
  cites: &'static str,
}

/// A colleague's live question about `JOB` in the open channel, answered from the job's status.
const ASK: Ask = Ask {
  text: "what happened to job 1234567?",
  channel: "C_TEST_OPEN",
  sender: COLLEAGUE,
  hosts: &[CLUSTER_A],
  timing: Timing::Live,
  cites: STATUS_MARK,
};

struct Outcome {
  decision: Decision,
  calls: Vec<ScriptedCall>,
}

impl Outcome {
  /// The host and the text of each item of `kind` that the writer was given. Empty when no
  /// writer ran.
  fn items(&self, kind: &str) -> Vec<(String, String)> {
    if !self.calls.iter().any(|call| call.system.starts_with(SLACK_AUTO_REPLY_WRITE)) {
      return Vec::new();
    }
    let material = json_block(&writer_call(&self.calls).prompt, "MATERIAL");
    let items = material.as_array().expect("the material is a list").iter();
    let field = |item: &Value, key: &str| item[key].as_str().unwrap_or("").to_string();
    items
      .filter(|item| item["kind"] == kind)
      .map(|item| (field(item, "host"), field(item, "text")))
      .collect()
  }

  fn hosts(&self, kind: &str) -> Vec<String> {
    self.items(kind).into_iter().map(|(host, _)| host).collect()
  }

  fn assert_no_job_fact(&self, story: &str) {
    assert!(self.items("job_status").is_empty() && self.items("job_log").is_empty(), "{story}");
    let of_job = |kind| matches!(kind, SourceKind::JobStatus | SourceKind::JobLog);
    assert!(!self.decision.sources.iter().any(|source| of_job(source.kind)), "{story}");
  }
}

/// Decides `ask` at the reference time over the hosts of `cluster`. Slack and GitHub hold their
/// matches when `other_sources`, and nothing otherwise.
async fn decide(cluster: &FakeCluster, ask: Ask, other_sources: bool) -> Outcome {
  let home = tempfile::tempdir().expect("a scratch home");
  let (mut slack, github) = if other_sources {
    (sources_world(""), github_world())
  } else {
    (base_world(), GithubWorld::default())
  };
  slack.messages = vec![message(ask.channel, REFERENCE_TS, ask.sender, ask.text)];
  let slack_base = serve_slack(&Arc::new(slack)).await;
  let github_base = serve_github(&Arc::new(github)).await;
  let script = Script {
    needs_job_info: true,
    reply: ANSWER,
    cites: Some(ask.cites),
    ..Script::answering(true)
  };
  let host = scripted_host(home.path(), OPTIONS, POOLS, CALLS, responder(script));
  let ssh = cluster.ssh();
  let pipeline = connect_with_jobs(&host, &slack_base, &github_base, &[ORG], ask.hosts, &ssh).await;
  let reference =
    MessageRef { channel: ask.channel.to_string(), ts: reference_ts(), thread_ts: None };
  let decision = decided(&pipeline, &reference, reference_as_of(), ask.timing).await;
  Outcome { decision, calls: host.record.calls() }
}

/// Sets the sacct row and the scontrol block of a job as the two commands print them, both with
/// `name` as it stands. `path` is the job's output and error path.
fn job(host: &FakeHost, id: &str, name: &str, state: &str, end: &str, path: impl Display) {
  let row =
    format!("{id}|example-user|{state}|0:0|2025-12-15T11:00:00|{end}|01:00:00|node-01|{name}\n");
  host.fixture(&format!("sacct-{id}"), &row);
  let block =
    format!("JobId={id} JobName={name}\n   UserId=u(1001)\n   StdErr={path}\n   StdOut={path}\n");
  host.fixture(&format!("scontrol-{id}"), &block);
}

/// The host `alias` with a finished job `id`, whose output and error go to one log that every user
/// can read. Returns the log's path too.
fn host_with_job(cluster: &FakeCluster, alias: &str, id: &str) -> (FakeHost, PathBuf) {
  let host = cluster.host(alias);
  let log = host.log(&format!("slurm-{id}.out"), &format!("started\n{LOG_MARK} the run\n"));
  job(&host, id, "train", "COMPLETED", ENDED_BEFORE, log.display());
  (host, log)
}

/// The reply that gives `ANSWER`, and says what of each job was `unread` and that the operator
/// follows.
fn reply(unread: &[(&str, Unread)]) -> String {
  let mut lines = vec![ANSWER.to_string()];
  lines
    .extend(unread.iter().map(|(id, what)| fixed_text::job_unread(Language::English, id, *what)));
  if !unread.is_empty() {
    lines.push(fixed_text::rest_over(Language::English, OPERATOR_NAME));
  }
  fixed_text::marked(&lines.join("\n"), OPERATOR_NAME)
}

fn status_reads(cluster: &FakeCluster) -> usize {
  cluster.calls().lines().filter(|line| line.contains("sacct -a -j")).count()
}

/// What a story changes in the host and the readable log that `host_with_job` made for `JOB`.
type Change = fn(&FakeHost, &Path);

/// Sets `JOB` again with the log path that `path` gives for the host's directory.
fn with_path(host: &FakeHost, path: impl Fn(&str) -> String) {
  let dir = host.dir().to_str().expect("a UTF-8 path");
  job(host, JOB, "train", "COMPLETED", ENDED_BEFORE, path(dir));
}

fn with_name_and_end(host: &FakeHost, log: &Path, name: &str, end: &str) {
  job(host, JOB, name, "COMPLETED", end, log.display());
}

fn link(log: &Path, target: &Path) {
  fs::remove_file(log).expect("the log is replaced");
  symlink(target, log).expect("the link");
}

#[tokio::test]
async fn no_ssh_starts_without_a_host_or_a_job_id_or_for_a_person_outside_the_company() {
  let stories = [
    (Ask { hosts: &[], cites: PUBLIC_MARK, ..ASK }, Kind::Answer),
    (Ask { text: "where are the job results?", cites: PUBLIC_MARK, ..ASK }, Kind::Answer),
    (Ask { sender: GUEST, ..ASK }, Kind::External),
    (Ask { channel: "C_TEST_SHARED", ..ASK }, Kind::External),
  ];
  let cluster = FakeCluster::new();
  host_with_job(&cluster, CLUSTER_A, JOB);
  for (ask, kind) in stories {
    let story = format!("{} by {} in {}", ask.text, ask.sender, ask.channel);
    let outcome = decide(&cluster, ask, true).await;
    assert_eq!(outcome.decision.kind, kind, "{story}");
    outcome.assert_no_job_fact(&story);
    assert_eq!(cluster.calls(), "", "{story}");
  }
}
