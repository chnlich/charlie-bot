//! The plan-close cold read of `charliebot plan close --as completed`: one judge-class read that compares the
//! approved plan version and its understanding pages with the delivery report, recorded as a `plan_close`
//! cold-read check. The recorded submissions hold the close: findings exit 3 on the first two, a read with no
//! answer exits 1, and the third submission closes the plan whatever its read gave.

use std::path::{Path, PathBuf};
use std::{fs, iter};

use charliebot_agents::cli_host::LazyHost;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::{CliExit, HELD_EXIT_CODE};
use charliebot_compat::file_urls;
use charliebot_core::artifact_genre::Genre;
use charliebot_core::paths;
use charliebot_core::text_repr::{sha256_bytes_hex, value_str};
use charliebot_html::dom::{descendants, element_text, find, parse_dom};
use charliebot_store::layout::ARTIFACTS_DIR_NAME;
use charliebot_tasks::cold_read;
use charliebot_tasks::page_read::COLD_READ_CHECK_PATH;
use charliebot_tasks::plan_close_check;
use charliebot_tasks::plan_close_gate;
use charliebot_tasks::reply_rounds::{UNANSWERED_READ_BACKEND, unanswered_finding};
use serde_json::{Value, json};

use crate::plan_close_verify;
use crate::plan_paths::read_session_file;

/// Runs the plan-close read of a covered plan's `completed` close and records it. `plan` is the registry entry the
/// listing returned; `report` is the `--report` argument, a file inside the session directory. `Ok` lets the close
/// post and carries the findings to print once it lands: a third submission's, or none after a clean read. `Err` keeps
/// the plan open: exit 3 with the findings printed, or exit 1 for a read that gave no answer.
pub fn gate(
  lazy_host: &LazyHost,
  session_id: &str,
  plan: &Value,
  report: Option<&str>,
) -> Result<Vec<String>, CliExit> {
  let report = report.ok_or_else(|| CliExit::usage(plan_close_verify::missing_report(plan)))?;
  let host = lazy_host.get().map_err(anyhow_exit)?;
  let sessions_dir = host.cfg.sessions_dir();
  let session_dir = sessions_dir.join(session_id);
  let (report_path, report_bytes) =
    read_session_file(&session_dir, report, &format!("report {report}")).map_err(CliExit::error)?;
  let report_text = file_text(&report_path, &report_bytes)?;
  let plan_file = approved_version_file(plan)?;
  let (_, plan_bytes) =
    read_session_file(&session_dir, plan_file, &format!("plan version {plan_file}"))
      .map_err(CliExit::error)?;
  let plan_source = String::from_utf8_lossy(&plan_bytes);
  let plan_text = plan_close_check::html_text(&plan_source).map_err(anyhow_exit)?;
  let plan_dir = Path::new(plan_file).parent().unwrap_or_else(|| Path::new(""));
  let understanding_texts =
    understanding_texts(&sessions_dir, &session_dir, plan_dir, &plan_source)
      .map_err(anyhow_exit)?;
  let read = plan_close_check::read_close(host, &plan_text, &understanding_texts, &report_text);
  let (backend, answer, findings) = match &read {
    Ok(read) => (read.backend.as_str(), Some(&read.answer), read.findings.clone()),
    Err(reason) => (UNANSWERED_READ_BACKEND, None, vec![unanswered_finding(reason)]),
  };
  let check = json!({
    "session_id": session_id,
    "name": cold_read::PLAN_CLOSE,
    "target": plan_close_gate::close_target(plan),
    "backend": backend,
    "answer": answer,
    "findings": findings,
    (cold_read::REPORT_SHA256_FIELD): sha256_bytes_hex(&report_bytes),
  });
  let recorded: Value = client::post_typed(COLD_READ_CHECK_PATH, &check, None, &[])?;
  let submissions = recorded["submissions"]
    .as_u64()
    .ok_or_else(|| CliExit::error("the cold-read record answered no submission count"))?;
  if findings.is_empty() || submissions >= 3 {
    return Ok(findings);
  }
  if let Err(reason) = read {
    return Err(CliExit::error(format!("the plan-close read gave no answer: {reason}")));
  }
  for finding in &findings {
    println!("{finding}");
  }
  Err(CliExit::contract(
    json!({"error": concat!(
      "the plan stays open: its close read holds it; ",
      "revise the delivery or the plan and run the command again"
    )}),
    HELD_EXIT_CODE,
  ))
}

/// The text the close read sees of a session file: an HTML page reduced to its visible text, any other file as its
/// UTF-8 text.
fn file_text(path: &Path, bytes: &[u8]) -> Result<String, CliExit> {
  let source = String::from_utf8_lossy(bytes);
  let is_html = path.extension().is_some_and(|extension| {
    extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
  });
  if is_html {
    plan_close_check::html_text(&source).map_err(anyhow_exit)
  } else {
    Ok(source.into_owned())
  }
}

/// The registry path of the plan version its takeoff approved.
fn approved_version_file(plan: &Value) -> Result<&str, CliExit> {
  let v = plan_close_gate::approved_version(plan).as_i64();
  let versions = plan["versions"].as_array();
  v.zip(versions)
    .and_then(|(v, versions)| versions.iter().find(|version| version["v"].as_i64() == Some(v)))
    .and_then(|version| version["file"].as_str())
    .ok_or_else(|| {
      let id = value_str(&plan["id"]);
      let v = v.map_or_else(|| "?".to_string(), |v| v.to_string());
      CliExit::error(format!("plan {id} has no version file for its approved version {v}"))
    })
}

/// The text of each understanding page that the plan's header chips name: the first non-empty file of the one beside
/// the plan's version file, the one at the session root, and the ones that a chip link of that file name leads to. A
/// page that no lookup finds is named on stderr and left out, so a missing page never keeps the close from its read.
fn understanding_texts(
  sessions_dir: &Path,
  session_dir: &Path,
  plan_dir: &Path,
  plan_source: &str,
) -> anyhow::Result<Vec<String>> {
  let (names, links) = chip_pages(plan_source)?;
  let mut texts = Vec::new();
  for name in &names {
    let own = [plan_dir.join(name), PathBuf::from(name)]
      .iter()
      .find_map(|file| read_session_file(session_dir, &file.to_string_lossy(), name).ok());
    let linked = || {
      let mut named = links.iter().filter(|link| link.ends_with(name));
      named.find_map(|link| artifact_bytes(sessions_dir, link))
    };
    match own.map(|(_, bytes)| bytes).or_else(linked) {
      Some(bytes) => texts.push(plan_close_check::html_text(&String::from_utf8_lossy(&bytes))?),
      None => eprintln!("understanding page {name} not found: its choices are not compared"),
    }
  }
  Ok(texts)
}

/// The bytes of `path` when it is a non-empty file inside the `artifacts` directory of a session under
/// `sessions_dir`. A chip link is plan text, so this check bounds what it can send to the model: symlinks resolve
/// before the containment check.
fn artifact_bytes(sessions_dir: &Path, path: &Path) -> Option<Vec<u8>> {
  let file = fs::canonicalize(path).ok()?;
  let below_sessions = file.strip_prefix(paths::realpath(sessions_dir)).ok()?;
  let mut parts = below_sessions.components().skip(1);
  if parts.next()?.as_os_str() != ARTIFACTS_DIR_NAME || !file.is_file() {
    return None;
  }
  fs::read(&file).ok().filter(|bytes| !bytes.is_empty())
}

/// What a page's header meta chips name, in order: the `understanding_*.html` file names in the chip text and in the
/// attribute values of the chip and its descendants, each once, and the host files that their file-server links lead to.
fn chip_pages(source: &str) -> anyhow::Result<(Vec<String>, Vec<PathBuf>)> {
  let nodes = parse_dom(source)?;
  let (mut names, mut links) = (Vec::new(), Vec::new());
  for chip in find(&nodes, 0, "span", &["mtag"]) {
    let mut texts = vec![element_text(&nodes, chip)];
    for index in iter::once(chip).chain(descendants(&nodes, chip)) {
      let attrs = &nodes[index].attrs;
      let href = attrs.get("href").and_then(Option::as_deref);
      links.extend(href.and_then(file_urls::file_server_link_path));
      texts.extend(attrs.values().flatten().cloned());
    }
    for name in texts.iter().flat_map(|text| scan_names(text)) {
      if !names.contains(&name) {
        names.push(name);
      }
    }
  }
  Ok((names, links))
}

/// The `understanding_*.html` file names inside `text`, in order.
fn scan_names(text: &str) -> Vec<String> {
  let prefix = Genre::Understanding.file_prefix();
  const SUFFIX: &str = ".html";
  let mut names = Vec::new();
  let mut rest = text;
  while let Some(at) = rest.find(prefix) {
    let after = &rest[at + prefix.len()..];
    let stem_len = after
      .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
      .unwrap_or(after.len());
    let stem = &after[..stem_len];
    let ends_name = |c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !stem.is_empty()
      && after[stem_len..]
        .strip_prefix(SUFFIX)
        .is_some_and(|tail| tail.chars().next().is_none_or(ends_name))
    {
      names.push(format!("{prefix}{stem}{SUFFIX}"));
    }
    rest = &rest[at + prefix.len()..];
  }
  names
}

fn anyhow_exit(error: anyhow::Error) -> CliExit {
  CliExit::error(format!("{error:#}"))
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::symlink;

  use super::*;

  #[test]
  fn the_chips_name_each_understanding_page_once() {
    assert_eq!(
      scan_names("understanding_understanding_a.html"),
      ["understanding_understanding_a.html", "understanding_a.html"]
    );
    let page = r#"<html><body><header>
      <span class="mtag">理解页 · <a href="https://h/x/artifacts/understanding_a_v1.html">understanding_a_v1.html</a></span>
      <span class="mtag">understanding_page, understanding_x 已答, understanding_a.md, understanding_a.html_old, understanding_a.htm中文</span>
      <span class="mtag">again <a href="/y/understanding_a_v1.html">understanding_a_v1.html</a> and understanding_b_v2.html</span>
      </header><p>understanding_not_a_chip.html</p></body></html>"#;
    assert_eq!(chip_pages(page).unwrap().0, ["understanding_a_v1.html", "understanding_b_v2.html"]);
  }

  #[test]
  fn an_understanding_page_reads_from_its_session_or_a_linked_sessions_artifacts() {
    let home = tempfile::tempdir().unwrap();
    let sessions = home.path().join("sessions");
    let own = sessions.join("own");
    let other = sessions.join("other");
    let artifacts = other.join("artifacts");
    fs::create_dir_all(&own).unwrap();
    fs::create_dir_all(&artifacts).unwrap();
    let outside = home.path().join("understanding_outside_v1.html");
    let link = artifacts.join("understanding_link_v1.html");
    symlink(&outside, &link).unwrap();
    let mut plan = String::new();
    for (path, body) in [
      (own.join("understanding_pump_v1.html"), Some("Buy the small pump.")),
      (artifacts.join("understanding_valve_v1.html"), Some("Use the brass valve.")),
      (outside, Some("outside")),
      (link, None),
      (other.join("understanding_data_v1.html"), Some("not an artifact")),
      (artifacts.join("understanding_absent_v1.html"), None),
    ] {
      let url = file_urls::mount_url(&path);
      plan += &format!(r#"<span class="mtag"><a href="https://h.example{url}">page</a></span>"#);
      if let Some(body) = body {
        fs::write(path, body).unwrap();
      }
    }

    let texts = understanding_texts(&sessions, &own, Path::new("artifacts"), &plan).unwrap();

    assert_eq!(texts, ["Buy the small pump.", "Use the brass valve."]);
  }

  #[test]
  fn the_approved_version_file_is_the_takeoffs_not_the_newest() {
    let missing = json!({"id": 2, "takeoff": {}, "versions": [{"file": "plan.html"}]});
    assert!(approved_version_file(&missing).is_err());
    let versions = [1, 2, 3].map(|v| json!({"v": v, "file": format!("artifacts/plan_0{v}.html")}));
    let plan = json!({"id": 2, "takeoff": {"v": 2}, "versions": versions});
    assert_eq!(approved_version_file(&plan).unwrap(), "artifacts/plan_02.html");
  }
}
