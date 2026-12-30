//! The GitHub draft target: a draft pull request, a pull-request or issue comment, or a review verdict.
//!
//! A verdict is the operator's approval of a pull request, or their request for changes, at one commit.
//!
//! The CLI builds and validates the target with this module before it registers, and the server validates the same
//! target again when it writes the event. Both sides share one rule: `Target::parse` reads the object once and names
//! the kind, so the label and the HTTP request work from the named kind.

use charliebot_core::github_rest::{self, WEB_BASE};
use charliebot_services::draft::{DraftDisplay, DraftPart, EMPTY_BODY};
use serde_json::{Value, json};

/// The target object's field names. The CLI builds the object, the event carries it, and the HTTP request reads it,
/// so every site names the field through these constants.
const REPO: &str = "repo";
const NUMBER: &str = "number";
const TITLE: &str = "title";
const HEAD: &str = "head";
const BASE: &str = "base";
const REVIEW: &str = "review";
const COMMIT: &str = "commit";

/// The characters of a commit id that the card shows.
const SHORT_COMMIT_CHARS: usize = 8;

/// What a verdict decides about its pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Verdict {
  Approve,
  RequestChanges,
}

impl Verdict {
  /// The value that the target object carries, which is also the `--review` value.
  fn as_str(self) -> &'static str {
    match self {
      Verdict::Approve => "approve",
      Verdict::RequestChanges => "request-changes",
    }
  }

  fn parse(value: &str) -> Option<Verdict> {
    [Verdict::Approve, Verdict::RequestChanges]
      .into_iter()
      .find(|verdict| verdict.as_str() == value)
  }

  /// The `event` value of GitHub's create-review request.
  fn event(self) -> &'static str {
    match self {
      Verdict::Approve => "APPROVE",
      Verdict::RequestChanges => "REQUEST_CHANGES",
    }
  }

  /// The words of the card and its button.
  fn action(self) -> &'static str {
    match self {
      Verdict::Approve => "Approve",
      Verdict::RequestChanges => "Request changes",
    }
  }

  /// The verdict that these words name, in any letter case.
  pub fn from_words(words: &str) -> Option<Verdict> {
    [Verdict::Approve, Verdict::RequestChanges]
      .into_iter()
      .find(|verdict| verdict.action().eq_ignore_ascii_case(words))
  }
}

/// One GitHub target: a comment on a pull request or issue, a verdict, or a new draft pull request.
#[derive(Debug, PartialEq, Eq)]
pub enum Target {
  /// A comment on a pull request or issue, named by its number.
  Comment { repo: String, number: u64 },
  /// A verdict on the pull request `number` at `commit`, the full commit id that was read.
  Review { repo: String, number: u64, verdict: Verdict, commit: String },
  /// A new draft pull request from `head` into `base`.
  DraftPullRequest { repo: String, title: String, head: String, base: String },
}

impl Target {
  /// The target one JSON object holds. An object that carries `review` is a verdict that needs `number` and `commit`.
  /// Any other object that carries `number` is a comment, and an object without both is a draft pull request that needs
  /// `title`, `head` and `base`. Any other set of fields is an error that names what is wrong.
  pub fn parse(target: &Value) -> Result<Target, String> {
    let Some(object) = target.as_object() else {
      return Err("the GitHub target must be an object".to_string());
    };
    let number = object.get(NUMBER);
    let review = object.get(REVIEW);
    let allowed: &[&str] = match (review, number) {
      (Some(_), _) => &[REPO, NUMBER, REVIEW, COMMIT],
      (None, Some(_)) => &[REPO, NUMBER],
      (None, None) => &[REPO, TITLE, HEAD, BASE],
    };
    if let Some(unknown) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
      return Err(format!("the GitHub target has no field {unknown}"));
    }
    let repo = object
      .get(REPO)
      .and_then(Value::as_str)
      .filter(|repo| valid_repo(repo))
      .ok_or_else(|| "target.repo must name owner/repository".to_string())?
      .to_string();
    if let Some(review) = review {
      let verdict = review
        .as_str()
        .and_then(Verdict::parse)
        .ok_or_else(|| "target.review must be approve or request-changes".to_string())?;
      let number = number
        .and_then(Value::as_u64)
        .filter(|number| *number > 0)
        .ok_or_else(|| "target.number must be a positive pull-request number".to_string())?;
      let commit = object
        .get(COMMIT)
        .and_then(Value::as_str)
        .filter(|commit| valid_commit(commit))
        .ok_or_else(|| "target.commit must be a full commit id of 40 hex digits".to_string())?
        .to_ascii_lowercase();
      return Ok(Target::Review { repo, number, verdict, commit });
    }
    if let Some(number) = number {
      let number = number
        .as_u64()
        .filter(|number| *number > 0)
        .ok_or_else(|| "target.number must be a positive comment number".to_string())?;
      return Ok(Target::Comment { repo, number });
    }
    let title = object
      .get(TITLE)
      .and_then(Value::as_str)
      .filter(|title| !title.trim().is_empty())
      .ok_or_else(|| "target.title must be a non-empty pull-request title".to_string())?
      .to_string();
    let head = object
      .get(HEAD)
      .and_then(Value::as_str)
      .filter(|head| valid_branch(head))
      .ok_or_else(|| "target.head must be a pull-request branch".to_string())?
      .to_string();
    let base = object
      .get(BASE)
      .and_then(Value::as_str)
      .filter(|base| valid_branch(base))
      .ok_or_else(|| "target.base must be a pull-request branch".to_string())?
      .to_string();
    Ok(Target::DraftPullRequest { repo, title, head, base })
  }

  /// The comment target for `repo` and `number`, validated as an object that carries `number` alone.
  pub fn comment(repo: &str, number: u64) -> Result<Target, String> {
    Self::parse(&json!({(REPO): repo, (NUMBER): number}))
  }

  /// The verdict target for these parts, validated as an object that carries `review`.
  pub fn review(repo: &str, number: u64, verdict: Verdict, commit: &str) -> Result<Target, String> {
    Self::parse(
      &json!({(REPO): repo, (NUMBER): number, (REVIEW): verdict.as_str(), (COMMIT): commit}),
    )
  }

  /// The draft pull-request target for these parts, validated as an object that carries `title`, `head` and `base`.
  pub fn draft_pull_request(
    repo: &str,
    title: &str,
    head: &str,
    base: &str,
  ) -> Result<Target, String> {
    Self::parse(&json!({(REPO): repo, (TITLE): title, (HEAD): head, (BASE): base}))
  }

  /// The canonical `Value` the event carries.
  pub fn to_value(&self) -> Value {
    match self {
      Target::Comment { repo, number } => json!({(REPO): repo, (NUMBER): number}),
      Target::Review { repo, number, verdict, commit } => {
        json!({(REPO): repo, (NUMBER): number, (REVIEW): verdict.as_str(), (COMMIT): commit})
      }
      Target::DraftPullRequest { repo, title, head, base } => {
        json!({(REPO): repo, (TITLE): title, (HEAD): head, (BASE): base})
      }
    }
  }

  /// The target's one-line card label.
  pub fn label(&self) -> String {
    match self {
      Target::Comment { repo, number } => format!("GitHub comment on {repo}#{number}"),
      Target::Review { repo, number, verdict, commit } => {
        format!("GitHub review of {repo}#{number}: {}", verdict_line(*verdict, commit))
      }
      Target::DraftPullRequest { repo, title, head, base } => {
        format!("GitHub draft PR {repo} {head} -> {base}: {title}")
      }
    }
  }

  /// Whether this target is the operator's own decision, as a verdict is. It goes out on their click or their words.
  pub fn operator_only(&self) -> bool {
    match self {
      Target::Review { .. } => true,
      Target::Comment { .. } | Target::DraftPullRequest { .. } => false,
    }
  }

  /// Refuses a blank `body` where GitHub requires a text. Only an approval goes out without one.
  pub fn check_body(&self, body: &str) -> Result<(), String> {
    match self {
      _ if !body.trim().is_empty() => Ok(()),
      Target::Review { verdict: Verdict::Approve, .. } => Ok(()),
      Target::Review { verdict: Verdict::RequestChanges, .. } => {
        Err("a request for changes needs a text (--file)".to_string())
      }
      Target::Comment { .. } | Target::DraftPullRequest { .. } => Err(EMPTY_BODY.to_string()),
    }
  }

  /// How the card shows this target: its name, its link, and a new pull request's title or a verdict with its commit.
  pub fn display(&self, body: &str) -> DraftDisplay {
    let mut action = None;
    let mut parts = vec![DraftPart::text(body)];
    let (target, url, title) = match self {
      Target::Comment { repo, number } => {
        (format!("{repo}#{number}"), format!("{WEB_BASE}{repo}/issues/{number}"), None)
      }
      Target::Review { repo, number, verdict, commit } => {
        action = Some(verdict.action().to_string());
        if body.trim().is_empty() {
          parts = vec![DraftPart::text(NO_TEXT)];
        }
        (
          format!("{repo}#{number}"),
          format!("{WEB_BASE}{repo}/pull/{number}"),
          Some(verdict_line(*verdict, commit)),
        )
      }
      Target::DraftPullRequest { repo, title, head, base } => (
        format!("{repo} · new pull request {head} -> {base}"),
        format!("{WEB_BASE}{repo}/pulls"),
        Some(title.clone()),
      ),
    };
    DraftDisplay {
      platform_name: "GitHub".to_string(),
      target,
      title,
      action,
      target_url: Some(url),
      parts,
    }
  }

  /// The path and JSON body of the HTTP request that sends `body` to this target.
  pub fn request(&self, body: &str) -> (String, Value) {
    match self {
      Target::Comment { repo, number } => {
        (github_rest::issue_comments_path(repo, number), json!({"body": body}))
      }
      Target::Review { repo, number, verdict, commit } => {
        let mut payload = json!({"event": verdict.event(), "commit_id": commit});
        if !body.trim().is_empty() {
          payload["body"] = json!(body);
        }
        (format!("{}/reviews", github_rest::pull_path(repo, number)), payload)
      }
      Target::DraftPullRequest { repo, title, head, base } => (
        github_rest::pulls_path(repo),
        json!({(TITLE): title, (HEAD): head, (BASE): base, "body": body, "draft": true}),
      ),
    }
  }
}

/// What the card says in place of the text of an approval that has none.
const NO_TEXT: &str = "This approval has no text.";

fn verdict_line(verdict: Verdict, commit: &str) -> String {
  format!("{} at commit {}", verdict.action(), short_commit(commit))
}

/// The first characters of a commit id, as the card and its failures name it.
pub fn short_commit(commit: &str) -> &str {
  commit.get(..SHORT_COMMIT_CHARS).unwrap_or(commit)
}

/// One GitHub target in canonical form: `{repo, title, head, base}` for a draft pull request,
/// `{repo, number}` for a comment, `{repo, number, review, commit}` for a verdict.
pub fn validate_target(target: &Value) -> Result<Value, String> {
  Target::parse(target).map(|target| target.to_value())
}

/// The target's one-line card label. The caller passes a target that `validate_target` accepted. A target it refuses
/// gets a label that names the refusal.
pub fn target_label(target: &Value) -> String {
  match Target::parse(target) {
    Ok(target) => target.label(),
    Err(error) => format!("GitHub target ({error})"),
  }
}

/// A full commit id: the send compares it with the pull request's head.
fn valid_commit(commit: &str) -> bool {
  commit.len() == 40 && commit.chars().all(|character| character.is_ascii_hexdigit())
}

/// `owner/repository`: exactly one slash, both sides made of GitHub's name characters.
pub fn valid_repo(repo: &str) -> bool {
  match repo.split_once('/') {
    Some((owner, name)) => {
      !owner.is_empty()
        && !name.is_empty()
        && !name.contains('/')
        && owner.chars().all(valid_repo_char)
        && name.chars().all(valid_repo_char)
    }
    None => false,
  }
}

fn valid_repo_char(character: char) -> bool {
  character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
}

/// A head or base: a branch ref, or `<owner>:<branch>` for a branch of another owner's fork. The owner is non-empty and
/// made of repository-name characters. The branch is a branch ref.
fn valid_branch(branch: &str) -> bool {
  match branch.split_once(':') {
    Some((owner, branch_ref)) => {
      !owner.is_empty() && owner.chars().all(valid_repo_char) && valid_branch_ref(branch_ref)
    }
    None => valid_branch_ref(branch),
  }
}

/// A branch ref: non-empty, no whitespace, and free of the characters git refuses.
fn valid_branch_ref(branch: &str) -> bool {
  !branch.is_empty()
    && !branch.chars().any(char::is_whitespace)
    && !branch
      .chars()
      .any(|character| matches!(character, '~' | '^' | ':' | '?' | '*' | '[' | '\\'))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_branch_may_name_another_owners_branch_but_not_a_malformed_owner_or_ref() {
    assert!(valid_branch("chnlich:fix/okta-429-tryagain"));
    assert!(valid_branch("fix/okta-429-tryagain"));
    for branch in [":branch", "owner:", "a:b:c"] {
      assert!(!valid_branch(branch), "{branch}");
    }
  }

  #[test]
  fn a_pull_request_target_canonicalizes_its_four_fields() {
    assert_eq!(
      validate_target(
        &json!({"repo": "owner/repo", "title": "T", "head": "feature", "base": "main"})
      )
      .unwrap(),
      json!({"repo": "owner/repo", "title": "T", "head": "feature", "base": "main"})
    );
  }

  #[test]
  fn a_comment_target_keeps_its_number() {
    assert_eq!(
      validate_target(&json!({"repo": "owner/repo", "number": 12})).unwrap(),
      json!({"repo": "owner/repo", "number": 12})
    );
  }

  #[test]
  fn a_verdict_needs_a_pull_request_a_known_review_and_a_full_commit() {
    let commit = "f7bb785ac7f6a4fbd85db831e6ddd0e544ce427c";
    let target = json!({"repo": "o/r", "number": 12, "review": "approve", "commit": commit});
    assert_eq!(validate_target(&target).unwrap(), target);
    for (field, value) in [
      ("number", json!(0)),
      ("review", json!("comment")),
      ("commit", json!("f7bb785a")),
      ("title", json!("T")),
    ] {
      let mut wrong = target.clone();
      wrong[field] = value;
      assert!(validate_target(&wrong).is_err(), "{wrong}");
    }
    // A commit without a review is no comment.
    assert!(validate_target(&json!({"repo": "o/r", "number": 12, "commit": commit})).is_err());
  }

  #[test]
  fn the_label_names_the_pull_request_or_the_comment() {
    assert_eq!(
      target_label(&json!({"repo": "owner/repo", "title": "T", "head": "feature", "base": "main"})),
      "GitHub draft PR owner/repo feature -> main: T"
    );
    assert_eq!(
      target_label(&json!({"repo": "owner/repo", "number": 12})),
      "GitHub comment on owner/repo#12"
    );
  }

  #[test]
  fn an_unparseable_repo_number_or_branch_fails() {
    for target in [
      json!({"repo": "owner", "number": 1}),
      json!({"repo": "owner/repo/extra", "number": 1}),
      json!({"repo": "owner /repo", "number": 1}),
      json!({"repo": "owner/repo", "number": 0}),
      json!({"repo": "owner/repo", "number": -1}),
      json!({"repo": "owner/repo", "number": "1"}),
      json!({"repo": "owner/repo", "title": "", "head": "h", "base": "b"}),
      json!({"repo": "owner/repo", "title": "T", "head": "a b", "base": "b"}),
      json!({"repo": "owner/repo", "title": "T", "head": "h"}),
      json!({"repo": "owner/repo", "title": "T", "head": "h", "base": "b", "number": 1}),
    ] {
      assert!(validate_target(&target).is_err(), "{target}");
    }
  }
}
