//! The files under the frontend root that the server serves or renders. `pages` in `charliebot-services` builds the
//! directories from these names.

/// The frontend root under `repo_root`: the web app's own templates and static files sit below it.
pub const WEB_DIR_NAME: &str = "web";

/// The template directory of the web app and of each page package.
pub const TEMPLATES_DIR_NAME: &str = "templates";

/// The static file directory of the web app and of each page package.
pub const STATIC_DIR_NAME: &str = "static";

/// The first dotted part of each page package whose directory sits under the frontend root: `features.<name>` maps to
/// `web/features/<name>` and `backends.<name>` to `web/backends/<name>` (`pages::package_directory`).
pub const WEB_PACKAGE_KINDS: &[&str] = &["features", "backends"];

/// Whether a changed file, named by its path relative to the repository root with `/` separators, is one the server
/// serves or renders. Those are the files under the web app's `templates/` and `static/` (`pages::web_templates_directory`,
/// `pages::web_static_directory`) and under the `templates/` and `static/` of each page package
/// (`pages::package_templates_directory`, `pages::package_static_directory`), where a page package is one dotted part below its kind
/// in `WEB_PACKAGE_KINDS`. Any other path under the frontend root, such as a test, the package manifest or a package's
/// own script, is not served.
pub fn is_served_path(path: &str) -> bool {
  let Some(under_web) = path.strip_prefix(WEB_DIR_NAME).and_then(|rest| rest.strip_prefix('/'))
  else {
    return false;
  };
  let parts: Vec<&str> = under_web.split('/').collect();
  match parts.as_slice() {
    [dir, _, ..] if is_served_dir(dir) => true,
    [kind, _, dir, _, ..] => WEB_PACKAGE_KINDS.contains(kind) && is_served_dir(dir),
    _ => false,
  }
}

/// Whether a directory name is one the server serves files from: `templates` or `static`.
fn is_served_dir(name: &str) -> bool {
  name == TEMPLATES_DIR_NAME || name == STATIC_DIR_NAME
}
