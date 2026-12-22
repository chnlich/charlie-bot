use crate::hooks::FeatureContext;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::http::header;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{Request, StatusCode};
use minijinja::Value;
use serde_json::json;
use sha1::{Digest, Sha1};

use charliebot_compat::compression::{CompressedEncoding, coded_body_tag};

use super::{
  STATIC_TAIL_CLOSE, STATIC_TAIL_PREFIX, Templating, collect_html_names, substitute_placeholders,
};
use crate::hooks::{HookError, RuntimeHooks};
use crate::icons::write_minimal_icon_tree;
use crate::pages::{package_static_directory, package_templates_directory};
use crate::test_home::features_over;

/// A temporary template root that carries the icon tree every page render loads.
fn template_root() -> tempfile::TempDir {
  let root = tempfile::tempdir().unwrap();
  write_minimal_icon_tree(root.path());
  root
}

fn notes_label(_features: &FeatureContext) -> Result<Value, String> {
  Ok(Value::from("synthetic-label"))
}

fn register_notes(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.template_global("notes_label", notes_label)
}

static GLOBAL_EVALUATIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn counted_label(_features: &FeatureContext) -> Result<Value, String> {
  Ok(Value::from(GLOBAL_EVALUATIONS.fetch_add(1, Ordering::SeqCst)))
}

fn register_counted(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.template_global_stable("counted_label", counted_label)
}

static LIVE_EVALUATIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn live_label(_features: &FeatureContext) -> Result<Value, String> {
  Ok(Value::from(LIVE_EVALUATIONS.fetch_add(1, Ordering::SeqCst)))
}

fn register_live(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.template_global("live_label", live_label)
}

#[tokio::test]
async fn render_page_renders_a_package_template_with_request_and_a_global() {
  let root = template_root();
  let templates = package_templates_directory(root.path(), "features.notes");
  fs::create_dir_all(&templates).unwrap();
  fs::write(
    templates.join("notes.html"),
    "{{ notes_label() }} {{ request.method }} {{ request.path }}?{{ request.query }}",
  )
  .unwrap();
  let mut registry = RuntimeHooks::new();
  register_notes(&mut registry).unwrap();
  registry.add_page_package("features.notes").unwrap();
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(registry));
  let templating = Templating::new(root.path(), root.path(), features.hooks.page_packages(), None);
  let (parts, _) =
    Request::builder().method("GET").uri("/notes?page=2").body(()).unwrap().into_parts();
  let response = templating.render_page(&features, "notes.html", &json!({}), &parts).unwrap();

  assert_eq!(response.status(), StatusCode::OK);
  assert_eq!(response.headers()[CONTENT_TYPE], "text/html; charset=utf-8");
  assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
  let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
  assert_eq!(body, "synthetic-label GET /notes?page=2");
}

/// A substitution writes the text where the page carries the placeholder. An absent placeholder fails the
/// render instead of serving the page with the placeholder in place of its text.
#[tokio::test]
async fn render_page_substitutes_a_placeholder_and_refuses_a_page_without_it() {
  let root = template_root();
  let templates = package_templates_directory(root.path(), "features.notes");
  fs::create_dir_all(&templates).unwrap();
  fs::write(templates.join("splice.html"), "const DATA = {{ payload|safe }};").unwrap();
  let mut registry = RuntimeHooks::new();
  register_notes(&mut registry).unwrap();
  registry.add_page_package("features.notes").unwrap();
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(registry));
  let templating = Templating::new(root.path(), root.path(), features.hooks.page_packages(), None);
  let (parts, _) = Request::builder().method("GET").uri("/splice").body(()).unwrap().into_parts();
  let context = json!({"payload": "PLACEHOLDER"});

  let response = templating
    .render_page_with_substitutions(
      &features,
      "splice.html",
      &context,
      &parts,
      &[("PLACEHOLDER", "[{\"name\": \"Synthetic\"}]")],
    )
    .unwrap();
  let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
  assert_eq!(body, "const DATA = [{\"name\": \"Synthetic\"}];");

  let error = templating
    .render_page_with_substitutions(&features, "splice.html", &context, &parts, &[("ABSENT", "[]")])
    .unwrap_err();
  assert_eq!(error.kind(), "TemplateError");
}

/// A page writes `static_page_tail` where its scripts stand, and the render puts the tail's stripped markup there.
/// The sentinel never reaches the page, and a tail that names no marker leaves a page without one as it was.
#[tokio::test]
async fn render_page_puts_a_static_tail_where_the_page_names_it() {
  let root = template_root();
  let templates = package_templates_directory(root.path(), "features.notes");
  fs::create_dir_all(templates.join("partials")).unwrap();
  fs::write(
    templates.join("partials/tail.html"),
    "<!-- tail -->\n<script>const tail = 1;</script>",
  )
  .unwrap();
  fs::write(
    templates.join("page.html"),
    "<p>head</p>\n{{ static_page_tail('partials/tail.html') }}\n<p>foot</p>",
  )
  .unwrap();
  fs::write(templates.join("plain.html"), "<p>no tail</p>").unwrap();
  let mut registry = RuntimeHooks::new();
  register_notes(&mut registry).unwrap();
  registry.add_page_package("features.notes").unwrap();
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(registry));
  let templating = Templating::new(root.path(), root.path(), features.hooks.page_packages(), None);
  let (parts, _) = Request::builder().method("GET").uri("/page").body(()).unwrap().into_parts();

  let html = templating.render_page_template(&features, "page.html", &json!({}), &parts).unwrap();
  assert_eq!(html.as_str(), "<p>head</p>\n\n<script>const tail = 1;</script>\n<p>foot</p>");
  assert!(!html.contains(STATIC_TAIL_CLOSE), "the page carries no sentinel");

  let plain = templating.render_page_template(&features, "plain.html", &json!({}), &parts).unwrap();
  assert_eq!(plain.as_str(), "<p>no tail</p>");
}

static TAIL_VALUE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn tail_value(_features: &FeatureContext) -> Result<Value, String> {
  Ok(Value::from(TAIL_VALUE.load(Ordering::SeqCst)))
}

/// A static tail reads the template globals: an unchanged set reuses the kept tail, and a moved value reaches the tail
/// at the same watch revision.
#[test]
fn a_static_tail_follows_the_template_globals() {
  let root = template_root();
  let templates = package_templates_directory(root.path(), "features.notes");
  fs::create_dir_all(templates.join("partials")).unwrap();
  fs::write(templates.join("partials/tail.html"), "{{ tail_value() }}").unwrap();
  fs::write(templates.join("page.html"), "{{ n }}:{{ static_page_tail('partials/tail.html') }}")
    .unwrap();
  let mut registry = RuntimeHooks::new();
  registry.template_global("tail_value", tail_value).unwrap();
  registry.add_page_package("features.notes").unwrap();
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(registry));
  let templating = Templating::new(root.path(), root.path(), features.hooks.page_packages(), None);
  let (parts, _) = Request::builder().method("GET").uri("/page").body(()).unwrap().into_parts();
  let render = |n: u32| {
    templating.render_page_template(&features, "page.html", &json!({ "n": n }), &parts).unwrap()
  };

  let kept_tail = || {
    let cache = templating.render_cache.lock().unwrap();
    let tails = cache.as_ref().unwrap().static_tails.lock().unwrap();
    Arc::clone(&tails["partials/tail.html"])
  };

  let revision = templating.revision();
  assert_eq!(render(1).as_str(), "1:0");
  let first = kept_tail();
  assert_eq!(render(2).as_str(), "2:0");
  assert!(Arc::ptr_eq(&first, &kept_tail()), "unchanged globals reuse the kept tail");
  TAIL_VALUE.store(7, Ordering::SeqCst);
  assert_eq!(render(1).as_str(), "1:7");
  assert_eq!(templating.revision(), revision, "no tree moved");
}

/// Page text that spells a marker without the environment's nonce is text, not a tail: a session name reaches the
/// page, and it may carry the marker's characters.
#[tokio::test]
async fn render_page_leaves_text_that_spells_a_marker_alone() {
  let root = template_root();
  let templates = package_templates_directory(root.path(), "features.notes");
  fs::create_dir_all(templates.join("partials")).unwrap();
  fs::write(templates.join("partials/tail.html"), "<script>const tail = 1;</script>").unwrap();
  fs::write(
    templates.join("page.html"),
    "{{ name }}\n{{ static_page_tail('partials/tail.html') }}",
  )
  .unwrap();
  let mut registry = RuntimeHooks::new();
  register_notes(&mut registry).unwrap();
  registry.add_page_package("features.notes").unwrap();
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(registry));
  let templating = Templating::new(root.path(), root.path(), features.hooks.page_packages(), None);
  let (parts, _) = Request::builder().method("GET").uri("/page").body(()).unwrap().into_parts();
  let forged = format!("{STATIC_TAIL_PREFIX}partials/tail.html{STATIC_TAIL_CLOSE}");

  let html = templating
    .render_page_template(&features, "page.html", &json!({"name": forged}), &parts)
    .unwrap();
  assert_eq!(html.as_str(), format!("{forged}\n<script>const tail = 1;</script>"));
}

/// One pass writes every occurrence of every pair's text, and an absent placeholder still fails the render.
#[test]
fn substitute_placeholders_writes_every_occurrence_in_one_pass() {
  let html = "<a>\u{1}one\u{1}</a><b>\u{2}two\u{2}</b><c>\u{1}one\u{1}</c>".to_string();
  let written =
    substitute_placeholders("page", html, &[("\u{1}one\u{1}", "1"), ("\u{2}two\u{2}", "2")])
      .unwrap();
  assert_eq!(written, "<a>1</a><b>2</b><c>1</c>");

  let error = substitute_placeholders("page", "<p>none</p>".to_string(), &[("\u{1}one\u{1}", "1")])
    .unwrap_err();
  assert_eq!(error.kind(), "TemplateError");
  assert!(error.to_string().contains("does not carry the placeholder"));
}

/// A page that links a stylesheet from the served static tree renders that file inline at the link's place. A
/// remote sheet, a tag that states a media query and a URL the loader does not hold keep their link.
#[tokio::test]
async fn a_local_stylesheet_link_renders_inline() {
  let root = template_root();
  let templates = root.path().join("web").join("templates");
  let css = root.path().join("web").join("static").join("css");
  fs::create_dir_all(&templates).unwrap();
  fs::create_dir_all(&css).unwrap();
  fs::write(css.join("page.css"), ".chat{display:flex}").unwrap();
  fs::write(
    templates.join("linked.html"),
    concat!(
      "<link rel=\"stylesheet\" href=\"/static/css/page.css?v=1\">\n",
      "<link rel=\"stylesheet\" href=\"https://cdn.example.com/x.css\">\n",
      "<link rel=\"stylesheet\" media=\"print\" href=\"/static/css/page.css\">\n",
      "<link rel=\"stylesheet\" href=\"/static/css/absent.css\">",
    ),
  )
  .unwrap();
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(RuntimeHooks::new()));
  let templating = Templating::new(root.path(), root.path(), &[], None);
  let (parts, _) = Request::builder().method("GET").uri("/linked").body(()).unwrap().into_parts();

  let response = templating.render_page(&features, "linked.html", &json!({}), &parts).unwrap();
  let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
  assert_eq!(
    body,
    concat!(
      "<style>.chat{display:flex}</style>\n",
      "<link rel=\"stylesheet\" href=\"https://cdn.example.com/x.css\">\n",
      "<link rel=\"stylesheet\" media=\"print\" href=\"/static/css/page.css\">\n",
      "<link rel=\"stylesheet\" href=\"/static/css/absent.css\">",
    )
  );
}

/// A page that inlines a script or a stylesheet carries the file's bytes as they stand. Without the build's table, the
/// engine serves each `.js` include unchanged, and a stylesheet is never rewritten.
#[tokio::test]
async fn an_inlined_script_or_stylesheet_is_served_as_its_source_stands() {
  let root = template_root();
  let templates = root.path().join("web").join("templates");
  let scripts = root.path().join("web").join("static").join("js");
  let styles = root.path().join("web").join("static").join("css");
  fs::create_dir_all(&templates).unwrap();
  fs::create_dir_all(&scripts).unwrap();
  fs::create_dir_all(&styles).unwrap();
  fs::write(scripts.join("page.js"), "// a note\n  let url = 'https://example.com'; // gone")
    .unwrap();
  fs::write(styles.join("page.css"), "/* a note */\n.chat{display:flex}").unwrap();
  fs::write(
    templates.join("scripted.html"),
    "<script>{% include 'js/page.js' %}</script><style>{% include 'css/page.css' %}</style>",
  )
  .unwrap();
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(RuntimeHooks::new()));
  // The page's `page.js` is not a table name, so this test serves the engine without a table, the source as it stands.
  let mut templating = Templating::new(root.path(), root.path(), &[], None);
  templating.minify_inline_js = None;
  let (parts, _) = Request::builder().method("GET").uri("/scripted").body(()).unwrap().into_parts();

  let response = templating.render_page(&features, "scripted.html", &json!({}), &parts).unwrap();
  let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
  assert_eq!(
    body,
    concat!(
      "<script>// a note\n  let url = 'https://example.com'; // gone</script>",
      "<style>/* a note */\n.chat{display:flex}</style>",
    )
  );
}

/// A repeat render answers from the compiled environment, and a template edited on disk moves the source list so
/// the next render compiles the new bytes.
#[tokio::test]
async fn a_repeat_render_reuses_the_environment_and_an_edit_takes_effect() {
  let root = template_root();
  let templates = package_templates_directory(root.path(), "features.notes");
  fs::create_dir_all(&templates).unwrap();
  fs::write(templates.join("repeat.html"), "{{ notes_label() }} one").unwrap();
  let mut registry = RuntimeHooks::new();
  register_notes(&mut registry).unwrap();
  registry.add_page_package("features.notes").unwrap();
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(registry));
  let templating = Templating::new(root.path(), root.path(), features.hooks.page_packages(), None);
  let (parts, _) = Request::builder().method("GET").uri("/repeat").body(()).unwrap().into_parts();

  async fn render(templating: &Templating, features: &FeatureContext, parts: &Parts) -> String {
    let response = templating.render_page(features, "repeat.html", &json!({}), parts).unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(body.to_vec()).unwrap()
  }

  assert_eq!(render(&templating, &features, &parts).await, "synthetic-label one");
  assert_eq!(render(&templating, &features, &parts).await, "synthetic-label one");
  fs::write(templates.join("repeat.html"), "{{ notes_label() }} two, longer").unwrap();
  assert_eq!(render(&templating, &features, &parts).await, "synthetic-label two, longer");
}

/// A stable global reads only the config and the credentials, so the engine evaluates it once per config version.
/// A repeat render of the same page serves the text and the globals the last render built; a config change
/// evaluates the globals again.
#[tokio::test]
async fn a_stable_template_global_is_evaluated_once_per_config_version() {
  let root = template_root();
  let templates = package_templates_directory(root.path(), "features.notes");
  fs::create_dir_all(&templates).unwrap();
  fs::write(templates.join("counted.html"), "{{ counted_label() }}").unwrap();
  let mut registry = RuntimeHooks::new();
  register_counted(&mut registry).unwrap();
  registry.add_page_package("features.notes").unwrap();
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(registry));
  let templating = Templating::new(root.path(), root.path(), features.hooks.page_packages(), None);
  let (parts, _) = Request::builder().method("GET").uri("/counted").body(()).unwrap().into_parts();
  let base = GLOBAL_EVALUATIONS.load(Ordering::SeqCst);

  let first =
    templating.render_page_template(&features, "counted.html", &json!({}), &parts).unwrap();
  let again =
    templating.render_page_template(&features, "counted.html", &json!({}), &parts).unwrap();
  assert_eq!(first.as_str(), base.to_string());
  assert!(Arc::ptr_eq(&first, &again), "the repeat serves the text the last render built");
  assert_eq!(GLOBAL_EVALUATIONS.load(Ordering::SeqCst) - base, 1, "the repeat reused the globals");

  fs::write(home.path().join("config.yaml"), "{}\n").unwrap();
  let moved =
    templating.render_page_template(&features, "counted.html", &json!({}), &parts).unwrap();
  assert_eq!(moved.as_str(), (base + 1).to_string(), "a moved config evaluates the globals again");
  assert_eq!(GLOBAL_EVALUATIONS.load(Ordering::SeqCst) - base, 2);
}

/// A reader who moves between two pages and comes back is served the render it leaves, because one page's render
/// no longer displaces the other's.
#[test]
fn a_page_rendered_before_another_is_still_served_from_the_memo() {
  let root = template_root();
  let templates = package_templates_directory(root.path(), "features.notes");
  fs::create_dir_all(&templates).unwrap();
  fs::write(templates.join("both.html"), "{{ name }}").unwrap();
  let mut registry = RuntimeHooks::new();
  register_notes(&mut registry).unwrap();
  registry.add_page_package("features.notes").unwrap();
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(registry));
  let templating = Templating::new(root.path(), root.path(), features.hooks.page_packages(), None);
  let (parts, _) = Request::builder().method("GET").uri("/both").body(()).unwrap().into_parts();

  let first_a =
    templating.render_page_template(&features, "both.html", &json!({"name": "a"}), &parts).unwrap();
  let first_b =
    templating.render_page_template(&features, "both.html", &json!({"name": "b"}), &parts).unwrap();
  let again_a =
    templating.render_page_template(&features, "both.html", &json!({"name": "a"}), &parts).unwrap();
  assert_eq!(first_a.as_str(), "a");
  assert_eq!(first_b.as_str(), "b");
  assert!(Arc::ptr_eq(&first_a, &again_a), "the page rendered before another one is still kept");
}

/// A live global may read state the config does not carry, so the engine evaluates it at every render.
#[tokio::test]
async fn a_live_template_global_is_evaluated_at_every_render() {
  let root = template_root();
  let templates = package_templates_directory(root.path(), "features.notes");
  fs::create_dir_all(&templates).unwrap();
  fs::write(templates.join("live.html"), "{{ live_label() }}").unwrap();
  let mut registry = RuntimeHooks::new();
  register_live(&mut registry).unwrap();
  registry.add_page_package("features.notes").unwrap();
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(registry));
  let templating = Templating::new(root.path(), root.path(), features.hooks.page_packages(), None);
  let (parts, _) = Request::builder().method("GET").uri("/live").body(()).unwrap().into_parts();
  let base = LIVE_EVALUATIONS.load(Ordering::SeqCst);

  let first = templating.render_page_template(&features, "live.html", &json!({}), &parts).unwrap();
  let second = templating.render_page_template(&features, "live.html", &json!({}), &parts).unwrap();
  assert_eq!(first.as_str(), base.to_string());
  assert_eq!(
    second.as_str(),
    (base + 1).to_string(),
    "the repeat rendered the freshly evaluated value"
  );
  assert_eq!(LIVE_EVALUATIONS.load(Ordering::SeqCst) - base, 2);
}

/// A page body at or above the transport's minimum travels compressed when the client asked for gzip. The next
/// request of that body reuses the compressed bytes instead of deflating it again.
#[tokio::test]
async fn a_gzip_page_request_reuses_the_compressed_body_it_kept() {
  let root = template_root();
  let templates = package_templates_directory(root.path(), "features.notes");
  fs::create_dir_all(&templates).unwrap();
  let page = "note ".repeat(400);
  fs::write(templates.join("bulk.html"), &page).unwrap();
  let mut registry = RuntimeHooks::new();
  register_notes(&mut registry).unwrap();
  registry.add_page_package("features.notes").unwrap();
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(registry));
  let templating = Templating::new(root.path(), root.path(), features.hooks.page_packages(), None);
  let parts = |encoding: Option<&str>| {
    let builder = Request::builder().method("GET").uri("/bulk");
    let builder = match encoding {
      Some(encoding) => builder.header(header::ACCEPT_ENCODING, encoding),
      None => builder,
    };
    builder.body(()).unwrap().into_parts().0
  };

  let first =
    templating.render_page(&features, "bulk.html", &json!({}), &parts(Some("gzip"))).unwrap();
  assert_eq!(first.headers()[header::CONTENT_ENCODING], "gzip");
  assert_eq!(first.headers()[header::VARY], "Accept-Encoding");
  let gzip_tag = coded_body_tag(page.as_bytes(), CompressedEncoding::Gzip);
  assert_eq!(
    first.headers()[header::ETAG].to_str().unwrap(),
    gzip_tag,
    "the gzip page names its identity tag with gzip"
  );
  let length: usize = first.headers()[header::CONTENT_LENGTH].to_str().unwrap().parse().unwrap();
  let first_body = axum::body::to_bytes(first.into_body(), usize::MAX).await.unwrap();
  assert_eq!(first_body.len(), length);
  assert!(first_body.len() < page.len(), "the compressed page is the shorter body");

  let second =
    templating.render_page(&features, "bulk.html", &json!({}), &parts(Some("gzip"))).unwrap();
  let second_body = axum::body::to_bytes(second.into_body(), usize::MAX).await.unwrap();
  assert_eq!(second_body, first_body);
  assert_eq!(templating.page_forms.lock().unwrap().len(), 1, "the repeat served the body it kept");

  let zstd =
    templating.render_page(&features, "bulk.html", &json!({}), &parts(Some("gzip, zstd"))).unwrap();
  assert_eq!(zstd.headers()[header::CONTENT_ENCODING], "zstd");
  assert_eq!(zstd.headers()[header::VARY], "Accept-Encoding");
  let zstd_tag = coded_body_tag(page.as_bytes(), CompressedEncoding::Zstd);
  assert_eq!(
    zstd.headers()[header::ETAG].to_str().unwrap(),
    zstd_tag,
    "the zstd page names its identity tag with zstd"
  );
  let zstd_body = axum::body::to_bytes(zstd.into_body(), usize::MAX).await.unwrap();
  assert!(zstd_body.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]), "zstd response carries a zstd frame");
  assert!(zstd_body.len() < page.len(), "the zstd page is shorter than identity");
  let zstd_repeat =
    templating.render_page(&features, "bulk.html", &json!({}), &parts(Some("gzip, zstd"))).unwrap();
  let zstd_repeat_body = axum::body::to_bytes(zstd_repeat.into_body(), usize::MAX).await.unwrap();
  assert_eq!(zstd_repeat_body, zstd_body);
  assert_eq!(
    templating.page_forms.lock().unwrap().len(),
    2,
    "zstd keeps its own form beside the gzip one"
  );

  let plain = templating.render_page(&features, "bulk.html", &json!({}), &parts(None)).unwrap();
  assert!(plain.headers().get(header::CONTENT_ENCODING).is_none());
  let plain_body = axum::body::to_bytes(plain.into_body(), usize::MAX).await.unwrap();
  assert_eq!(plain_body, page.as_bytes());
}

/// A page part's list is resolved once per compiled environment. A part added on disk is a new template source,
/// so the next render rebuilds the environment and includes the part.
#[tokio::test]
async fn a_page_part_added_on_disk_reaches_the_next_render() {
  let root = template_root();
  let templates = package_templates_directory(root.path(), "features.notes");
  fs::create_dir_all(templates.join("notes")).unwrap();
  fs::write(
    templates.join("parts.html"),
    "{% for part in page_parts('head') %}{% include part %}{% endfor %}",
  )
  .unwrap();
  let mut registry = RuntimeHooks::new();
  register_notes(&mut registry).unwrap();
  registry.add_page_package("features.notes").unwrap();
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(registry));
  let templating = Templating::new(root.path(), root.path(), features.hooks.page_packages(), None);
  let (parts, _) = Request::builder().method("GET").uri("/parts").body(()).unwrap().into_parts();

  async fn render(templating: &Templating, features: &FeatureContext, parts: &Parts) -> String {
    let response = templating.render_page(features, "parts.html", &json!({}), parts).unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(body.to_vec()).unwrap()
  }

  assert_eq!(render(&templating, &features, &parts).await, "");
  fs::write(templates.join("notes").join("page_head.html"), "note-part").unwrap();
  assert_eq!(render(&templating, &features, &parts).await, "note-part");
}

#[test]
#[ignore = "integration"]
fn asset_digest_hashes_each_static_file_by_url_path_in_path_order() {
  let root = tempfile::tempdir().unwrap();
  let static_root = root.path().join("web").join("static");
  fs::create_dir_all(static_root.join("sub")).unwrap();
  fs::write(static_root.join(".gitignore"), "excluded.js\n").unwrap();
  fs::write(static_root.join(".hidden.js"), "hidden").unwrap();
  fs::write(static_root.join("a.js"), "alpha").unwrap();
  fs::write(static_root.join("excluded.js"), "excluded").unwrap();
  fs::write(static_root.join("sub").join("b.css"), "beta").unwrap();
  std::os::unix::fs::symlink(static_root.join("sub"), static_root.join("linked")).unwrap();
  std::os::unix::fs::symlink(static_root.join("missing"), static_root.join("dangling")).unwrap();
  let package_static = package_static_directory(root.path(), "features.notes");
  fs::create_dir_all(&package_static).unwrap();
  fs::write(package_static.join("x.txt"), "gamma").unwrap();
  let templating = Templating::new(root.path(), root.path(), &["features.notes"], None);
  // Each file contributes its URL path and its content's sha1, in path order; a dangling link contributes nothing
  // and a symlinked directory's files count under the link's name. Hidden and git-ignored files still count.
  let mut combined = Sha1::new();
  for (rel, content) in [
    (".gitignore", "excluded.js\n"),
    (".hidden.js", "hidden"),
    ("a.js", "alpha"),
    ("excluded.js", "excluded"),
    ("features/notes/x.txt", "gamma"),
    ("linked/b.css", "beta"),
    ("sub/b.css", "beta"),
  ] {
    combined.update(rel.as_bytes());
    combined.update(b"\0");
    combined.update(Sha1::digest(content));
  }
  let expected: String =
    combined.finalize()[..6].iter().map(|byte| format!("{byte:02x}")).collect();
  let version = templating.static_asset_version().unwrap();
  assert_eq!(version.rsplit_once('-').unwrap().1, expected);

  // A file written after the first digest moves the version, so the next render sees a static edit.
  fs::write(static_root.join("later.js"), "delta").unwrap();
  let changed = templating.static_asset_version().unwrap();
  assert_ne!(changed.rsplit_once('-').unwrap().1, expected);
}

#[test]
fn html_names_match_rglob_and_do_not_enter_symlinked_directories() {
  let root = tempfile::tempdir().unwrap();
  let pages = root.path().join("templates");
  fs::create_dir_all(pages.join("nested")).unwrap();
  fs::write(pages.join(".gitignore"), "*.html\n").unwrap();
  fs::create_dir(pages.join("dir.html")).unwrap();
  fs::write(pages.join(".hidden.html"), "").unwrap();
  fs::write(pages.join("index.html"), "").unwrap();
  fs::write(pages.join("ignored.html"), "").unwrap();
  fs::write(pages.join("nested").join("deep.html"), "").unwrap();
  fs::write(pages.join("notes.txt"), "").unwrap();
  std::os::unix::fs::symlink(pages.join("nested"), pages.join("linked")).unwrap();
  let mut names = Vec::new();
  collect_html_names(&pages, &mut names);
  names.sort();
  assert_eq!(names, [".hidden.html", "dir.html", "ignored.html", "index.html", "nested/deep.html"]);
}

#[test]
fn icon_template_globals_use_static_files_and_reload_after_an_icon_edit() {
  let root = tempfile::tempdir().unwrap();
  let templates = root.path().join("web").join("templates");
  let icons = root.path().join("web").join("static").join("icons");
  let lucide = icons.join("lucide");
  fs::create_dir_all(&templates).unwrap();
  fs::create_dir_all(&lucide).unwrap();
  fs::write(
    templates.join("icons.html"),
    "{{ icon('close', 8, 'custom', 'data-test=\"yes\"') }}{{ icon_script() }}",
  )
  .unwrap();
  fs::write(templates.join("icons-subset.html"), "{{ icon_script(['close']) }}").unwrap();
  fs::write(icons.join("LICENSE"), "ISC\n").unwrap();
  fs::write(icons.join("icons.json"), r#"{"close":{"lucide":"x"},"open":{"lucide":"plus"}}"#)
    .unwrap();
  fs::write(
    lucide.join("x.svg"),
    "<!-- @license lucide-static v1.76.0 - ISC -->\n<svg viewBox=\"0 0 24 24\"><path d=\"M1 2\"/></svg>\n",
  )
  .unwrap();
  fs::write(
    lucide.join("plus.svg"),
    "<!-- @license lucide-static v1.76.0 - ISC -->\n<svg viewBox=\"0 0 24 24\"><path d=\"M5 6\"/></svg>\n",
  )
  .unwrap();

  let templating = Templating::new(root.path(), root.path(), &[], None);
  let first_revision = templating.watch.revision();
  let first = templating.render("icons.html", &json!({}), Vec::new(), first_revision).unwrap();
  assert!(first.contains("class=\"cb-icon custom\" width=\"8\" height=\"8\""));
  assert!(first.contains("stroke-width=\"3\""));
  assert!(first.contains("data-test=\"yes\""));
  assert!(first.contains("window.CB_ICON_TABLE ="));
  assert!(first.contains("\"open\":"));
  // A template that names its icons gets a table of those alone, so a page pays only for the icons its scripts use.
  let subset =
    templating.render("icons-subset.html", &json!({}), Vec::new(), first_revision).unwrap();
  assert!(subset.contains("\"close\":"));
  assert!(!subset.contains("\"open\":"));
  assert!(
    templating.icons().unwrap().svg("close", 12, "", "").unwrap().contains("stroke-width=\"2\"")
  );

  fs::write(
    lucide.join("x.svg"),
    "<!-- @license lucide-static v1.76.0 - ISC -->\n<svg viewBox=\"0 0 24 24\"><path d=\"M3 4\"/></svg>\n",
  )
  .unwrap();
  let changed_revision = templating.watch.revision();
  assert!(changed_revision > first_revision);
  let changed = templating.render("icons.html", &json!({}), Vec::new(), changed_revision).unwrap();
  assert!(changed.contains("<path d=\"M3 4\"/>"));
}
