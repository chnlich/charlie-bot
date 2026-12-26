//! The version 20 card target of the serve home: one synthetic serve session whose chat links a sitrep page and an
//! understanding page, each in a web reply, so the chat page draws each link as an artifact card.
//!
//! The session's id is a UUID v5 derived from the version that added it, so a card driver names it without reading the
//! manifest and every later version keeps it. It is written after the version 18 fixture and listed last in the
//! manifest, and `Manifest::planned_count` takes it out of the planned count.
//!
//! The chat page resolves a card's link only when the link names a real file on the serving host. The two links
//! therefore name the path that the home is generated at, where every other link of the home names
//! `UNHOSTED_HOME_ROOT`. A trial that copies the home serves the pages from the generated home. The session's chat log
//! carries that path, so its bytes hold at that output path only, and the home is served on the host that holds it.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use charliebot_compat::file_urls::mount_url;
use charliebot_core::event_types::USER;
use charliebot_store::{encode_line, layout};
use serde_json::json;
use uuid::Uuid;

use crate::rng::Rng;
use crate::{DataVersion, Language};
use crate::{artifact_pages, bubble_and_pending, replies, session, text};
use charliebot_store::layout::ARTIFACTS_DIR_NAME;

/// The namespace of the target session's id: a fixed UUID, the same in every build.
const TARGET_NAMESPACE: Uuid = Uuid::from_u128(0x7c0b2f5e_9a41_4d8a_b3c6_2e51a0d4f917);
/// The name that the target session's id derives from: the version that added it and its role.
const TARGET_NAME: &str = "20/card-target-session";
const SESSION_NAME: &str = "artifact card target";
/// The genre, file name and link label of each linked page.
const PAGES: [(&str, &str, &str); 2] = [
  ("sitrep", "sitrep_card-target-queue-render_v1.html", "status report"),
  ("understanding", "understanding_card-target-retry-policy_v1.html", "explainer"),
];

/// The target session's id.
fn target_id() -> String {
  Uuid::new_v5(&TARGET_NAMESPACE, TARGET_NAME.as_bytes()).to_string()
}

/// The paths of the target session's linked pages, relative to the home root.
pub(crate) fn artifact_paths() -> [String; 2] {
  let id = target_id();
  PAGES.map(|(_, name, _)| format!("{id}/{ARTIFACTS_DIR_NAME}/{name}"))
}

/// The card target that `write_session` wrote: its id and the bytes of its chat log.
pub(crate) struct CardTarget {
  pub id: String,
  pub event_log_bytes: u64,
}

/// Writes the card target into the staged home, with links that name the pages under `output_home`, the path that the
/// finished home sits at. Returns `None` when `data_version` writes no card target. The id is printed so the build
/// output names it.
pub(crate) fn write_session(
  data_version: DataVersion,
  staging: &Path,
  output_home: &Path,
  language: Language,
) -> Result<Option<CardTarget>> {
  if !data_version.seeds_card_target() {
    return Ok(None);
  }
  let id = target_id();
  println!("version {} card target session {id}", data_version.as_str());
  let moment = bubble_and_pending::fixture_moment();
  let stamp = session::stamp(moment);
  let timestamp = session::event_stamp(moment, 0);
  let session_dir = staging.join(&id);
  for dir in [layout::data_dir(&session_dir), session_dir.join(ARTIFACTS_DIR_NAME)] {
    fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
  }

  let mut rng = Rng::new(replies::fnv1a(id.as_bytes()));
  let question =
    json!({"type": USER, "content": text::phrase(&mut rng, language), "timestamp": timestamp});
  let mut log = encode_line(&question);
  for (genre, name, label) in PAGES {
    let path = session_dir.join(ARTIFACTS_DIR_NAME).join(name);
    let html = artifact_pages::page(genre, name, &id, language)?;
    fs::write(&path, html).with_context(|| format!("cannot write {}", path.display()))?;
    let url = mount_url(&output_home.join(&id).join(ARTIFACTS_DIR_NAME).join(name));
    let content = format!("{} [{label}]({url})", text::phrase(&mut rng, language));
    let row_id = session::session_id(&mut rng);
    log.push_str(&encode_line(&replies::web_reply_row(content, &timestamp, row_id)?));
  }
  let log_path = layout::chat_events_path(&session_dir);
  fs::write(&log_path, &log).with_context(|| format!("cannot write {}", log_path.display()))?;
  session::write_json(
    &layout::metadata_path(&session_dir),
    &bubble_and_pending::metadata(&id, SESSION_NAME, &stamp),
    b"  ",
  )?;
  session::set_session_times(&session_dir, moment)?;
  Ok(Some(CardTarget { id, event_log_bytes: log.len() as u64 }))
}

#[cfg(test)]
mod tests {
  use charliebot_compat::file_urls::FILE_SERVER_MOUNT;

  use super::*;
  use crate::generate::generate;
  use crate::manifest::Manifest;
  use crate::{Shape, declared_files};

  /// A version 20 home lists the target session past the plan, declares its two pages, and links each page by the path
  /// that the file server reads, so the chat page's card opens it.
  #[test]
  #[ignore = "integration"]
  fn each_link_of_the_card_target_names_a_page_of_the_generated_home() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    generate(&home, 43, 6, Shape::ServeTaskTree, Language::Mixed, DataVersion::V20).unwrap();

    let manifest = Manifest::read(&home).unwrap();
    assert_eq!(manifest.planned_count().unwrap(), 43);
    assert_eq!(manifest.sessions.last().unwrap().id, target_id());
    assert!(declared_files::mismatches(&home, &manifest).is_empty());
    let log = fs::read_to_string(layout::chat_events_path(&home.join(target_id()))).unwrap();
    let root = fs::canonicalize(&home).unwrap();
    for path in artifact_paths() {
      let link = format!("({FILE_SERVER_MOUNT}{})", root.join(&path).display());
      assert!(log.contains(&link), "the chat links {path}: {log}");
      assert!(root.join(&path).is_file(), "{path}");
      assert!(manifest.declared_files.iter().any(|file| file.path == path), "{path}");
    }
  }
}
