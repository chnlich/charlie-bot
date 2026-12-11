//! The HTML artifact pages of the synthetic sessions. Each page is one genre template from `prompts/`: its body is
//! filled with synthetic prose (`page_fill`), and the page assembly that `charliebot artifact wrap` uses puts the body
//! in the template's head and style. A page's prose draws from a stream seeded by its session and its file name, so no
//! other draw of a session changes with the page text.

use anyhow::{Context, Result};
use charliebot_html::{assemble_page, template_body};
use charliebot_tasks::prompts::{DEBUG_TEMPLATE, EXPLAIN_TEMPLATE, PLAN_TEMPLATE, SITREP_TEMPLATE};

use crate::Language;
use crate::page_fill::fill_body;
use crate::replies;
use crate::rng::Rng;

/// The genres that the live file names begin with (`prompts/manager_workflows.md`), in the order the file names draw
/// them. An understanding page carries the plan template, as `artifact check` maps the genre (`genre_template`), so the
/// four genres reach every genre template.
pub(crate) const GENRES: [&str; 4] = ["explain", "debug", "sitrep", "understanding"];

/// The template of a genre in `GENRES`.
fn template_of(genre: &str) -> &'static str {
  match genre {
    "explain" => EXPLAIN_TEMPLATE,
    "debug" => DEBUG_TEMPLATE,
    "sitrep" => SITREP_TEMPLATE,
    "understanding" => PLAN_TEMPLATE,
    other => unreachable!("the page genres are drawn from GENRES, not {other}"),
  }
}

/// The opening of an understanding page: the requester's words and their restatement. The plan template's body is a
/// plan, so the understanding page adds this opening as it adds the tracking paragraph. Its session is a placeholder
/// that the artifact-check test writes into the test home.
const REQUESTER_OPENING_BLOCK: &str = concat!(
  r#"<blockquote class="asked" data-kind="user">「Keep the routing simple, and say which sessions it touches.」"#,
  r#"<span class="src"> <a href="https://charliebot.example/?session=00000000-0000-4000-8000-000000000003">"#,
  r#"understanding example · 00000000</a></span></blockquote>"#,
  r#"<p>Restated: the routing change keeps its scope small and names the sessions it touches.</p>"#,
);

/// The paragraph that answers the tracking question on an understanding page: `artifact check` requires one
/// `p.tracking-issue` outside every fold. It follows the opening, and its prose fills with the rest of the body.
const TRACKING_ISSUE_PARAGRAPH: &str =
  r#"<p class="tracking-issue">The work line uses the tracking issue that host rules name.</p>"#;

/// The page of `genre` named `name`, written for `session`: the genre's template with a body of synthetic prose.
pub(crate) fn page(genre: &str, name: &str, session: &str, language: Language) -> Result<String> {
  let template = template_of(genre);
  let mut rng = Rng::new(replies::fnv1a(format!("{session}/{name}").as_bytes()));
  let raw = template_body(template).map_err(anyhow::Error::msg).with_context(|| format!("the {genre} template"))?;
  let body = if genre == "understanding" {
    // The opening and the tracking paragraph are the first blocks of `main`, ahead of the template's own blocks.
    let main_end = raw.find("<main>").map(|index| index + "<main>".len()).context("the plan template opens main")?;
    format!("{}{REQUESTER_OPENING_BLOCK}{TRACKING_ISSUE_PARAGRAPH}{}", &raw[..main_end], &raw[main_end..])
  } else {
    raw.to_owned()
  };
  let filled = fill_body(&body, &mut rng, language, 1)?;
  assemble_page(genre, template, &filled).map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::{Path, PathBuf};

  use anyhow::Result;
  use charliebot_artifacts::artifact_check::{genre_from_file_name, run_assertions_with_chrome};
  use charliebot_artifacts::plans::{self, PLANS_FILE};
  use charliebot_core::config;
  use charliebot_services::RuntimeHooks;
  use charliebot_store::layout;
  use charliebot_user_text_checks::UserTextChecksConfig;
  use serde_json::{Value, json};

  use super::*;
  use crate::artifact_cards::LONGEST_TITLE_CHARS;
  use crate::bubble_and_pending;
  use crate::claude_credential;
  use crate::declared_files;
  use crate::plan_material;
  use crate::session::first_session_time;
  use crate::usage_ledger;
  use crate::voice_recordings::{self, Host};
  use crate::{DATA_VERSION, Shape};

  /// Each genre's template marker: the `<title>` that only its template carries, in the head that the page keeps.
  const MARKERS: [(&str, &str); 4] = [
    ("explain", "<title>CharlieBot Explain Template</title>"),
    ("debug", "<title>CharlieBot Debug Template</title>"),
    ("sitrep", "<title>CharlieBot Sitrep Template</title>"),
    ("understanding", "<title>CharlieBot Plan Template</title>"),
  ];

  /// The registry the artifact checks run through: the taste package supplies the `taste-cited` check.
  fn checks_registry() -> RuntimeHooks {
    let mut registry = RuntimeHooks::new();
    registry.install_package("features.taste", charliebot_taste::register).expect("the taste package registers");
    registry
  }

  /// A file name of `genre` at the longest title in use (`LONGEST_TITLE_CHARS` characters).
  fn longest_name(genre: &str) -> String {
    let suffix = "_v1.html";
    format!("{genre}_{}{suffix}", "x".repeat(LONGEST_TITLE_CHARS - genre.len() - 1 - suffix.len()))
  }

  fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..").canonicalize().expect("the repository root")
  }

  /// The genres whose pages open with the requester's words (`artifact check` reads the opening of each).
  const OPENING_GENRES: [&str; 3] = ["explain", "debug", "understanding"];

  /// Writes the words that open `html` as a user message of the session its source link names, so the requester check
  /// reads them from `home`.
  fn write_opening_source(home: &Path, html: &str) {
    let start = html.find(r#"<blockquote class="asked""#).expect("the page opens with the requester's words");
    let opening = &html[start..start + html[start..].find("</blockquote>").expect("the blockquote closes")];
    let session = &opening.split("?session=").nth(1).expect("the link names a session")[..36];
    let words = opening
      .split_once('「')
      .and_then(|(_, rest)| rest.split_once('」'))
      .map(|(words, _)| words)
      .expect("the words are quoted");
    let session_dir = config::sessions_dir_in(home).join(session);
    fs::create_dir_all(layout::data_dir(&session_dir)).unwrap();
    let event = json!({"type": "user", "content": words});
    fs::write(layout::chat_events_path(&session_dir), format!("{event}\n")).unwrap();
  }

  #[test]
  #[ignore = "integration"]
  fn each_genre_page_carries_its_template_marker_and_passes_the_artifact_checks() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let registry = checks_registry();
    for (genre, marker) in MARKERS {
      let name = longest_name(genre);
      let html = page(genre, &name, "session-check", Language::Mixed).unwrap();
      assert!(html.contains(marker), "{genre}: the page carries its template's marker");
      if OPENING_GENRES.contains(&genre) {
        write_opening_source(dir.path(), &html);
      }

      let artifact = dir.path().join(&name);
      fs::write(&artifact, &html).unwrap();
      let check_genre = genre_from_file_name(&name).expect("the file name carries its genre");
      let outcomes = runtime
        .block_on(run_assertions_with_chrome(
          check_genre,
          artifact,
          String::new(),
          repo_root(),
          UserTextChecksConfig::default(),
          dir.path().to_path_buf(),
          None,
          &registry,
        ))
        .unwrap();
      let failures: Vec<String> = outcomes
        .iter()
        .filter(|outcome| !outcome.passed)
        .map(|outcome| format!("{}: {}", outcome.name, outcome.detail))
        .collect();
      assert!(failures.is_empty(), "{genre}: the artifact checks fail: {failures:#?}");
    }
  }

  #[test]
  fn one_seed_gives_the_same_page_bytes_twice() {
    for (genre, _) in MARKERS {
      let name = longest_name(genre);
      let first = page(genre, &name, "session-repeat", Language::Mixed).unwrap();
      let second = page(genre, &name, "session-repeat", Language::Mixed).unwrap();
      assert_eq!(first, second, "{genre}");
    }
  }

  /// The values of the generating host that a page must not carry, each with its kind: the login name, the home path,
  /// the host name, and the session id in the environment. A value the host does not hold is left out.
  fn generating_host_values() -> Result<Vec<(&'static str, String)>> {
    let login = nix::unistd::User::from_uid(nix::unistd::getuid())?
      .ok_or_else(|| anyhow::anyhow!("the generating host has no login name for this user"))?;
    let host = charliebot_core::hostname::os_name()?.to_string_lossy().into_owned();
    let home = std::env::var("HOME")?;
    let mut values = vec![("user name", login.name), ("home path", home), ("host name", host)];
    if let Ok(session) = std::env::var("CHARLIEBOT_SESSION_ID") {
      values.push(("session id", session));
    }
    Ok(values)
  }

  /// The kind of the first of `values` that `page` carries, or `None` when it carries none.
  fn leaked(page: &str, values: &[(&'static str, String)]) -> Option<&'static str> {
    values.iter().find(|(_, value)| page.contains(value.as_str())).map(|(kind, _)| *kind)
  }

  #[test]
  fn the_host_check_names_each_generating_host_value_a_page_carries() {
    let values = vec![
      ("user name", "pilot".to_string()),
      ("home path", "/srv/depot-home".to_string()),
      ("host name", "bench-07".to_string()),
      ("session id", "0f3a9c21-4d2e".to_string()),
    ];
    assert_eq!(leaked("<p>a plain page</p>", &values), None);
    assert_eq!(leaked("<p>run by pilot</p>", &values), Some("user name"));
    assert_eq!(leaked("<p>under /srv/depot-home</p>", &values), Some("home path"));
    assert_eq!(leaked("<p>on bench-07</p>", &values), Some("host name"));
    assert_eq!(leaked("<p>session 0f3a9c21-4d2e</p>", &values), Some("session id"));
  }

  /// The genre pages, the plan pages, the plan registries of two sessions, the voice recordings of the serve shape, the
  /// usage ledger's text columns, and the version 18 bubble and open request carry no value of the generating host. So
  /// do the version 19 Claude credential and the paths the manifest declares, which must stay under the home root.
  #[test]
  #[ignore = "integration"]
  fn generated_pages_carry_no_value_of_the_generating_host() {
    let values = generating_host_values().unwrap();
    for (genre, _) in MARKERS {
      for session in ["session-privacy-a", "session-privacy-b"] {
        let html = page(genre, &longest_name(genre), session, Language::Mixed).unwrap();
        if let Some(kind) = leaked(&html, &values) {
          panic!("{genre} page of {session} carries this host's {kind}");
        }
      }
    }
    let started_at = first_session_time();
    for session in ["session-privacy-a", "session-privacy-b"] {
      let lineages = plan_material::lineages(session, started_at, Language::Mixed).unwrap();
      for lineage in &lineages {
        for plan_page in &lineage.pages {
          if let Some(kind) = leaked(&plan_page.html, &values) {
            panic!("plan page {} of {session} carries this host's {kind}", plan_page.name);
          }
        }
      }
      let entries: Vec<Value> = lineages.into_iter().map(|lineage| lineage.entry).collect();
      let dir = tempfile::tempdir().unwrap();
      let registry = dir.path().join(PLANS_FILE);
      plans::write_registry(&registry, &entries).unwrap();
      let text = fs::read_to_string(&registry).unwrap();
      if let Some(kind) = leaked(&text, &values) {
        panic!("the plan registry of {session} carries this host's {kind}");
      }
    }
    // The recordings' files and their `.json` parts, as the generator writes them, read back as text.
    let started_at = first_session_time();
    let hosts: Vec<Host> = (0..3)
      .map(|day| Host {
        manager: true,
        runs: 1,
        started_at: started_at + chrono::TimeDelta::days(day),
        modified_at: started_at + chrono::TimeDelta::days(day + 1),
      })
      .collect();
    let recordings = voice_recordings::plan(Shape::ServeTaskTree, &hosts, 1, Language::Mixed).unwrap();
    let indexed_recordings = recordings.iter().enumerate();
    for (index, runs) in indexed_recordings {
      let dir = tempfile::tempdir().unwrap();
      voice_recordings::write(dir.path(), runs).unwrap();
      for entry in fs::read_dir(dir.path().join("voice")).unwrap() {
        let path = entry.unwrap().path();
        let text = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
        if let Some(kind) = leaked(&text, &values) {
          panic!("the voice file {} of host {index} carries this host's {kind}", path.display());
        }
      }
    }
    // The usage ledger's text columns, read back from the file the generator writes.
    let dir = tempfile::tempdir().unwrap();
    usage_ledger::write(dir.path(), DATA_VERSION).unwrap();
    let connection = rusqlite::Connection::open(dir.path().join(usage_ledger::LEDGER_FILE)).unwrap();
    let text: String = connection
      .query_row(
        "SELECT group_concat(record_id || ' ' || kind || ' ' || source || ' ' || model || ' ' || account \
         || ' ' || host || ' ' || ts || ' ' || origin || ' ' || captured_at, char(10)) FROM usage",
        [],
        |row| row.get(0),
      )
      .unwrap();
    if let Some(kind) = leaked(&text, &values) {
      panic!("the usage ledger carries this host's {kind}");
    }
    // The version 18 fixture's bubble message and open request, as the generator writes them.
    let bubble = bubble_and_pending::bubble_text("session-privacy-a");
    if let Some(kind) = leaked(&bubble, &values) {
      panic!("the artifact-comment bubble carries this host's {kind}");
    }
    let request = bubble_and_pending::request_record("session-privacy-a", "2026-11-19T00:00:05Z").to_string();
    if let Some(kind) = leaked(&request, &values) {
      panic!("the open sudo request carries this host's {kind}");
    }
    // The version 19 credential: its tokens are synthetic, and it carries no value of this host.
    let credential = claude_credential::credential_text();
    if let Some(kind) = leaked(&credential, &values) {
      panic!("the Claude credential carries this host's {kind}");
    }
    let parsed: Value = serde_json::from_str(&credential).expect("the credential is JSON");
    for token in ["accessToken", "refreshToken"] {
      let value = parsed["claudeAiOauth"][token].as_str().unwrap_or_else(|| panic!("the credential holds {token}"));
      assert!(value.starts_with("synthetic-"), "the credential's {token} is synthetic: {value}");
    }
    // The declared paths are relative to the home root, and none names a value of this host.
    let artifact = bubble_and_pending::artifact_path("session-privacy-a");
    let declared = [usage_ledger::LEDGER_FILE, claude_credential::CREDENTIAL_PATH, artifact.as_str()];
    for path in declared {
      assert!(declared_files::is_under_home(path), "the declared path {path} is relative to the home root");
      if let Some(kind) = leaked(path, &values) {
        panic!("the declared path {path} carries this host's {kind}");
      }
    }
    for outside in ["/srv/depot/usage_ledger.sqlite3", "../usage_ledger.sqlite3"] {
      assert!(!declared_files::is_under_home(outside), "{outside} is not under the home root");
    }
  }
}
