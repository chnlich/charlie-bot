//! The concurrency groups and job conditions of the workflows that run on pull requests, evaluated as GitHub evaluates
//! their expressions. The runs of one pull request share a group, so a newer head cancels the runs of the older head,
//! and the closed event of the pull request cancels the runs of its head. Each push of ci.yml to main has a group of
//! its own, and its `place` job bounds the runs under way (dev/ci-main-place.sh, run here against a stub `gh`); a push
//! of the other pull request workflows shares one group per workflow, and none of these is cancelled. A manual run, a scheduled run and an edited pull request each get a group of their own, and the closed
//! event starts no job. The integration jobs of ci.yml start on no pull request event and on a manual run only when
//! its `integration` input asks; their aggregate jobs are checked on push and on those manual runs.

use std::collections::BTreeMap;
use std::fs;

use charliebot_shell_harness::{self as harness, Sandbox};
use serde_yaml::Value;

/// A value of a GitHub expression: null, a boolean, or text. A number is its text.
#[derive(Clone, Debug, PartialEq)]
enum Val {
  Null,
  Bool(bool),
  Text(String),
}

impl Val {
  fn truthy(&self) -> bool {
    match self {
      Val::Null => false,
      Val::Bool(flag) => *flag,
      Val::Text(text) => !text.is_empty(),
    }
  }

  /// The text GitHub prints for a value: null prints nothing.
  fn text(&self) -> String {
    match self {
      Val::Null => String::new(),
      Val::Bool(flag) => flag.to_string(),
      Val::Text(text) => text.clone(),
    }
  }

  /// GitHub's equality: text compares without case, and values of different kinds are unequal.
  fn equals(&self, other: &Val) -> bool {
    match (self, other) {
      (Val::Null, Val::Null) => true,
      (Val::Bool(a), Val::Bool(b)) => a == b,
      (Val::Text(a), Val::Text(b)) => a.eq_ignore_ascii_case(b),
      _ => false,
    }
  }
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
  Open,
  Close,
  Comma,
  Not,
  Eq,
  Ne,
  And,
  Or,
  Literal(Val),
  Name(String),
}

fn tokenize(source: &str) -> Vec<Token> {
  let chars: Vec<char> = source.chars().collect();
  let mut tokens = Vec::new();
  let mut at = 0;
  while at < chars.len() {
    let next = chars.get(at + 1).copied();
    let (token, width) = match (chars[at], next) {
      (' ' | '\t' | '\n', _) => (None, 1),
      ('(', _) => (Some(Token::Open), 1),
      (')', _) => (Some(Token::Close), 1),
      (',', _) => (Some(Token::Comma), 1),
      ('!', Some('=')) => (Some(Token::Ne), 2),
      ('!', _) => (Some(Token::Not), 1),
      ('=', Some('=')) => (Some(Token::Eq), 2),
      ('&', Some('&')) => (Some(Token::And), 2),
      ('|', Some('|')) => (Some(Token::Or), 2),
      ('\'', _) => {
        let close = chars[at + 1..]
          .iter()
          .position(|&c| c == '\'')
          .unwrap_or_else(|| panic!("an open string literal in {source}"));
        let text: String = chars[at + 1..at + 1 + close].iter().collect();
        (Some(Token::Literal(Val::Text(text))), close + 2)
      }
      (c, _) if c.is_ascii_alphanumeric() || c == '_' => {
        let end = chars[at..]
          .iter()
          .position(|c| !(c.is_ascii_alphanumeric() || matches!(*c, '_' | '-' | '.')))
          .map_or(chars.len(), |offset| at + offset);
        let word: String = chars[at..end].iter().collect();
        let token = match word.as_str() {
          "true" => Token::Literal(Val::Bool(true)),
          "false" => Token::Literal(Val::Bool(false)),
          "null" => Token::Literal(Val::Null),
          _ => Token::Name(word),
        };
        (Some(token), end - at)
      }
      (c, _) => panic!("the character {c:?} is not in the expression {source}"),
    };
    tokens.extend(token);
    at += width;
  }
  tokens
}

/// The values a context names. Every context a case uses is in this map, so an unmodelled name fails the test.
type Context = BTreeMap<&'static str, Val>;

/// The expression parser and evaluator: `!` binds tightest, then `==` and `!=`, then `&&`, then `||`. Each operator
/// yields one of its operands, as GitHub's do.
struct Eval<'a> {
  tokens: Vec<Token>,
  at: usize,
  context: &'a Context,
}

impl Eval<'_> {
  fn eat(&mut self, token: &Token) -> bool {
    if self.tokens.get(self.at) == Some(token) {
      self.at += 1;
      true
    } else {
      false
    }
  }

  fn take(&mut self) -> Token {
    let token = self.tokens.get(self.at).cloned().expect("the expression ends early");
    self.at += 1;
    token
  }

  fn or(&mut self) -> Val {
    let mut left = self.and();
    while self.eat(&Token::Or) {
      let right = self.and();
      left = if left.truthy() { left } else { right };
    }
    left
  }

  fn and(&mut self) -> Val {
    let mut left = self.compare();
    while self.eat(&Token::And) {
      let right = self.compare();
      left = if left.truthy() { right } else { left };
    }
    left
  }

  fn compare(&mut self) -> Val {
    let left = self.unary();
    if self.eat(&Token::Eq) {
      return Val::Bool(left.equals(&self.unary()));
    }
    if self.eat(&Token::Ne) {
      return Val::Bool(!left.equals(&self.unary()));
    }
    left
  }

  fn unary(&mut self) -> Val {
    if self.eat(&Token::Not) {
      return Val::Bool(!self.unary().truthy());
    }
    self.primary()
  }

  fn primary(&mut self) -> Val {
    match self.take() {
      Token::Open => {
        let value = self.or();
        assert!(self.eat(&Token::Close), "a parenthesis is not closed");
        value
      }
      Token::Literal(value) => value,
      Token::Name(name) => {
        if self.eat(&Token::Open) {
          if name == "always" {
            // GitHub's always() holds on every event, whatever the jobs it waits for concluded.
            assert!(self.eat(&Token::Close), "always( takes no argument");
            return Val::Bool(true);
          }
          if name == "cancelled" {
            // GitHub's cancelled() holds while the run is being cancelled.
            assert!(self.eat(&Token::Close), "cancelled( takes no argument");
            return self
              .context
              .get("cancelled")
              .cloned()
              .unwrap_or_else(|| panic!("the cancelled state is not modelled"));
          }
          assert!(name == "format", "only always(), cancelled() and format() are evaluated");
          let mut args = vec![self.or()];
          while self.eat(&Token::Comma) {
            args.push(self.or());
          }
          assert!(self.eat(&Token::Close), "{name}( is not closed");
          Val::Text(format_text(&args))
        } else {
          self
            .context
            .get(name.as_str())
            .cloned()
            .unwrap_or_else(|| panic!("the context {name} is not modelled"))
        }
      }
      other => panic!("unexpected {other:?} in an expression"),
    }
  }
}

/// `format(template, values...)`: each `{n}` of the template prints the n-th value.
fn format_text(args: &[Val]) -> String {
  let (template, values) = args.split_first().expect("format takes a template");
  let mut out = template.text();
  for (index, value) in values.iter().enumerate() {
    out = out.replace(&format!("{{{index}}}"), &value.text());
  }
  out
}

/// The value of a workflow expression: the text inside `${{ }}`, or the bare expression that an `if` holds.
fn evaluate(source: &str, context: &Context) -> Val {
  let body = match source.trim().strip_prefix("${{") {
    Some(rest) => {
      rest.strip_suffix("}}").unwrap_or_else(|| panic!("{source} does not close its wrapper"))
    }
    None => source.trim(),
  };
  let mut eval = Eval { tokens: tokenize(body), at: 0, context };
  let value = eval.or();
  assert_eq!(eval.at, eval.tokens.len(), "the expression {body} has tokens after its end");
  value
}

/// One run as its context names it: the event, the action, the pull request number, the run id, whether GitHub
/// is cancelling the run, and whether a manual run selected the integration jobs.
#[derive(Clone, Copy, Debug)]
struct Event {
  name: &'static str,
  action: Option<&'static str>,
  pull_request: Option<i64>,
  run_id: i64,
  cancelled: bool,
  integration: bool,
}

impl Event {
  fn context(self, workflow: &str) -> Context {
    let action = self.action.map_or(Val::Null, |action| Val::Text(action.to_string()));
    let number = self.pull_request.map_or(Val::Null, |number| Val::Text(number.to_string()));
    BTreeMap::from([
      ("github.event_name", Val::Text(self.name.to_string())),
      ("github.event.action", action),
      ("github.event.pull_request.number", number),
      ("github.run_id", Val::Text(self.run_id.to_string())),
      ("github.workflow", Val::Text(workflow.to_string())),
      ("cancelled", Val::Bool(self.cancelled)),
      ("inputs.integration", Val::Bool(self.integration)),
      ("needs.rust-integration-build.result", Val::Text("success".to_string())),
      // The first unit-test time checks handed a test on, so the jobs that measure it again have work.
      ("needs.frontend-test.outputs.handoff", Val::Text("[]".to_string())),
      ("needs.rust-test.outputs.handoff", Val::Text("[]".to_string())),
    ])
  }

  fn pull_request(action: &'static str, number: i64, run_id: i64) -> Self {
    Event {
      name: "pull_request",
      action: Some(action),
      pull_request: Some(number),
      run_id,
      cancelled: false,
      integration: false,
    }
  }

  fn plain(name: &'static str, run_id: i64) -> Self {
    Event { name, action: None, pull_request: None, run_id, cancelled: false, integration: false }
  }

  /// A manual run whose `integration` input asks for the integration jobs.
  fn integration_dispatch(run_id: i64) -> Self {
    Event { integration: true, ..Self::plain("workflow_dispatch", run_id) }
  }

  /// The same run while GitHub cancels it.
  fn cancelled_run(mut self) -> Self {
    self.cancelled = true;
    self
  }
}

fn runs_on_pull_request(doc: &Value) -> bool {
  match &doc["on"] {
    Value::Mapping(events) => events.keys().any(|key| key.as_str() == Some("pull_request")),
    Value::String(event) => event == "pull_request",
    Value::Sequence(events) => events.iter().any(|event| event.as_str() == Some("pull_request")),
    _ => false,
  }
}

/// The workflow files under `.github/workflows` that declare a pull_request trigger, with their parsed text. The
/// directory must hold one, so a parse that finds no trigger fails here rather than passing with nothing checked.
fn pull_request_workflows() -> Vec<(String, Value)> {
  let dir = harness::repo_root().join(".github/workflows");
  let mut found = Vec::new();
  for entry in fs::read_dir(&dir).unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
  {
    let path = entry.expect("a workflow entry reads").path();
    let text =
      fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    let doc: Value = serde_yaml::from_str(&text)
      .unwrap_or_else(|error| panic!("{} parses: {error}", path.display()));
    if runs_on_pull_request(&doc) {
      found.push((path.display().to_string(), doc));
    }
  }
  found.sort_by(|a, b| a.0.cmp(&b.0));
  assert!(!found.is_empty(), "no workflow under {} declares a pull_request trigger", dir.display());
  found
}

fn name_of(path: &str, doc: &Value) -> String {
  doc["name"].as_str().unwrap_or_else(|| panic!("{path} has no workflow name")).to_string()
}

/// The runs of one pull request share a group, and the closed event joins it. A manual run, a scheduled run and an
/// `edited` run each get a group of their own, as does each push of ci.yml to main,
/// a push of the other workflows shares one group per workflow, and only the pull request's own events cancel.
#[test]
fn the_runs_of_a_pull_request_share_a_group_and_only_they_cancel() {
  for (path, doc) in pull_request_workflows() {
    let workflow = name_of(&path, &doc);
    let group = doc["concurrency"]["group"]
      .as_str()
      .unwrap_or_else(|| panic!("{path} declares no concurrency group"));
    let cancel = doc["concurrency"]["cancel-in-progress"]
      .as_str()
      .unwrap_or_else(|| panic!("{path} declares no cancel-in-progress"));
    let group_of = |event: Event| evaluate(group, &event.context(&workflow)).text();
    let cancels = |event: Event| evaluate(cancel, &event.context(&workflow)).truthy();

    let head = Event::pull_request("synchronize", 42, 1);
    let merged = Event::pull_request("closed", 42, 2);
    let edited = Event::pull_request("edited", 42, 3);
    let other_pull_request = Event::pull_request("synchronize", 43, 4);
    let push = Event::plain("push", 100);
    let next_push = Event::plain("push", 101);
    let manual = Event::plain("workflow_dispatch", 102);
    let scheduled = Event::plain("schedule", 103);

    assert_eq!(group_of(head), group_of(merged), "{path}: the closed event joins the head's group");
    assert_ne!(
      group_of(head),
      group_of(other_pull_request),
      "{path}: another pull request has its own group"
    );
    assert_ne!(
      group_of(head),
      group_of(edited),
      "{path}: an edit of the body joins no head's group"
    );
    assert_ne!(group_of(head), group_of(push), "{path}: a push never joins a pull request's group");
    // ci.yml bounds its pushes by its `place` job; the other workflows keep one run going and one pending on main.
    if workflow == "CI" {
      assert_ne!(group_of(push), group_of(next_push), "{path}: GitHub holds no push back");
    } else {
      assert_eq!(group_of(push), format!("{workflow}-main"), "{path}: the pushes to main share");
      assert_eq!(group_of(next_push), group_of(push), "{path}: a later push joins the group");
    }
    assert_ne!(group_of(manual), group_of(push), "{path}: a manual run has its own group");
    assert_ne!(group_of(scheduled), group_of(push), "{path}: a scheduled run has its own group");

    assert!(cancels(head), "{path}: a newer head cancels the older head's runs");
    assert!(cancels(merged), "{path}: the closed event cancels the head's runs");
    assert!(!cancels(edited), "{path}: an edit of the body cancels nothing");
    assert!(!cancels(push), "{path}: a push to main is never cancelled");
    assert!(!cancels(next_push), "{path}: a later push does not cancel an earlier one");
    assert!(!cancels(manual), "{path}: a manual run is never cancelled");
    assert!(!cancels(scheduled), "{path}: a scheduled run is never cancelled");
  }
}

/// The closed event starts no job of a pull request workflow: each job's `if` skips it, and a skipped job is green. A
/// job that a pull request starts runs on every other event too. The integration jobs of ci.yml are the exception:
/// no pull request event starts them, a push starts them, and a manual run starts them only when its `integration`
/// input asks.
#[test]
fn a_closed_pull_request_starts_no_job_and_the_other_events_start_each_job_they_cover() {
  for (path, doc) in pull_request_workflows() {
    let workflow = name_of(&path, &doc);
    let jobs = doc["jobs"].as_mapping().unwrap_or_else(|| panic!("{path} declares no jobs"));
    for (key, job) in jobs {
      let key = key.as_str().expect("a job key is text");
      // `place` calls main-place.yml, whose one job holds the condition.
      if key == "place" {
        continue;
      }
      let condition =
        job["if"].as_str().unwrap_or_else(|| panic!("{path} job {key} has no if condition"));
      let runs = |event: Event| evaluate(condition, &event.context(&workflow)).truthy();
      assert!(
        !runs(Event::pull_request("closed", 42, 1)),
        "{path} job {key} runs on the closed event"
      );
      let integration = matches!(
        key,
        "rust-integration-build"
          | "rust-integration-shard"
          | "rust-integration"
          | "node-integration-selected"
          | "node-integration-support"
          | "node-integration"
      );
      for action in ["opened", "reopened", "synchronize"] {
        assert_eq!(runs(Event::pull_request(action, 42, 2)), !integration, "{path} {key} {action}");
      }
      if !integration {
        assert!(runs(Event::plain("push", 100)), "{path} job {key} skips a push to main");
        assert!(
          runs(Event::plain("workflow_dispatch", 101)),
          "{path} job {key} skips a manual run"
        );
      } else {
        assert!(runs(Event::plain("push", 100)), "{path} job {key} skips a push to main");
        assert!(
          !runs(Event::plain("workflow_dispatch", 101)),
          "{path} job {key} runs on a manual run that does not select it"
        );
        assert!(
          runs(Event::integration_dispatch(102)),
          "{path} job {key} skips a manual run that selects it"
        );
      }
    }
  }
}

/// The aggregate jobs of ci.yml are the required checks: they must not start while their run is cancelled, or their
/// check steps would read the cancelled jobs and conclude the commit red. `!cancelled()` refuses that start;
/// `always()` still runs them, and fails them, after a job of a run that is not cancelled. They start on no pull
/// request event, and on a manual run only when it selects the integration tests.
#[test]
fn the_aggregate_jobs_do_not_start_on_a_cancelled_run() {
  let path = harness::repo_root().join(".github/workflows/ci.yml");
  let text =
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
  let doc: Value = serde_yaml::from_str(&text)
    .unwrap_or_else(|error| panic!("{} parses: {error}", path.display()));
  let path = path.display().to_string();
  let workflow = name_of(&path, &doc);

  for job in ["rust-integration", "node-integration"] {
    let condition = doc["jobs"][job]["if"]
      .as_str()
      .unwrap_or_else(|| panic!("{path} job {job} has no if condition"));
    for event in [Event::plain("push", 100), Event::integration_dispatch(101)] {
      assert!(
        !evaluate(condition, &event.cancelled_run().context(&workflow)).truthy(),
        "{path} job {job} starts on a cancelled run"
      );
      assert!(
        evaluate(condition, &event.context(&workflow)).truthy(),
        "{path} job {job} skips a run that is not cancelled"
      );
    }
    assert!(
      !evaluate(condition, &Event::pull_request("synchronize", 42, 1).context(&workflow)).truthy(),
      "{path} job {job} starts on a pull request"
    );
    assert!(
      !evaluate(condition, &Event::plain("workflow_dispatch", 102).context(&workflow)).truthy(),
      "{path} job {job} starts on a manual run that does not select it"
    );
  }
}

/// The closed event triggers each pull request workflow, so a merge or a close cancels the head's runs at all.
#[test]
fn every_pull_request_workflow_declares_the_closed_event() {
  for (path, doc) in pull_request_workflows() {
    let types = doc["on"]["pull_request"]["types"].as_sequence().unwrap_or_else(|| {
      panic!("{path} lists no pull_request types, so its defaults omit the closed event")
    });
    assert!(
      types.iter().any(|event| event.as_str() == Some("closed")),
      "{path} lacks the closed type"
    );
  }
}

/// `gh`: the n-th list read answers with `runs.n` (one run number per line, each unfinished, beside a finished run of
/// every number), and fails when the case wrote no such file. A cancel is recorded.
const GH_STUB: &str = r#"case "$*" in
  "api --method POST repos/owner/repo/actions/runs/7/cancel") touch "$STUB_STATE/cancelled" ;;
  "api repos/owner/repo/actions/workflows/ci.yml/runs?branch=main&event=push&per_page=100 --jq "*)
    echo >> "$STUB_STATE/reads"
    file="$STUB_STATE/runs.$(wc -l < "$STUB_STATE/reads")"
    [ -f "$file" ] || exit 1
    jq -Rn '{workflow_runs: [inputs | tonumber | {run_number: ., status: "queued"},
      {run_number: ., status: "completed"}]}' "$file" | jq -r "$4" ;;
  *) echo "unexpected gh call: $*" >&2; exit 9 ;;
esac
"#;

/// Runs the choice of run 10 over the successive lists `reads`: how many lists it read, and whether it cancelled its
/// run. A `None` list is a read that fails.
fn choose_place(reads: &[Option<&[u32]>]) -> (usize, bool) {
  let sandbox = Sandbox::new();
  let state = sandbox.dir("state");
  for (index, runs) in reads.iter().enumerate() {
    if let Some(runs) = runs {
      let lines: String = runs.iter().map(|number| format!("{number}\n")).collect();
      fs::write(state.join(format!("runs.{}", index + 1)), lines).expect("a run list writes");
    }
  }
  sandbox.stub("gh", GH_STUB);
  // GitHub kills a cancelled run's job while the script sleeps; the stub lets every sleep end at once.
  sandbox.stub("sleep", "exit 0\n");
  let mut env = sandbox.env();
  env.insert("STUB_STATE".to_string(), state.display().to_string());
  env.insert("GITHUB_REPOSITORY".to_string(), "owner/repo".to_string());
  env.insert("GITHUB_RUN_ID".to_string(), "7".to_string());
  env.insert("GITHUB_RUN_NUMBER".to_string(), "10".to_string());
  let script = harness::repo_root().join("dev/ci-main-place.sh");
  let run = harness::run(&mut harness::command(script, &env));
  assert_eq!(run.code, 0, "{}", run.describe());
  let count = fs::read_to_string(state.join("reads")).expect("the script reads").lines().count();
  (count, state.join("cancelled").exists())
}

#[test]
fn a_push_starts_at_once_while_a_place_is_free() {
  // None and one older run under way.
  assert_eq!(choose_place(&[Some(&[10])]), (1, false));
  assert_eq!(choose_place(&[Some(&[10, 9])]), (1, false));
  // Two pushes in the same seconds: the older one takes the free place.
  assert_eq!(choose_place(&[Some(&[11, 10, 9])]), (1, false));
}

#[test]
fn a_push_with_no_free_place_waits_and_starts_when_a_run_ends() {
  assert_eq!(choose_place(&[Some(&[10, 9, 8]), Some(&[10, 9, 8]), Some(&[10, 9])]), (3, false));
}

#[test]
fn a_newer_push_replaces_a_waiting_push() {
  // Two waiting: the older one (this run) is replaced, even on the read that shows a free place.
  assert_eq!(choose_place(&[Some(&[10, 9, 8]), Some(&[11, 10, 9])]), (2, true));
  // Two pushes in the same seconds with no place free: the older one is replaced at its first read.
  assert_eq!(choose_place(&[Some(&[11, 10, 9, 8])]), (1, true));
}

#[test]
fn a_read_that_fails_lets_the_push_start() {
  // At its first read, or while it waits.
  assert_eq!(choose_place(&[None]), (1, false));
  assert_eq!(choose_place(&[Some(&[10, 9, 8]), None]), (2, false));
}
