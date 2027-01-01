//! Unit tests of the on-demand context. The fixtures are synthetic: a workspace with two sibling clones, a checkout, a
//! profile home, and memory entries with invented topics.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use charliebot_core::event_types::{
  ASSISTANT, BACKEND_SWITCHED, COMPACT_BOUNDARY, CONTEXT_COMPACTED, PROMPT_CHANGED, QUOTA_FAILOVER,
  RESUME_CONTEXT_DROPPED, SYSTEM, TOOL_USE, USER, WEB_STATUS,
};
use charliebot_core::repo_root::RepoRoot;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::memory_hooks::MemoryEntryView;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::{ChatEvent, CompactValue};
use serde_json::{Value, json};

use super::catalog::{self, Catalog, Item, Kind, Roots};
use super::read_events::{self, ToolRead, ToolUse};
use super::render::{self, OUTLINE_MAX_LINES, SINGLE_ITEM_INLINE_BYTES, TURN_BLOCK_BYTES};
use super::state::{self, Form};
use super::triggers::{ranking_tokens, skill_triggers, title_entities};
use super::{Recorded, due_items, matcher, push_session_signals, read_indices, record};
use crate::test_fixtures;

/// The events and runs that [`state::window`] admits from a whole history.
pub(super) struct Window<'a> {
  pub events: Vec<&'a ChatEvent>,
  pub runs: Vec<RunRecord>,
}

pub(super) fn window_over<'a>(
  history: &[&'a ChatEvent],
  from_window_start: bool,
  native_started: Option<UtcDateTime>,
  native_id: Option<&str>,
  runs: Vec<RunRecord>,
) -> anyhow::Result<Window<'a>> {
  let mut start = 0;
  let mut boundary_at = None;
  for (index, event) in history.iter().enumerate() {
    if state::is_boundary(event) {
      let at = state::event_time(event)?
        .ok_or_else(|| anyhow::anyhow!("a context boundary event has no timestamp"))?;
      start = index + 1;
      boundary_at = Some(at);
    }
  }
  let window = state::window(boundary_at, from_window_start, native_started, native_id, runs);
  let mut events = Vec::new();
  for event in &history[start..] {
    let at = window.cutoff.map(|_| state::event_time(event)).transpose()?.flatten();
    if window.cutoff.is_none_or(|cutoff| at.is_none_or(|at| at >= cutoff)) {
      events.push(*event);
    }
  }
  Ok(Window { events, runs: window.runs })
}

fn window_reads(window: &Window<'_>) -> Vec<ToolRead> {
  window
    .events
    .iter()
    .filter(|event| event.get("type").and_then(CompactValue::as_str) == Some(ASSISTANT))
    .flat_map(|event| read_events::reads(&event.to_value()))
    .collect()
}

const DOC: &str = "repo:demo-repo/CLAUDE.md";
const MEMORY: &str = "memory:demo-topic/alpha";
const SKILL: &str = "skill:synthetic-skill";
const FIXTURE_SIGNALS: &str = "demo-repo lantern synthetic-skill";

/// A synthetic checkout tree: a workspace with the checkout and two sibling clones, a profile home with a skill.
struct Tree {
  _dir: tempfile::TempDir,
  workspace: PathBuf,
  checkout: PathBuf,
  home: PathBuf,
}

impl Tree {
  fn new() -> Self {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let checkout = workspace.join("charlie-bot");
    let home = dir.path().join("home");
    write(&checkout.join("CLAUDE.md"), &guide("Checkout guide"));
    write(&workspace.join("demo-repo/CLAUDE.md"), &guide("Demo guide"));
    write(&workspace.join("demo-repo-acc8/CLAUDE.md"), &guide("Sibling guide"));
    write(
      &workspace.join("demo-repo/.claude/skills/repo-only-skill/SKILL.md"),
      &skill("Runs the Private checks"),
    );
    write(
      &checkout.join("skills/global-skill/SKILL.md"),
      &skill("Explains the Widget pipeline when the user asks"),
    );
    write(&home.join("skills/home-skill/SKILL.md"), "# Home skill\n");
    Self { _dir: dir, workspace, checkout, home }
  }

  fn catalog(&self, memory: &[MemoryEntryView]) -> Catalog {
    let workspace_dirs = [self.workspace.clone()];
    let checkout = RepoRoot::new(Some(self.checkout.clone().into_os_string())).unwrap();
    let roots = Roots {
      workspace_dirs: &workspace_dirs,
      charlie_bot: &checkout,
      charliebot_home: &self.home,
    };
    catalog::scan(&roots, memory).unwrap()
  }
}

fn write(path: &Path, text: &str) {
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(path, text).unwrap();
}

/// A repository document longer than the redirect-stub limit.
fn guide(title: &str) -> String {
  format!("# {title}\n\n{}\n", "Synthetic guidance line. ".repeat(12))
}

fn skill(description: &str) -> String {
  format!("---\ndescription: {description}\n---\n# Skill body\n")
}

fn memory_view(topic: &str, slug: &str, title: &str, body: &str) -> MemoryEntryView {
  MemoryEntryView {
    id: format!("{topic}/{slug}"),
    topic: topic.to_string(),
    slug: slug.to_string(),
    scope: None,
    audience: vec!["master".to_string()],
    title: title.to_string(),
    body: body.to_string(),
    path: PathBuf::from(format!("/synthetic/memory/{topic}/{slug}.md")),
    is_resident: false,
  }
}

/// One non-resident master entry, one resident entry and one worker-only entry.
fn memory_views() -> Vec<MemoryEntryView> {
  let lantern = memory_view(
    "demo-topic",
    "lantern-archive-notes",
    "Lantern archive notes",
    "Synthetic lantern body.",
  );
  let mut resident = memory_view("resident-topic", "core", "Core rules", "Resident body.");
  resident.is_resident = true;
  let mut worker = memory_view("worker-topic", "detail", "Worker detail", "Worker body.");
  worker.audience = vec!["worker".to_string()];
  vec![lantern, resident, worker]
}

fn matched_keys(catalog: &Catalog, signals: &str) -> Vec<String> {
  matcher::matched_indices(catalog, signals)
    .into_iter()
    .map(|index| catalog.items[index].key.clone())
    .collect()
}

#[test]
fn the_scan_lists_the_four_categories_in_order_and_keeps_only_master_memory() {
  let tree = Tree::new();
  let catalog = tree.catalog(&memory_views());
  let keys: Vec<&str> = catalog.items.iter().map(|item| item.key.as_str()).collect();
  assert_eq!(
    keys,
    [
      "repo:charlie-bot/CLAUDE.md",
      "repo:demo-repo/CLAUDE.md",
      "repo:demo-repo-acc8/CLAUDE.md",
      "memory:demo-topic/lantern-archive-notes",
      "skill:demo-repo/repo-only-skill",
      "skill:global-skill",
      "skill:home-skill",
    ]
  );
  assert_eq!(catalog.topics, BTreeSet::from(["demo-topic".to_string()]));
}

#[test]
fn a_skill_with_malformed_frontmatter_is_skipped_and_the_rest_of_the_scan_stands() {
  let tree = Tree::new();
  write(
    &tree.checkout.join("skills/broken-skill/SKILL.md"),
    "---\ndescription: [unclosed\n---\n# Broken\n",
  );
  let catalog = tree.catalog(&[]);
  let keys: Vec<&str> = catalog.items.iter().map(|item| item.key.as_str()).collect();
  assert!(!keys.contains(&"skill:broken-skill"));
  assert!(keys.contains(&"skill:global-skill"));
  assert!(keys.contains(&"skill:home-skill"));
  assert!(keys.contains(&DOC));
}

#[test]
fn a_topic_without_entries_yields_no_memory_items() {
  let tree = Tree::new();
  let catalog = tree.catalog(&[]);
  assert!(catalog.topics.is_empty());
  assert!(catalog.items.iter().all(|item| item.kind != Kind::Memory));
}

#[cfg(unix)]
#[test]
fn a_document_reached_through_a_symlink_is_listed_once() {
  let tree = Tree::new();
  std::os::unix::fs::symlink(
    tree.workspace.join("demo-repo/CLAUDE.md"),
    tree.workspace.join("demo-repo/AGENTS.md"),
  )
  .unwrap();
  let catalog = tree.catalog(&[]);
  let docs: Vec<&str> = catalog
    .items
    .iter()
    .filter(|item| item.kind == Kind::RepoDoc && item.repo.as_deref() == Some("demo-repo"))
    .map(|item| item.key.as_str())
    .collect();
  assert_eq!(docs, [DOC]);
}

#[test]
fn a_document_of_at_most_160_bytes_is_a_redirect_stub_and_is_skipped() {
  let tree = Tree::new();
  let path = tree.workspace.join("demo-repo/CLAUDE.md");
  write(&path, &"s".repeat(160));
  assert!(tree.catalog(&[]).items.iter().all(|item| item.key != DOC));
  write(&path, &"s".repeat(161));
  assert!(tree.catalog(&[]).items.iter().any(|item| item.key == DOC));
}

#[test]
fn a_missing_workspace_directory_fails_the_scan() {
  let tree = Tree::new();
  let missing = [tree.workspace.join("absent")];
  let checkout = RepoRoot::new(Some(tree.checkout.clone().into_os_string())).unwrap();
  let roots =
    Roots { workspace_dirs: &missing, charlie_bot: &checkout, charliebot_home: &tree.home };
  assert!(catalog::scan(&roots, &[]).is_err());
}

#[test]
fn a_document_that_exists_but_cannot_be_read_fails_the_scan() {
  let tree = Tree::new();
  fs::create_dir_all(tree.workspace.join("broken-repo/CLAUDE.md")).unwrap();
  let workspace_dirs = [tree.workspace.clone()];
  let checkout = RepoRoot::new(Some(tree.checkout.clone().into_os_string())).unwrap();
  let roots =
    Roots { workspace_dirs: &workspace_dirs, charlie_bot: &checkout, charliebot_home: &tree.home };
  assert!(catalog::scan(&roots, &[]).is_err());
}

#[test]
fn a_repository_name_matches_only_its_own_documents() {
  let tree = Tree::new();
  let catalog = tree.catalog(&[]);
  assert_eq!(matched_keys(&catalog, "continue the work in demo-repo"), [DOC]);
  assert_eq!(
    matched_keys(&catalog, "continue the work in demo-repo-acc8"),
    ["repo:demo-repo-acc8/CLAUDE.md"]
  );
}

#[test]
fn the_checkout_name_needs_its_explicit_name_or_its_crate_path() {
  let tree = Tree::new();
  let catalog = tree.catalog(&[]);
  assert!(matched_keys(&catalog, "continue the work on charlie-bot-acc8").is_empty());
  assert_eq!(
    matched_keys(&catalog, "continue the work on charlie-bot"),
    ["repo:charlie-bot/CLAUDE.md"]
  );
  assert_eq!(
    matched_keys(&catalog, "edit rust/crates/runtime/tasks/src/lib.rs"),
    ["repo:charlie-bot/CLAUDE.md"]
  );
}

#[test]
fn memory_topics_and_entry_triggers_match_as_whole_words() {
  let tree = Tree::new();
  let catalog = tree.catalog(&memory_views());
  let lantern = ["memory:demo-topic/lantern-archive-notes"];
  assert_eq!(matched_keys(&catalog, "check demo-topic status"), lantern);
  assert_eq!(matched_keys(&catalog, "find the lantern"), lantern);
  assert!(matched_keys(&catalog, "find the lanterns").is_empty());
}

#[test]
fn the_operators_name_triggers_no_source_while_the_other_triggers_do() {
  let tree = Tree::new();
  let views =
    [memory_view("demo-topic", "travel-rules", "Trips that Dana books with `railpass`", "Body.")];
  let key = "memory:demo-topic/travel-rules";

  let mut catalog = tree.catalog(&views);
  matcher::remove_operator_name(&mut catalog, None);
  assert_eq!(matched_keys(&catalog, "ask DANA"), [key]);

  matcher::remove_operator_name(&mut catalog, Some("dana Reed"));
  assert!(matched_keys(&catalog, "ask DANA Reed").is_empty());
  for signals in ["renew the railpass", "open travel-rules", "the demo-topic notes"] {
    assert_eq!(matched_keys(&catalog, signals), [key], "{signals}");
  }
}

#[test]
fn skills_match_by_their_name_and_repo_skills_need_their_repo() {
  let tree = Tree::new();
  let catalog = tree.catalog(&[]);
  assert_eq!(matched_keys(&catalog, "use home-skill now"), ["skill:home-skill"]);
  // The description of `global-skill` names the widget pipeline, but a description is prose and names no skill.
  assert!(matched_keys(&catalog, "the widget pipeline").is_empty());
  assert!(matched_keys(&catalog, "the user asks about the pipeline").is_empty());
  assert_eq!(matched_keys(&catalog, "run repo-only-skill"), ["skill:demo-repo/repo-only-skill"]);
  assert!(matched_keys(&catalog, "private checks").is_empty());
  // The description of `repo-only-skill` names its private checks, but a description names no skill.
  assert_eq!(matched_keys(&catalog, "private checks in demo-repo"), [DOC]);
  // A multi-word skill slug names its skill only as the whole slug, never as its separate words.
  assert!(matched_keys(&catalog, "run the only skill").is_empty());
  assert!(matched_keys(&catalog, "use the global skill").is_empty());
  assert_eq!(matched_keys(&catalog, "use the global-skill"), ["skill:global-skill"]);
}

#[test]
fn a_repository_tool_skill_matches_its_tool_only_together_with_its_repository() {
  let tree = Tree::new();
  write(
    &tree.workspace.join("demo-repo/.claude/skills/using-kiln/SKILL.md"),
    &skill("Runs the kiln jobs"),
  );
  let catalog = tree.catalog(&[]);
  assert!(matched_keys(&catalog, "run kiln jobs").is_empty());
  assert_eq!(matched_keys(&catalog, "run kiln in demo-repo"), [DOC, "skill:demo-repo/using-kiln"]);
}

#[test]
fn prose_slugs_and_titles_match_their_entities_and_never_their_generic_words() {
  let tree = Tree::new();
  let catalog = tree.catalog(&[
    memory_view(
      "drink-notes",
      "beverage-order-preferences",
      "Beverage order preferences",
      "Drinks body.",
    ),
    memory_view(
      "board-notes",
      "quillboard-defaults",
      "Quillboard defaults and command conventions",
      "Board body.",
    ),
    memory_view("gate-notes", "approval-gates", "Action approval gates", "Gate body."),
  ]);
  assert!(
    matched_keys(&catalog, "change the order defaults, the command and the action gates")
      .is_empty()
  );
  assert!(matched_keys(&catalog, "approval gates").is_empty());
  assert_eq!(
    matched_keys(&catalog, "a beverage"),
    ["memory:drink-notes/beverage-order-preferences"]
  );
  assert_eq!(
    matched_keys(&catalog, "the quillboard board"),
    ["memory:board-notes/quillboard-defaults"]
  );
  assert_eq!(matched_keys(&catalog, "approval-gates"), ["memory:gate-notes/approval-gates"]);
}

#[test]
fn title_entities_name_identifiers_acronyms_and_proper_nouns_but_not_generic_words() {
  let title = "Use `LanternLedger` on synth-k8s, the API and QMX; RPL and KRN need Zerdon, while Varnex and Quillon \
               watch relay3.";
  let triggers = title_entities("infra-notes", title);
  let expected =
    ["krn", "lanternledger", "qmx", "quillon", "relay3", "rpl", "synth-k8s", "varnex", "zerdon"];
  assert_eq!(triggers.iter().map(String::as_str).collect::<Vec<_>>(), expected);
}

#[test]
fn public_tool_names_in_a_title_are_entities_and_a_sentence_start_word_is_not() {
  let title = "Enroll with ExampleSSO and ExampleVPN; QZX and VBN rules, Zorlia dashboards";
  let triggers = title_entities("access-notes", title);
  let expected = ["examplesso", "examplevpn", "qzx", "vbn", "zorlia"];
  assert_eq!(triggers.iter().map(String::as_str).collect::<Vec<_>>(), expected);
  let tree = Tree::new();
  let catalog = tree.catalog(&[memory_view(
    "access-topic",
    "access-notes",
    "Enroll with ExampleSSO and ExampleVPN",
    "Body.",
  )]);
  assert_eq!(
    matched_keys(&catalog, "enroll with examplesso"),
    ["memory:access-topic/access-notes"]
  );
}

#[test]
fn a_skill_matches_by_its_slug_and_its_using_tool_and_its_description_names_no_source() {
  let tree = Tree::new();
  write(
    &tree.checkout.join("skills/prose-tool/SKILL.md"),
    &skill("Tool maps terms from CharlieBot and Acme supplies meshes"),
  );
  write(&tree.checkout.join("skills/using-pixi/SKILL.md"), &skill("Runs the environment tasks"));
  let catalog = tree.catalog(&[]);
  assert!(matched_keys(&catalog, "charliebot acme meshes").is_empty());
  assert_eq!(matched_keys(&catalog, "run prose-tool"), ["skill:prose-tool"]);
  assert_eq!(matched_keys(&catalog, "use pixi here"), ["skill:using-pixi"]);
  assert!(matched_keys(&catalog, "environment tasks").is_empty());
}

#[test]
fn a_memory_title_claims_no_word_another_source_owns_nor_a_shared_organization_prefix() {
  let tree = Tree::new();
  write(&tree.workspace.join("example-research/CLAUDE.md"), &guide("Research guide"));
  write(&tree.workspace.join("example-envelope/CLAUDE.md"), &guide("Envelope guide"));
  write(&tree.checkout.join("skills/notewiki/SKILL.md"), &skill("Reads the workspace pages"));
  write(&tree.checkout.join("skills/taskdeck/SKILL.md"), &skill("Reads the board"));
  let catalog = tree.catalog(&[
    memory_view(
      "garden-club",
      "seed-swap-rota",
      "The Example QZX rota, posted on Notewiki",
      "Rota body.",
    ),
    memory_view(
      "orchard-feed",
      "pump-taskdeck-hookup",
      "Orchard pump: Taskdeck hookup",
      "Hookup body.",
    ),
  ]);
  let rota = ["memory:garden-club/seed-swap-rota"];
  let hookup = ["memory:orchard-feed/pump-taskdeck-hookup"];
  // The entries keep the identifiers that they own: the `QZX` acronym, their topics and their full slugs.
  assert_eq!(matched_keys(&catalog, "check the qzx rules"), rota);
  assert_eq!(matched_keys(&catalog, "seed-swap-rota"), rota);
  assert_eq!(matched_keys(&catalog, "orchard-feed status"), hookup);
  assert_eq!(matched_keys(&catalog, "pump-taskdeck-hookup"), hookup);
  // Another source owns `Notewiki` and `Taskdeck`, so only that source matches them, and `Example` is a prefix that
  // two repositories share, so no entry matches it.
  assert_eq!(matched_keys(&catalog, "notewiki"), ["skill:notewiki"]);
  assert_eq!(matched_keys(&catalog, "taskdeck"), ["skill:taskdeck"]);
  assert!(matched_keys(&catalog, "example").is_empty());
}

#[test]
fn a_memory_title_keeps_the_tool_and_cluster_identifiers_that_its_entry_owns() {
  let tree = Tree::new();
  let catalog = tree.catalog(&[memory_view(
    "access-topic",
    "access-notes",
    "Enroll with ExampleSSO, ExampleVPN and QZX; test-k8s and VBN",
    "Body.",
  )]);
  let access = ["memory:access-topic/access-notes"];
  for signal in ["enroll with examplesso", "examplevpn", "qzx", "test-k8s", "vbn"] {
    assert_eq!(matched_keys(&catalog, signal), access, "signal: {signal}");
  }
}

#[test]
fn a_lower_case_title_word_ranks_an_entry_but_names_no_source() {
  let tree = Tree::new();
  let room = memory_view("drink-notes", "room-notes", "Notes about the lantern room", "Room body.");
  let sizes = memory_view("drink-notes", "cup-sizes", "Cup sizes", "Sizes body.");
  let catalog = tree.catalog(&[room, sizes]);
  assert!(matched_keys(&catalog, "lantern").is_empty());
  let items: Vec<&Item> = catalog.items.iter().filter(|item| item.kind == Kind::Memory).collect();
  let rendered = render::render(&items, &matcher::words_of("drink-notes lantern")).unwrap();
  let keys: Vec<&str> = rendered.delivered.iter().map(|(key, _)| key.as_str()).collect();
  assert_eq!(keys, ["memory:drink-notes/room-notes", "memory:drink-notes/cup-sizes"]);
}

#[test]
fn a_dispatched_child_contributes_its_repository_name_and_web_goal() {
  let tree = Tree::new();
  let catalog = tree.catalog(&[]);
  let mut child = SessionMetadata::new("child-id", "child-session", TaskProfile::Manager);
  child.task = serde_json::from_value(json!({
    "goal": "Investigate the archive",
    "repo_path": "/synthetic/workspace/demo-repo"
  }))
  .unwrap();
  child.extra.insert(WEB_STATUS.to_string(), json!({"goal": "Review the global-skill pipeline"}));
  let mut signals = Vec::new();
  push_session_signals(&mut signals, &child);
  assert_eq!(matched_keys(&catalog, &signals.join("\n")), [DOC, "skill:global-skill"]);
}

#[test]
fn an_unrelated_turn_matches_nothing_and_renders_nothing() {
  let tree = Tree::new();
  let catalog = tree.catalog(&memory_views());
  let signals = "good morning, how was the weekend";
  assert!(matched_keys(&catalog, signals).is_empty());
  let rendered = render::render(&[], &matcher::words_of(signals)).unwrap();
  assert!(rendered.text.is_empty());
}

#[test]
fn every_repo_skill_header_parses() {
  // The scan logs and skips a malformed header on each turn, so this test keeps every repo skill header parseable
  // and no repo skill is dropped silently.
  let skills = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../../skills"));
  for entry in fs::read_dir(skills).unwrap() {
    let file = entry.unwrap().path().join("SKILL.md");
    if !file.is_file() {
      continue;
    }
    let text = fs::read_to_string(&file).unwrap();
    if let Err(error) = catalog::skill_header(&text, &file) {
      panic!("{error:#}");
    }
  }
}

fn doc_item(key: &str, path: &str, text: String) -> Item {
  Item {
    key: key.to_string(),
    kind: Kind::RepoDoc,
    title: "Synthetic document".to_string(),
    path: Some(PathBuf::from(path)),
    repo: Some("demo-repo".to_string()),
    skill: None,
    topic: None,
    bytes: text.len(),
    text,
    match_triggers: BTreeSet::new(),
    ranking_tokens: BTreeSet::new(),
  }
}

/// A memory entry that the words name: each word is both a match trigger and a ranking token of the entry.
fn memory_item(id: &str, topic: &str, words: &[&str], text: String) -> Item {
  let words: BTreeSet<String> = words.iter().map(|word| word.to_string()).collect();
  Item {
    key: format!("memory:{id}"),
    kind: Kind::Memory,
    title: "Synthetic entry".to_string(),
    path: None,
    repo: None,
    skill: None,
    topic: Some(topic.to_string()),
    bytes: text.len(),
    text,
    match_triggers: words.clone(),
    ranking_tokens: words,
  }
}

fn skill_item(name: &str, text: String) -> Item {
  Item {
    key: format!("skill:{name}"),
    kind: Kind::GlobalSkill,
    title: "Synthetic skill".to_string(),
    path: Some(PathBuf::from(format!("/synthetic/skills/{name}/SKILL.md"))),
    repo: None,
    skill: Some(name.to_string()),
    topic: None,
    bytes: text.len(),
    text,
    match_triggers: skill_triggers(name),
    ranking_tokens: ranking_tokens(name, ""),
  }
}

fn render_one(item: &Item) -> render::Rendered {
  render::render(&[item], &HashSet::new()).unwrap()
}

#[test]
fn a_document_at_the_single_item_cap_is_inlined() {
  let text = format!("# Exact\n{}", "a".repeat(SINGLE_ITEM_INLINE_BYTES - 8));
  assert_eq!(text.len(), SINGLE_ITEM_INLINE_BYTES);
  let rendered = render_one(&doc_item(DOC, "/synthetic/demo-repo/CLAUDE.md", text));
  assert_eq!(rendered.delivered, [(DOC.to_string(), Form::Full)]);
  assert!(!rendered.text.contains("Not inlined"));
}

#[test]
fn a_document_one_byte_past_the_single_item_cap_renders_as_an_outline_and_a_path() {
  let text = format!("# Exact\n{}", "a".repeat(SINGLE_ITEM_INLINE_BYTES - 7));
  let rendered = render_one(&doc_item(DOC, "/synthetic/demo-repo/CLAUDE.md", text));
  assert_eq!(rendered.delivered, [(DOC.to_string(), Form::Pointer)]);
  assert!(rendered.text.contains("Not inlined: 4097 B. Path: /synthetic/demo-repo/CLAUDE.md"));
  assert!(rendered.text.contains("L1: Exact"));
  assert!(!rendered.text.contains("aaaa"));
  assert!(rendered.text.contains(&format!("{DOC}=pointer -->")));
}

#[test]
fn the_turn_cap_moves_the_document_past_it_to_an_outline() {
  let docs: Vec<Item> = (1..=3)
    .map(|n| {
      let text = format!("# Doc {n}\n{}", "b".repeat(3000 - 8));
      doc_item(
        &format!("repo:demo-repo/doc{n}.md"),
        &format!("/synthetic/demo-repo/doc{n}.md"),
        text,
      )
    })
    .collect();
  let refs: Vec<&Item> = docs.iter().collect();
  let rendered = render::render(&refs, &HashSet::new()).unwrap();
  let forms: Vec<Form> = rendered.delivered.iter().map(|(_, form)| *form).collect();
  assert_eq!(forms, [Form::Full, Form::Full, Form::Pointer]);
  assert_eq!(rendered.text.matches("Not inlined: 3000 B").count(), 1);
}

#[test]
fn a_turn_of_many_large_sources_renders_within_the_block_cap_and_its_marker_names_each_rendered_source()
 {
  let docs: Vec<Item> = (1..=3)
    .map(|n| {
      let text = format!("# Doc {n}\n\n## Part\n{}", "d".repeat(4_400));
      doc_item(
        &format!("repo:demo-repo/doc{n}.md"),
        &format!("/synthetic/demo-repo/doc{n}.md"),
        text,
      )
    })
    .collect();
  let memory: Vec<Item> = (1..=4)
    .map(|n| memory_item(&format!("demo-topic/entry{n}"), "demo-topic", &[], "m".repeat(2_000)))
    .collect();
  let skills: Vec<Item> = (1..=3)
    .map(|n| skill_item(&format!("skill-{n}"), format!("# Skill {n}\n{}", "s".repeat(2_000))))
    .collect();
  let items: Vec<&Item> = docs.iter().chain(&memory).chain(&skills).collect();
  let rendered = render::render(&items, &HashSet::new()).unwrap();
  assert!(rendered.text.len() <= TURN_BLOCK_BYTES, "the block is {} B", rendered.text.len());
  assert!(rendered.text.ends_with(&format!("{}\n", rendered.marker)));
  for prefix in ["repo:", "memory:", "skill:"] {
    assert!(
      rendered.delivered.iter().any(|(key, _)| key.starts_with(prefix)),
      "no {prefix} source rendered"
    );
  }
  for (key, form) in &rendered.delivered {
    let word = if *form == Form::Full { "full" } else { "pointer" };
    assert!(rendered.marker.contains(&format!("{key}={word}")), "the marker misses {key}={word}");
  }
}

#[test]
fn a_document_whose_outline_cannot_fit_renders_as_one_path_line() {
  let mut item =
    doc_item(DOC, "/synthetic/demo-repo/CLAUDE.md", format!("# Guide\n{}", "g".repeat(5_000)));
  item.title = "t".repeat(8_000);
  let rendered = render_one(&item);
  assert!(
    rendered
      .text
      .contains(&format!("\n- {DOC} ({} B): /synthetic/demo-repo/CLAUDE.md\n", item.bytes))
  );
  assert_eq!(rendered.delivered, [(DOC.to_string(), Form::Pointer)]);
  assert!(rendered.text.len() <= TURN_BLOCK_BYTES);
}

#[test]
fn documents_render_before_memory_and_memory_before_skills() {
  let skill = skill_item("global-skill", "Skill body.".to_string());
  let memory =
    memory_item("demo-topic/lantern", "demo-topic", &["lantern"], "Memory body.".to_string());
  let doc = doc_item(DOC, "/synthetic/demo-repo/CLAUDE.md", "# Guide\nDoc body.".to_string());
  let rendered = render::render(&[&skill, &memory, &doc], &HashSet::new()).unwrap();
  let keys: Vec<&str> = rendered.delivered.iter().map(|(key, _)| key.as_str()).collect();
  assert_eq!(keys, [DOC, "memory:demo-topic/lantern", "skill:global-skill"]);
}

#[test]
fn memory_entries_of_a_topic_rank_by_token_overlap_with_the_turn() {
  let alpha = memory_item("demo-topic/alpha", "demo-topic", &["alpha"], "Alpha body.".to_string());
  let lantern =
    memory_item("demo-topic/lantern", "demo-topic", &["lantern"], "Lantern body.".to_string());
  let words = matcher::words_of("lantern question");
  let rendered = render::render(&[&alpha, &lantern], &words).unwrap();
  let keys: Vec<&str> = rendered.delivered.iter().map(|(key, _)| key.as_str()).collect();
  assert_eq!(keys, ["memory:demo-topic/lantern", MEMORY]);
}

#[test]
fn a_topic_overflowing_the_turn_cap_names_its_remaining_entries_by_pointer() {
  let entries: Vec<Item> = ["a", "b", "c"]
    .iter()
    .map(|slug| memory_item(&format!("demo-topic/{slug}"), "demo-topic", &[], "m".repeat(3000)))
    .collect();
  let refs: Vec<&Item> = entries.iter().collect();
  let rendered = render::render(&refs, &HashSet::new()).unwrap();
  assert_eq!(
    rendered.delivered,
    [
      ("memory:demo-topic/a".to_string(), Form::Full),
      ("memory:demo-topic/b".to_string(), Form::Full),
      ("memory:demo-topic/c".to_string(), Form::Pointer),
    ]
  );
  assert!(rendered.text.contains("Query them with: charliebot memory query --topic demo-topic"));
  assert!(rendered.text.contains("memory:demo-topic/c=pointer -->"));
}

#[test]
fn an_outline_skips_front_matter_and_fenced_code_and_numbers_lines_from_one() {
  let text = "---\ntitle: x\n# not a heading\n---\n# Top\nbody\n```\n## inside fence\n```\n### Deep\n#### too deep\n";
  assert_eq!(render::outline_lines(text), ["L5: Top", "L10: Deep"]);
}

#[test]
fn an_outline_lists_at_most_thirty_headings() {
  let text: String = (1..=40).map(|n| format!("# Heading {n}\n")).collect();
  assert_eq!(render::outline_lines(&text).len(), OUTLINE_MAX_LINES);
}

fn timed(id: &str, kind: &str, time: &str) -> Value {
  json!({"id": id, "type": kind, "timestamp": time})
}

fn boundary(kind: &str) -> Value {
  timed("boundary", kind, "2026-12-14T10:00:00Z")
}

fn chat(values: &[Value]) -> Vec<ChatEvent> {
  values.iter().map(CompactValue::from_value).collect()
}

fn refs(events: &[ChatEvent]) -> Vec<&ChatEvent> {
  events.iter().collect()
}

fn ids(events: &[&ChatEvent]) -> Vec<String> {
  events
    .iter()
    .map(|event| event.get("id").and_then(CompactValue::as_str).unwrap_or_default().to_string())
    .collect()
}

#[test]
fn a_marker_line_reads_back_to_the_deliveries_it_wrote() {
  let delivered = vec![(DOC.to_string(), Form::Full), (MEMORY.to_string(), Form::Pointer)];
  let line = state::marker_line(&delivered).unwrap();
  assert_eq!(state::markers_in(&format!("prompt text\n{line}\nmore text")), delivered);
}

#[test]
fn a_key_that_would_break_the_marker_syntax_is_refused() {
  for key in ["a=b", "a,b", "a -->", " padded"] {
    let delivered = vec![(key.to_string(), Form::Full)];
    assert!(state::marker_line(&delivered).is_err(), "key {key:?} must be refused");
  }
}

#[test]
fn only_lines_matching_the_marker_grammar_are_deliveries() {
  let delivered = vec![(DOC.to_string(), Form::Full)];
  let marker = state::marker_line(&delivered).unwrap();
  // An inlined document can carry marker-like text: a bare opening, an unknown form, a pair without a form and an
  // indented copy. None of them is a delivery, and the exact marker line after them still is.
  let text = format!(
    "inlined body\n<!-- on-demand-context: broken -->\n<!-- on-demand-context: {DOC}=maybe -->\n\
     <!-- on-demand-context: {DOC} -->\n  {marker}\n{marker}\n"
  );
  assert_eq!(state::markers_in(&text), delivered);
}

#[test]
fn each_context_boundary_resets_the_window() {
  let mut system = boundary(SYSTEM);
  system["subtype"] = json!(COMPACT_BOUNDARY);
  let boundaries = [
    boundary(CONTEXT_COMPACTED),
    boundary(RESUME_CONTEXT_DROPPED),
    boundary(BACKEND_SWITCHED),
    boundary(QUOTA_FAILOVER),
    system,
  ];
  for reset in boundaries {
    let events = chat(&[
      timed("before", USER, "2026-12-14T09:00:00Z"),
      reset,
      timed("after", USER, "2026-12-14T11:00:00Z"),
    ]);
    let history = refs(&events);
    let window = window_over(&history, false, None, None, Vec::new()).unwrap();
    assert_eq!(ids(&window.events), ["after"]);
  }
}

#[test]
fn a_prompt_change_does_not_reset_the_window() {
  let events = chat(&[
    timed("before", USER, "2026-12-14T09:00:00Z"),
    timed("prompt", PROMPT_CHANGED, "2026-12-14T10:00:00Z"),
    timed("after", USER, "2026-12-14T11:00:00Z"),
  ]);
  let history = refs(&events);
  let window = window_over(&history, false, None, None, Vec::new()).unwrap();
  assert_eq!(ids(&window.events), ["before", "prompt", "after"]);
}

#[test]
fn the_later_of_the_boundary_and_the_native_start_sets_the_cutoff() {
  let events = chat(&[
    boundary(CONTEXT_COMPACTED),
    timed("between", USER, "2026-12-14T10:15:00Z"),
    timed("late", USER, "2026-12-14T11:00:00Z"),
  ]);
  let history = refs(&events);
  let started = UtcDateTime::parse("2026-12-14T10:30:00Z").unwrap();
  let window = window_over(&history, false, Some(started), None, Vec::new()).unwrap();
  assert_eq!(ids(&window.events), ["late"]);
}

#[test]
fn a_native_session_start_alone_sets_the_cutoff() {
  let events = chat(&[
    timed("early", USER, "2026-12-14T09:00:00Z"),
    timed("late", USER, "2026-12-14T11:00:00Z"),
  ]);
  let history = refs(&events);
  let started = UtcDateTime::parse("2026-12-14T10:30:00Z").unwrap();
  let window = window_over(&history, false, Some(started), None, Vec::new()).unwrap();
  assert_eq!(ids(&window.events), ["late"]);
}

#[test]
fn an_event_without_a_timestamp_stays_in_the_window() {
  let events =
    chat(&[json!({"id": "untimed", "type": USER}), timed("late", USER, "2026-12-14T11:00:00Z")]);
  let history = refs(&events);
  let started = UtcDateTime::parse("2026-12-14T10:30:00Z").unwrap();
  let window = window_over(&history, false, Some(started), None, Vec::new()).unwrap();
  assert_eq!(ids(&window.events), ["untimed", "late"]);
}

#[test]
fn a_boundary_without_a_timestamp_and_a_timestamp_that_does_not_parse_are_errors() {
  let untimed = chat(&[json!({"id": "b", "type": CONTEXT_COMPACTED})]);
  assert!(window_over(&refs(&untimed), false, None, None, Vec::new()).is_err());
  let malformed = chat(&[timed("bad", USER, "not a time")]);
  let started = UtcDateTime::parse("2026-12-14T10:30:00Z").unwrap();
  assert!(window_over(&refs(&malformed), false, Some(started), None, Vec::new()).is_err());
}

/// A manager run of the session `session`, started at `started` and ended at `ended` when it has ended.
fn manager_run(run_id: &str, started: &str, ended: Option<&str>) -> RunRecord {
  let mut run = test_fixtures::run_record("session", run_id, RunKind::ManagerTurn);
  run.started_at = Some(UtcDateTime::parse(started).unwrap());
  run.ended_at = ended.map(|time| UtcDateTime::parse(time).unwrap());
  run
}

fn run_ids(window: &Window<'_>) -> Vec<String> {
  window.runs.iter().map(|run| run.id.clone()).collect()
}

#[test]
fn a_first_turn_that_creates_the_native_session_stays_in_its_window_while_it_runs_and_after_it_ends()
 {
  // The turn starts at 10:00:00 and stamps the native session at 10:00:24, before it ends at 10:00:25.
  let stamp = UtcDateTime::parse("2026-12-14T10:00:24Z").unwrap();
  for ended in [None, Some("2026-12-14T10:00:25Z")] {
    let events = chat(&[timed("read", ASSISTANT, "2026-12-14T10:00:05Z")]);
    let history = refs(&events);
    let runs = vec![manager_run("turn-1", "2026-12-14T10:00:00Z", ended)];
    let window = window_over(&history, false, Some(stamp), None, runs).unwrap();
    assert_eq!(run_ids(&window), ["turn-1"]);
    assert_eq!(ids(&window.events), ["read"]);
  }
}

#[test]
fn a_first_turn_read_before_the_native_stamp_counts_in_the_window() {
  let stamp = UtcDateTime::parse("2026-12-14T10:00:24Z").unwrap();
  let mut read = assistant_with(json!([tool_block("Skill", json!({"skill": "global-skill"}))]));
  read["id"] = json!("read");
  read["timestamp"] = json!("2026-12-14T10:00:05Z");
  let events = chat(&[read]);
  let history = refs(&events);
  let runs = vec![manager_run("turn-1", "2026-12-14T10:00:00Z", None)];
  let window = window_over(&history, false, Some(stamp), None, runs).unwrap();
  assert_eq!(window_reads(&window), [ToolRead::Skill("global-skill".to_string())]);
}

#[test]
fn a_run_that_ended_before_the_native_start_is_outside_the_window() {
  let stamp = UtcDateTime::parse("2026-12-14T10:00:24Z").unwrap();
  let runs = vec![
    manager_run("old", "2026-12-14T09:00:00Z", Some("2026-12-14T09:00:05Z")),
    manager_run("new", "2026-12-14T10:00:00Z", Some("2026-12-14T10:00:25Z")),
  ];
  let window = window_over(&[], false, Some(stamp), None, runs).unwrap();
  assert_eq!(run_ids(&window), ["new"]);
}

#[test]
fn a_run_of_the_current_native_session_stays_in_the_window_when_it_ends_before_the_stamp() {
  // A turn resumed after a restart ends at 10:00:10, and its resumed result stamps the native session at 10:00:24.
  let stamp = UtcDateTime::parse("2026-12-14T10:00:24Z").unwrap();
  let mut resumed = manager_run("resumed", "2026-12-14T09:59:50Z", Some("2026-12-14T10:00:10Z"));
  resumed.native_session_id = Some("claude-current".to_string());
  let runs = vec![resumed];
  let window = window_over(&[], false, Some(stamp), Some("claude-current"), runs.clone()).unwrap();
  assert_eq!(run_ids(&window), ["resumed"]);
  let window = window_over(&[], false, Some(stamp), Some("claude-other"), runs).unwrap();
  assert!(run_ids(&window).is_empty());
}

#[test]
fn each_context_boundary_resets_the_runs_and_a_run_still_running_across_it_is_outside_the_window() {
  let mut system = boundary(SYSTEM);
  system["subtype"] = json!(COMPACT_BOUNDARY);
  let boundaries = [
    boundary(CONTEXT_COMPACTED),
    boundary(RESUME_CONTEXT_DROPPED),
    boundary(BACKEND_SWITCHED),
    boundary(QUOTA_FAILOVER),
    system,
  ];
  for reset in boundaries {
    // The boundary is at 10:00:00: the first run started before it and still runs, the second started after it.
    let events = chat(&[reset]);
    let history = refs(&events);
    let runs = vec![
      manager_run("across", "2026-12-14T09:59:00Z", None),
      manager_run("after", "2026-12-14T10:01:00Z", None),
    ];
    let window = window_over(&history, false, None, None, runs).unwrap();
    assert_eq!(run_ids(&window), ["after"]);
  }
}

fn assistant_with(blocks: Value) -> Value {
  json!({"type": ASSISTANT, "message": {"content": blocks}})
}

fn tool_block(name: &str, input: Value) -> Value {
  json!({"type": TOOL_USE, "name": name, "input": input})
}

#[test]
fn a_window_reads_come_from_its_assistant_events_only() {
  let call = tool_block("Skill", json!({"skill": "global-skill"}));
  let mut assistant = assistant_with(json!([call.clone()]));
  assistant["id"] = json!("a");
  assistant["timestamp"] = json!("2026-12-14T11:00:00Z");
  let user = json!({"id": "u", "type": USER, "timestamp": "2026-12-14T11:01:00Z", "message": {"content": [call]}});
  let events = chat(&[assistant, user]);
  let history = refs(&events);
  let window = window_over(&history, false, None, None, Vec::new()).unwrap();
  assert_eq!(window_reads(&window), [ToolRead::Skill("global-skill".to_string())]);
}

#[test]
fn a_skill_call_names_the_skill_from_its_first_non_empty_input() {
  let names = |input: Value| -> Vec<ToolUse> {
    read_events::tool_uses(&assistant_with(json!([tool_block("Skill", input)])))
  };
  assert_eq!(
    names(json!({"skill": "first", "skill_name": "second"})),
    [ToolUse::Skill("first".to_string())]
  );
  assert_eq!(
    names(json!({"skill": "", "skill_name": "second"})),
    [ToolUse::Skill("second".to_string())]
  );
  assert!(names(json!({"skill": ""})).is_empty());
}

#[test]
fn only_assistant_events_carry_tool_uses() {
  let user = json!({"type": USER, "message": {"content": [tool_block("Skill", json!({"skill": "global-skill"}))]}});
  assert!(read_events::tool_uses(&user).is_empty());
}

#[test]
fn a_read_of_an_existing_file_names_its_canonical_path_and_a_missing_one_names_nothing() {
  let dir = tempfile::tempdir().unwrap();
  let file = dir.path().join("notes.md");
  fs::write(&file, "# Notes\n").unwrap();
  let existing =
    assistant_with(json!([tool_block("Read", json!({"file_path": file.display().to_string()}))]));
  assert_eq!(read_events::reads(&existing), [ToolRead::File(fs::canonicalize(&file).unwrap())]);
  let missing = dir.path().join("absent.md");
  let absent = assistant_with(json!([tool_block(
    "Read",
    json!({"file_path": missing.display().to_string()})
  )]));
  assert!(read_events::reads(&absent).is_empty());
  // A relative path resolves against the parser's own working directory, which names no session file; this crate's
  // manifest exists there, so the path would resolve if relative paths were read.
  let relative = assistant_with(json!([tool_block("Read", json!({"file_path": "Cargo.toml"}))]));
  assert!(read_events::reads(&relative).is_empty());
}

#[test]
fn a_memory_query_names_its_topic_unless_it_is_index_only() {
  let shell = |command: &str| {
    read_events::reads(&assistant_with(json!([tool_block("Bash", json!({"command": command}))])))
  };
  let topic = [ToolRead::MemoryTopic("demo-topic".to_string())];
  assert_eq!(shell("charliebot memory query --topic demo-topic"), topic);
  assert_eq!(shell("charliebot memory query --topic=demo-topic"), topic);
  assert!(shell("charliebot memory query --index").is_empty());
  assert!(shell("charliebot memory query --topic demo-topic --index").is_empty());
}

#[test]
fn a_shell_read_names_the_existing_files_it_reads_after_a_cd() {
  let dir = tempfile::tempdir().unwrap();
  let notes = dir.path().join("notes");
  fs::create_dir_all(&notes).unwrap();
  fs::write(notes.join("sample.md"), "# Sample\n").unwrap();
  let canonical = fs::canonicalize(notes.join("sample.md")).unwrap();
  let after_cd = assistant_with(json!([tool_block(
    "Bash",
    json!({"command": format!("cd {} && cat sample.md", notes.display())})
  )]));
  assert_eq!(read_events::reads(&after_cd), [ToolRead::File(canonical)]);
  let unknown_cwd =
    assistant_with(json!([tool_block("Bash", json!({"command": "cat sample.md"}))]));
  assert!(read_events::reads(&unknown_cwd).is_empty());
}

fn fixture_catalog() -> Catalog {
  Catalog {
    items: vec![
      doc_item(DOC, "/synthetic/demo-repo/CLAUDE.md", "# Guide\n".to_string()),
      memory_item("demo-topic/alpha", "demo-topic", &["lantern"], "Lantern body.".to_string()),
      skill_item("synthetic-skill", "Skill body.".to_string()),
    ],
    repos: BTreeSet::from(["demo-repo".to_string()]),
    self_repo: None,
    topics: BTreeSet::from(["demo-topic".to_string()]),
  }
}

fn due_keys(catalog: &Catalog, recorded: &Recorded) -> Vec<String> {
  due_items(catalog, FIXTURE_SIGNALS, recorded).iter().map(|item| item.key.clone()).collect()
}

#[test]
fn a_source_nothing_delivered_is_due() {
  let catalog = fixture_catalog();
  let recorded = Recorded::default();
  assert_eq!(due_keys(&catalog, &recorded), [DOC, MEMORY, SKILL]);
}

#[test]
fn a_full_delivery_is_not_due() {
  let catalog = fixture_catalog();
  let mut recorded = Recorded::default();
  record(&mut recorded.forms, DOC.to_string(), Form::Full);
  assert_eq!(due_keys(&catalog, &recorded), [MEMORY, SKILL]);
}

#[test]
fn a_pointer_delivery_is_not_due() {
  let catalog = fixture_catalog();
  let mut recorded = Recorded::default();
  record(&mut recorded.forms, MEMORY.to_string(), Form::Pointer);
  assert_eq!(due_keys(&catalog, &recorded), [DOC, SKILL]);
}

#[test]
fn a_tool_read_opens_the_source_it_names_and_a_read_source_is_not_due() {
  let catalog = fixture_catalog();
  let reads = [
    ToolRead::File(PathBuf::from("/synthetic/demo-repo/CLAUDE.md")),
    ToolRead::MemoryTopic("demo-topic".to_string()),
  ];
  assert_eq!(read_indices(&catalog, &reads), BTreeSet::from([0, 1]));
  let recorded = Recorded {
    forms: BTreeMap::new(),
    read: read_indices(&catalog, &[ToolRead::Skill("synthetic-skill".to_string())]),
  };
  assert_eq!(due_keys(&catalog, &recorded), [DOC, MEMORY]);
  let one_entry = [ToolRead::MemoryTopic("demo-topic/alpha".to_string())];
  assert_eq!(read_indices(&catalog, &one_entry), BTreeSet::from([1]));
}

#[test]
fn a_full_delivery_outranks_a_pointer_for_the_same_source() {
  let mut forms = BTreeMap::new();
  record(&mut forms, DOC.to_string(), Form::Pointer);
  record(&mut forms, DOC.to_string(), Form::Full);
  assert_eq!(forms.get(DOC), Some(&Form::Full));
  record(&mut forms, DOC.to_string(), Form::Pointer);
  assert_eq!(forms.get(DOC), Some(&Form::Full));
}

#[test]
fn writing_genres_are_delivered_and_recorded_independently() {
  let tree = Tree::new();
  let style = tree.checkout.join("skills/writing-style");
  write(&style.join("SKILL.md"), "# Genres");
  let path = tree.checkout.join(crate::model_text::FILE);
  write(&path, "# Model");
  write(&style.join("genres/explaining.md"), "# Explanation");
  let catalog = tree.catalog(&[]);
  let read = read_indices(&catalog, &[ToolRead::Skill("writing-style".into())]);
  let mut recorded = Recorded { read, ..Default::default() };
  for signal in [
    "edit prompts/example.md",
    "skills/example/SKILL.md",
    "revise rules",
    "AGENTS.md",
    "memory/entries/topic/test.md",
  ] {
    let due = due_items(&catalog, signal, &recorded);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].key, catalog::MODEL_TEXT);
  }
  assert!(due_items(&catalog, "edit src/main.rs", &recorded).is_empty());
  let signal = "edit prompts/example.md";
  let due = due_items(&catalog, signal, &recorded);
  let block = render::render(&due, &matcher::words_of(signal)).unwrap();
  recorded.forms = state::markers_in(&block.marker).into_iter().collect();
  assert!(due_items(&catalog, signal, &recorded).is_empty());
  recorded.forms.clear();
  recorded.read = read_indices(&catalog, &[ToolRead::File(path.canonicalize().unwrap())]);
  assert!(due_items(&catalog, signal, &recorded).is_empty());
  let due = due_items(&catalog, "write HTML", &recorded);
  assert_eq!(due[0].key, "skill:writing-style/explaining");
}
