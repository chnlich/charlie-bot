use std::fs;
use std::path::Path;

use charliebot_compat::file_urls;
use charliebot_services::RuntimeHooks;
use tempfile::TempDir;
use uuid::Uuid;

use super::*;

fn loaded_checks(config_text: &str) -> (TempDir, UserTextChecks) {
  let home = tempfile::tempdir().expect("the synthetic home exists");
  let sessions = home.path().join("sessions");
  fs::create_dir(&sessions).expect("the sessions directory exists");
  fs::write(home.path().join("config.yaml"), config_text).expect("the synthetic config writes");
  let mut registry = RuntimeHooks::new();
  registry
    .install_package("tests.user_text_checks", register)
    .expect("the user text checks package registers");
  let config = registry.load_config(home.path()).expect("the synthetic config loads");
  let checks =
    UserTextChecks::new(config.section::<UserTextChecksConfig>(CONFIG_SECTION), home.path())
      .expect("the checker reads the synthetic session directories");
  (home, checks)
}

fn add_session(home: &TempDir, id: &str) {
  fs::create_dir(home.path().join("sessions").join(id))
    .expect("the synthetic session directory exists");
}

fn file_server_link(host: &str, path: &Path) -> String {
  format!("{host}{}{}", file_urls::FILE_SERVER_MOUNT, path.display())
}

fn violations(checks: &UserTextChecks, _home: &TempDir, text: &str) -> Vec<TextViolation> {
  checks.check_reply(text).expect("the synthetic text checks")
}

fn count_named(violations: &[TextViolation], name: &str) -> usize {
  violations.iter().filter(|violation| violation.check == name).count()
}

#[test]
fn config_loader_accepts_the_section_and_empty_patterns_match_nothing() {
  let (home, checks) = loaded_checks("user_text_checks: {}\n");

  assert!(violations(&checks, &home, "internal id zz123").is_empty());
}

#[test]
fn invalid_pattern_refuses_config_load_with_the_pattern_named() {
  let home = tempfile::tempdir().expect("the synthetic home exists");
  fs::write(home.path().join("config.yaml"), "user_text_checks:\n  internal_id_patterns: ['[']\n")
    .expect("the synthetic config writes");
  let mut registry = RuntimeHooks::new();
  registry
    .install_package("tests.user_text_checks", register)
    .expect("the user text checks package registers");

  let error = registry
    .load_config(home.path())
    .expect_err("the invalid pattern fails config load")
    .to_string();

  assert!(error.contains("pattern \"[\""), "{error}");
}

#[test]
fn tracker_id_needs_a_linear_id_within_40_characters() {
  let (home, checks) = loaded_checks("user_text_checks:\n  internal_id_patterns: ['zz\\d{3}']\n");
  for (text, expected) in [
    (format!("ABC-12{}zz123", " ".repeat(40)), 0),
    (format!("ABC-12{}zz123", " ".repeat(41)), 1),
    (format!("zz123{}ABC-12", " ".repeat(40)), 0),
    (format!("zz123{}ABC-12", " ".repeat(41)), 1),
  ] {
    let count = count_named(&violations(&checks, &home, &text), TRACKER_ID_NEARBY);
    assert_eq!(count, expected, "{text}");
  }
}

#[test]
fn page_tracker_blocks_include_table_rows_code_spans_and_pre_text() {
  let (home, checks) = loaded_checks("user_text_checks:\n  internal_id_patterns: ['zz\\d{3}']\n");
  let at_40 = format!("<table><tr><td>ABC-12</td><td>{}zz123</td></tr></table>", " ".repeat(40));
  let at_41 = format!("<table><tr><td>ABC-12</td><td>{}zz123</td></tr></table>", " ".repeat(41));
  let with_code = "<p><code>zz234</code></p><pre>zz345</pre>";

  assert_eq!(count_named(&checks.check_page(&at_40).unwrap(), TRACKER_ID_NEARBY), 0);
  assert_eq!(count_named(&checks.check_page(&at_41).unwrap(), TRACKER_ID_NEARBY), 1);
  let hits = checks.check_page(with_code).unwrap();
  assert_eq!(count_named(&hits, TRACKER_ID_NEARBY), 2);
  assert!(
    hits.iter().all(|hit| hit.block.as_deref().is_some_and(|block| block.contains(&hit.snippet)))
  );
  assert!(home.path().join("sessions").is_dir());
}

#[test]
fn session_ids_skip_links_urls_paths_and_long_code_but_check_bare_code() {
  let (home, _) = loaded_checks("");
  let id = Uuid::new_v4().to_string();
  add_session(&home, &id);
  let checks = UserTextChecks::new(&UserTextChecksConfig::default(), home.path()).unwrap();
  let cases = [
    (format!("[job · {}](https://example.invalid/?session={id})", &id[..8]), 0),
    (format!("[job · {}](https://example.invalid/?session={id}#reply)", &id[..8]), 0),
    (id[..8].to_string(), 1),
    (format!("the id is {id}"), 1),
    (format!("https://example.invalid/sessions/{id}"), 0),
    (format!("(file:///{id})"), 0),
    (format!("/tmp/sessions/{id}/metadata.json"), 0),
    (format!("`{id} run-command`"), 0),
    (format!("`{id}`"), 1),
    (format!("```\n{id}\n```"), 0),
  ];
  for (text, expected) in cases {
    assert_eq!(count_named(&violations(&checks, &home, &text), SESSION_LINKED), expected, "{text}");
  }
}

#[test]
fn a_session_id_in_a_link_target_or_a_closed_fold_passes_and_an_open_body_id_fails() {
  let (home, _) = loaded_checks("");
  let id = Uuid::new_v4().to_string();
  add_session(&home, &id);
  let checks = UserTextChecks::new(&UserTextChecksConfig::default(), home.path()).unwrap();
  let short = &id[..8];
  let target_only =
    format!(r#"<p>Done, see <a href="https://example.invalid/?session={id}">the review</a>.</p>"#);
  let folded_end =
    format!("<p>Done.</p><details><summary>Sources</summary><p>Session {short}</p></details>");
  let open_end =
    format!("<p>Done.</p><details open><summary>Sources</summary><p>Session {short}</p></details>");

  assert_eq!(count_named(&checks.check_page(&target_only).unwrap(), SESSION_LINKED), 0);
  assert_eq!(count_named(&checks.check_page(&folded_end).unwrap(), SESSION_LINKED), 0);
  assert_eq!(count_named(&checks.check_page(&open_end).unwrap(), SESSION_LINKED), 1);
}

#[test]
fn an_internal_id_in_a_link_target_or_a_closed_fold_needs_no_linear_id() {
  let (home, checks) = loaded_checks("user_text_checks:\n  internal_id_patterns: ['zz\\d{3}']\n");
  let folded_end = "<p>Done.</p><details><summary>Sources</summary><p>zz123</p></details>";
  let open_end = "<p>Done.</p><details open><summary>Sources</summary><p>zz123</p></details>";

  assert_eq!(count_named(&checks.check_page(folded_end).unwrap(), TRACKER_ID_NEARBY), 0);
  assert_eq!(count_named(&checks.check_page(open_end).unwrap(), TRACKER_ID_NEARBY), 1);
  assert_eq!(
    count_named(
      &violations(&checks, &home, "the run is [the run](https://example.invalid/run/zz123)"),
      TRACKER_ID_NEARBY
    ),
    0
  );
  assert_eq!(count_named(&violations(&checks, &home, "the run is zz123"), TRACKER_ID_NEARBY), 1);
}

#[test]
fn session_ids_in_pre_and_exact_page_code_follow_the_exemptions() {
  let (home, _) = loaded_checks("");
  let id = Uuid::new_v4().to_string();
  add_session(&home, &id);
  let checks = UserTextChecks::new(&UserTextChecksConfig::default(), home.path()).unwrap();
  let pre = format!("<pre>{id}</pre>");
  let bare_code = format!("<p><code>{id}</code></p>");
  let linked = format!(r#"<p><a href="https://example.invalid/?session={id}">{id}</a></p>"#);

  assert_eq!(count_named(&checks.check_page(&pre).unwrap(), SESSION_LINKED), 0);
  assert_eq!(count_named(&checks.check_page(&bare_code).unwrap(), SESSION_LINKED), 1);
  assert_eq!(count_named(&checks.check_page(&linked).unwrap(), SESSION_LINKED), 0);
}

#[test]
fn session_ids_beside_non_ascii_whitespace_get_the_ascii_verdicts() {
  let (home, _) = loaded_checks("");
  let id = Uuid::new_v4().to_string();
  add_session(&home, &id);
  let checks = UserTextChecks::new(&UserTextChecksConfig::default(), home.path()).unwrap();
  let short = &id[..8];
  for separator in [" ", "\u{3000}"] {
    let before = format!("<b>Goal</b>{separator}{short}");
    let after = format!("<p>{short}{separator}x</p>");
    let scheme_token = format!("Goal{separator}(file:{short})");

    assert_eq!(count_named(&checks.check_page(&before).unwrap(), SESSION_LINKED), 1, "{before}");
    assert_eq!(count_named(&checks.check_page(&after).unwrap(), SESSION_LINKED), 1, "{after}");
    assert_eq!(
      count_named(&violations(&checks, &home, &scheme_token), SESSION_LINKED),
      0,
      "{scheme_token}"
    );
  }
}

#[test]
fn ambiguous_short_prefix_is_not_a_session_id() {
  let (home, _) = loaded_checks("");
  let first = Uuid::from_u128(0xdeadbeef000000000000000000000001).to_string();
  let second = Uuid::from_u128(0xdeadbeef000000000000000000000002).to_string();
  add_session(&home, &first);
  add_session(&home, &second);
  let checks = UserTextChecks::new(&UserTextChecksConfig::default(), home.path()).unwrap();

  assert_eq!(count_named(&violations(&checks, &home, "deadbeef"), SESSION_LINKED), 0);
}

#[test]
fn link_app_routes_pass() {
  for link in ["/?session=abc", "/diff", "/diff/abc", "/api", "/api/status"] {
    assert_eq!(check_page_link(Some(link)), Ok(PageLinkTarget::ApplicationRoute), "{link}");
  }
}

#[test]
fn link_mapped_page_and_missing_target() {
  let directory = tempfile::tempdir().expect("the linked page directory exists");
  let page = directory.path().join("page.html");
  fs::write(&page, "<p>Rendered page</p>").expect("the mapped page writes");
  let page_link = file_server_link("https://synthetic.invalid", &page);
  let missing_link =
    file_server_link("https://synthetic.invalid", &directory.path().join("missing.html"));

  assert_eq!(check_page_link(Some(&page_link)), Ok(PageLinkTarget::HostFile(page)));
  let missing = check_page_link(Some(&missing_link)).expect_err("a missing mapped page is refused");
  assert!(missing.contains("missing.html") && missing.contains("No such file"), "{missing}");
}

#[test]
fn link_mapped_nonpage_extensions_refused() {
  let directory = tempfile::tempdir().expect("the linked page directory exists");
  for extension in ["md", "diff", "patch"] {
    let path = directory.path().join(format!("report.{extension}"));
    fs::write(&path, "source text").expect("the mapped non-page file writes");
    let link = file_server_link("https://synthetic.invalid", &path);
    let reason = check_page_link(Some(&link)).expect_err("a mapped non-page extension is refused");
    assert!(reason.contains("non-page file"), "{reason}");
  }
}

#[test]
fn link_retired_prefix_any_host_refused() {
  for link in ["https://public.example/files/old.html", "http://localhost/file/old.html"] {
    let reason =
      check_page_link(Some(link)).expect_err("retired file prefixes are refused on every host");
    assert!(reason.contains("retired"), "{reason}");
  }
}

#[test]
fn link_external_http_option_a() {
  for link in [
    "https://github.com/example/project/README.md",
    "https://example.invalid/data.tsv",
    "http://example.invalid/archive.patch",
  ] {
    assert_eq!(check_page_link(Some(link)), Ok(PageLinkTarget::External), "{link}");
  }
}

#[test]
fn link_other_forms_refused() {
  let directory = tempfile::tempdir().expect("the path directory exists");
  let local = directory.path().join("page.html");
  fs::write(&local, "<p>Local page</p>").expect("the local page writes");
  for link in [
    local.to_str().expect("the test path is UTF-8"),
    "relative/page.html",
    "mailto:user@example.invalid",
    "ftp://example.invalid/page.html",
    "http://[broken",
  ] {
    let reason = check_page_link(Some(link)).expect_err("non-page link forms are refused");
    assert!(!reason.is_empty(), "{link}");
  }
}

#[test]
fn link_single_renderability_owner() {
  let directory = tempfile::tempdir().expect("the linked page directory exists");
  let mut links = Vec::new();
  for extension in ["md", "diff", "patch"] {
    let path = directory.path().join(format!("report.{extension}"));
    fs::write(&path, "source text").expect("the mapped non-page file writes");
    links.push(file_server_link("https://public.example", &path));
  }
  let (_, checks) = loaded_checks("");
  let html = links.iter().map(|link| format!("<a href=\"{link}\">source</a>")).collect::<String>();
  let reply = links.iter().map(|link| format!("[source]({link})")).collect::<Vec<_>>().join(" ");

  assert_eq!(count_named(&checks.check_page(&html).unwrap(), LINK_RENDERABLE), links.len());
  assert_eq!(count_named(&checks.check_reply(&reply).unwrap(), LINK_RENDERABLE), links.len());
}

#[test]
fn page_fragment_links_pass_only_when_the_page_holds_their_target() {
  let (_, checks) = loaded_checks("");
  let linked = r##"<nav><a href="#s1">1</a></nav><section id="s1"><p>x</p></section>"##;
  assert_eq!(count_named(&checks.check_page(linked).unwrap(), LINK_RENDERABLE), 0);
  for dangling in [r##"<a href="#missing">x</a>"##, r##"<p id="">x</p><a href="#">x</a>"##] {
    assert_eq!(
      count_named(&checks.check_page(dangling).unwrap(), LINK_RENDERABLE),
      1,
      "{dangling}"
    );
  }
}

#[test]
fn code_examples_do_not_make_reply_urls_into_links() {
  let (home, checks) = loaded_checks("");
  let directory = tempfile::tempdir().expect("the linked page directory exists");
  let path = directory.path().join("data.md");
  fs::write(&path, "source text").expect("the mapped non-page file writes");
  let link = file_server_link("https://public.example", &path);
  let text = format!("`{link}`\n```\n{link}\n```\n[table]({link})");

  let findings = violations(&checks, &home, &text);
  assert_eq!(count_named(&findings, LINK_RENDERABLE), 1, "{findings:?}");
}

#[test]
fn page_scripts_and_styles_are_not_user_text() {
  let (home, _) = loaded_checks("user_text_checks:\n  internal_id_patterns: ['zz\\d{3}']\n");
  let id = Uuid::new_v4().to_string();
  add_session(&home, &id);
  let mut registry = RuntimeHooks::new();
  registry.install_package("tests.user_text_checks", register).unwrap();
  let config = registry.load_config(home.path()).unwrap();
  let checks =
    UserTextChecks::new(config.section::<UserTextChecksConfig>(CONFIG_SECTION), home.path())
      .unwrap();
  let html = format!(
    "<script>const id = '{id}'; const run = 'zz123';</script><style>/* {id} zz123 */</style><p>visible</p>"
  );

  assert!(checks.check_page(&html).unwrap().is_empty());
}

#[test]
fn bare_commit_hash_in_reply_is_flagged() {
  let (home, checks) = loaded_checks("");
  let bare_hash = "已合并 a6799847a。";
  let v = violations(&checks, &home, bare_hash);
  assert_eq!(count_named(&v, COMMIT_NAMED), 1);
  assert_eq!(v[0].snippet, "a6799847a");

  let lone_link_label = "快进到 [8d098a8](https://example.com/8d098a8)。";
  let v2 = violations(&checks, &home, lone_link_label);
  assert_eq!(count_named(&v2, COMMIT_NAMED), 1);
  assert_eq!(v2[0].snippet, "8d098a8");

  let named_link = "[修复状态折叠 · a6799847a](https://example.com/a6799847a)";
  assert_eq!(count_named(&violations(&checks, &home, named_link), COMMIT_NAMED), 0);

  let in_url = "https://github.com/example/repo/commit/a6799847a";
  assert_eq!(count_named(&violations(&checks, &home, in_url), COMMIT_NAMED), 0);

  let in_fenced = "```\na6799847a\n```";
  assert_eq!(count_named(&violations(&checks, &home, in_fenced), COMMIT_NAMED), 0);
}

#[test]
fn rule_defined_agent_terms_in_reply_are_flagged() {
  let (home, checks) = loaded_checks("");
  let text = "合入后我把提交和 lab-b 读回要求交给主线安装。";
  let v = violations(&checks, &home, text);
  assert_eq!(count_named(&v, VOCABULARY_RULE_TERM), 2); // "读回" and "主线"
  let snippets: Vec<_> =
    v.iter().filter(|x| x.check == VOCABULARY_RULE_TERM).map(|x| x.snippet.as_str()).collect();
  assert!(snippets.contains(&"读回"));
  assert!(snippets.contains(&"主线"));

  let fenced = "```\n读回\n```";
  assert_eq!(count_named(&violations(&checks, &home, fenced), VOCABULARY_RULE_TERM), 0);
}

#[test]
fn known_terms_and_ordinary_english_agent_terms_pass_but_the_fixed_rule_term_is_refused() {
  let (home, checks) = loaded_checks("");
  let known = "我们用 take off 起飞，2-node 和 KL divergence，线上 online 没有问题。";
  assert_eq!(count_named(&violations(&checks, &home, known), VOCABULARY_RULE_TERM), 0);
  let rule_term = "Waiting on you, not an online line.";
  let findings = violations(&checks, &home, rule_term);
  assert_eq!(count_named(&findings, VOCABULARY_RULE_TERM), 1);
  assert_eq!(findings[0].snippet, "Waiting on you");
}

#[test]
fn rule_terms_and_em_dashes_in_page_prose_fail_but_code_quotes_and_urls_pass() {
  let (_, checks) = loaded_checks("");
  let term = "<p>这次取舍写进了说明。</p>";
  let dash = "<p>第一步完成——继续下一步。</p>";
  let asked = "<blockquote class=\"asked\">取舍—— 原样引用。</blockquote>";
  let code = "<p><code>取舍——</code></p><pre>取舍——</pre>";
  let hidden = "<style>/* 取舍—— */</style><script>取舍——</script>";
  let url = "<p>见 https://example.invalid/x—y 的记录。</p>";

  assert_eq!(count_named(&checks.check_page(term).unwrap(), VOCABULARY_RULE_TERM), 1);
  assert_eq!(count_named(&checks.check_page(dash).unwrap(), PROSE_DASH), 1);
  for exempt in [asked, code, hidden, url] {
    let hits = checks.check_page(exempt).unwrap();
    assert_eq!(count_named(&hits, VOCABULARY_RULE_TERM), 0, "{exempt}");
    assert_eq!(count_named(&hits, PROSE_DASH), 0, "{exempt}");
  }
}

#[test]
fn em_dashes_in_reply_prose_fail_but_code_targets_urls_and_quotes_pass() {
  let (home, checks) = loaded_checks("");
  let prose = "第一步完成——继续。再—停。";
  assert_eq!(count_named(&violations(&checks, &home, prose), PROSE_DASH), 2);

  let label = "[——](https://example.invalid)";
  assert_eq!(count_named(&violations(&checks, &home, label), PROSE_DASH), 1);

  for exempt in
    ["```\n——\n```", "`——`", "[x](https://example.invalid/a——b)", "https://example.invalid/x—y"]
  {
    assert_eq!(count_named(&violations(&checks, &home, exempt), PROSE_DASH), 0, "{exempt}");
  }

  // A `>` line quotes the user, so the quoted em-dash is not the reply's prose.
  for quote in ["> quoted —— text", "  > indented — quote", ">> nested —— quote"] {
    assert_eq!(count_named(&violations(&checks, &home, quote), PROSE_DASH), 0, "{quote}");
  }
  let mixed = "> quoted —— text\nplain —— prose";
  assert_eq!(count_named(&violations(&checks, &home, mixed), PROSE_DASH), 1);
}
