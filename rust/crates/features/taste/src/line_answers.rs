//! The earlier answers that a taste-match check reads: the choices the user gave on earlier pages of the line. The
//! check reads its manager session and each session linked above it, and counts two records of the user's answer: the
//! answer marks on the session's pages, and the option picks in the user's comment messages, which hold a pick even
//! when no session marked it on the page. A session that its parent approved holds the parent's answers, so neither of
//! its records counts.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
use charliebot_compat::file_urls;
use charliebot_core::config::sessions_dir_in;
use charliebot_core::{event_types, page_answer_message, paths, str_methods};
use charliebot_services::taste_hooks::{PageForksReader, PageForksSource};
use charliebot_store::chat_events;
use charliebot_store::layout;
use charliebot_store::metadata::read_session_metadata;
use serde_json::Value;

/// One answer the user gave on an earlier page: the open decision it settled, the answer, and the page it was given on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlierAnswer {
  pub question: String,
  pub answer: String,
  pub page: PathBuf,
}

/// The user's earlier answers in `session_id` and in each session linked above it, the session's own first. The walk
/// follows both `task_parent_id` and `parent_session_id`, breadth first, and reads each session once. In each session
/// the marks come from the HTML files directly in its `artifacts` directory, in name order, and the picks from its chat
/// logs. A pick whose page and question carry a mark is left out, because the mark holds the fuller answer, and a later
/// pick of one question replaces an earlier one. A missing linked session or an unreadable page is an error: the check
/// stops rather than skip it. A pick on a page that no longer exists, or that no longer holds its question's number,
/// has no question to match and is left out.
pub fn earlier_answers(
  source: &dyn PageForksSource,
  home: &Path,
  session_id: &str,
) -> anyhow::Result<Vec<EarlierAnswer>> {
  let reader = source.page_forks_reader()?;
  let mut marks = Vec::new();
  let mut pick_dirs = Vec::new();
  let mut visited = BTreeSet::new();
  let mut queue = VecDeque::from([session_id.to_owned()]);
  while let Some(id) = queue.pop_front() {
    if !visited.insert(id.clone()) {
      continue;
    }
    let session_dir = sessions_dir_in(home).join(&id);
    let metadata = read_session_metadata(&layout::metadata_path(&session_dir))
      .with_context(|| format!("could not read the metadata of session {id}"))?
      .ok_or_else(|| anyhow!("session {id} has no metadata"))?;
    if !metadata.parent_approved() {
      for page in html_pages(&layout::artifacts_dir(&session_dir))? {
        let page_marks = reader
          .approver_answers(&page)
          .with_context(|| format!("could not read the answer marks of {}", page.display()))?;
        for mark in page_marks {
          marks.push(EarlierAnswer {
            question: mark.question,
            answer: mark.answer,
            page: page.clone(),
          });
        }
      }
      pick_dirs.push(session_dir);
    }
    queue.extend([metadata.task_parent_id, metadata.parent_session_id].into_iter().flatten());
  }
  let marked: BTreeSet<(PathBuf, String)> =
    marks.iter().map(|mark| (paths::realpath(&mark.page), mark.question.clone())).collect();
  let picks = picked_answers(reader.as_ref(), &pick_dirs)?;
  marks.extend(
    picks
      .into_iter()
      .filter(|pick| !marked.contains(&(paths::realpath(&pick.page), pick.question.clone()))),
  );
  Ok(marks)
}

/// The option picks of the user's comment messages in the chat logs of `session_dirs`, one per page and question, in
/// the order the questions were first picked.
fn picked_answers(
  reader: &dyn PageForksReader,
  session_dirs: &[PathBuf],
) -> anyhow::Result<Vec<EarlierAnswer>> {
  let events = chat_events::events_containing_text(
    session_dirs,
    &[page_answer_message::HEADER_PREFIX],
    || Ok(()),
  )?;
  let mut picks: Vec<(String, EarlierAnswer)> = Vec::new();
  let mut questions = BTreeMap::new();
  for event in &events {
    let Some(content) = event_types::operator_message_text(event) else { continue };
    for (link, entries) in page_answer_message::sections(content) {
      let Ok(Some(page)) = file_urls::host_file(Some(link)) else { continue };
      let page = paths::realpath(&page);
      if !page.is_file() {
        continue;
      }
      let numbered = match questions.entry(page.clone()) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(
          reader
            .numbered_questions(&page)
            .with_context(|| format!("could not read the questions of {}", page.display()))?,
        ),
      };
      // The event time orders the picks of logs that are read one session after another.
      let at = event.get("timestamp").and_then(Value::as_str).unwrap_or_default();
      for entry in entries {
        let Some(picked) = entry.reference.strip_prefix('Q') else { continue };
        let Some((_, question)) = numbered.iter().find(|(number, _)| number == picked) else {
          continue;
        };
        let answer = str_methods::collapse_whitespace(&entry.answer);
        match picks.iter_mut().find(|(_, pick)| pick.page == page && &pick.question == question) {
          Some((earlier_at, pick)) => {
            if at >= earlier_at.as_str() {
              *earlier_at = at.to_owned();
              pick.answer = answer;
            }
          }
          None => picks.push((
            at.to_owned(),
            EarlierAnswer { question: question.clone(), answer, page: page.clone() },
          )),
        }
      }
    }
  }
  Ok(picks.into_iter().map(|(_, pick)| pick).collect())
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
  fn earlier_answers_follow_both_links_of_a_copied_session_once() {
    let home = Home::new();
    home.metadata("task", None, false);
    home.metadata("source", Some("task"), false);
    let dir = home.session_dir(SESSION);
    fs::create_dir_all(&dir).expect("the session directory is created");
    let value = json!({
      "id": SESSION,
      "name": SESSION,
      "profile": "manager",
      "task_parent_id": "task",
      "parent_session_id": "source",
    });
    fs::write(layout::metadata_path(&dir), value.to_string()).expect("the metadata writes");
    artifact(&home, "task", "plan_task_v1.html", "Which store?\tregional");
    artifact(&home, "source", "plan_source_v1.html", "Which cache?\tnone");

    let answers =
      earlier_answers(&registry(), home.path(), SESSION).expect("the earlier answers read");

    let given: Vec<&str> = answers.iter().map(|answer| answer.answer.as_str()).collect();
    assert_eq!(given, vec!["regional", "none"]);
  }

  #[test]
  fn earlier_answers_read_unmarked_option_picks_from_the_users_comment_messages() {
    let home = Home::new();
    home.metadata(SESSION, None, false);
    let page = artifact(&home, SESSION, "plan_v1.html", "Where do logs go?\tstdout, as asked");
    fs::write(page.with_extension("numbered"), "1\tWhere do logs go?\n2\tWhich store?\n")
      .expect("the numbered forks write");
    let message = |id: &str, at: &str, body: &str| {
      json!({
        "type": "user",
        "id": id,
        "timestamp": at,
        "content": format!("[Artifact comments · /absolute_filepath{}] (2)\n\n{body}", page.display()),
      })
    };
    let second = artifact(&home, SESSION, "plan_w1.html", "");
    fs::write(second.with_extension("numbered"), "1\tWhich label?\n")
      .expect("the numbered forks write");
    let two_pages = format!(
      "1. ▸ Q9\n   ↳ none\n\n[Artifact comments · /absolute_filepath{}] (1)\n\n1. ▸ Q1\n   ↳ short",
      second.display()
    );
    home.events(
      SESSION,
      &[
        message("u0", "2025-12-31T00:00:00Z", &two_pages),
        message("u1", "2026-01-01T00:00:00Z", "1. ▸ Q1\n   ↳ stdout\n\n2. ▸ Q2\n   ↳ global"),
        message("u2", "2026-01-02T00:00:00Z", "1. ▸ Q2\n   ↳ regional\n\n2. ▸ Q2 \"Which\"\n   ↳ why?"),
        json!({"type": "user", "id": "u3", "content": "[Artifact comments · /gone.html] (1)\n\n1. ▸ Q1\n   ↳ x"}),
        json!({"type": "assistant", "content": message("a", "", "1. ▸ Q2\n   ↳ agent")["content"]}),
      ],
    );

    let answers =
      earlier_answers(&registry(), home.path(), SESSION).expect("the earlier answers read");

    let given: Vec<(&str, &str)> =
      answers.iter().map(|answer| (answer.question.as_str(), answer.answer.as_str())).collect();
    assert_eq!(
      given,
      vec![
        ("Where do logs go?", "stdout, as asked"),
        ("Which label?", "short"),
        ("Which store?", "regional")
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
