//! The earlier answers that a taste-match check reads: the choices the user gave on earlier pages of the line. The
//! check reads the pages of its manager session and of each parent session above it, and counts only the answer marks
//! that the user gave. A session that its parent approved holds the parent's answers, so its marks do not count.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
use charliebot_core::config::sessions_dir_in;
use charliebot_services::taste_hooks::PageForksSource;
use charliebot_store::layout;
use charliebot_store::metadata::read_session_metadata;

/// One answer the user gave on an earlier page: the open decision it settled, the answer, and the page it was given on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlierAnswer {
  pub question: String,
  pub answer: String,
  pub page: PathBuf,
}

/// The user's earlier answers on the pages of `session_id` and of each parent session above it, the session's own
/// first. The walk climbs each session's `task_parent_id`, falling back to `parent_session_id` on a history copy, and
/// stops at a session it already visited. Each session's pages are the HTML files directly in its `artifacts`
/// directory, in name order. A missing parent session or an unreadable page is an error: the check stops rather than
/// skip it.
pub fn earlier_answers(
  source: &dyn PageForksSource,
  home: &Path,
  session_id: &str,
) -> anyhow::Result<Vec<EarlierAnswer>> {
  let reader = source.page_forks_reader()?;
  let mut answers = Vec::new();
  let mut visited = BTreeSet::new();
  let mut next = Some(session_id.to_owned());
  while let Some(id) = next {
    if !visited.insert(id.clone()) {
      break;
    }
    let session_dir = sessions_dir_in(home).join(&id);
    let metadata = read_session_metadata(&layout::metadata_path(&session_dir))
      .with_context(|| format!("could not read the metadata of session {id}"))?
      .ok_or_else(|| anyhow!("session {id} has no metadata"))?;
    if !metadata.parent_approved() {
      for page in html_pages(&session_dir.join("artifacts"))? {
        let marks = reader
          .approver_answers(&page)
          .with_context(|| format!("could not read the answer marks of {}", page.display()))?;
        for mark in marks {
          answers.push(EarlierAnswer {
            question: mark.question,
            answer: mark.answer,
            page: page.clone(),
          });
        }
      }
    }
    next = metadata.task_parent_id.or(metadata.parent_session_id);
  }
  Ok(answers)
}

/// The HTML files directly in `artifacts`, sorted by name. A session with no `artifacts` directory has no pages.
fn html_pages(artifacts: &Path) -> anyhow::Result<Vec<PathBuf>> {
  if !artifacts.is_dir() {
    return Ok(Vec::new());
  }
  let mut pages = Vec::new();
  for entry in std::fs::read_dir(artifacts)
    .with_context(|| format!("could not read {}", artifacts.display()))?
  {
    let path = entry.with_context(|| format!("could not list {}", artifacts.display()))?.path();
    if path.is_file() && path.extension().and_then(OsStr::to_str) == Some("html") {
      pages.push(path);
    }
  }
  pages.sort();
  Ok(pages)
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::*;
  use crate::test_support::{Home, SESSION, registry};
  use serde_json::json;

  /// Writes an HTML page named `name` into the `artifacts` directory of `session`, with its answer marks in the sidecar
  /// that the test page reader reads: one `question<TAB>answer` line per mark.
  fn artifact(home: &Home, session: &str, name: &str, marks: &str) -> PathBuf {
    let dir = home.session_dir(session).join("artifacts");
    fs::create_dir_all(&dir).expect("the artifacts directory is created");
    let page = dir.join(name);
    fs::write(&page, "<p>Pick.</p>").expect("the page writes");
    fs::write(page.with_extension("answers"), marks).expect("the answer marks write");
    page
  }

  /// Writes the metadata of a history copy `session` of `source`: the `parent_session_id` link a clone or elone
  /// carries, with no `task_parent_id`.
  fn history_copy(home: &Home, session: &str, source: &str) {
    let dir = home.session_dir(session);
    fs::create_dir_all(&dir).expect("the session directory is created");
    let value = json!({
      "id": session,
      "name": session,
      "profile": "manager",
      "parent_session_id": source,
    });
    fs::write(layout::metadata_path(&dir), value.to_string()).expect("the metadata writes");
  }

  #[test]
  fn earlier_answers_take_only_the_users_marks_of_the_session_and_its_user_parents() {
    let home = Home::new();
    home.metadata("p00", None, false);
    home.metadata("p0", Some("p00"), true);
    home.metadata(SESSION, Some("p0"), false);
    let own = artifact(&home, SESSION, "plan_own_v1.html", "Where do logs go?\tstdout");
    artifact(&home, "p0", "plan_parent_v1.html", "Which store?\tregional");
    let grandparent = artifact(&home, "p00", "plan_grand_v1.html", "Which cache?\tnone");

    let answers =
      earlier_answers(&registry(), home.path(), SESSION).expect("the earlier answers read");

    assert_eq!(
      answers,
      vec![
        EarlierAnswer {
          question: "Where do logs go?".to_owned(),
          answer: "stdout".to_owned(),
          page: own
        },
        EarlierAnswer {
          question: "Which cache?".to_owned(),
          answer: "none".to_owned(),
          page: grandparent
        },
      ]
    );
  }

  #[test]
  fn earlier_answers_walk_task_parents_and_history_copy_parents() {
    let home = Home::new();
    home.metadata("p00", None, false);
    home.metadata("p0", Some("p00"), true);
    history_copy(&home, "copy", "p0");
    home.metadata(SESSION, Some("copy"), false);
    let own = artifact(&home, SESSION, "plan_own_v1.html", "Where do logs go?\tstdout");
    let copied = artifact(&home, "copy", "plan_copy_v1.html", "Which retry?\tlinear");
    artifact(&home, "p0", "plan_parent_v1.html", "Which store?\tregional");
    let grandparent = artifact(&home, "p00", "plan_grand_v1.html", "Which cache?\tnone");

    let answers =
      earlier_answers(&registry(), home.path(), SESSION).expect("the earlier answers read");

    assert_eq!(
      answers,
      vec![
        EarlierAnswer {
          question: "Where do logs go?".to_owned(),
          answer: "stdout".to_owned(),
          page: own
        },
        EarlierAnswer {
          question: "Which retry?".to_owned(),
          answer: "linear".to_owned(),
          page: copied
        },
        EarlierAnswer {
          question: "Which cache?".to_owned(),
          answer: "none".to_owned(),
          page: grandparent
        },
      ]
    );
  }

  #[test]
  fn a_missing_parent_session_stops_the_read() {
    let home = Home::new();
    home.metadata(SESSION, Some("gone"), false);

    let error = earlier_answers(&registry(), home.path(), SESSION)
      .expect_err("the missing parent is an error");

    assert!(format!("{error:#}").contains("session gone has no metadata"), "{error:#}");
  }

  #[test]
  fn an_unreadable_page_stops_the_read() {
    let home = Home::new();
    home.metadata(SESSION, None, false);
    let page = artifact(&home, SESSION, "plan_broken_v1.html", "");
    fs::write(page.with_extension("answers"), [0xff_u8, 0xfe]).expect("the unreadable marks write");

    let error = earlier_answers(&registry(), home.path(), SESSION)
      .expect_err("the unreadable page is an error");

    assert!(format!("{error:#}").contains("could not read the answer marks of"), "{error:#}");
    assert!(format!("{error:#}").contains("plan_broken_v1.html"), "{error:#}");
  }
}
