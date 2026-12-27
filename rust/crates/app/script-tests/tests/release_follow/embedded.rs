//! The files outside rust/ that the release build embeds. `cargo build --release -p charliebot-server -p
//! charliebot-cli` (the release-build job of .github/workflows/ci.yml) compiles the lib, proc-macro and
//! build-script targets of their dependency closure and the two packages' binaries; a production
//! include_str!/include_bytes! in that code bakes a repository file into the binary, so a change to the file is a
//! change a release ships. The release_follow test every_embedded_file_is_shipped holds scripts/release-follow.sh's
//! EMBEDDED list complete against this scan.
//!
//! The scan walks each compiled target's module tree from its root, so a file only a #[cfg(test)] module reaches
//! never counts. An include_str!/include_bytes! whose argument is not one string literal (a concat! or an env!) is
//! not seen; the workspace has none in production code.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use syn::visit::Visit;
use syn::{
  Arm, Attribute, Expr, ExprLit, Field, FieldValue, ImplItem, Item, ItemMod, Lit, LitStr, Local,
  Macro, Meta, StmtMacro, TraitItem,
};

/// Sorted repo-relative paths of the files outside rust/ that the release build embeds.
pub fn embedded_outside_rust(repo: &Path) -> Vec<String> {
  let rust = repo.join("rust");
  let closure = closure_dirs(&rust);
  let mut scan = Scan { repo, embeds: BTreeSet::new(), seen: BTreeSet::new() };
  for root in target_roots(&rust, &closure) {
    scan.file(&root, true);
  }
  scan.embeds.into_iter().collect()
}

// ---- the release build's dependency closure ------------------------------------------------------------------------

/// The package directories `cargo build --release -p charliebot-server -p charliebot-cli` compiles, from
/// `cargo tree --edges normal,build`: dev-dependencies never reach the release binary. cargo tree reads the crate
/// sources, so it runs online: an integration shard runs a prebuilt test archive on a machine with no crates.
fn closure_dirs(rust: &Path) -> BTreeSet<PathBuf> {
  let output = Command::new("cargo")
    .args([
      "tree",
      "--locked",
      "--edges",
      "normal,build",
      "--prefix",
      "none",
      "-p",
      "charliebot-server",
      "-p",
      "charliebot-cli",
    ])
    .current_dir(rust)
    .output()
    .expect("cargo tree runs");
  assert!(
    output.status.success(),
    "cargo tree failed: {}",
    String::from_utf8_lossy(&output.stderr)
  );
  String::from_utf8(output.stdout)
    .expect("cargo tree output is UTF-8")
    .lines()
    .filter_map(|line| {
      let open = line.rfind('(')?;
      let close = line.rfind(')')?;
      (close > open).then(|| PathBuf::from(&line[open + 1..close]))
    })
    .collect()
}

/// The compiled source roots of the closure's packages, from `cargo metadata`: every lib, proc-macro and
/// build-script target, and the bins of the two release packages alone — a dependency's own bins are not built.
fn target_roots(rust: &Path, closure: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
  let output = Command::new("cargo")
    .args(["metadata", "--no-deps", "--offline", "--format-version", "1"])
    .current_dir(rust)
    .output()
    .expect("cargo metadata runs");
  assert!(
    output.status.success(),
    "cargo metadata failed: {}",
    String::from_utf8_lossy(&output.stderr)
  );
  let json: Value = serde_json::from_slice(&output.stdout).expect("cargo metadata output is JSON");
  let mut roots = Vec::new();
  for package in json["packages"].as_array().expect("cargo metadata holds packages") {
    let manifest = PathBuf::from(package["manifest_path"].as_str().expect("a manifest path"));
    if !closure.contains(manifest.parent().expect("a manifest directory")) {
      continue;
    }
    let name = package["name"].as_str().expect("a package name");
    let release_bin = name == "charliebot-server" || name == "charliebot-cli";
    for target in package["targets"].as_array().expect("package targets") {
      let kinds: Vec<&str> =
        target["kind"].as_array().expect("target kinds").iter().filter_map(Value::as_str).collect();
      let compiled = kinds.iter().any(|kind| {
        matches!(
          *kind,
          "lib" | "proc-macro" | "rlib" | "dylib" | "cdylib" | "staticlib" | "custom-build"
        )
      }) || (release_bin && kinds.contains(&"bin"));
      if compiled {
        roots.push(PathBuf::from(target["src_path"].as_str().expect("a target src_path")));
      }
    }
  }
  roots
}

// ---- the module walk -----------------------------------------------------------------------------------------------

struct Scan<'a> {
  repo: &'a Path,
  embeds: BTreeSet<String>,
  seen: BTreeSet<PathBuf>,
}

impl Scan<'_> {
  /// Reads one source file and scans its production items. `root` marks a crate root, whose modules live beside it;
  /// a module file's live under the directory `module_dir` names. The module walk follows the convention of
  /// crates/runtime/backend_check's internals.rs: `mod name;` resolves under the module directory, `#[path]` under
  /// the containing file's own directory, and an include path under the containing file's directory at any depth.
  fn file(&mut self, path: &Path, root: bool) {
    let path = normalize(path).expect("a source path stays inside its root");
    if !self.seen.insert(path.clone()) {
      return;
    }
    let source =
      fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let parsed =
      syn::parse_file(&source).unwrap_or_else(|e| panic!("cannot parse {}: {e}", path.display()));
    let file_dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let base = if root { file_dir.clone() } else { module_dir(&path) };
    self.items(&parsed.items, &base, &file_dir, &file_dir);
  }

  fn items(&mut self, items: &[Item], base: &Path, path_dir: &Path, file_dir: &Path) {
    for item in items {
      if is_cfg_test(item_attrs(item)) {
        continue;
      }
      match item {
        Item::Mod(module) => match &module.content {
          // An inline module's declarations resolve under its own name; its include paths stay this file's.
          Some((_, inner)) => {
            let inline = base.join(module.ident.to_string());
            self.items(inner, &inline, &inline, file_dir);
          }
          None => self.file_module(module, base, path_dir),
        },
        _ => {
          let mut collector =
            EmbedCollector { embeds: &mut self.embeds, repo: self.repo, file_dir };
          collector.visit_item(item);
        }
      }
    }
  }

  /// Follows one `mod name;` declaration to its file and scans it.
  fn file_module(&mut self, module: &ItemMod, base: &Path, path_dir: &Path) {
    let file = match path_attr(&module.attrs) {
      Some(path) => {
        normalize(&path_dir.join(path)).expect("a #[path] module stays inside its root")
      }
      None => {
        let name = module.ident.to_string();
        let flat = base.join(format!("{name}.rs"));
        let nested = base.join(&name).join("mod.rs");
        // rustc refuses the pair; either alone is the module's file.
        if flat.is_file() {
          flat
        } else if nested.is_file() {
          nested
        } else {
          return;
        }
      }
    };
    self.file(&file, false);
  }
}

/// The directory a module file's own `mod` declarations resolve against: beside a mod.rs, lib.rs or main.rs, and
/// under the file's name otherwise.
fn module_dir(file: &Path) -> PathBuf {
  let parent = file.parent().map(Path::to_path_buf).unwrap_or_default();
  match file.file_name().and_then(|name| name.to_str()) {
    Some("mod.rs" | "lib.rs" | "main.rs") => parent,
    _ => parent.join(file.file_stem().unwrap_or_default()),
  }
}

/// A repo-relative path with `.` and `..` folded, or None when `..` climbs past the root.
fn normalize(path: &Path) -> Option<PathBuf> {
  let mut out = PathBuf::new();
  for component in path.components() {
    match component {
      Component::CurDir => {}
      Component::ParentDir => {
        if !out.pop() {
          return None;
        }
      }
      other => out.push(other.as_os_str()),
    }
  }
  Some(out)
}

/// The repo-relative path of an embedded file outside rust/, or None for a path inside rust/ or outside the repo.
fn embedded_path(repo: &Path, file_dir: &Path, literal: &str) -> Option<String> {
  let joined = file_dir.join(literal);
  let normalized = normalize(&joined)?;
  let relative = normalized.strip_prefix(repo).ok()?;
  let text = relative.to_str()?;
  (!text.starts_with("rust/")).then(|| text.to_string())
}

// ---- the include collector ------------------------------------------------------------------------------------------

/// Collects the include_str!/include_bytes! literals of one production item, skipping #[cfg(test)] code the way
/// crates/app/structure's LiteralCollector does.
struct EmbedCollector<'a> {
  embeds: &'a mut BTreeSet<String>,
  repo: &'a Path,
  file_dir: &'a Path,
}

impl<'ast> Visit<'ast> for EmbedCollector<'_> {
  fn visit_item(&mut self, node: &'ast Item) {
    if !is_cfg_test(item_attrs(node)) {
      syn::visit::visit_item(self, node);
    }
  }

  fn visit_item_mod(&mut self, node: &'ast ItemMod) {
    if !is_cfg_test(&node.attrs) {
      syn::visit::visit_item_mod(self, node);
    }
  }

  fn visit_impl_item(&mut self, node: &'ast ImplItem) {
    if !is_cfg_test(impl_item_attrs(node)) {
      syn::visit::visit_impl_item(self, node);
    }
  }

  fn visit_trait_item(&mut self, node: &'ast TraitItem) {
    if !is_cfg_test(trait_item_attrs(node)) {
      syn::visit::visit_trait_item(self, node);
    }
  }

  fn visit_field(&mut self, node: &'ast Field) {
    if !is_cfg_test(&node.attrs) {
      syn::visit::visit_field(self, node);
    }
  }

  fn visit_field_value(&mut self, node: &'ast FieldValue) {
    if !is_cfg_test(&node.attrs) {
      syn::visit::visit_field_value(self, node);
    }
  }

  fn visit_arm(&mut self, node: &'ast Arm) {
    if !is_cfg_test(&node.attrs) {
      syn::visit::visit_arm(self, node);
    }
  }

  fn visit_local(&mut self, node: &'ast Local) {
    if !is_cfg_test(&node.attrs) {
      syn::visit::visit_local(self, node);
    }
  }

  fn visit_stmt_macro(&mut self, node: &'ast StmtMacro) {
    if !is_cfg_test(&node.attrs) {
      syn::visit::visit_stmt_macro(self, node);
    }
  }

  fn visit_macro(&mut self, node: &'ast Macro) {
    if node
      .path
      .segments
      .last()
      .is_some_and(|segment| segment.ident == "include_str" || segment.ident == "include_bytes")
      && let Ok(literal) = syn::parse2::<LitStr>(node.tokens.clone())
      && let Some(path) = embedded_path(self.repo, self.file_dir, &literal.value())
    {
      self.embeds.insert(path);
    }
    syn::visit::visit_macro(self, node);
  }
}

// ---- attributes -----------------------------------------------------------------------------------------------------

fn is_cfg_test(attrs: &[Attribute]) -> bool {
  attrs.iter().any(|attr| {
    attr.path().is_ident("cfg")
      && match &attr.meta {
        Meta::List(list) => list.tokens.to_string().replace(' ', "") == "test",
        Meta::Path(_) | Meta::NameValue(_) => false,
      }
  })
}

/// The `#[path = "..."]` string of a module declaration.
fn path_attr(attrs: &[Attribute]) -> Option<String> {
  for attr in attrs {
    if !attr.path().is_ident("path") {
      continue;
    }
    if let Meta::NameValue(name_value) = &attr.meta
      && let Expr::Lit(ExprLit { lit: Lit::Str(value), .. }) = &name_value.value
    {
      return Some(value.value());
    }
  }
  None
}

/// The attributes of an item, for the cfg(test) check. See crates/app/structure's item_attrs.
fn item_attrs(item: &Item) -> &[Attribute] {
  match item {
    Item::Const(node) => &node.attrs,
    Item::Enum(node) => &node.attrs,
    Item::ExternCrate(node) => &node.attrs,
    Item::Fn(node) => &node.attrs,
    Item::ForeignMod(node) => &node.attrs,
    Item::Impl(node) => &node.attrs,
    Item::Macro(node) => &node.attrs,
    Item::Mod(node) => &node.attrs,
    Item::Static(node) => &node.attrs,
    Item::Struct(node) => &node.attrs,
    Item::Trait(node) => &node.attrs,
    Item::TraitAlias(node) => &node.attrs,
    Item::Type(node) => &node.attrs,
    Item::Union(node) => &node.attrs,
    Item::Use(node) => &node.attrs,
    Item::Verbatim(_) => &[],
    _ => panic!("syn added an Item variant; the embed scan must read its attributes"),
  }
}

fn impl_item_attrs(item: &ImplItem) -> &[Attribute] {
  match item {
    ImplItem::Const(node) => &node.attrs,
    ImplItem::Fn(node) => &node.attrs,
    ImplItem::Type(node) => &node.attrs,
    ImplItem::Macro(node) => &node.attrs,
    ImplItem::Verbatim(_) => &[],
    _ => panic!("syn added an ImplItem variant; the embed scan must read its attributes"),
  }
}

fn trait_item_attrs(item: &TraitItem) -> &[Attribute] {
  match item {
    TraitItem::Const(node) => &node.attrs,
    TraitItem::Fn(node) => &node.attrs,
    TraitItem::Type(node) => &node.attrs,
    TraitItem::Macro(node) => &node.attrs,
    TraitItem::Verbatim(_) => &[],
    _ => panic!("syn added a TraitItem variant; the embed scan must read its attributes"),
  }
}
