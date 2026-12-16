//! The file-link scanner on the link forms a page can carry: the canonical link, which names the file itself, the
//! retired `/files/` prefix, and a local path, which opens nothing on the web page. Each form reports its liveness,
//! its correct link where one exists, and the detail text its dead links produce.

use std::fs;
use std::path::Path;

use charliebot_compat::file_urls::{
  FILE_SERVER_MOUNT, FileLinkForm, ScanContext, dead_links_detail, scan_file_links,
};

const HEADER: &str = "Dead file links; nothing was recorded.";

fn write_page(path: &Path) {
  fs::create_dir_all(path.parent().expect("a page has a parent directory")).unwrap();
  fs::write(path, "page").unwrap();
}

/// A home with a session page under the home and under the session directory, and a live page under `root`.
fn context(root: &Path) -> ScanContext {
  let context = ScanContext {
    server_port: 18498,
    charliebot_home: root.join("charliebot-home"),
    session_dir: root.join("sessions").join("synthetic-session"),
    user_home: root.join("user-home"),
  };
  write_page(&context.charliebot_home.join("sessions/synthetic-session/plan.html"));
  write_page(&context.session_dir.join("artifacts/plan.html"));
  write_page(&root.join("live/page.html"));
  context
}

#[test]
fn a_canonical_link_to_a_live_page_is_live_and_needs_no_correction() {
  let root = tempfile::tempdir().unwrap();
  let context = context(root.path());
  let text = format!(
    "see http://localhost:18498{FILE_SERVER_MOUNT}{}/live/page.html",
    root.path().display()
  );
  let found = scan_file_links(&text, Some(&context)).unwrap();
  assert_eq!(found.len(), 1);
  assert_eq!(found[0].form, FileLinkForm::Canonical);
  assert_eq!(found[0].live, Some(true));
  assert!(found[0].correct_link.is_none());
  assert_eq!(dead_links_detail(&found), HEADER);
}

#[test]
fn a_canonical_link_to_a_missing_page_is_dead_and_says_where_it_points() {
  let root = tempfile::tempdir().unwrap();
  let context = context(root.path());
  let link =
    format!("http://localhost:18498{FILE_SERVER_MOUNT}{}/missing/page.html", root.path().display());
  let found = scan_file_links(&format!("see {link}"), Some(&context)).unwrap();
  assert_eq!(found.len(), 1);
  assert_eq!(found[0].form, FileLinkForm::Canonical);
  assert_eq!(found[0].live, Some(false));
  assert_eq!(
    dead_links_detail(&found),
    format!("{HEADER}\n- {link}: no file exists at {}/missing/page.html.", root.path().display())
  );
}

#[test]
fn a_retired_files_prefix_names_its_correct_link() {
  let root = tempfile::tempdir().unwrap();
  let context = context(root.path());
  let text = "see https://charliebot.example:18498/files/sessions/synthetic-session/plan.html";
  let found = scan_file_links(text, Some(&context)).unwrap();
  assert_eq!(found.len(), 1);
  assert_eq!(found[0].form, FileLinkForm::RetiredPrefix);
  let correct = format!(
    "https://charliebot.example:18498{FILE_SERVER_MOUNT}{}/charliebot-home/sessions/synthetic-session/plan.html",
    root.path().display()
  );
  assert_eq!(found[0].correct_link.as_deref(), Some(correct.as_str()));
  assert_eq!(
    dead_links_detail(&found),
    format!(
      "{HEADER}\n- https://charliebot.example:18498/files/sessions/synthetic-session/plan.html: \
       /files/ is a retired prefix. Correct link: {correct}"
    )
  );
}

#[test]
fn a_local_path_names_the_session_file_it_stands_for_when_the_context_resolves_it() {
  let root = tempfile::tempdir().unwrap();
  let context = context(root.path());
  let found = scan_file_links("[plan](artifacts/plan.html)", Some(&context)).unwrap();
  assert_eq!(found.len(), 1);
  assert_eq!(found[0].form, FileLinkForm::LocalPath);
  let correct = format!(
    "{FILE_SERVER_MOUNT}{}/sessions/synthetic-session/artifacts/plan.html",
    root.path().display()
  );
  assert_eq!(found[0].correct_link.as_deref(), Some(correct.as_str()));
  let detail = format!(
    "{HEADER}\n- artifacts/plan.html: a local path opens nothing on the web page. Correct link: {correct}"
  );
  assert_eq!(dead_links_detail(&found), detail);
}

#[test]
fn a_local_path_without_a_context_finds_nothing() {
  assert!(scan_file_links("[plan](artifacts/plan.html)", None).unwrap().is_empty());
}
