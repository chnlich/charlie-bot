//! Workspace structure check over `cargo metadata` and each target's syntax tree.
//!
//! Checks: every crate sits in a group, and each dependency follows its group's directions. A runtime crate
//! depends only on its own layer or a lower one, and no crate has a module cycle. A name that two crates must agree
//! on is spelled only in its owner. The product UI check finds the strings a browser shows that hold a Han, kana or
//! Hangul letter. Each check returns its failures, and a `#[test]` asserts the list is empty.
//!
//! The rules live beside the data each check reads. `group_of_dir` and `allowed_groups` hold the group mapping and
//! the directions. `RUNTIME_LAYERS` holds the layer order. `module_outgoing` holds the module-graph edges.
//! `OWNER_TABLE`, `PATH_ARGUMENT_OWNER_TABLE`, `COMMAND_OWNER_TABLE` and
//! `SPELLING_CLASSES` hold the owned names, command lines and name classes.
//! `FORMAT_TABLE` holds the file-kind writers. `POOL_MEMBER_RAW_RECORDS` and `POOL_MEMBER_FILTERS` hold the unfiltered session-record calls and the
//! display filters. `UI_TEXT_EXEMPTIONS` lists the files whose Han, kana or Hangul letters a model or a user reads.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use charliebot_core::ui_text::is_ui_text;
use glob::{MatchOptions, Pattern};
use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};
use syn::spanned::Spanned;
use syn::visit::Visit;
use syn::{
  Arm, Attribute, Expr, ExprCall, ExprLit, ExprMethodCall, Field, FieldValue, ForeignItemFn,
  ForeignItemStatic, ForeignItemType, Ident, ImplItem, ImplItemFn, Item, ItemConst, ItemEnum,
  ItemFn, ItemMacro, ItemMod, ItemStatic, ItemStruct, ItemTrait, ItemTraitAlias, ItemType,
  ItemUnion, ItemUse, Lit, LitStr, Local, Macro, Meta, StmtMacro, TraitItemFn, UseTree, Visibility,
};
use toml::Table;

const CHAT_CHANNELS: [&str; 4] = ["slack", "discord", "feishu", "github"];

/// The runtime layers, keyed by the crate's directory name under `rust/crates/runtime`.
///
/// A runtime crate depends only on its own layer or a lower layer. The table must cover every runtime crate and name
/// no missing one.
const RUNTIME_LAYERS: [(&str, usize); 9] = [
  ("state-db", 1),
  ("store", 1),
  ("services", 2),
  ("user_text_checks", 3),
  ("backend_check", 3),
  ("agents", 4),
  ("tasks", 5),
  ("triggers", 6),
  ("session-api", 7),
];

const DEPEND_ON_THE_RUNTIME: &str = "Depend on the registry: the imported crate registers its implementation, and the \
                                    importer looks it up there.";
const FIX_THE_UPWARD_IMPORT: &str = "Fix it in one of four ways. Give the lower module a narrow protocol that the \
                                     higher module satisfies. Give the owning module an instance accessor. Move the \
                                     shared code to the lower module. Delete the forwarder.";

// ---------------------------------------------------------------------------------------------------------------------
// The workspace, read from `cargo metadata`.

struct Workspace {
  root: PathBuf,
  crates: Vec<Crate>,
  path_failures: Vec<String>,
}

struct Crate {
  name: String,
  manifest_rel: String,
  dir_rel: String,
  group: Option<String>,
  /// Workspace packages this crate's normal and build dependencies name.
  deps: BTreeSet<String>,
  targets: Vec<Target>,
}

struct Target {
  /// `crate` for the crate's root target. The other targets are `<kind>.<name>`.
  label: String,
  root: bool,
  modules: BTreeMap<Vec<String>, Module>,
}

#[derive(Default)]
struct Module {
  file: PathBuf,
  children: BTreeSet<String>,
  defs: BTreeSet<String>,
  reexports: BTreeMap<String, Vec<String>>,
  globs: Vec<Vec<String>>,
  uses: Vec<UseRecord>,
  paths: Vec<PathRecord>,
  macro_paths: Vec<PathRecord>,
  /// Identifiers the module's own code names, outside `use` declarations.
  idents: BTreeSet<String>,
  /// The string literals of the module's production code. It is empty for a test module.
  literals: Vec<Literal>,
  /// The `include_str!` calls of the module's production code. It is empty for a test module.
  embeds: Vec<Embed>,
  /// The production functions of the module's own items. It is empty for a test module.
  functions: Vec<FunctionRecord>,
  /// The production statics of the module's own items and macro invocations. It is empty for a test module.
  statics: Vec<StaticRecord>,
  /// The production `use` items that import a process-environment writer. It is empty for a test module.
  environment_uses: Vec<EnvironmentUse>,
}

struct Literal {
  value: String,
  line: usize,
  /// The literal is the argument of `.join(..)`, `Path::new(..)` or `PathBuf::from(..)`.
  path_arg: bool,
  /// The literal is the argument of `.strip_prefix(..)` or `.starts_with(..)`, a prefix that claims routes.
  prefix_arg: bool,
}

/// One `include_str!` call: the path it names, relative to the file that holds the call, and the call's line.
struct Embed {
  path: String,
  line: usize,
}

struct UseRecord {
  path: Vec<String>,
  name: Option<String>,
  glob: bool,
  is_pub: bool,
  line: usize,
}

struct PathRecord {
  segs: Vec<String>,
  line: usize,
}

struct TargetMeta {
  kind: String,
  name: String,
  src: PathBuf,
}

/// The `cargo metadata --no-deps` document of the workspace at `manifest_dir`.
fn cargo_metadata(manifest_dir: &Path) -> serde_json::Value {
  let cargo = std::env::var("CARGO").expect("CARGO names the cargo program for a test process");
  let manifest = manifest_dir.join("Cargo.toml");
  let output = Command::new(&cargo)
    .args(["metadata", "--no-deps", "--offline", "--format-version", "1", "--manifest-path"])
    .arg(&manifest)
    .output()
    .unwrap_or_else(|error| {
      panic!("cannot run {cargo} metadata for {}: {error}", manifest.display())
    });
  assert!(
    output.status.success(),
    "cargo metadata for {} failed: {}",
    manifest.display(),
    String::from_utf8_lossy(&output.stderr)
  );
  serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
    panic!("cargo metadata for {} is not JSON: {error}", manifest.display())
  })
}

fn load_workspace(manifest_dir: &Path) -> Workspace {
  let json = cargo_metadata(manifest_dir);
  let root =
    PathBuf::from(json["workspace_root"].as_str().expect("cargo metadata holds workspace_root"));

  let mut crates = Vec::new();
  let mut path_failures = Vec::new();
  for package in json["packages"].as_array().expect("cargo metadata holds packages") {
    let name = package["name"].as_str().expect("a package has a name").to_string();
    let manifest_path =
      PathBuf::from(package["manifest_path"].as_str().expect("a package has a manifest path"));
    let dir = manifest_path.parent().expect("a manifest has a parent directory").to_path_buf();
    let dir_rel = rel(&root, &dir);
    let group = group_of_dir(&dir_rel);
    let deps = workspace_deps(package);
    let metas = target_metas(package);
    let root_target = root_target_index(&metas);
    let mut targets = Vec::new();
    let indexed_metas = metas.iter().enumerate();
    for (index, meta) in indexed_metas {
      let is_root = root_target == Some(index);
      targets.push(build_target(&root, &dir, meta, is_root, &mut path_failures));
    }
    crates.push(Crate {
      name,
      manifest_rel: rel(&root, &manifest_path),
      dir_rel,
      group,
      deps,
      targets,
    });
  }
  crates.sort_by(|left, right| left.manifest_rel.cmp(&right.manifest_rel));
  Workspace { root, crates, path_failures }
}

/// The dependency names a package declares for normal or build code. A dev-dependency does not count: test code
/// follows no direction.
fn workspace_deps(package: &serde_json::Value) -> BTreeSet<String> {
  let mut deps = BTreeSet::new();
  for dep in package["dependencies"].as_array().expect("a package holds dependencies") {
    if dep["kind"].as_str() == Some("dev") {
      continue;
    }
    deps.insert(dep["name"].as_str().expect("a dependency has a name").to_string());
  }
  deps
}

fn target_metas(package: &serde_json::Value) -> Vec<TargetMeta> {
  let mut metas = Vec::new();
  for target in package["targets"].as_array().expect("a package holds targets") {
    let kinds: Vec<&str> = target["kind"]
      .as_array()
      .expect("a target holds kinds")
      .iter()
      .map(|kind| kind.as_str().expect("a target kind is a string"))
      .collect();
    let kind = if kinds
      .iter()
      .any(|kind| matches!(*kind, "lib" | "proc-macro" | "cdylib" | "staticlib" | "dylib"))
    {
      "lib"
    } else if kinds.contains(&"bin") {
      "bin"
    } else if kinds.contains(&"test") {
      "test"
    } else if kinds.contains(&"example") {
      "example"
    } else if kinds.contains(&"bench") {
      "bench"
    } else {
      continue;
    };
    metas.push(TargetMeta {
      kind: kind.to_string(),
      name: target["name"].as_str().expect("a target has a name").to_string(),
      src: PathBuf::from(target["src_path"].as_str().expect("a target has a source path")),
    });
  }
  metas.sort_by(|left, right| (&left.kind, &left.name).cmp(&(&right.kind, &right.name)));
  metas
}

/// The lib is the root target. A crate without a lib uses its main bin. Every other target is prefixed by its kind.
fn root_target_index(metas: &[TargetMeta]) -> Option<usize> {
  if let Some(index) = metas.iter().position(|meta| meta.kind == "lib") {
    return Some(index);
  }
  if let Some(index) = metas.iter().position(|meta| {
    meta.kind == "bin" && meta.src.file_name().is_some_and(|name| name == "main.rs")
  }) {
    return Some(index);
  }
  metas.iter().position(|meta| meta.kind == "bin").or(if metas.is_empty() { None } else { Some(0) })
}

fn build_target(
  workspace_root: &Path,
  crate_dir: &Path,
  meta: &TargetMeta,
  is_root: bool,
  path_failures: &mut Vec<String>,
) -> Target {
  let label = if is_root { "crate".to_string() } else { format!("{}.{}", meta.kind, meta.name) };
  let test_like = matches!(meta.kind.as_str(), "test" | "example" | "bench");
  let source = fs::read_to_string(&meta.src)
    .unwrap_or_else(|error| panic!("cannot read target root {}: {error}", meta.src.display()));
  let parsed = syn::parse_file(&source)
    .unwrap_or_else(|error| panic!("cannot parse {}: {error}", meta.src.display()));
  let logical_dir = meta.src.parent().expect("a target root has a parent directory").to_path_buf();
  let mut builder = Builder { workspace_root, crate_dir, modules: BTreeMap::new(), path_failures };
  builder.process_scope(Vec::new(), &meta.src, &logical_dir, &parsed.items, test_like, false);
  Target { label, root: is_root, modules: builder.modules }
}

struct Builder<'a> {
  workspace_root: &'a Path,
  crate_dir: &'a Path,
  modules: BTreeMap<Vec<String>, Module>,
  path_failures: &'a mut Vec<String>,
}

impl Builder<'_> {
  /// The walk over one module's own items: inline `mod` blocks become child modules, and their items stay out.
  fn process_scope(
    &mut self,
    path: Vec<String>,
    file: &Path,
    logical_dir: &Path,
    items: &[Item],
    test: bool,
    inline: bool,
  ) {
    let mut collector = Collector::default();
    for item in items {
      collector.visit_item(item);
    }
    let (literals, embeds) =
      if test { (Vec::new(), Vec::new()) } else { production_literals(items) };
    let functions = if test { Vec::new() } else { production_functions(items) };
    let (statics, environment_uses) =
      if test { (Vec::new(), Vec::new()) } else { production_global_state(items) };
    let child_mods = collector.child_mods;
    let children = child_mods.iter().map(|node| node.ident.to_string()).collect();
    self.modules.insert(
      path.clone(),
      Module {
        file: file.to_path_buf(),
        children,
        defs: collector.defs,
        reexports: collector.reexports,
        globs: collector.globs,
        uses: collector.uses,
        paths: collector.paths,
        macro_paths: collector.macro_paths,
        idents: collector.idents,
        literals,
        embeds,
        functions,
        statics,
        environment_uses,
      },
    );

    for node in child_mods {
      let name = node.ident.to_string();
      let child_test = test || is_cfg_test(&node.attrs);
      let mut child_path = path.clone();
      child_path.push(name.clone());
      match &node.content {
        Some((_, child_items)) => {
          let child_logical = logical_dir.join(&name);
          self.process_scope(child_path, file, &child_logical, child_items, child_test, true);
        }
        None => {
          let found =
            self.resolve_module_file(file, logical_dir, inline, &name, &node.attrs, child_test);
          let child_logical = module_logical_dir(&found);
          let source = fs::read_to_string(&found).unwrap_or_else(|error| {
            panic!(
              "cannot read {} for module {name} declared in {}: {error}",
              found.display(),
              file.display()
            )
          });
          let parsed = syn::parse_file(&source)
            .unwrap_or_else(|error| panic!("cannot parse {}: {error}", found.display()));
          self.process_scope(child_path, &found, &child_logical, &parsed.items, child_test, false);
        }
      }
    }
  }

  fn resolve_module_file(
    &mut self,
    file: &Path,
    logical_dir: &Path,
    inline: bool,
    name: &str,
    attrs: &[Attribute],
    test: bool,
  ) -> PathBuf {
    if let Some((path_text, line)) = path_attr(attrs) {
      let base = if inline {
        logical_dir
      } else {
        file.parent().expect("a source file has a parent directory")
      };
      let target = normalize(&base.join(path_text));
      if !test && !is_inside(self.crate_dir, &target) {
        self.path_failures.push(format!(
          "{}:{}: #[path] names {}, which is outside the crate directory {}; move the file into the crate.",
          rel(self.workspace_root, file),
          line,
          rel(self.workspace_root, &target),
          rel(self.workspace_root, self.crate_dir)
        ));
      }
      return target;
    }
    let plain = logical_dir.join(format!("{name}.rs"));
    if plain.is_file() {
      return plain;
    }
    let nested = logical_dir.join(name).join("mod.rs");
    if nested.is_file() {
      return nested;
    }
    panic!(
      "no source file for module {name} declared in {}: expected {} or {}",
      file.display(),
      plain.display(),
      nested.display()
    );
  }
}

/// The group of a crate directory relative to the workspace root: `crates/<group>/<name>`.
///
/// `infra/<name>`, `runtime/<name>` and `app/<name>` map to `infra`, `runtime` and `app`. `backends/<name>` and
/// `features/<name>` map to `backends.<name>` and `features.<name>`. Any other directory yields None.
fn group_of_dir(dir_rel: &str) -> Option<String> {
  let parts: Vec<&str> = dir_rel.split('/').collect();
  if parts.len() != 3 || parts[0] != "crates" {
    return None;
  }
  match parts[1] {
    "infra" | "runtime" | "app" => Some(parts[1].to_string()),
    "backends" | "features" => Some(format!("{}.{}", parts[1], parts[2])),
    // `group_failures` reports a crate that no group names, so None is that error path.
    _ => None,
  }
}

/// The groups `group` may import besides itself. It is None for app, which may import every group.
///
/// The infra group imports infra only. The runtime group adds infra. A backend or a feature adds runtime and
/// infra, plus `features.chat_threads` for the ones in `CHAT_CHANNELS`.
fn allowed_groups(group: &str) -> Option<BTreeSet<String>> {
  let (kind, name) = match group.split_once('.') {
    Some((kind, name)) => (kind, name),
    None => (group, ""),
  };
  let mut allowed = BTreeSet::new();
  match kind {
    "app" => return None,
    "infra" => {}
    "runtime" => {
      allowed.insert("infra".to_string());
    }
    "backends" => {
      allowed.insert("infra".to_string());
      allowed.insert("runtime".to_string());
    }
    "features" => {
      allowed.insert("infra".to_string());
      allowed.insert("runtime".to_string());
      if CHAT_CHANNELS.contains(&name) {
        allowed.insert("features.chat_threads".to_string());
      }
    }
    _ => panic!("unknown group {group}"),
  }
  Some(allowed)
}

// ---------------------------------------------------------------------------------------------------------------------
// The group, direction and layer checks.

fn group_failures(workspace: &Workspace) -> Vec<String> {
  workspace
    .crates
    .iter()
    .filter(|item| item.group.is_none())
    .map(|item| {
      format!(
        "{}: sits outside the groups rust/crates/infra, rust/crates/runtime, rust/crates/backends/<name>, \
         rust/crates/features/<name>, rust/crates/app; move it into one.",
        item.manifest_rel
      )
    })
    .collect()
}

fn direction_failures(workspace: &Workspace) -> Vec<String> {
  let by_name: BTreeMap<&str, &Crate> =
    workspace.crates.iter().map(|item| (item.name.as_str(), item)).collect();
  let mut failures = Vec::new();
  for item in &workspace.crates {
    let Some(group) = &item.group else { continue };
    let allowed = allowed_groups(group);
    for dep_name in &item.deps {
      let Some(dep) = by_name.get(dep_name.as_str()) else { continue };
      let Some(dep_group) = &dep.group else { continue };
      if dep_group == group {
        continue;
      }
      if let Some(allowed) = &allowed
        && !allowed.contains(dep_group.as_str())
      {
        let mut may = allowed.clone();
        may.insert(group.clone());
        failures.push(format!(
          "{}: group {} depends on {} (group {}), and {} may depend only on {}. {}",
          item.manifest_rel,
          group,
          dep.name,
          dep_group,
          group,
          may.into_iter().collect::<Vec<_>>().join(", "),
          DEPEND_ON_THE_RUNTIME
        ));
      }
    }
  }
  failures
}

fn layer_of(item: &Crate) -> Option<(&'static str, usize)> {
  if item.group.as_deref() != Some("runtime") {
    return None;
  }
  let dir_name = item.dir_rel.rsplit('/').next().unwrap_or(&item.dir_rel);
  RUNTIME_LAYERS.iter().find(|(name, _)| *name == dir_name).map(|(name, layer)| (*name, *layer))
}

fn layer_break_failures(workspace: &Workspace) -> Vec<String> {
  let by_name: BTreeMap<&str, &Crate> =
    workspace.crates.iter().map(|item| (item.name.as_str(), item)).collect();
  let mut failures = Vec::new();
  for item in &workspace.crates {
    let Some((source_name, source_layer)) = layer_of(item) else { continue };
    for dep_name in &item.deps {
      let Some(dep) = by_name.get(dep_name.as_str()) else { continue };
      let Some((target_name, target_layer)) = layer_of(dep) else { continue };
      if target_layer > source_layer {
        failures.push(format!(
          "{}: layer {} ({}) crate {} depends on {} (layer {}, {}); layer {} may depend only on layers 1 to {}. {}",
          item.manifest_rel,
          source_layer,
          source_name,
          item.name,
          dep.name,
          target_layer,
          target_name,
          source_layer,
          source_layer,
          FIX_THE_UPWARD_IMPORT
        ));
      }
    }
  }
  failures
}

fn unplaced_runtime_failures(workspace: &Workspace) -> Vec<String> {
  workspace
    .crates
    .iter()
    .filter(|item| item.group.as_deref() == Some("runtime") && layer_of(item).is_none())
    .map(|item| {
      format!(
        "{}: no layer in the runtime layer table; add it to the layer of the modules it serves.",
        item.manifest_rel
      )
    })
    .collect()
}

fn stale_layer_failures(workspace: &Workspace) -> Vec<String> {
  RUNTIME_LAYERS
    .iter()
    .filter(|(name, _)| {
      !workspace.crates.iter().any(|item| {
        item.group.as_deref() == Some("runtime") && item.dir_rel.rsplit('/').next() == Some(*name)
      })
    })
    .map(|(name, _)| format!("{name}: names no runtime module; remove it from the layer table."))
    .collect()
}

// ---------------------------------------------------------------------------------------------------------------------
// The module graph.

const MAX_RESOLVE_DEPTH: usize = 32;

impl Crate {
  /// The crate's directory under `rust/crates`, such as `infra/core`. The owner table names crates this way.
  fn key(&self) -> &str {
    self.dir_rel.strip_prefix("crates/").unwrap_or(&self.dir_rel)
  }

  fn target(&self, target: usize) -> &Target {
    &self.targets[target]
  }

  /// The module a path written in `cur` resolves to, or None when its first segment names no module.
  fn resolve(&self, target: usize, cur: &[String], segs: &[String]) -> Option<Vec<String>> {
    self.resolve_at(target, cur, segs, 0)
  }

  fn resolve_at(
    &self,
    target: usize,
    cur: &[String],
    segs: &[String],
    depth: usize,
  ) -> Option<Vec<String>> {
    if depth > MAX_RESOLVE_DEPTH || segs.is_empty() {
      return if segs.is_empty() { Some(cur.to_vec()) } else { None };
    }
    match segs[0].as_str() {
      "crate" => self.lookup(target, &[], &segs[1..], depth),
      "self" | "super" => {
        let mut base = cur.to_vec();
        let mut index = 0;
        while index < segs.len() && (segs[index] == "self" || segs[index] == "super") {
          if segs[index] == "super" {
            base.pop()?;
          }
          index += 1;
        }
        self.lookup(target, &base, &segs[index..], depth)
      }
      _ => self.lookup(target, cur, segs, depth),
    }
  }

  /// The resolution of `segs` from `base` through child modules, re-exports and globs to the module that defines it.
  fn lookup(
    &self,
    target: usize,
    base: &[String],
    segs: &[String],
    depth: usize,
  ) -> Option<Vec<String>> {
    if depth > MAX_RESOLVE_DEPTH {
      return None;
    }
    let module = self.target(target).modules.get(base)?;
    if segs.is_empty() {
      return Some(base.to_vec());
    }
    let first = &segs[0];
    if module.children.contains(first) {
      let mut child = base.to_vec();
      child.push(first.clone());
      if segs.len() == 1 {
        return Some(child);
      }
      return self.lookup(target, &child, &segs[1..], depth);
    }
    if let Some(path) = module.reexports.get(first) {
      let resolved = self.resolve_at(target, base, path, depth + 1)?;
      return self.lookup(target, &resolved, &segs[1..], depth + 1);
    }
    if module.defs.contains(first) {
      return Some(base.to_vec());
    }
    for glob in &module.globs {
      if let Some(resolved) = self.resolve_at(target, base, glob, depth + 1)
        && let Some(glob_module) = self.target(target).modules.get(&resolved)
        && (glob_module.children.contains(first)
          || glob_module.reexports.contains_key(first)
          || glob_module.defs.contains(first))
      {
        return self.lookup(target, &resolved, segs, depth + 1);
      }
    }
    None
  }
}

fn module_name(target: &Target, path: &[String]) -> String {
  if target.root {
    if path.is_empty() { "crate".to_string() } else { path.join("::") }
  } else if path.is_empty() {
    target.label.clone()
  } else {
    format!("{}::{}", target.label, path.join("::"))
  }
}

/// The modules `module`'s own code points at, with the line of the first reference to each.
///
/// A node is a target root, a file module or an inline `mod` block. An edge A -> B means A's own code holds a path
/// that resolves to an item defined in B. The path reaches through `use` trees, expressions, types, patterns and the
/// tokens of macro calls. A `mod` declaration is no edge, and a `pub use` that only re-exports a name is no edge
/// until the module's own code uses that name.
fn module_outgoing(
  item: &Crate,
  target: usize,
  path: &[String],
  module: &Module,
) -> Vec<(Vec<String>, usize)> {
  let mut outgoing = Vec::new();
  for record in &module.uses {
    if record.is_pub
      && !record.glob
      && let Some(name) = &record.name
      && !module.idents.contains(name)
    {
      continue;
    }
    if let Some(resolved) = item.resolve(target, path, &record.path) {
      outgoing.push((resolved, record.line));
    }
  }
  for record in &module.paths {
    if let Some(resolved) = item.resolve(target, path, &record.segs) {
      outgoing.push((resolved, record.line));
    }
  }
  for record in &module.macro_paths {
    if let Some(resolved) = item.resolve(target, path, &record.segs) {
      outgoing.push((resolved, record.line));
    }
  }
  outgoing
}

struct Cycle {
  package: String,
  members: Vec<String>,
  /// `(from, to, file relative to the workspace root, line)`.
  edges: Vec<(String, String, String, usize)>,
}

impl Cycle {
  fn message(&self) -> String {
    let mut lines = Vec::with_capacity(self.edges.len() + 2);
    lines.push(format!(
      "module cycle in {} among {} modules: {}",
      self.package,
      self.members.len(),
      self.members.join(", ")
    ));
    for (from, to, file, line) in &self.edges {
      lines.push(format!("  {file}:{line} {from} -> {to}"));
    }
    lines.push(
      "Move the shared definitions to a leaf module that both use, or merge the modules."
        .to_string(),
    );
    lines.join("\n")
  }
}

/// Every module cycle: a strongly connected component of two or more modules. A cycle is a defect of the code, not a
/// recorded exception.
fn detect_cycles(workspace: &Workspace) -> Vec<Cycle> {
  let mut cycles = Vec::new();
  for item in &workspace.crates {
    let mut nodes = BTreeSet::new();
    let mut edges: BTreeMap<(String, String), (String, usize)> = BTreeMap::new();
    let indexed_targets = item.targets.iter().enumerate();
    for (target_index, target) in indexed_targets {
      for (path, module) in &target.modules {
        let from = module_name(target, path);
        nodes.insert(from.clone());
        for (resolved, line) in module_outgoing(item, target_index, path, module) {
          if resolved == *path {
            continue;
          }
          let to = module_name(target, &resolved);
          nodes.insert(to.clone());
          let file = rel(&workspace.root, &module.file);
          edges
            .entry((from.clone(), to))
            .and_modify(|(retained_file, retained_line)| {
              if line < *retained_line {
                *retained_file = file.clone();
                *retained_line = line;
              }
            })
            .or_insert((file, line));
        }
      }
    }
    let mut graph: BTreeMap<String, Vec<String>> =
      nodes.into_iter().map(|node| (node, Vec::new())).collect();
    for (from, to) in edges.keys() {
      graph.get_mut(from).expect("an edge starts at a known module").push(to.clone());
    }
    for neighbors in graph.values_mut() {
      neighbors.sort();
      neighbors.dedup();
    }
    for component in strongly_connected(&graph) {
      let members: BTreeSet<&String> = component.iter().collect();
      let mut cycle_edges: Vec<(String, String, String, usize)> = edges
        .iter()
        .filter(|((from, to), _)| members.contains(from) && members.contains(to))
        .map(|((from, to), (file, line))| (from.clone(), to.clone(), file.clone(), *line))
        .collect();
      cycle_edges.sort();
      cycles.push(Cycle { package: item.name.clone(), members: component, edges: cycle_edges });
    }
  }
  cycles
    .sort_by(|left, right| (&left.package, &left.members).cmp(&(&right.package, &right.members)));
  cycles
}

/// The groups of two or more modules that all reach each other (Tarjan).
fn strongly_connected(graph: &BTreeMap<String, Vec<String>>) -> Vec<Vec<String>> {
  struct State<'a> {
    graph: &'a BTreeMap<String, Vec<String>>,
    index: BTreeMap<String, usize>,
    low: BTreeMap<String, usize>,
    stack: Vec<String>,
    on_stack: BTreeSet<String>,
    next: usize,
    components: Vec<Vec<String>>,
  }

  fn visit(node: &str, state: &mut State<'_>) {
    let number = state.next;
    state.index.insert(node.to_string(), number);
    state.low.insert(node.to_string(), number);
    state.next += 1;
    state.stack.push(node.to_string());
    state.on_stack.insert(node.to_string());
    let neighbors = state.graph.get(node).cloned().unwrap_or_default();
    for neighbor in neighbors {
      if !state.index.contains_key(&neighbor) {
        visit(&neighbor, state);
        let lower = state.low[node].min(state.low[&neighbor]);
        state.low.insert(node.to_string(), lower);
      } else if state.on_stack.contains(&neighbor) {
        let lower = state.low[node].min(state.index[&neighbor]);
        state.low.insert(node.to_string(), lower);
      }
    }
    if state.low[node] == state.index[node] {
      let mut component = Vec::new();
      loop {
        let member = state.stack.pop().expect("the stack holds the node itself");
        state.on_stack.remove(&member);
        component.push(member.clone());
        if member == node {
          break;
        }
      }
      if component.len() > 1 {
        component.sort();
        state.components.push(component);
      }
    }
  }

  let mut state = State {
    graph,
    index: BTreeMap::new(),
    low: BTreeMap::new(),
    stack: Vec::new(),
    on_stack: BTreeSet::new(),
    next: 0,
    components: Vec::new(),
  };
  for node in graph.keys() {
    if !state.index.contains_key(node) {
      visit(node, &mut state);
    }
  }
  state.components.sort();
  state.components
}

fn cycle_failures(workspace: &Workspace) -> Vec<String> {
  detect_cycles(workspace).iter().map(Cycle::message).collect()
}

// ---------------------------------------------------------------------------------------------------------------------
// The owner rule.

/// A name that one owner crate defines. A production literal that spells the name in another crate fails.
#[derive(Clone, Copy)]
struct OwnerRow {
  name: &'static str,
  /// The owner crate's directory under `rust/crates`.
  owner: &'static str,
  /// Names the owner's const or function that the other crates use instead.
  hint: &'static str,
}

/// The hint for a content type that the MIME table names.
const MIME_HINT: &str =
  "Keep the content type in `infra/compat`'s MIME table; the transport skip list reads it there.";

/// The names with an owner. A task that fixes the sites of a name adds the name's row in the same commit, so the rule
/// stays green at every commit.
const OWNER_TABLE: &[OwnerRow] = &[
  OwnerRow {
    name: "/head/sha",
    owner: "infra/core",
    hint: "Use `charliebot_core::github_rest::PULL_HEAD_SHA_POINTER`.",
  },
  OwnerRow {
    name: "state.sqlite3",
    owner: "runtime/state-db",
    hint: "Use `charliebot_state_db::FILE_NAME`; a crate above `runtime/store` takes \
           `charliebot_store::STATE_DB_FILE_NAME`.",
  },
  OwnerRow {
    name: "https://slack.com",
    owner: "infra/core",
    hint: "Use `charliebot_core::slack_permalink`: `message_link` or `channel_link`, or `WEB_BASE` for another page of \
           the Slack web app.",
  },
  OwnerRow {
    name: "commondir",
    owner: "infra/core",
    hint: "Use `charliebot_core::git_dirs::common_dir_of`.",
  },
  OwnerRow {
    name: "gitdir: ",
    owner: "infra/core",
    hint: "Use `charliebot_core::git_dirs::git_dir_at` or `linked_git_dir`.",
  },
  OwnerRow {
    name: "--!>",
    owner: "infra/html",
    hint: "Use `charliebot_html::comment_close`, which closes a comment where the browser does.",
  },
  OwnerRow {
    name: "absolute_filepath",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::file_urls::FILE_SERVER_MOUNT` or `FILE_SERVER_ROOT_URL`.",
  },
  OwnerRow {
    name: "feishu.cn",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::feishu_hosts::FEISHU_DOMAINS` or `is_feishu_host`.",
  },
  OwnerRow {
    name: "larksuite.com",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::feishu_hosts::FEISHU_DOMAINS` or `is_feishu_host`.",
  },
  OwnerRow {
    name: "larkoffice.com",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::feishu_hosts::FEISHU_DOMAINS` or `is_feishu_host`.",
  },
  OwnerRow {
    name: "session/update",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::acp::session_update`.",
  },
  OwnerRow {
    name: "rawInput",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::acp::tool_call_input`.",
  },
  OwnerRow {
    name: "rawOutput/output",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::acp::tool_call_raw_output`.",
  },
  OwnerRow {
    name: "sessionUpdate",
    owner: "runtime/services",
    hint: "Use `charliebot_services::acp_update::update_kind`.",
  },
  OwnerRow {
    name: "agent_message_chunk",
    owner: "runtime/services",
    hint: "Use `charliebot_services::acp_update::AGENT_MESSAGE_CHUNK`.",
  },
  OwnerRow {
    name: "content/text",
    owner: "runtime/services",
    hint: "Use `charliebot_services::acp_update::chunk_text`.",
  },
  OwnerRow {
    name: "tool_call",
    owner: "runtime/services",
    hint: "Use `charliebot_services::acp_update::TOOL_CALL`.",
  },
  OwnerRow {
    name: "tool_call_update",
    owner: "runtime/services",
    hint: "Use `charliebot_services::acp_update::TOOL_CALL_UPDATE`.",
  },
  OwnerRow {
    name: "usage_update",
    owner: "runtime/services",
    hint: "Use `charliebot_services::acp_update::USAGE_UPDATE`.",
  },
  OwnerRow {
    name: "params/update",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::acp::session_update`.",
  },
  OwnerRow {
    name: "GIT_CEILING_DIRECTORIES",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::agent_environment::confine_git_to_home`.",
  },
  OwnerRow {
    name: "last_seen_seq",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::LAST_SEEN_SEQ`.",
  },
  OwnerRow {
    name: "sender_user_id",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::SENDER_USER_ID`.",
  },
  OwnerRow {
    name: "received_index",
    owner: "runtime/store",
    hint: "Use `charliebot_store::RECEIVED_INDEX`.",
  },
  OwnerRow {
    name: "ended_trigger_move_failed",
    owner: "runtime/store",
    hint: "Log `charliebot_store::trigger_files::ENDED_MOVE_FAILED_EVENT`.",
  },
  OwnerRow {
    name: "force_push_start_sha",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::OBSERVATION_FORCE_PUSH_START_SHA`.",
  },
  OwnerRow {
    name: "oldest_message_ordinal",
    owner: "runtime/session-api",
    hint: "Use `charliebot_session_api::api::OLDEST_MESSAGE_ORDINAL_FIELD`.",
  },
  OwnerRow {
    name: "server_",
    owner: "infra/core",
    hint: "Read a server log's file name through `charliebot_core::log_dir::server_log_stamp`.",
  },
  OwnerRow {
    name: "plan_",
    owner: "infra/core",
    hint: "Use `charliebot_core::artifact_genre::Genre::file_prefix`.",
  },
  OwnerRow {
    name: "understanding_",
    owner: "infra/core",
    hint: "Use `charliebot_core::artifact_genre::Genre::file_prefix`.",
  },
  OwnerRow {
    name: "sitrep_",
    owner: "infra/core",
    hint: "Use `charliebot_core::artifact_genre::Genre::file_prefix`.",
  },
  OwnerRow {
    name: "debug_",
    owner: "infra/core",
    hint: "Use `charliebot_core::artifact_genre::Genre::file_prefix`.",
  },
  OwnerRow {
    name: "explain_",
    owner: "infra/core",
    hint: "Use `charliebot_core::artifact_genre::Genre::file_prefix`.",
  },
  OwnerRow {
    name: "waiting_",
    owner: "infra/core",
    hint: "Use `charliebot_core::artifact_genre::Genre::file_prefix`.",
  },
  OwnerRow {
    name: "agent.raw.ndjson",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::RAW_LOG_NAME`.",
  },
  OwnerRow {
    name: "events.jsonl",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::RUN_EVENTS_NAME`.",
  },
  OwnerRow {
    name: "events.ndjson",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::backend_run::RAW_EVENTS_FILE_NAME`.",
  },
  OwnerRow {
    name: "task_spec.md",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::RUN_TASK_SPEC_NAME`.",
  },
  OwnerRow {
    name: "report.md",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_conclusion::REPORT_FILE_NAME`.",
  },
  OwnerRow {
    name: "findings.md",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_conclusion::FINDINGS_FILE_NAME`.",
  },
  OwnerRow {
    name: "retry_of_run_id",
    owner: "infra/core",
    hint: "Use `charliebot_core::session_fields::RETRY_OF_RUN_ID_FIELD`.",
  },
  OwnerRow {
    name: "review_of_run_id",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::REVIEW_OF_RUN_ID_FIELD`; the run metadata file names a review's work \
           run under it.",
  },
  OwnerRow {
    name: "threads",
    owner: "runtime/store",
    hint: "Use `charliebot_store::layout::threads_dir`.",
  },
  OwnerRow {
    name: "schema_version",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::SCHEMA_VERSION_FIELD`.",
  },
  OwnerRow {
    name: "source_session_id",
    owner: "runtime/store",
    hint: "Use `charliebot_store::control_events::SOURCE_SESSION_ID_FIELD`; every request event's header and every \
           prompt source names the session it came from there.",
  },
  OwnerRow {
    name: "master_runs",
    owner: "runtime/store",
    hint: "Use `charliebot_store::layout::master_runs_dir`.",
  },
  OwnerRow {
    name: "archives",
    owner: "runtime/store",
    hint: "Use `charliebot_store::layout::archives_dir`.",
  },
  OwnerRow {
    name: "report_sha256",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::cold_read::REPORT_SHA256_FIELD`, the key of a `plan_close` check's report digest.",
  },
  OwnerRow {
    name: "/takeoff/v",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::plan_close_gate::approved_version`, the read of a plan's approved version.",
  },
  OwnerRow {
    name: "char_count",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::CHAR_COUNT_FIELD`, the key of a stored prompt snapshot's length.",
  },
  OwnerRow {
    name: "received_at",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::session_turn::RECEIVED_AT_FIELD`, the key of a turn input's receipt time.",
  },
  OwnerRow {
    name: "turn_text",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::session_turn::TURN_TEXT_FIELD`, the key of a reply check's turn record.",
  },
  OwnerRow {
    name: "target_session_id",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::routes::SESSION_MESSAGE_TARGET_SESSION_ID_FIELD`, the key that names the receiver in \
           a session-message request.",
  },
  OwnerRow {
    name: "launch_prompt.md",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::LAUNCH_TEXT_FILENAME`.",
  },
  OwnerRow {
    name: "prompt_snapshot.json",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::SNAPSHOT_FILENAME`.",
  },
  OwnerRow {
    name: "prompts",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::prompts::PROMPTS_DIR_NAME`, or `charliebot_tasks::prompts::prompt_doc_path` for a path \
           under it.",
  },
  OwnerRow {
    name: "prompts/worker.md",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::spawner_prompt::WORKER_PROMPT_PATH`.",
  },
  OwnerRow {
    name: "plan_template.html",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::spawner_prompt::PLAN_TEMPLATE_FILE`, or `PLAN_TEMPLATE_PATH` for the path under \
           `prompts/`.",
  },
  OwnerRow {
    name: "task_base.md",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::spawner_prompt::TASK_BASE_PROMPT_FILE`, or `TASK_BASE_PROMPT_PATH` for the path under \
           `prompts/`.",
  },
  OwnerRow {
    name: "worker.md",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::spawner_prompt::WORKER_PROMPT_FILE`, or `WORKER_PROMPT_PATH` for the path under \
           `prompts/`.",
  },
  OwnerRow {
    name: "master.md",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::prompts::MASTER_PROMPT_FILE`, or `prompt_doc_path` for the path under `prompts/`.",
  },
  OwnerRow {
    name: "manager_workflows.md",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::prompts::MANAGER_WORKFLOWS_PROMPT_FILE`, or `prompt_doc_path` for the path under \
           `prompts/`.",
  },
  OwnerRow {
    name: "task_manager.md",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::prompts::TASK_MANAGER_PROMPT_FILE`, or `prompt_doc_path` for the path under `prompts/`.",
  },
  OwnerRow {
    name: "verify.md",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::prompts::VERIFY_PROMPT_FILE`, or `prompt_doc_path` for the path under `prompts/`.",
  },
  OwnerRow {
    name: "model_overlays",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::prompts::MODEL_OVERLAYS_DIR_NAME`, or `prompt_doc_path` for a path under it.",
  },
  OwnerRow {
    name: "master_cc_resuming",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::master_run::MASTER_CC_RESUMING_EVENT`.",
  },
  OwnerRow {
    name: "ext_usage_poll_error",
    owner: "runtime/services",
    hint: "Use `charliebot_services::usage::POLL_ERROR_EVENT`; every usage source logs a failed fetch under that name.",
  },
  OwnerRow {
    name: "bar_tone",
    owner: "runtime/services",
    hint: "Use `charliebot_services::usage::PANEL_BAR_TONE`.",
  },
  OwnerRow {
    name: "login_required",
    owner: "runtime/services",
    hint: "Use `charliebot_services::usage::PANEL_LOGIN_REQUIRED`.",
  },
  OwnerRow {
    name: "reserved_pct",
    owner: "runtime/services",
    hint: "Use `charliebot_services::usage::PANEL_RESERVED_PCT`.",
  },
  OwnerRow {
    name: "near_full",
    owner: "runtime/services",
    hint: "Use `charliebot_services::usage::BarTone::NearFull`.",
  },
  OwnerRow {
    name: "imminent_reset",
    owner: "runtime/services",
    hint: "Use `charliebot_services::usage::BarTone::ImminentReset`.",
  },
  OwnerRow {
    name: "claude_session_id",
    owner: "runtime/services",
    hint: "Use `charliebot_services::backend::CLAUDE_SESSION_ID_FIELD`.",
  },
  OwnerRow {
    name: "claude_account",
    owner: "runtime/services",
    hint: "Use `charliebot_services::backend::CLAUDE_ACCOUNT_FIELD`.",
  },
  OwnerRow {
    name: "config_dir",
    owner: "infra/core",
    hint: "Use `charliebot_core::accounts::CONFIG_DIR_FIELD`.",
  },
  OwnerRow {
    name: "stdout.log",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::STDOUT_LOG_NAME`.",
  },
  OwnerRow {
    name: "agent.stdout.log",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_logs::AGENT_STDOUT_LOG_NAME`.",
  },
  OwnerRow {
    name: "agent.stderr.log",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::STDERR_LOG_NAME`.",
  },
  OwnerRow {
    name: "native_session_id",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::NATIVE_SESSION_ID_FIELD`.",
  },
  OwnerRow {
    name: "AGENTS.md",
    owner: "runtime/services",
    hint: "Use `charliebot_services::backend::AGENTS_INSTRUCTIONS_FILE_NAME`.",
  },
  OwnerRow {
    name: "CLAUDE.md",
    owner: "runtime/services",
    hint: "Use `charliebot_services::backend::CLAUDE_INSTRUCTIONS_FILE_NAME`.",
  },
  OwnerRow {
    name: "task.md",
    owner: "backends/all",
    hint: "Use the `TASK_FILE_NAME` of `backends/all/src/drivers/charlie_code/charlie_code_cli.rs`.",
  },
  OwnerRow {
    name: ".claude",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::CLAUDE_CONFIG_DIR_NAME`.",
  },
  OwnerRow {
    name: ".codex",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::CODEX_HOME_DIR_NAME`.",
  },
  OwnerRow {
    name: "rollout-",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::CODEX_ROLLOUT_PREFIX`; the Codex backend finds rollout files by \
           it.",
  },
  OwnerRow {
    name: "SKILL.md",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::SKILL_FILE_NAME`.",
  },
  OwnerRow { name: ".git", owner: "infra/core", hint: "Use `charliebot_core::git::GIT_DIR_NAME`." },
  OwnerRow {
    name: "show-ref",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::ref_exists_args`.",
  },
  OwnerRow {
    name: "--verify",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::resolve_args` or `ref_exists_args`; an option list takes `VERIFY_OPTION`.",
  },
  OwnerRow {
    name: "symbolic-ref",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::head_ref_args`, `head_branch_args` or `head_branch_or_error_args`.",
  },
  OwnerRow {
    name: "--git-common-dir",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::common_dir_args`.",
  },
  OwnerRow {
    name: "--show-toplevel",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::top_level_args`.",
  },
  OwnerRow {
    name: "--exclude-standard",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::untracked_files_args`, `ignored_files_args` or `unignored_files_args`.",
  },
  OwnerRow {
    name: "--stage",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::index_entries_args`.",
  },
  OwnerRow {
    name: "pre-commit",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::PRE_COMMIT_HOOK`.",
  },
  OwnerRow {
    name: "commit-msg",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::COMMIT_MSG_HOOK`.",
  },
  OwnerRow {
    name: "pre-push",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::PRE_PUSH_HOOK`.",
  },
  OwnerRow {
    name: ".venv",
    owner: "infra/core",
    hint: "Use `charliebot_core::paths::VENV_DIR_NAME`.",
  },
  OwnerRow {
    name: ".pixi",
    owner: "infra/core",
    hint: "Use `charliebot_core::paths::PIXI_ENV_DIR_NAME`.",
  },
  OwnerRow {
    name: ".pixi-cache",
    owner: "infra/core",
    hint: "Use `charliebot_core::paths::PIXI_CACHE_DIR_NAME`.",
  },
  OwnerRow {
    name: ".uv-cache",
    owner: "infra/core",
    hint: "Use `charliebot_core::paths::UV_CACHE_DIR_NAME`.",
  },
  OwnerRow {
    name: "pyvenv.cfg",
    owner: "infra/core",
    hint: "Use `charliebot_core::paths::PYVENV_CFG_NAME`.",
  },
  OwnerRow {
    name: "__pycache__",
    owner: "infra/core",
    hint: "Use `charliebot_core::paths::PYCACHE_DIR_NAME`.",
  },
  OwnerRow {
    name: ".gemini",
    owner: "infra/core",
    hint: "Use `charliebot_core::accounts::GEMINI_DIR_NAME`.",
  },
  OwnerRow { name: ".ssh", owner: "infra/core", hint: "Use `charliebot_core::ssh::ssh_dir`." },
  OwnerRow {
    name: "proc/pressure",
    owner: "infra/core",
    hint: "Use `charliebot_core::host_pressure`.",
  },
  OwnerRow {
    name: "PreToolUse",
    owner: "infra/core",
    hint: "Use `charliebot_core::hooks::PRE_TOOL_USE_HOOK_EVENT`.",
  },
  OwnerRow {
    name: "SessionStart",
    owner: "backends/all",
    hint: "Use `charliebot_backends::drivers::claude_code::claude_launch::SESSION_START_HOOK_EVENT`.",
  },
  OwnerRow {
    name: "plans.json",
    owner: "runtime/services",
    hint: "Use `charliebot_services::hooks::PLAN_REGISTRY_FILE`.",
  },
  OwnerRow {
    name: "config.yaml",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::CONFIG_FILENAME`.",
  },
  OwnerRow {
    name: ".credentials.json",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::CREDENTIALS_FILE`.",
  },
  OwnerRow {
    name: "claudeAiOauth",
    owner: "infra/core",
    hint: "Use `charliebot_core::claude_credentials::OAUTH_KEY`.",
  },
  OwnerRow {
    name: "refreshToken",
    owner: "infra/core",
    hint: "Use `charliebot_core::claude_credentials::REFRESH_TOKEN_KEY`.",
  },
  OwnerRow {
    name: "expiresAt",
    owner: "infra/core",
    hint: "Use `charliebot_core::claude_credentials::EXPIRES_AT_KEY`.",
  },
  OwnerRow {
    name: "credentials.yaml",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::CREDENTIALS_FILENAME`.",
  },
  OwnerRow {
    name: "config.d",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::CONFIG_D_DIR_NAME`.",
  },
  OwnerRow {
    name: "dev/cron",
    owner: "infra/core",
    hint: "Use `charliebot_core::served_tree::DEV_CRON_DIR`.",
  },
  OwnerRow {
    name: "dev/integration-selection/run-pre-land.mjs",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::land::SELECTED_INTEGRATION_SCRIPT`.",
  },
  OwnerRow {
    name: "cron.d",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::CRON_D_DIR_NAME`.",
  },
  OwnerRow {
    name: "configs",
    owner: "infra/core",
    hint: "Use `charliebot_core::repo_root::CONFIGS_DIR_NAME`.",
  },
  OwnerRow {
    name: "config.example.yaml",
    owner: "infra/core",
    hint: "Use `charliebot_core::repo_root::CONFIG_EXAMPLE_FILE_NAME`; home provisioning seeds it and the backend \
           check reads its ids.",
  },
  OwnerRow {
    name: "credentials.example.yaml",
    owner: "infra/core",
    hint: "Use `charliebot_core::repo_root::CREDENTIALS_EXAMPLE_FILE_NAME`; home provisioning seeds it.",
  },
  OwnerRow {
    name: "sessions",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::sessions_dir_in`.",
  },
  OwnerRow {
    name: "logs/server",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::SERVER_LOGS_DIR_NAME`.",
  },
  OwnerRow {
    name: "charliebot_runs",
    owner: "infra/core",
    hint: "Use `charliebot_core::ssh::REMOTE_RUNS_DIR`.",
  },
  OwnerRow {
    name: ".charliebot",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::DEFAULT_HOME_DIR_NAME`.",
  },
  OwnerRow {
    name: "prompt_bodies",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::PROMPT_BODIES_DIR_NAME`.",
  },
  OwnerRow {
    name: "state",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::state_dir` for a path in the home's state directory, and \
           `charliebot_core::home::OPENCODE_XDG_STATE_DIR_NAME` for the OpenCode store's state directory.",
  },
  OwnerRow {
    name: "pid_start",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::PID_START_FIELD`.",
  },
  OwnerRow { name: "NaN", owner: "infra/core", hint: "Use `charliebot_core::text_repr::NAN`." },
  OwnerRow {
    name: "Infinity",
    owner: "infra/core",
    hint: "Use `charliebot_core::text_repr::INFINITY`.",
  },
  OwnerRow {
    name: "-Infinity",
    owner: "infra/core",
    hint: "Use `charliebot_core::text_repr::NEGATIVE_INFINITY`.",
  },
  OwnerRow {
    name: "boot_recovery.json",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::BOOT_RECOVERY_FILE_NAME`, or `charliebot_core::home::boot_recovery_marker_path` \
           for the path under a home.",
  },
  OwnerRow {
    name: "pass_started_at",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::boot_marker::boot_marker_payload`, the boot marker's one encoder.",
  },
  OwnerRow {
    name: "boot_skip_proof.json",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::BOOT_SKIP_PROOF_FILE_NAME`, or `charliebot_core::home::boot_skip_proof_path` for \
           the path under a home.",
  },
  OwnerRow {
    name: "boot_trigger_index.json",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::BOOT_TRIGGER_INDEX_FILE_NAME`, or \
           `charliebot_core::home::boot_trigger_index_path` for the path under a home.",
  },
  OwnerRow {
    name: "metadata.json",
    owner: "infra/core",
    hint: "Use `charliebot_core::metadata_slot::METADATA_FILE_NAME`, or `charliebot_store::layout::metadata_path` for a \
           session.",
  },
  OwnerRow {
    name: "cgroup.procs",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::PROCS_FILE_NAME`.",
  },
  OwnerRow {
    name: "oom_score_adj",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::OOM_SCORE_ADJ_FILE_NAME` or `SELF_OOM_SCORE_ADJ_PATH`.",
  },
  OwnerRow {
    name: "cgroup.kill",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::KILL_FILE_NAME`.",
  },
  OwnerRow {
    name: "memory.events",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::MEMORY_EVENTS_FILE_NAME`.",
  },
  OwnerRow {
    name: "memory.max",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::MEMORY_MAX_FILE_NAME`.",
  },
  OwnerRow {
    name: "memory.swap.max",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::MEMORY_SWAP_MAX_FILE_NAME`.",
  },
  OwnerRow {
    name: "pids.max",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::PIDS_MAX_FILE_NAME`.",
  },
  OwnerRow {
    name: "cpu.weight",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::CPU_WEIGHT_FILE_NAME`.",
  },
  OwnerRow {
    name: "io.weight",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::IO_WEIGHT_FILE_NAME`.",
  },
  OwnerRow {
    name: "session_cgroup_created",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::SESSION_CGROUP_CREATED_EVENT`.",
  },
  OwnerRow {
    name: "session_cgroup_enabled",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::SESSION_CGROUP_ENABLED_EVENT`.",
  },
  OwnerRow {
    name: "session_cgroup_sweep_removed",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::SESSION_CGROUP_SWEEP_REMOVED_EVENT`.",
  },
  OwnerRow {
    name: "session_cgroup_sweep_retained",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::SESSION_CGROUP_SWEEP_RETAINED_EVENT`.",
  },
  OwnerRow {
    name: "chrome_crashpad_handler",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::CRASHPAD_HANDLER_EXE`.",
  },
  OwnerRow {
    name: "extra_body",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::EXTRA_BODY_KEY`.",
  },
  OwnerRow {
    name: "charliebot_agents",
    owner: "infra/core",
    hint: "Use `charliebot_core::logging::AGENTS_LOG_TARGET`.",
  },
  OwnerRow {
    name: "charliebot_triggers",
    owner: "infra/core",
    hint: "Use `charliebot_core::logging::TRIGGERS_LOG_TARGET`.",
  },
  OwnerRow {
    name: "charliebot_voice",
    owner: "infra/core",
    hint: "Use `charliebot_core::logging::VOICE_LOG_TARGET`.",
  },
  OwnerRow {
    name: "charliebot_store",
    owner: "infra/core",
    hint: "Use `charliebot_core::logging::STORE_LOG_TARGET`.",
  },
  OwnerRow {
    name: "HTTP_PROXY",
    owner: "infra/core",
    hint: "Use `charliebot_core::proxy_env::HTTP_PROXY`.",
  },
  OwnerRow {
    name: "HTTPS_PROXY",
    owner: "infra/core",
    hint: "Use `charliebot_core::proxy_env::HTTPS_PROXY`.",
  },
  OwnerRow {
    name: "NO_PROXY",
    owner: "infra/core",
    hint: "Use `charliebot_core::proxy_env::NO_PROXY`.",
  },
  OwnerRow {
    name: "USE_INHERITED_LISTENER",
    owner: "infra/core",
    hint: "Use `charliebot_core::inherited_listener::USE_INHERITED_LISTENER_ENV`.",
  },
  OwnerRow {
    name: "/message/content",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::MESSAGE_CONTENT_POINTER`.",
  },
  OwnerRow {
    name: "/message/model",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::MESSAGE_MODEL_POINTER`.",
  },
  OwnerRow {
    name: "/message/usage",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::MESSAGE_USAGE_POINTER`.",
  },
  OwnerRow {
    name: "WebSearch",
    owner: "infra/core",
    hint: "Use `charliebot_core::web_search::TOOL_NAME`.",
  },
  OwnerRow {
    name: "over_budget",
    owner: "infra/core",
    hint: "Use `charliebot_core::reply::OVER_BUDGET_FIELD` and `charliebot_core::reply::is_over_budget`.",
  },
  OwnerRow {
    name: "check-ref-format",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::ref_name_is_valid`.",
  },
  OwnerRow {
    name: "rev-parse",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::object_id_args`, `short_id_args`, `resolve_args` or another of its \
           `rev-parse` argument functions.",
  },
  OwnerRow {
    name: "merge-base",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::merge_base_args` or `charliebot_core::git::ancestry_args`.",
  },
  OwnerRow {
    name: "merge-tree",
    owner: "runtime/tasks",
    hint: "`git merge-tree` runs in `land::merge_check::merge_tree` of `runtime/tasks`.",
  },
  OwnerRow {
    name: "data",
    owner: "runtime/store",
    hint: "Use `charliebot_store::layout::data_dir`.",
  },
  OwnerRow {
    name: "runs",
    owner: "runtime/store",
    hint: "Use `charliebot_store::layout::runs_dir`.",
  },
  OwnerRow {
    name: ".task-",
    owner: "runtime/store",
    hint: "Use `task_tree::is_staging_name` for a create's staging directory.",
  },
  OwnerRow {
    name: "tracked.patch",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::TRACKED_PATCH_NAME`.",
  },
  OwnerRow {
    name: "triggers",
    owner: "runtime/store",
    hint: "Use `charliebot_store::layout::triggers_dir`.",
  },
  OwnerRow {
    name: "chat_events.jsonl",
    owner: "runtime/store",
    hint: "Use `charliebot_store::layout::chat_events_path`.",
  },
  OwnerRow {
    name: "scripts/v1_session_conversion.py",
    owner: "runtime/store",
    hint: "Use `charliebot_store::v1_session_conversion::CONVERSION_SCRIPT`.",
  },
  OwnerRow {
    name: "schedule_task",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::SCHEDULE_TASK`.",
  },
  OwnerRow {
    name: "schedule_cron",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::SCHEDULE_CRON`.",
  },
  OwnerRow {
    name: "schedule_enabled",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::SCHEDULE_ENABLED`.",
  },
  OwnerRow {
    name: "schedule_next_run",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::SCHEDULE_NEXT_RUN`.",
  },
  OwnerRow {
    name: "schedule_timezone",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::SCHEDULE_TIMEZONE`.",
  },
  OwnerRow {
    name: "schedule_allow_failure",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::SCHEDULE_ALLOW_FAILURE`.",
  },
  OwnerRow {
    name: "handler_task_error",
    owner: "infra/core",
    hint: "Use `charliebot_core::log_events::HANDLER_TASK_ERROR`.",
  },
  OwnerRow {
    name: "scheduled_fire_delivered",
    owner: "infra/core",
    hint: "Use `charliebot_core::log_events::SCHEDULED_FIRE_DELIVERED`.",
  },
  OwnerRow {
    name: "scheduled_task",
    owner: "infra/core",
    hint: "Use `charliebot_core::session_fields::SCHEDULED_TASK`.",
  },
  OwnerRow {
    name: "last_scheduled_run",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::LAST_SCHEDULED_RUN`.",
  },
  OwnerRow {
    name: "last_scheduled_cron",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::LAST_SCHEDULED_CRON`.",
  },
  OwnerRow {
    name: "last_run_status",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::LAST_RUN_STATUS`.",
  },
  OwnerRow {
    name: "task_schedule_slots",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::TASK_SCHEDULE_SLOTS`.",
  },
  OwnerRow {
    name: "cc_session_id",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::CC_SESSION_ID_FIELD`.",
  },
  OwnerRow {
    name: "cc_session_started_at",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::CC_SESSION_STARTED_AT`.",
  },
  OwnerRow {
    name: "native_model",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::NATIVE_MODEL`.",
  },
  OwnerRow {
    name: "round_ratings",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::ROUND_RATINGS`.",
  },
  OwnerRow {
    name: "thumbs_up",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::THUMBS_UP`.",
  },
  OwnerRow {
    name: "thumbs_down",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::THUMBS_DOWN`.",
  },
  OwnerRow {
    name: "work_state",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::WORK_STATE`.",
  },
  OwnerRow {
    name: "task_state",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::TASK_STATE`.",
  },
  OwnerRow {
    name: "has_unread",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::HAS_UNREAD`.",
  },
  OwnerRow {
    name: "has_running_tasks",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::HAS_RUNNING_TASKS`.",
  },
  OwnerRow {
    name: "keep_worktree",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::KEEP_WORKTREE_FIELD`.",
  },
  OwnerRow {
    name: "parent_session_id",
    owner: "infra/core",
    hint: "Use `charliebot_core::session_fields::PARENT_SESSION_ID`.",
  },
  OwnerRow {
    name: "successor_session_id",
    owner: "infra/core",
    hint: "Use `charliebot_core::session_fields::SUCCESSOR_SESSION_ID`.",
  },
  OwnerRow {
    name: "task_parent_id",
    owner: "infra/core",
    hint: "Use `charliebot_core::session_fields::TASK_PARENT_ID_FIELD`.",
  },
  OwnerRow {
    name: "has_pending_trigger",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::HAS_PENDING_TRIGGER`.",
  },
  OwnerRow {
    name: "pending_trigger_count",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::PENDING_TRIGGER_COUNT`.",
  },
  OwnerRow {
    name: "next_trigger_at",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::NEXT_TRIGGER_AT`.",
  },
  OwnerRow {
    name: "archive_offset",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::ARCHIVE_OFFSET`.",
  },
  OwnerRow {
    name: "page_path",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::COLD_READ_PAGE_PATH_FIELD`.",
  },
  OwnerRow {
    name: "has_pending_plan_approval",
    owner: "runtime/store",
    hint: "Use `charliebot_store::sidebar_state::HAS_PENDING_PLAN_APPROVAL`.",
  },
  OwnerRow {
    name: "task_tree_activity",
    owner: "runtime/store",
    hint: "Use `charliebot_store::sidebar_state::TASK_TREE_ACTIVITY`.",
  },
  OwnerRow {
    name: "raw_log_ref",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::OBSERVATION_RAW_LOG_REF`.",
  },
  OwnerRow {
    name: "events_ref",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::OBSERVATION_EVENTS_REF`.",
  },
  OwnerRow {
    name: "result_ref",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::OBSERVATION_RESULT_REF`.",
  },
  OwnerRow {
    name: "branch_name",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::OBSERVATION_BRANCH_NAME`.",
  },
  OwnerRow {
    name: "repo_path",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::REPO_PATH_FIELD`, or `charliebot_store::run_records::OBSERVATION_REPO_PATH` \
           for a run record.",
  },
  OwnerRow {
    name: "base_branch",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::BASE_BRANCH_FIELD`.",
  },
  OwnerRow {
    name: "reply_sha256",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::cold_read::REPLY_SHA256_FIELD`, the digest key of a recorded reply check.",
  },
  OwnerRow {
    name: "task_type",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::TASK_TYPE_FIELD`.",
  },
  OwnerRow {
    name: "report_to",
    owner: "runtime/store",
    hint: "Use `charliebot_store::control_events::REPORT_TO_FIELD`.",
  },
  OwnerRow {
    name: "archived_by",
    owner: "runtime/store",
    hint: "Use `charliebot_store::control_events::ARCHIVED_BY_FIELD`.",
  },
  OwnerRow {
    name: "context_refs",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::CONTEXT_REFS_FIELD`; the retired task-spec list keeps its name there.",
  },
  OwnerRow {
    name: "worktree_path",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::OBSERVATION_WORKTREE_PATH`.",
  },
  OwnerRow {
    name: "local_pid",
    owner: "runtime/store",
    hint: "Use `charliebot_store::trigger_files::LOCAL_PID_KIND`.",
  },
  OwnerRow {
    name: "remote_pid",
    owner: "runtime/store",
    hint: "Use `charliebot_store::trigger_files::REMOTE_PID_KIND`.",
  },
  OwnerRow {
    name: "slurm_job",
    owner: "runtime/store",
    hint: "Use `charliebot_store::trigger_files::SLURM_JOB_KIND`.",
  },
  OwnerRow {
    name: "fire_at",
    owner: "runtime/store",
    hint: "Use `charliebot_store::trigger_files::FIRE_AT_FIELD`.",
  },
  OwnerRow {
    name: "exit_file",
    owner: "runtime/store",
    hint: "Use `charliebot_store::trigger_files::EXIT_FILE_FIELD`.",
  },
  OwnerRow {
    name: "delay_seconds",
    owner: "runtime/triggers",
    hint: "Use `charliebot_triggers::triggers::DELAY_SECONDS_FIELD`.",
  },
  OwnerRow {
    name: "login_watch",
    owner: "runtime/triggers",
    hint: "Use `charliebot_triggers::triggers::LOGIN_WATCH_SOURCE`.",
  },
  OwnerRow {
    name: "watch_targets",
    owner: "runtime/triggers",
    hint: "Use `charliebot_triggers::triggers::WATCH_TARGETS_FIELD`.",
  },
  OwnerRow {
    name: "job_id",
    owner: "runtime/triggers",
    hint: "Use `charliebot_triggers::triggers::JOB_ID_FIELD`.",
  },
  OwnerRow {
    name: "modelUsage",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::MODEL_USAGE`.",
  },
  OwnerRow {
    name: "active_backend",
    owner: "runtime/session-api",
    hint: "Use `charliebot_session_api::detail::ACTIVE_BACKEND_FIELD`.",
  },
  OwnerRow {
    name: "active_backend_type",
    owner: "runtime/session-api",
    hint: "Use `charliebot_session_api::detail::ACTIVE_BACKEND_TYPE_FIELD`.",
  },
  OwnerRow {
    name: "catchup_complete",
    owner: "runtime/session-api",
    hint: "Use `charliebot_session_api::api::CATCHUP_COMPLETE_FRAME`.",
  },
  OwnerRow {
    name: "parent_id",
    owner: "runtime/session-api",
    hint: "Use `charliebot_session_api::api::SESSION_TREE_PARENT_ID_QUERY`.",
  },
  OwnerRow {
    name: "include_archived",
    owner: "runtime/session-api",
    hint: "Use `charliebot_session_api::api::SESSION_TREE_INCLUDE_ARCHIVED_QUERY`.",
  },
  OwnerRow {
    name: "ColdReadSpec",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::routes::COLD_READ_SPEC_CLASS_NAME`.",
  },
  OwnerRow { name: "application/gzip", owner: "infra/compat", hint: MIME_HINT },
  OwnerRow {
    name: "application/json",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::mimetypes_table::APPLICATION_JSON`; the JSON response helpers, the session and \
           task routes' JSON bodies, and every client that sends a JSON body read it.",
  },
  OwnerRow { name: "application/msword", owner: "infra/compat", hint: MIME_HINT },
  OwnerRow {
    name: "application/octet-stream",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::mimetypes_table::APPLICATION_OCTET_STREAM`; the table's binary rows and Slack's \
           file upload read it.",
  },
  OwnerRow { name: "application/pdf", owner: "infra/compat", hint: MIME_HINT },
  OwnerRow { name: "application/vnd.ms-powerpoint", owner: "infra/compat", hint: MIME_HINT },
  OwnerRow { name: "application/x-7z-compressed", owner: "infra/compat", hint: MIME_HINT },
  OwnerRow { name: "application/zip", owner: "infra/compat", hint: MIME_HINT },
  OwnerRow { name: "font/woff", owner: "infra/compat", hint: MIME_HINT },
  OwnerRow { name: "image/gif", owner: "infra/compat", hint: MIME_HINT },
  OwnerRow { name: "image/heic", owner: "infra/compat", hint: MIME_HINT },
  OwnerRow { name: "image/jpeg", owner: "infra/compat", hint: MIME_HINT },
  OwnerRow { name: "image/png", owner: "infra/compat", hint: MIME_HINT },
  OwnerRow { name: "image/vnd.microsoft.icon", owner: "infra/compat", hint: MIME_HINT },
  OwnerRow { name: "image/webp", owner: "infra/compat", hint: MIME_HINT },
  OwnerRow {
    name: "text/event-stream",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::compression::TEXT_EVENT_STREAM`; the transport skip list, the server's identity \
           responder and Slack's MCP client read it.",
  },
  OwnerRow {
    name: "text/html",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::mimetypes_table::TEXT_HTML`; the auth gate's login-page check and Slack's \
           download check read it.",
  },
  OwnerRow {
    name: "text/plain",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::mimetypes_table::TEXT_PLAIN`; the table's text rows, the static-file fallback \
           and the websocket refusal read it.",
  },
  OwnerRow {
    name: "client_ts",
    owner: "infra/cli-common",
    hint: "Use `charliebot_cli_common::fields::CLIENT_TS`; the diag telemetry body and the voice startup body both \
           declare the browser's clock stamp.",
  },
  OwnerRow {
    name: "capture_settings",
    owner: "features/voice",
    hint: "Use `charliebot_voice::DEVICE_CAPTURE_SETTINGS_FIELD`; it names the browser's capture settings under \
           `audio.devices`.",
  },
  OwnerRow {
    name: "/static/",
    owner: "runtime/services",
    hint: "Use `charliebot_services::pages::STATIC_URL_PREFIX`; the router mounts it, the access-key gate leaves it \
           public, and the template engine inlines a stylesheet from it.",
  },
  OwnerRow {
    name: "static_asset_version",
    owner: "runtime/services",
    hint: "Use `charliebot_services::templating::STATIC_ASSET_VERSION_KEY`; every page context inserts its version \
           under it.",
  },
  OwnerRow {
    name: "web",
    owner: "runtime/services",
    hint: "Use `charliebot_services::pages::web_directory` for the frontend root, or its `web_templates_directory` \
           and `web_static_directory` for the web app's asset directories.",
  },
  OwnerRow {
    name: "templates",
    owner: "runtime/services",
    hint: "Use `charliebot_services::pages::package_templates_directory` for a page package's template directory, \
           or `web_templates_directory` for the web app's.",
  },
  OwnerRow {
    name: "static",
    owner: "runtime/services",
    hint: "Use `charliebot_services::pages::package_static_directory` for a page package's static directory, or \
           `web_static_directory` for the web app's.",
  },
  OwnerRow {
    name: "session_name",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::SESSION_NAME_FIELD`; the voice recordings page's rows carry a session's \
           display name under it.",
  },
  OwnerRow {
    name: "thinking_since",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::THINKING_SINCE`; the session listing, the sidebar status row and the \
           running-changed broadcast carry a live run's thinking start under it.",
  },
  OwnerRow {
    name: "run_backend",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::RUN_BACKEND`; the session listing and the chat page carry the backend a \
           live run resolved to under it.",
  },
  OwnerRow {
    name: "pool_member",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::model_pool::POOL_MEMBER_FIELD`; the chat page reads the member a pool session runs \
           on under it.",
  },
  OwnerRow {
    name: "Read",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::READ_TOOL`.",
  },
  OwnerRow {
    name: "Write",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::WRITE_TOOL`.",
  },
  OwnerRow {
    name: "Edit",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::EDIT_TOOL`.",
  },
  OwnerRow {
    name: "MultiEdit",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::MULTI_EDIT_TOOL`.",
  },
  OwnerRow {
    name: "NotebookEdit",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::NOTEBOOK_EDIT_TOOL`.",
  },
  OwnerRow {
    name: "Glob",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::GLOB_TOOL`.",
  },
  OwnerRow {
    name: "Grep",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::GREP_TOOL`.",
  },
  OwnerRow {
    name: "cost-state",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::COST_STATE`.",
  },
  OwnerRow {
    name: "Content-Type",
    owner: "infra/core",
    hint: "Use `charliebot_core::headers::CONTENT_TYPE`; the Google, Feishu and Devin token requests and the CLI's \
           request builders write the name.",
  },
  OwnerRow {
    name: "Accept-Encoding",
    owner: "infra/core",
    hint: "Use `charliebot_core::headers::ACCEPT_ENCODING`; the responses whose body varies by coding name it in \
           `Vary`, and the transport gzip appends it.",
  },
  OwnerRow {
    name: "Authorization",
    owner: "infra/core",
    hint: "Use `charliebot_core::headers::AUTHORIZATION`; a request names its bearer credential in it, and \
           `charliebot_core::headers::bearer_value` builds the value that it carries.",
  },
  OwnerRow {
    name: "x-goog-api-key",
    owner: "infra/core",
    hint: "Use `charliebot_core::headers::X_GOOG_API_KEY`; the Gemini live session and the Google search request state \
           the Google API key in it.",
  },
  OwnerRow {
    name: "application/x-www-form-urlencoded",
    owner: "infra/core",
    hint: "Use `charliebot_core::headers::FORM_URLENCODED`; the CLI's Google token requests state it, and the \
           multipart form reader selects the urlencoded parser by it.",
  },
  OwnerRow {
    name: "read_point_id",
    owner: "features/chat_threads",
    hint: "Use `ThreadPlatform::read_point_key` in `charliebot_chat_threads::thread_entry`.",
  },
  OwnerRow {
    name: "message_ids",
    owner: "features/chat_threads",
    hint: "Use `charliebot_chat_threads::thread_entry::MESSAGE_IDS`; the ack event and each platform's ack request \
           name the ids there.",
  },
  OwnerRow {
    name: "author_id",
    owner: "features/chat_threads",
    hint: "Use `charliebot_chat_threads::thread_read::AUTHOR_ID`; every message view in a thread read names the \
           author field from it.",
  },
  OwnerRow {
    name: "/proc/{pid}/environ",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::read_environ`.",
  },
  OwnerRow {
    name: "sender_role",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::SENDER_ROLE`, the platform block's key for the sender's role.",
  },
  OwnerRow {
    name: "tenant_key",
    owner: "features/chat_threads",
    hint: "Use `TENANT_KEY` in `features/chat_threads/src/platforms/feishu/fields.rs`.",
  },
  OwnerRow {
    name: "chat_id",
    owner: "features/chat_threads",
    hint: "Use `CHAT_ID` in `features/chat_threads/src/platforms/feishu/fields.rs`.",
  },
  OwnerRow {
    name: "root_id",
    owner: "features/chat_threads",
    hint: "Use `ROOT_ID` in `features/chat_threads/src/platforms/feishu/fields.rs`.",
  },
  OwnerRow {
    name: "message_type",
    owner: "features/chat_threads",
    hint: "Use `MESSAGE_TYPE` in `features/chat_threads/src/platforms/feishu/fields.rs`.",
  },
];

/// Plain path part names that other literals also spell, as a feature id or an asset path segment. Only the whole
/// argument of a path call (`join`, `Path::new`, `PathBuf::from`) names the directory, so only that fails.
const PATH_ARGUMENT_OWNER_TABLE: &[OwnerRow] = &[
  OwnerRow {
    name: "charliebot",
    owner: "infra/core",
    hint: "Use `charliebot_core::running_release::BINARY_NAME`, the name of the executable.",
  },
  OwnerRow {
    name: "artifacts",
    owner: "runtime/store",
    hint: "Use `charliebot_store::layout::artifacts_dir` or `ARTIFACTS_DIR_NAME`.",
  },
  OwnerRow {
    name: "skills",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::SKILLS_DIR_NAME`.",
  },
  OwnerRow {
    name: "memory",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::MEMORY_DIR_NAME`.",
  },
  OwnerRow {
    name: "entries",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::memory_entries_dir` or `MEMORY_ENTRIES_DIR_NAME`.",
  },
  OwnerRow {
    name: "rust",
    owner: "infra/core",
    hint: "Use `charliebot_core::compile_queue::cargo_workspace` or `cargo_target`.",
  },
];

/// Plain names that only an exact literal match catches. The path matcher reads a plain word as a path segment, so a
/// config key or a reply field with no separator would slip past it. These must match an exact string literal outside
/// their owner, so a raw field name cannot return unnoticed.
const EXACT_LITERAL_OWNER_TABLE: &[OwnerRow] = &[
  OwnerRow {
    name: "{platform}:{id}",
    owner: "runtime/store",
    hint: "Use `charliebot_store::mention_names::mention_key`.",
  },
  OwnerRow {
    name: "foreground-call",
    owner: "runtime/agents",
    hint: "Use `FOREGROUND_CALL_SUBCOMMAND` or `FOREGROUND_CALL_COMMAND` in `charliebot_agents::hook_commands`.",
  },
  OwnerRow {
    name: "foreground-cap",
    owner: "runtime/agents",
    hint: "Use `FOREGROUND_CAP_SUBCOMMAND` or `FOREGROUND_CAP_COMMAND` in `charliebot_agents::hook_commands`.",
  },
  OwnerRow {
    name: "scan-guard",
    owner: "runtime/agents",
    hint: "Use `SCAN_GUARD_SUBCOMMAND` or `SCAN_GUARD_COMMAND` in `charliebot_agents::hook_commands`.",
  },
  OwnerRow {
    name: "kill-guard",
    owner: "runtime/agents",
    hint: "Use `KILL_GUARD_SUBCOMMAND` or `KILL_GUARD_COMMAND` in `charliebot_agents::hook_commands`.",
  },
  OwnerRow {
    name: "secret-mask",
    owner: "runtime/agents",
    hint: "Use `SECRET_MASK_SUBCOMMAND` or `SECRET_MASK_COMMAND` in `charliebot_agents::hook_commands`.",
  },
  OwnerRow {
    name: "wait-guard",
    owner: "runtime/agents",
    hint: "Use `WAIT_GUARD_SUBCOMMAND` or `WAIT_GUARD_COMMAND` in `charliebot_agents::hook_commands`.",
  },
  OwnerRow {
    name: "read-budget",
    owner: "runtime/agents",
    hint: "Use `READ_BUDGET_SUBCOMMAND` or `READ_BUDGET_COMMAND` in `charliebot_agents::hook_commands`.",
  },
  OwnerRow {
    name: "read-only-guard",
    owner: "runtime/agents",
    hint: "Use `READ_ONLY_GUARD_SUBCOMMAND` or `READ_ONLY_GUARD_COMMAND` in `charliebot_agents::hook_commands`.",
  },
  OwnerRow {
    name: "push-guard",
    owner: "runtime/agents",
    hint: "Use `PUSH_GUARD_SUBCOMMAND` or `PUSH_GUARD_COMMAND` in `charliebot_agents::hook_commands`.",
  },
  OwnerRow {
    name: "outbound-guard",
    owner: "runtime/agents",
    hint: "Use `OUTBOUND_GUARD_SUBCOMMAND` or `OUTBOUND_GUARD_COMMAND` in `charliebot_agents::hook_commands`.",
  },
  OwnerRow {
    name: "compaction-context",
    owner: "runtime/agents",
    hint: "Use `COMPACTION_CONTEXT_SUBCOMMAND` or `COMPACTION_CONTEXT_COMMAND` in `charliebot_agents::hook_commands`.",
  },
  OwnerRow {
    name: ".br",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::static_files::brotli_path` or `BROTLI_SUFFIX`.",
  },
  OwnerRow {
    name: "ref:",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::expected_outputs::git_reference`.",
  },
  OwnerRow {
    name: "memory:",
    owner: "runtime/services",
    hint: "Read a memory ref through `charliebot_services::memory_hooks::memory_ref_id`.",
  },
  OwnerRow {
    name: "memory:{}",
    owner: "runtime/services",
    hint: "Build a memory ref through `charliebot_services::memory_hooks::memory_ref`.",
  },
  OwnerRow {
    name: "server_unavailable",
    owner: "infra/cli-common",
    hint: "Use `charliebot_cli_common::client::SERVER_UNAVAILABLE_CODE`.",
  },
  OwnerRow {
    name: "outcome_unknown",
    owner: "infra/cli-common",
    hint: "Use `charliebot_cli_common::client::OUTCOME_UNKNOWN_CODE`.",
  },
  OwnerRow {
    name: "extra_forbidden",
    owner: "infra/compat",
    hint: "Answer through `charliebot_compat::extract::extra_forbidden`.",
  },
  OwnerRow {
    name: "value_error",
    owner: "infra/compat",
    hint: "Answer through `charliebot_compat::extract::invalid_value`.",
  },
  OwnerRow {
    name: "literal_error",
    owner: "infra/compat",
    hint: "Answer through `charliebot_compat::extract::literal_error`.",
  },
  OwnerRow {
    name: "credentials",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::CREDENTIALS_DIR_NAME`, the profile home's directory of secret files.",
  },
  OwnerRow {
    name: "item.completed",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::CODEX_ITEM_COMPLETED`; the Codex translator and the usage waste scan read \
           the same `codex exec --json` log.",
  },
  OwnerRow {
    name: "demo",
    owner: "infra/html",
    hint: "Use `charliebot_html::fork_options::DEMO_CLASS`.",
  },
  OwnerRow {
    name: "no-demo",
    owner: "infra/html",
    hint: "Use `charliebot_html::fork_options::NO_DEMO_CLASS`.",
  },
  OwnerRow {
    name: "draft-",
    owner: "infra/html",
    hint: "Use `charliebot_html::draft_card::DRAFT_FRAGMENT_PREFIX`.",
  },
  OwnerRow {
    name: "$CHARLIEBOT_HOME",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::DISPLAY_HOME`, the profile home as a message or a task spec writes it.",
  },
  OwnerRow {
    name: "cron:",
    owner: "runtime/store",
    hint: "Build and read a cron fire's ids through `charliebot_store::cron_ids`.",
  },
  OwnerRow {
    name: ":leaf",
    owner: "runtime/store",
    hint: "Build and read a cron fire's ids through `charliebot_store::cron_ids`.",
  },
  OwnerRow {
    name: ":retry",
    owner: "runtime/store",
    hint: "Build and read a cron fire's ids through `charliebot_store::cron_ids`.",
  },
  OwnerRow {
    name: "'\\''",
    owner: "infra/core",
    hint: "Quote a shell word through `charliebot_core::shell_word`: `quoted`, or `quoted_if_needed`.",
  },
  OwnerRow {
    name: "'\"'\"'",
    owner: "infra/core",
    hint: "Quote a shell word through `charliebot_core::shell_word`: `quoted`, or `quoted_if_needed`.",
  },
  OwnerRow {
    name: "thread:",
    owner: "features/usage",
    hint: "Use `THREAD_PREFIX` in `features/usage/src/record_id.rs`, a prefix of a usage ledger `record_id`.",
  },
  OwnerRow {
    name: "master:",
    owner: "features/usage",
    hint: "Use `MASTER_PREFIX` in `features/usage/src/record_id.rs`, a prefix of a usage ledger `record_id`.",
  },
  OwnerRow {
    name: "call:",
    owner: "features/usage",
    hint: "Use `CALL_PREFIX` in `features/usage/src/record_id.rs`, a prefix of a usage ledger `record_id`.",
  },
  OwnerRow {
    name: "login:",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::host_auth_page::login_row_id` or `LOGIN_ROW_PREFIX`.",
  },
  OwnerRow {
    name: "login:{name}",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::host_auth_page::login_row_id` or `LOGIN_ROW_PREFIX`.",
  },
  OwnerRow {
    name: "login:{}",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::host_auth_page::login_row_id` or `LOGIN_ROW_PREFIX`.",
  },
  OwnerRow {
    name: "credentials_absent",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::slot_selector::REASON_CREDENTIALS_ABSENT`.",
  },
  OwnerRow {
    name: "--check-config",
    owner: "infra/core",
    hint: "Use `charliebot_core::server_flags::CHECK_CONFIG_FLAG`.",
  },
  OwnerRow {
    name: "/sessions/{session_id}/events",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::session_links::EVENTS_PAGE_ROUTE`, or `events_page_session` to match a path.",
  },
  OwnerRow {
    name: "/api/sessions/",
    owner: "runtime/session-api",
    hint: "Use `charliebot_session_api::api::SESSIONS_PATH`, the prefix of the session routes.",
  },
  OwnerRow {
    name: "user_action",
    owner: "infra/core",
    hint: "Use `charliebot_core::waiting_kind::USER_ACTION`, a user-only kind of a Waiting on you item.",
  },
  OwnerRow {
    name: "opus",
    owner: "infra/core",
    hint: "Use `charliebot_core::model_id::CLAUDE_FAMILIES`, the Claude family names.",
  },
  OwnerRow {
    name: "sonnet",
    owner: "infra/core",
    hint: "Use `charliebot_core::model_id::CLAUDE_FAMILIES`, the Claude family names.",
  },
  OwnerRow {
    name: "fable",
    owner: "infra/core",
    hint: "Use `charliebot_core::model_id::CLAUDE_FAMILIES`, the Claude family names.",
  },
  OwnerRow {
    name: "landed:",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::completion::LANDING_REF_PREFIX`, the prefix of a landing entry in `result_refs`.",
  },
  OwnerRow {
    name: "run:{}",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::completion::RUN_REF_PREFIX`, the prefix of a run entry in `result_refs`.",
  },
  OwnerRow {
    name: "ended_at",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::ENDED_AT_FIELD`, a field of a run record.",
  },
  OwnerRow {
    name: "sensitive",
    owner: "infra/core",
    hint: "Use `charliebot_core::auto_reply_row::RowReason::Sensitive`, a reason an `auto_reply_skipped` row stores.",
  },
  OwnerRow {
    name: "external",
    owner: "infra/core",
    hint: "Use `charliebot_core::auto_reply_row::RowReason::External`, a reason an `auto_reply_skipped` row stores.",
  },
  OwnerRow {
    name: "undecided",
    owner: "infra/core",
    hint: "Use `charliebot_core::auto_reply_row::RowReason::Undecided`, a reason an `auto_reply_skipped` row stores.",
  },
  OwnerRow {
    name: "<synthetic>",
    owner: "infra/core",
    hint: "Use `charliebot_core::model_id::SYNTHETIC_MODEL`.",
  },
  OwnerRow {
    name: "cooldowns",
    owner: "runtime/services",
    hint: "Use `charliebot_services::usage::PANEL_COOLDOWNS`.",
  },
  OwnerRow {
    name: "BatchMode=yes",
    owner: "infra/core",
    hint: "Use `charliebot_core::ssh::BATCH_MODE_OPTION`.",
  },
  OwnerRow {
    name: "ConnectTimeout=10",
    owner: "infra/core",
    hint: "Use `charliebot_core::ssh::connect_timeout_option`.",
  },
  OwnerRow {
    name: "ControlPath={}/%C",
    owner: "infra/core",
    hint: "Use `charliebot_core::ssh::control_path_option`; a reuser finds the master only under the same socket name.",
  },
  OwnerRow {
    name: "Bash",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::SHELL_TOOL`; it names the shell tool in the Claude Code, Codex and \
           charlie_code events.",
  },
  OwnerRow {
    name: "server.port",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::update_server_port`; the config module owns this key's YAML update.",
  },
  OwnerRow {
    name: "/proc",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::PROC_ROOT`, or `list_process_dirs` to list its pid directories.",
  },
  OwnerRow {
    name: "/proc/{pid}/exe",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::read_process_executable`.",
  },
  OwnerRow {
    name: "/proc/{pid}/stat",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::read_pid_stat`, or `read_stat_text` with `parse_stat_fields`.",
  },
  OwnerRow {
    name: "/proc/{pid}/status",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::read_status_text`.",
  },
  OwnerRow {
    name: "/proc/{pid}/cmdline",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::read_cmdline` with `process_dir`.",
  },
  OwnerRow {
    name: "/proc/{pid}/comm",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::read_command_name`.",
  },
  OwnerRow {
    name: "/proc/{pid}/cwd",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::read_link_target` with `CWD_LINK`.",
  },
  OwnerRow {
    name: "/proc/{pid}/root",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::read_link_target` with `ROOT_LINK`.",
  },
  OwnerRow {
    name: "/proc/{pid}/fd",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::read_fd_targets`.",
  },
  OwnerRow {
    name: "/proc/{pid}/maps",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::read_maps`.",
  },
  OwnerRow {
    name: "/proc/{pid}/mem",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::open_memory`.",
  },
  OwnerRow {
    name: "/proc/self/io",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::read_self_storage_reads`.",
  },
  OwnerRow {
    name: "chrome",
    owner: "infra/core",
    hint: "Use `charliebot_core::cgroup::CHROME_EXE`.",
  },
  OwnerRow {
    name: "offline-shell-worker.js",
    owner: "app/server",
    hint: "Use `crate::inline_js::OFFLINE_SHELL_WORKER_TEMPLATE_NAME`.",
  },
  OwnerRow {
    name: "acceptance",
    owner: "runtime/store",
    hint: "Use `charliebot_store::metadata::ACCEPTANCE_FIELD`; the retired task-spec list keeps its name there.",
  },
  OwnerRow {
    name: "actor",
    owner: "runtime/store",
    hint: "Use `charliebot_store::control_events::ACTOR_FIELD`.",
  },
  OwnerRow {
    name: "pending_draft",
    owner: "runtime/store",
    hint: "Use `charliebot_store::projection::PENDING_DRAFT_FIELD`; the session bootstrap, the chat page's context and \
           the switch helper read the key there.",
  },
  OwnerRow {
    name: "sessions_root",
    owner: "runtime/session-api",
    hint: "Render it from `charliebot_session_api::shell_config::ShellConfig::document`.",
  },
  OwnerRow {
    name: "older_for_you",
    owner: "runtime/session-api",
    hint: "Use `charliebot_session_api::detail::OLDER_FOR_YOU_FIELD`.",
  },
  OwnerRow {
    name: "new_since_seen_count",
    owner: "runtime/session-api",
    hint: "Use `charliebot_session_api::detail::NEW_SINCE_SEEN_COUNT_FIELD`.",
  },
  OwnerRow {
    name: "event_count",
    owner: "runtime/store",
    hint: "Use `charliebot_store::projection::EVENT_COUNT_FIELD`; the session bootstrap, the chat page's context, the \
           session reader and the release fake use the key there.",
  },
  OwnerRow {
    name: "credential",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::CREDENTIAL_KEY`.",
  },
  OwnerRow {
    name: "api_key",
    owner: "infra/core",
    hint: "Use `charliebot_core::credentials::API_KEY_FIELD`.",
  },
  OwnerRow {
    name: "access_key",
    owner: "infra/core",
    hint: "Read it through `charliebot_core::credentials::Credentials::access_key` or `require_access_key`; the field \
           name is `charliebot_core::credentials::ACCESS_KEY_FIELD`.",
  },
  OwnerRow {
    name: "bot_token",
    owner: "infra/core",
    hint: "Use `charliebot_core::credentials::BOT_TOKEN_FIELD`; the Slack and Discord sections of \
           credentials.yaml hold a bot's token under it.",
  },
  OwnerRow {
    name: "rateLimitType",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::RATE_LIMIT_TYPE`; every reader of a `rate_limit_info` object names the \
           field there.",
  },
  OwnerRow {
    name: "person",
    owner: "features/chat_threads",
    hint: "Use `charliebot_chat_threads::thread_read::PERSON`; every message view in a thread read names the person \
           field from it.",
  },
  OwnerRow {
    name: "session_backend",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::backend_pool::ROUTER_SESSION_BACKEND_FIELD`; the backend router request names the \
           delegating session's backend under it.",
  },
  OwnerRow {
    name: "cooling_until",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::backend_pool::ROUTER_CANDIDATE_COOLING_UNTIL_FIELD`; the backend router candidate \
           object carries its recovery time under it.",
  },
  OwnerRow {
    name: "routed",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::backend_pool::RouterAnswer` and `ROUTER_ROUTED_FIELD`; the backend router answers \
           through them.",
  },
  OwnerRow {
    name: "prompt_overlay",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::OPTION_PROMPT_OVERLAY_KEY`; the option record's writer and reader and \
           `charliebot config get backends` name the key from it.",
  },
  OwnerRow {
    name: "billing",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::OPTION_BILLING_KEY`; the option record's writer and reader and `charliebot \
           config get backends` name the key from it.",
  },
  OwnerRow {
    name: "charliebot_home",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::CHARLIEBOT_HOME_KEY`; `CharlieBotConfig` owns its top-level keys.",
  },
  OwnerRow {
    name: "headless_chrome_bin",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::HEADLESS_CHROME_BIN_KEY`; `CharlieBotConfig` owns its top-level keys.",
  },
  OwnerRow {
    name: "remote_run",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::REMOTE_RUN_KEY` or serialize `RemoteRunConfig`; `infra/core` owns its schema.",
  },
  OwnerRow {
    name: "subprocess_buffer_limit_mb",
    owner: "infra/core",
    hint: "Render `ServerConfig` through `ServerConfig::dump_json` in `infra/core`.",
  },
  OwnerRow {
    name: "session_memory_max_mb",
    owner: "infra/core",
    hint: "Render `ServerConfig` through `ServerConfig::dump_json` in `infra/core`.",
  },
  OwnerRow {
    name: "session_swap_max_mb",
    owner: "infra/core",
    hint: "Render `ServerConfig` through `ServerConfig::dump_json` in `infra/core`.",
  },
  OwnerRow {
    name: "session_tasks_max",
    owner: "infra/core",
    hint: "Render `ServerConfig` through `ServerConfig::dump_json` in `infra/core`.",
  },
  OwnerRow {
    name: "min_free_disk_gib",
    owner: "infra/core",
    hint: "Render `ServerConfig` through `ServerConfig::dump_json` in `infra/core`.",
  },
  OwnerRow {
    name: "workspace_dirs",
    owner: "infra/core",
    hint: "Serialize `PathsConfig` from `infra/core` instead of spelling its fields.",
  },
  OwnerRow {
    name: "worktree_dir",
    owner: "infra/core",
    hint: "Serialize `PathsConfig` from `infra/core` instead of spelling its fields.",
  },
  OwnerRow {
    name: "scratch_dir",
    owner: "infra/core",
    hint: "Serialize `PathsConfig` from `infra/core` instead of spelling its fields.",
  },
  OwnerRow {
    name: "remote_base",
    owner: "infra/core",
    hint: "Serialize `RemoteRunConfig` from `infra/core` instead of spelling its fields.",
  },
  OwnerRow {
    name: "home_services",
    owner: "infra/core",
    hint: "Serialize `UiConfig` from `infra/core` instead of spelling its fields.",
  },
  OwnerRow {
    name: "user_token_command",
    owner: "infra/core",
    hint: "Serialize `GithubConfig` from `infra/core` instead of spelling its fields.",
  },
  OwnerRow {
    name: "app_token_command",
    owner: "infra/core",
    hint: "Serialize `GithubConfig` from `infra/core` instead of spelling its fields.",
  },
  OwnerRow {
    name: "scheduled_tasks",
    owner: "features/cron",
    hint: "Use `charliebot_cron::seed::SCHEDULED_TASKS_KEY`; the repo's `configs/cron.default.yaml` names its task list \
           there.",
  },
  OwnerRow {
    name: "code_server",
    owner: "features/code_server",
    hint: "Use `CodeServerConfig::KEY` in the crate's config module, the owner of the `code_server:` section.",
  },
  OwnerRow {
    name: "cron_steps",
    owner: "features/cron",
    hint: "Use `charliebot_cron::SEQUENCE_KIND`, the `sequence_ref.kind` of a cron task's step run.",
  },
  OwnerRow {
    name: "systemd-run",
    owner: "infra/core",
    hint: "Use `charliebot_core::systemd::RUN_BINARY`.",
  },
  OwnerRow {
    name: "systemctl",
    owner: "infra/core",
    hint: "Use `charliebot_core::systemd::CONTROL_BINARY`.",
  },
  OwnerRow {
    name: "projects",
    owner: "backends/all",
    hint: "Use `charliebot_backends::drivers::claude_code::login_dirs::PROJECTS_DIR_NAME`.",
  },
  OwnerRow {
    name: "cmdline",
    owner: "infra/core",
    hint: "Use `charliebot_core::proc_identity::read_cmdline` to read it and `CMDLINE_FIELD` to name it.",
  },
  OwnerRow {
    name: "/host-auth",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::host_auth_page::PAGE_PATH`.",
  },
  OwnerRow {
    name: "foreground-guard",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::foreground::call::GUARD_SUBCOMMAND`; the guard unit's spawn and the CLI's dispatch \
           read it.",
  },
  OwnerRow {
    name: "separator",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::SEPARATOR_ROLE`.",
  },
  OwnerRow {
    name: "scheduler",
    owner: "runtime/services",
    hint: "Use `charliebot_services::service_names::SCHEDULER`.",
  },
  OwnerRow {
    name: "merge_pool",
    owner: "runtime/services",
    hint: "Use `charliebot_services::service_names::MERGE_POOL`.",
  },
  OwnerRow {
    name: "HOME",
    owner: "infra/core",
    hint: "Use `charliebot_core::paths::HOME_ENV` for the name in a child's environment map; read this process's home \
           with `process_home`.",
  },
  OwnerRow {
    name: "thinking_tokens",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_logs::THINKING_TOKENS_SUBTYPE`.",
  },
  OwnerRow {
    name: "origin",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::REMOTE_NAME`, the remote that the clones fetch from and push to.",
  },
  OwnerRow {
    name: "hookSpecificOutput",
    owner: "infra/core",
    hint: "Use `charliebot_core::hooks::HOOK_SPECIFIC_OUTPUT_FIELD`, the envelope key of a hook answer.",
  },
  OwnerRow {
    name: "hookEventName",
    owner: "infra/core",
    hint: "Use `charliebot_core::hooks::HOOK_EVENT_NAME_FIELD`, the key that names the hook event in an answer.",
  },
  OwnerRow {
    name: "permissionDecision",
    owner: "infra/core",
    hint: "Use `charliebot_core::hooks::PERMISSION_DECISION_FIELD`, the key of a hook answer's allow or deny decision.",
  },
  OwnerRow {
    name: "additionalContext",
    owner: "infra/core",
    hint: "Use `charliebot_core::hooks::ADDITIONAL_CONTEXT_FIELD`, the key of the context a hook answer adds.",
  },
  OwnerRow {
    name: "next_cursor",
    owner: "infra/core",
    hint: "Use `charliebot_core::paging::NEXT_CURSOR`, the key of a paged list response's next-page cursor.",
  },
  OwnerRow {
    name: "needs_user",
    owner: "runtime/services",
    hint: "Use `charliebot_services::host_row::RowState::NeedsUser.id()`, the state word of a host row that asks the \
           user.",
  },
  OwnerRow {
    name: "cache_read",
    owner: "runtime/services",
    hint: "Use `charliebot_services::usage::SNAPSHOT_CACHE_READ_TOKENS` for the cache-read token category.",
  },
  OwnerRow {
    name: "cache_write",
    owner: "runtime/services",
    hint: "Use `charliebot_services::usage::SNAPSHOT_CACHE_WRITE_TOKENS` for the cache-write token category.",
  },
  OwnerRow {
    name: "XDG_DATA_HOME",
    owner: "infra/core",
    hint: "Use `charliebot_core::paths::XDG_DATA_HOME_ENV`; the Devin backend reads it and the OpenCode backend sets it \
           through that const.",
  },
  OwnerRow {
    name: "refs/heads/",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::HEADS_REF_PREFIX`, or `charliebot_core::git::heads_ref` for a branch's ref.",
  },
  OwnerRow {
    name: "GIT_DIR",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::GIT_DIR_ENV`, the variable that points a git call at a repository.",
  },
  OwnerRow {
    name: "GIT_WORK_TREE",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::GIT_WORK_TREE_ENV`, the variable that points a git call at a work tree.",
  },
  OwnerRow {
    name: "GIT_TERMINAL_PROMPT",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::GIT_TERMINAL_PROMPT_ENV` with `GIT_TERMINAL_PROMPT_OFF`.",
  },
  OwnerRow {
    name: "GIT_OPTIONAL_LOCKS",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::GIT_OPTIONAL_LOCKS_ENV` with `GIT_OPTIONAL_LOCKS_OFF` to turn optional locks off.",
  },
  OwnerRow {
    name: "CODEX_HOME",
    owner: "infra/core",
    hint: "Use `charliebot_core::home::CODEX_HOME_ENV`; the Codex backend and the review reads both read the variable \
           through that const and resolve the home with `codex_home_dir`.",
  },
  OwnerRow {
    name: "thread.started",
    owner: "runtime/services",
    hint: "Use `charliebot_services::usage::CODEX_THREAD_STARTED`; the Codex translator, the usage capture and the \
           review reads all match the codex thread-start event through that const.",
  },
  OwnerRow {
    name: "XDG_CACHE_HOME",
    owner: "infra/core",
    hint: "Use `charliebot_core::paths::XDG_CACHE_HOME_ENV`; the OpenCode backend sets it and the scan guard reads it \
           through that const.",
  },
  OwnerRow {
    name: "VIRTUAL_ENV",
    owner: "infra/core",
    hint: "Use `charliebot_core::paths::VIRTUAL_ENV_ENV`; the agent environment and the scan guard read the variable \
           through that const.",
  },
  OwnerRow {
    name: "https://api.github.com/",
    owner: "infra/core",
    hint: "Use `charliebot_core::github_rest::API_BASE`, and append the request path to it.",
  },
  OwnerRow {
    name: "https://github.com/",
    owner: "infra/core",
    hint: "Use `charliebot_core::github_rest::WEB_BASE`, the https base of a GitHub web page.",
  },
  OwnerRow {
    name: "github.com",
    owner: "infra/core",
    hint: "Use `charliebot_core::github_rest::WEB_HOST`, or `WEB_BASE` for the https base of a web page.",
  },
  OwnerRow {
    name: "github\\.com",
    owner: "infra/core",
    hint: "Build the pattern from `regex::escape(charliebot_core::github_rest::WEB_BASE)`.",
  },
  OwnerRow {
    name: "repos/{repo}/pulls",
    owner: "infra/core",
    hint: "Use `charliebot_core::github_rest::pulls_path`.",
  },
  OwnerRow {
    name: "repos/{repo}/pulls/{number}",
    owner: "infra/core",
    hint: "Use `charliebot_core::github_rest::pull_path`.",
  },
  OwnerRow {
    name: "repos/{repo}/issues/{number}/comments",
    owner: "infra/core",
    hint: "Use `charliebot_core::github_rest::issue_comments_path`.",
  },
  OwnerRow {
    name: "application/vnd.github+json",
    owner: "infra/core",
    hint: "Use `charliebot_core::github_rest::ACCEPT_JSON`, the Accept media type of a GitHub REST JSON call.",
  },
  OwnerRow {
    name: "application/vnd.github.raw+json",
    owner: "infra/core",
    hint: "Use `charliebot_core::github_rest::ACCEPT_RAW`, the Accept media type of a file's raw body.",
  },
  OwnerRow {
    name: "X-GitHub-Api-Version",
    owner: "infra/core",
    hint: "Use `charliebot_core::github_rest::API_VERSION_HEADER`, and send `API_VERSION` with it.",
  },
  OwnerRow {
    name: "2022-11-28",
    owner: "infra/core",
    hint: "Use `charliebot_core::github_rest::API_VERSION`, the REST API version that every call requests.",
  },
  OwnerRow {
    name: "x-ratelimit-remaining",
    owner: "infra/core",
    hint: "Use `charliebot_core::github_rest::RATE_LIMIT_REMAINING_HEADER`.",
  },
  OwnerRow {
    name: "x-ratelimit-reset",
    owner: "infra/core",
    hint: "Use `charliebot_core::github_rest::RATE_LIMIT_RESET_HEADER`.",
  },
  OwnerRow {
    name: ".zst",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_logs::COMPRESSED_SUFFIX`, the suffix of a compressed run log.",
  },
  OwnerRow {
    name: "slack_auto_reply",
    owner: "infra/core",
    hint: "Use `charliebot_core::cron_handler::SLACK_AUTO_REPLY`, the handler name that the cron task files bind to.",
  },
  OwnerRow {
    name: "host_auth.browser_logins",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::HOST_AUTH_BROWSER_LOGINS_PATH`.",
  },
  OwnerRow {
    name: "github.user_token_command",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::GITHUB_USER_TOKEN_COMMAND_PATH`.",
  },
  OwnerRow {
    name: "github.app_token_command",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::GITHUB_APP_TOKEN_COMMAND_PATH`.",
  },
  OwnerRow {
    name: "code_server.bin",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::CODE_SERVER_BIN_PATH`.",
  },
  OwnerRow {
    name: "publish.command",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::PUBLISH_COMMAND_PATH`.",
  },
  OwnerRow {
    name: "backends.routing.command",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::BACKENDS_ROUTING_COMMAND_PATH`.",
  },
  OwnerRow {
    name: "disk_sweep.reference_command",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::DISK_SWEEP_REFERENCE_COMMAND_PATH`.",
  },
  OwnerRow {
    name: "voice.default_backend",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::VOICE_DEFAULT_BACKEND_PATH`.",
  },
  OwnerRow {
    name: "voice.backends",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::VOICE_BACKENDS_PATH`.",
  },
  OwnerRow {
    name: "voice.talk.trial.credential",
    owner: "infra/core",
    hint: "Use `charliebot_core::config::VOICE_TALK_TRIAL_CREDENTIAL_PATH`.",
  },
  OwnerRow {
    name: "ssh",
    owner: "infra/core",
    hint: "Use `charliebot_core::ssh::SSH_PROGRAM`, or `SSH_SCHEME` for the ssh URL scheme.",
  },
  OwnerRow {
    name: "git",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::GIT_PROGRAM`, or `GIT_SCHEME` for the git URL scheme.",
  },
  OwnerRow {
    name: "--git-dir",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::GIT_DIR_OPTION`, or `GLOBAL_VALUE_OPTIONS` to skip git's global options.",
  },
  OwnerRow {
    name: "--work-tree",
    owner: "infra/core",
    hint: "Use `charliebot_core::git::WORK_TREE_OPTION`, or `GLOBAL_VALUE_OPTIONS` to skip git's global options.",
  },
  OwnerRow {
    name: "gh",
    owner: "infra/core",
    hint: "Use `charliebot_core::gh::GH_PROGRAM`, the GitHub CLI's executable name.",
  },
  OwnerRow {
    name: "draft_id",
    owner: "infra/cli-common",
    hint: "Use `charliebot_cli_common::draft::DRAFT_ID`, the draft's id field.",
  },
  OwnerRow {
    name: "reply_to",
    owner: "infra/cli-common",
    hint: "Use `charliebot_cli_common::draft::REPLY_TO`, the draft event's Slack message field.",
  },
  OwnerRow {
    name: "is_api_error_message",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::IS_API_ERROR_MESSAGE`, the Claude Code field that marks a synthetic API \
           error message.",
  },
];

/// The phrases that one crate owns: the response detail sentences that a route answers with, the log
/// event names a request path writes, and the help text that several commands print. A site reads
/// the owner's const, so a reworded phrase reaches every site at once. Each row matches its phrase
/// whole: a phrase splits on no separator that the name rules could match.
const PHRASE_OWNER_TABLE: &[OwnerRow] = &[
  OwnerRow {
    name: "task {session_id} not found",
    owner: "runtime/store",
    hint: "Use `charliebot_store::StoreError::task_not_found`.",
  },
  OwnerRow {
    name: "session {session_id} not found",
    owner: "runtime/store",
    hint: "Use `charliebot_store::StoreError::session_not_found`.",
  },
  OwnerRow {
    name: "%Y-%m-%d %H:%M %Z",
    owner: "infra/core",
    hint: "Use `charliebot_core::instance_zone::stamp` or `stamp_text`.",
  },
  OwnerRow {
    name: "text/html; charset=utf-8",
    owner: "infra/compat",
    hint: "Build the response with `charliebot_compat::responses::html`, and set its status when it is not 200.",
  },
  OwnerRow {
    name: "not selectable",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::provider_refusal::NOT_SELECTABLE`.",
  },
  OwnerRow {
    name: "stopped from outside CharlieBot by SIGTERM",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::OutsideStop::cause`.",
  },
  OwnerRow {
    name: "cut by a host reboot",
    owner: "runtime/store",
    hint: "Use `charliebot_store::run_records::OutsideStop::cause`.",
  },
  OwnerRow {
    name: "Session ID (optional; taken from the CHARLIEBOT_SESSION_ID the server writes into the master environment)",
    owner: "infra/cli-common",
    hint: "Use `charliebot_cli_common::resolve::SESSION_HELP`.",
  },
  OwnerRow {
    name: "draft body is empty",
    owner: "runtime/services",
    hint: "Use `charliebot_services::draft::EMPTY_BODY`.",
  },
  OwnerRow {
    name: "[User message]",
    owner: "infra/core",
    hint: "Use `charliebot_core::turn_labels::USER_MESSAGE`; the usage waste scan reads the label back from a run's launch \
           text.",
  },
  OwnerRow {
    name: "[Scheduled trigger] ",
    owner: "infra/core",
    hint: "Use `charliebot_core::turn_labels::SCHEDULED_TRIGGER`; the usage waste scan reads the label back from a run's launch \
           text.",
  },
  OwnerRow {
    name: "[Scheduled trigger fired",
    owner: "infra/core",
    hint: "Use `charliebot_core::turn_labels::TRIGGER_FIRED`; the usage waste scan reads the label back from a run's launch \
           text.",
  },
  OwnerRow {
    name: "[Artifact comments",
    owner: "infra/core",
    hint: "Use `charliebot_core::page_answer_message::HEADER_PREFIX`.",
  },
  OwnerRow {
    name: "[Diff comments",
    owner: "infra/core",
    hint: "Use `charliebot_core::click_headers::DIFF_COMMENTS_PREFIX`.",
  },
  OwnerRow {
    name: "[Status · Waiting on you]",
    owner: "infra/core",
    hint: "Use `charliebot_core::click_headers::STATUS_CLICK`.",
  },
  OwnerRow {
    name: "[AI auto reply]",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::AI_AUTO_REPLY_PREFIX`.",
  },
  OwnerRow {
    name: "## Expected Outputs",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::expected_outputs`: `HEADING`, `NONE_SECTION` or `with_output`.",
  },
  OwnerRow {
    name: "## Source Files",
    owner: "runtime/tasks",
    hint: "Use the section name consts in `charliebot_tasks::task_spec_headings`.",
  },
  OwnerRow {
    name: "Source Files",
    owner: "runtime/tasks",
    hint: "Use the section name consts in `charliebot_tasks::task_spec_headings`.",
  },
  OwnerRow {
    name: "Required Behavior",
    owner: "runtime/tasks",
    hint: "Use the section name consts in `charliebot_tasks::task_spec_headings`.",
  },
  OwnerRow {
    name: "Acceptance Tests",
    owner: "runtime/tasks",
    hint: "Use the section name consts in `charliebot_tasks::task_spec_headings`.",
  },
  OwnerRow {
    name: "Reviewer Checklist",
    owner: "runtime/tasks",
    hint: "Use the section name consts in `charliebot_tasks::task_spec_headings`.",
  },
  OwnerRow {
    name: "- (none)",
    owner: "runtime/store",
    hint: "Use `charliebot_store::test_conditions::NONE_LINE`, or `charliebot_store::task_spec_none_line!()` in a \
           `concat!`; every task spec section writes it when empty.",
  },
  OwnerRow {
    name: "cold-read reader fault after {tries} reads: {reason}",
    owner: "runtime/tasks",
    hint: "Use `charliebot_tasks::cold_read_reread::reader_fault_message`; every check that ends on a reader fault \
           words it there.",
  },
  OwnerRow {
    name: "Field required",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::extract::FIELD_REQUIRED`; it is the pydantic message for a missing required \
           field.",
  },
  OwnerRow {
    name: "Extra inputs are not permitted",
    owner: "infra/compat",
    hint: "Use `charliebot_compat::extract::EXTRA_FORBIDDEN`; it is the pydantic message for a field the model \
           forbids.",
  },
  OwnerRow {
    name: "Session not found",
    owner: "runtime/store",
    hint: "Use `charliebot_store::SESSION_NOT_FOUND_DETAIL`; every route that answers a missing session reads its \
           detail from there.",
  },
  OwnerRow {
    name: "session backend resolution requires a configured backends.options entry",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::model_pool::MISSING_BACKEND_OPTION`; every path that resolves a session's backend \
           reads its refusal there.",
  },
  OwnerRow {
    name: "Exception in ASGI application",
    owner: "infra/core",
    hint: "Use `charliebot_core::event_types::REQUEST_EXCEPTION_EVENT`; every request path that logs an escaped error \
           names the event there.",
  },
];

/// The hook command lines. A row matches the bare line and the line followed by arguments, because
/// a launch may pass flags that the phrase table's whole-literal match would let through.
const COMMAND_OWNER_TABLE: &[OwnerRow] = &[
  OwnerRow {
    name: "charliebot foreground-call",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::hook_commands::FOREGROUND_CALL_COMMAND`.",
  },
  OwnerRow {
    name: "charliebot foreground-cap",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::hook_commands::FOREGROUND_CAP_COMMAND`.",
  },
  OwnerRow {
    name: "charliebot scan-guard",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::hook_commands::SCAN_GUARD_COMMAND`.",
  },
  OwnerRow {
    name: "charliebot kill-guard",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::hook_commands::KILL_GUARD_COMMAND`.",
  },
  OwnerRow {
    name: "charliebot secret-mask",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::hook_commands::SECRET_MASK_COMMAND`.",
  },
  OwnerRow {
    name: "charliebot wait-guard",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::hook_commands::WAIT_GUARD_COMMAND`.",
  },
  OwnerRow {
    name: "charliebot read-budget",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::hook_commands::READ_BUDGET_COMMAND`.",
  },
  OwnerRow {
    name: "charliebot read-only-guard",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::hook_commands::READ_ONLY_GUARD_COMMAND`.",
  },
  OwnerRow {
    name: "charliebot push-guard",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::hook_commands::PUSH_GUARD_COMMAND`.",
  },
  OwnerRow {
    name: "charliebot outbound-guard",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::hook_commands::OUTBOUND_GUARD_COMMAND`.",
  },
  OwnerRow {
    name: "charliebot compaction-context",
    owner: "runtime/agents",
    hint: "Use `charliebot_agents::hook_commands::COMPACTION_CONTEXT_COMMAND`.",
  },
];

/// The event names that the output formats of Claude Code, Codex and Charlie Code also use. A backend spelling one
/// of them may be writing that output, so the owner rule cannot tell the two apart, and these stay unprotected.
const EXTERNAL_EVENT_NAMES: [&str; 14] = [
  "tool_use",
  "tool_result",
  "input_tokens",
  "output_tokens",
  "total_cost_usd",
  "agent_message",
  "compact_boundary",
  "compact_metadata",
  "pre_tokens",
  "post_tokens",
  "context_tokens",
  "context_full",
  "command_progress",
  "session_id",
];

/// The owner rows for the event names: the production literal values of `infra/core`'s `event_types.rs`.
/// Each name is owned by `infra/core`, so a new const there is protected with no table edit.
/// A value without `_` stays unprotected: it is a single word with other meanings in the same code.
fn event_name_rows(workspace: &'static Workspace) -> Vec<OwnerRow> {
  const EVENT_NAME_HINT: &str =
    "Reference the const in `charliebot_core::event_types` that holds this name.";
  let krate =
    workspace.crates.iter().find(|item| item.key() == "infra/core").unwrap_or_else(|| {
      panic!("infra/core holds the event names; the owner rule has no owner without it")
    });
  let module = krate
    .targets
    .iter()
    .flat_map(|target| target.modules.values())
    .find(|module| module.file.ends_with("event_types.rs"))
    .unwrap_or_else(|| {
      panic!("infra/core holds event_types.rs; the owner rule has no owner without it")
    });
  let mut names: Vec<&str> = module
    .literals
    .iter()
    .map(|literal| literal.value.as_str())
    .filter(|value| {
      !value.contains(char::is_whitespace)
        && value.contains('_')
        && !EXTERNAL_EVENT_NAMES.contains(value)
    })
    .collect();
  names.sort_unstable();
  names.dedup();
  names
    .into_iter()
    .map(|name| OwnerRow { name, owner: "infra/core", hint: EVENT_NAME_HINT })
    .collect()
}

/// A class of names that one crate must hold. A production literal that `name_of` maps to a name counts toward the
/// crates that spell that name. A name spelled in two or more crates fails.
struct SpellingClass {
  name_of: fn(&Site) -> Option<String>,
  hint: &'static str,
}

const ENVIRONMENT_HINT: &str = "Name it once, as a const in its owner module (infra/core for CHARLIEBOT_ names), and \
                                reference that const from the other crates.";

const ROUTE_HINT: &str = "Export the path as a `pub const` from the crate that registers its route, and reference that \
                          const from the other crates. `charliebot_cli_common::route::fill` fills its `{}` parameters.";

const PACKAGE_HINT: &str = "Export the label as `pub const PACKAGE` from the crate that registers the package, and \
                            reference that const from the composition list and from every other crate that names the \
                            package.";

/// The environment variable names: `CHARLIEBOT_` followed by one or more of `A-Z`, `0-9` and `_`. The route paths: the
/// part of a literal from `/api/` on, with each `{...}` parameter written `{}`. The package labels: `backends.` or
/// `features.` followed by a lowercase name.
const SPELLING_CLASSES: &[SpellingClass] = &[
  SpellingClass { name_of: environment_name, hint: ENVIRONMENT_HINT },
  SpellingClass { name_of: route_name, hint: ROUTE_HINT },
  SpellingClass { name_of: package_label_name, hint: PACKAGE_HINT },
];

/// A production string literal and where it sits.
struct Site {
  krate: String,
  file: String,
  line: usize,
  value: String,
  path_arg: bool,
  prefix_arg: bool,
}

impl Site {
  fn location(&self) -> String {
    format!("{}:{}", self.file, self.line)
  }
}

/// Every production literal of the workspace that `keep` selects, sorted by file and line. A literal that holds no
/// whitespace is a name, which the name rules read. One that holds whitespace is a sentence, which only an exact
/// literal phrase table reads.
fn production_sites(workspace: &Workspace, keep: fn(&str) -> bool) -> Vec<Site> {
  let mut sites = Vec::new();
  for item in &workspace.crates {
    for target in &item.targets {
      for module in target.modules.values() {
        let file = rel(&workspace.root, &module.file);
        for literal in &module.literals {
          if keep(&literal.value) {
            sites.push(Site {
              krate: item.key().to_string(),
              file: file.clone(),
              line: literal.line,
              value: literal.value.clone(),
              path_arg: literal.path_arg,
              prefix_arg: literal.prefix_arg,
            });
          }
        }
      }
    }
  }
  sites.sort_by(|left, right| (&left.file, left.line).cmp(&(&right.file, right.line)));
  sites.dedup_by(|left, right| {
    left.file == right.file && left.line == right.line && left.value == right.value
  });
  sites
}

/// Whether a site spells `name`. A name with `.`, `_` or `/` matches a literal whose `/`-separated segments hold the
/// name's segments in sequence. A name holding an uppercase letter is a protocol identifier, so only a literal equal to
/// it matches, and so is a lowercase hyphenated name. A plain word matches only in a path form: an argument of
/// `.join(..)`, `Path::new(..)` or `PathBuf::from(..)` equal to it, or a segment of a relative path literal. A literal
/// that holds `/api/` is a route path, which its router owns, and a literal that starts with `repos/` is a GitHub REST
/// path, which GitHub owns; each spells no name in any form.
fn spells(site: &Site, name: &str) -> bool {
  if site.value.contains("/api/") || site.value.starts_with("repos/") {
    return false;
  }
  if name.contains(['.', '_', '/']) {
    let wanted: Vec<&str> = name.split('/').collect();
    let segments: Vec<&str> = site.value.split('/').collect();
    return segments.windows(wanted.len()).any(|window| window == wanted.as_slice());
  }
  if name.bytes().any(|byte| byte.is_ascii_uppercase()) || name.contains('-') {
    return site.value == name;
  }
  let relative =
    site.value.contains('/') && !site.value.starts_with('/') && !site.value.contains("://");
  (site.path_arg && site.value == name)
    || (relative && site.value.split('/').any(|segment| segment == name))
}

/// The `CHARLIEBOT_[A-Z0-9_]+` name a literal spells, whole or before its first `=`.
fn environment_name(site: &Site) -> Option<String> {
  let name = site.value.split_once('=').map_or(site.value.as_str(), |(name, _)| name);
  let suffix = name.strip_prefix("CHARLIEBOT_")?;
  let spelled = !suffix.is_empty()
    && suffix
      .bytes()
      .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_');
  spelled.then(|| name.to_string())
}

/// The package label a literal spells: `backends.` or `features.` followed by a lowercase name.
fn package_label_name(site: &Site) -> Option<String> {
  let suffix =
    site.value.strip_prefix("backends.").or_else(|| site.value.strip_prefix("features."))?;
  let spelled = !suffix.is_empty()
    && suffix
      .bytes()
      .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
  spelled.then(|| site.value.clone())
}

/// The route path a literal spells: the part from `/api/` up to the first `?`, with each `{...}` parameter written `{}`,
/// so `{session_id}` and `{id}` name one path. A literal that is the argument of `strip_prefix(..)` or `starts_with(..)`
/// is a prefix that claims routes, so it names no path.
fn route_name(site: &Site) -> Option<String> {
  if site.prefix_arg {
    return None;
  }
  let start = site.value.find("/api/")?;
  let path = site.value[start..].split('?').next().unwrap_or_default();
  Some(parameters_as_empty(path))
}

/// The path with each `{...}` parameter replaced by `{}`.
fn parameters_as_empty(path: &str) -> String {
  let mut named = String::with_capacity(path.len());
  let mut in_parameter = false;
  for character in path.chars() {
    match (in_parameter, character) {
      (false, '{') => {
        in_parameter = true;
        named.push_str("{}");
      }
      (true, '}') => in_parameter = false,
      (false, _) => named.push(character),
      (true, _) => {}
    }
  }
  named
}

/// The owner rule's failures: each owner row's name spelled outside its owner, and each spelling class's name spelled
/// in two or more crates. Path and segment names use `spells`. Plain config keys and detail sentences use exact
/// literal matching. The name rules read each production literal that holds no whitespace, and the phrase table
/// reads the sentences, which the name rules treat as prose.
fn owner_failures(
  workspace: &Workspace,
  rows: &[OwnerRow],
  classes: &[SpellingClass],
) -> Vec<String> {
  let sites = production_sites(workspace, |value| !value.contains(char::is_whitespace));
  let phrases = production_sites(workspace, |value| value.contains(char::is_whitespace));
  let mut failures = owner_row_failures(&sites, rows, spells);
  failures.extend(owner_row_failures(&sites, EXACT_LITERAL_OWNER_TABLE, matches_exact_literal));
  failures.extend(owner_row_failures(&sites, PATH_ARGUMENT_OWNER_TABLE, matches_path_argument));
  failures.extend(owner_row_failures(&phrases, PHRASE_OWNER_TABLE, matches_exact_literal));
  failures.extend(owner_row_failures(&phrases, COMMAND_OWNER_TABLE, matches_command_line));
  for class in classes {
    let mut by_name: BTreeMap<String, Vec<&Site>> = BTreeMap::new();
    for site in &sites {
      if let Some(name) = (class.name_of)(site) {
        by_name.entry(name).or_default().push(site);
      }
    }
    for (name, group) in by_name {
      let crates: BTreeSet<&str> = group.iter().map(|site| site.krate.as_str()).collect();
      if crates.len() > 1 {
        let heading = format!("{name}: spelled in {} crates at:", crates.len());
        failures.push(site_failure(&heading, &group, class.hint));
      }
    }
  }
  failures
}

/// The crate that the `screenshots-status` workflow builds alone, cold, and the owned names it spells itself: it
/// depends on no workspace crate, so it cannot import them from their owners.
const STANDALONE_SPELLINGS: (&str, [&str; 3]) =
  ("infra/web_paths", ["git", "merge-base", "prompts"]);

fn owner_row_failures(
  sites: &[Site],
  rows: &[OwnerRow],
  name_matches: fn(&Site, &str) -> bool,
) -> Vec<String> {
  let mut failures = Vec::new();
  for row in rows {
    let (standalone, spelled) = STANDALONE_SPELLINGS;
    let outside: Vec<&Site> = sites
      .iter()
      .filter(|site| {
        site.krate != row.owner && !(site.krate == standalone && spelled.contains(&row.name))
      })
      .filter(|site| name_matches(site, row.name))
      .collect();
    if !outside.is_empty() {
      let heading = format!("{}: owner {}; spelled outside it at:", row.name, row.owner);
      failures.push(site_failure(&heading, &outside, row.hint));
    }
  }
  failures
}

fn matches_path_argument(site: &Site, name: &str) -> bool {
  site.path_arg && site.value == name
}

fn matches_exact_literal(site: &Site, name: &str) -> bool {
  site.value == name
}

fn matches_command_line(site: &Site, name: &str) -> bool {
  site.value.strip_prefix(name).is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

fn site_failure(heading: &str, sites: &[&Site], hint: &str) -> String {
  let mut lines = vec![heading.to_string()];
  lines.extend(sites.iter().map(|site| format!("  {}", site.location())));
  lines.push(hint.to_string());
  lines.join("\n")
}

// ---------------------------------------------------------------------------------------------------------------------
// The format rule.

/// A file kind that one owner crate reads and writes. A production function outside the owner that names one of the
/// kind's `names` and makes a decode or an encode call in its body fails.
struct FormatRow {
  /// The file kind, named for a reader.
  kind: &'static str,
  /// The owner crate's directory under `rust/crates`.
  owner: &'static str,
  /// The owner's accessor functions and file-name consts for the kind.
  names: &'static [&'static str],
  /// The owner's read and write functions that a caller uses instead.
  hint: &'static str,
}

/// The file kinds with an owner. A file kind adds its row in the change that makes its owner the only reader and writer
/// of the file.
const FORMAT_TABLE: &[FormatRow] = &[
  FormatRow {
    kind: "chat event log",
    owner: "runtime/store",
    names: &[
      "chat_events_path",
      "archives_dir",
      "is_chat_events_archive",
      "CHAT_EVENTS_FILE_NAME",
      "session_log_paths",
      "archive_files",
    ],
    hint: "Read it through `charliebot_store::chat_events` (`read_lines`, `read_universal_text`, \
           `take_complete_lines`), get its paths from `session_log_paths` or `archive_files`, decode a line with \
           `LogLine::decode`, and append with `append_event`.",
  },
  FormatRow {
    kind: "session metadata",
    owner: "runtime/store",
    names: &["metadata_path", "METADATA_FILE_NAME"],
    hint: "Read it through `charliebot_store::metadata` (`read_metadata_value`, `read_metadata_object`, \
           `read_session_metadata`, `read_metadata`), and write it through the store's `persist_*` saves.",
  },
  FormatRow {
    kind: "thread metadata",
    owner: "runtime/store",
    names: &["thread_metadata_path", "METADATA_FILE_NAME"],
    hint: "Read it through `charliebot_store::metadata::read_metadata_object`; the store writes no thread metadata \
           file.",
  },
  FormatRow {
    kind: "run metadata",
    owner: "runtime/store",
    names: &["RUN_METADATA_NAME", "run_metadata_path"],
    hint: "Read it through `charliebot_store::run_records` (`read_run_metadata`, `read_run_record_file`), and write it \
           through `write_run_metadata` or the store's run-record save.",
  },
  FormatRow {
    kind: "run event log",
    owner: "runtime/store",
    names: &["RUN_EVENTS_NAME"],
    hint: "Encode a line with `charliebot_store::run_records::event_line`, decode a line with `decode_event_line`, read \
           the log with `read_event_values` or `read_event_lines_lossy`, decode a line under the skip contract with \
           `charliebot_store::run_event_scan::parse_event_line`, and read the log newest first with \
           `charliebot_store::run_event_scan::visit_events_from_end` or `NewestFirstEvents`.",
  },
  FormatRow {
    kind: "trigger file",
    owner: "runtime/store",
    names: &["triggers_dir", "trigger_path", "iter_trigger_file_stats", "pending_trigger_state"],
    hint: "Read it through `charliebot_store::trigger_files::read_trigger`, a raw document through \
           `charliebot_store::metadata::read_metadata_value`, and write it through `write_trigger`.",
  },
  FormatRow {
    kind: "improve loop state",
    owner: "features/improve",
    names: &["STATE_FILE", "read_loop_state_value", "load_loop_state", "save_loop_state"],
    hint: "Read it through `charliebot_improve::command` (`read_loop_state_value`, `load_loop_state`), and write it \
           through `save_loop_state`.",
  },
  FormatRow {
    kind: "OpenCode server record",
    owner: "backends/all",
    names: &[
      "SERVER_DIRECTORY_NAME",
      "server_directory",
      "write_server_record",
      "read_server_record",
      "write_server_exit_reason",
    ],
    hint: "Read it through `relay::read_server_record`, and write it through `relay::write_server_record` or \
           `write_server_exit_reason`.",
  },
];

/// A production function of a module, with the names its body uses and the decode, encode and environment-write calls
/// it makes.
struct FunctionRecord {
  name: String,
  line: usize,
  /// The identifiers the body names: path segments, method names and the identifiers in macro tokens.
  names: BTreeSet<String>,
  /// The last segment of each function path the body calls, and each method name it calls. A call inside macro tokens
  /// is not a call expression to the syntax tree, so it is not recorded here.
  calls: BTreeSet<String>,
  /// The identifiers the body names inside a `json!` macro, where a response's object keys are written.
  json_names: BTreeSet<String>,
  /// The decode calls, by callee path.
  decodes: BTreeSet<String>,
  /// The encode calls, by callee path.
  encodes: BTreeSet<String>,
  /// The calls to a process-environment writer in the body.
  environment_writes: Vec<EnvironmentWrite>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Codec {
  Decode,
  Encode,
}

impl FunctionRecord {
  /// The callee path of a call, recorded when the call decodes or encodes.
  fn note_call(&mut self, path: &[String]) {
    let joined = path.join("::");
    match codec_of_call(path) {
      Some(Codec::Decode) => {
        self.decodes.insert(joined);
      }
      Some(Codec::Encode) => {
        self.encodes.insert(joined);
      }
      None => {}
    }
  }

  /// The callee path of a call, recorded when the path ends in a process-environment writer.
  fn note_environment_write(&mut self, path: &[String], line: usize) {
    if let Some(writer) =
      path.last().filter(|writer| ENVIRONMENT_WRITERS.contains(&writer.as_str()))
    {
      self.environment_writes.push(EnvironmentWrite { writer: writer.clone(), line });
    }
  }
}

/// The codec of a call by its callee path. A serde decoder or encoder is named through `serde_json` or `serde_yaml`,
/// and a bare name, or a method name, counts as the name alone.
fn codec_of_call(path: &[String]) -> Option<Codec> {
  let last = path.last()?.as_str();
  let serde = path.iter().any(|segment| segment == "serde_json" || segment == "serde_yaml");
  let bare = path.len() == 1;
  match last {
    "lines" | "split_inclusive" | "split_terminator" | "read_until" => Some(Codec::Decode),
    "from_str" | "from_slice" | "from_reader" if serde || bare => Some(Codec::Decode),
    "json_dumps" => Some(Codec::Encode),
    _ if last.starts_with("to_") && serde => Some(Codec::Encode),
    _ => None,
  }
}

/// The collector of one module's production functions: each item and impl item that is not `#[cfg(test)]`, with the
/// names its body uses and the codec calls in it. An inline module is its own scope and stays out.
#[derive(Default)]
struct FunctionCollector {
  functions: Vec<FunctionRecord>,
  /// The functions whose bodies the visitor is inside, innermost last.
  open: Vec<FunctionRecord>,
}

impl FunctionCollector {
  fn enter(&mut self, name: &Ident) {
    self.open.push(FunctionRecord {
      name: name.to_string(),
      line: name.span().start().line,
      names: BTreeSet::new(),
      calls: BTreeSet::new(),
      json_names: BTreeSet::new(),
      decodes: BTreeSet::new(),
      encodes: BTreeSet::new(),
      environment_writes: Vec::new(),
    });
  }

  fn exit(&mut self) {
    let record = self.open.pop().expect("a function is entered before it is left");
    self.functions.push(record);
  }

  /// The function whose body the visitor is inside, when it is inside one.
  fn current(&mut self) -> Option<&mut FunctionRecord> {
    self.open.last_mut()
  }
}

impl<'ast> Visit<'ast> for FunctionCollector {
  fn visit_item(&mut self, node: &'ast Item) {
    if !is_cfg_test(item_attrs(node)) {
      syn::visit::visit_item(self, node);
    }
  }

  fn visit_item_mod(&mut self, _node: &'ast ItemMod) {
    // An inline module is its own scope, and `process_scope` reads it.
  }

  fn visit_impl_item(&mut self, node: &'ast ImplItem) {
    if !is_cfg_test(impl_item_attrs(node)) {
      syn::visit::visit_impl_item(self, node);
    }
  }

  fn visit_item_fn(&mut self, node: &'ast ItemFn) {
    self.enter(&node.sig.ident);
    syn::visit::visit_item_fn(self, node);
    self.exit();
  }

  fn visit_impl_item_fn(&mut self, node: &'ast ImplItemFn) {
    self.enter(&node.sig.ident);
    syn::visit::visit_impl_item_fn(self, node);
    self.exit();
  }

  fn visit_trait_item_fn(&mut self, node: &'ast TraitItemFn) {
    self.enter(&node.sig.ident);
    syn::visit::visit_trait_item_fn(self, node);
    self.exit();
  }

  fn visit_expr(&mut self, node: &'ast Expr) {
    if !is_cfg_test(expr_attrs(node)) {
      syn::visit::visit_expr(self, node);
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

  fn visit_path(&mut self, node: &'ast syn::Path) {
    if let Some(record) = self.current() {
      record.names.extend(path_segments(node));
    }
    syn::visit::visit_path(self, node);
  }

  fn visit_expr_call(&mut self, node: &'ast ExprCall) {
    if let Expr::Path(callee) = &*node.func
      && let Some(record) = self.current()
    {
      let path = path_segments(&callee.path);
      if let Some(name) = path.last() {
        record.calls.insert(name.clone());
      }
      record.note_call(&path);
      record.note_environment_write(&path, callee.path.span().start().line);
    }
    syn::visit::visit_expr_call(self, node);
  }

  fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
    if let Some(record) = self.current() {
      let method = node.method.to_string();
      record.names.insert(method.clone());
      record.calls.insert(method.clone());
      record.note_call(std::slice::from_ref(&method));
    }
    syn::visit::visit_expr_method_call(self, node);
  }

  fn visit_macro(&mut self, node: &'ast Macro) {
    if let Some(record) = self.current() {
      scan_macro_tokens(node.tokens.clone(), record);
      if node.path.segments.last().is_some_and(|segment| segment.ident == "json") {
        collect_token_idents(node.tokens.clone(), &mut record.json_names);
      }
    }
  }
}

/// The identifiers and calls of a macro call's tokens, recorded from the token stream. Syn does not parse a macro's
/// tokens, so a path that a parenthesized group follows counts as a call.
fn scan_macro_tokens(tokens: TokenStream, record: &mut FunctionRecord) {
  let trees: Vec<TokenTree> = tokens.into_iter().collect();
  let indexed_trees = trees.iter().enumerate();
  for (index, tree) in indexed_trees {
    match tree {
      TokenTree::Ident(ident) => {
        record.names.insert(ident.to_string());
        if let Some(TokenTree::Group(group)) = trees.get(index + 1)
          && group.delimiter() == Delimiter::Parenthesis
        {
          let path = call_path_before(&trees, index);
          record.note_call(&path);
          record.note_environment_write(&path, ident.span().start().line);
        }
      }
      TokenTree::Group(group) => scan_macro_tokens(group.stream(), record),
      TokenTree::Punct(_) | TokenTree::Literal(_) => {}
    }
  }
}

/// The callee path that ends at `trees[index]`: the identifiers joined by `::` before it.
fn call_path_before(trees: &[TokenTree], index: usize) -> Vec<String> {
  let mut segments = vec![trees[index].to_string()];
  let mut at = index;
  while at >= 3 && is_path_separator(&trees[at - 2], &trees[at - 1]) {
    let TokenTree::Ident(previous) = &trees[at - 3] else { break };
    segments.insert(0, previous.to_string());
    at -= 3;
  }
  segments
}

/// The production functions of a module's items, each with the names and codec calls its body holds.
fn production_functions(items: &[Item]) -> Vec<FunctionRecord> {
  let mut collector = FunctionCollector::default();
  for item in items {
    collector.visit_item(item);
  }
  collector.functions
}

/// The calls that serialize a session record without the pool member filter. A response that calls one shows the
/// recorded `pool_member` only through a function in `POOL_MEMBER_FILTERS`.
const POOL_MEMBER_RAW_RECORDS: &[&str] = &["session_metadata_value", "session_detail"];

/// The names through which a response shows the member its pool lists: the predicate and the helpers that call it.
const POOL_MEMBER_FILTERS: &[&str] =
  &["display_pool_member", "show_display_member", "session_metadata_shown", "session_detail_shown"];

/// The identifier of the `pool_member` key constant. A `json!` object that names it writes the key into a response.
const POOL_MEMBER_KEY: &str = "POOL_MEMBER_FIELD";

/// A filter counts when the body names it, macro tokens included: a status row builds its `pool_member` inside `json!`.
fn shows_pool_member(function: &FunctionRecord) -> bool {
  POOL_MEMBER_FILTERS.iter().any(|name| function.names.contains(*name))
}

/// Every identifier in a token stream, groups included.
fn collect_token_idents(tokens: TokenStream, out: &mut BTreeSet<String>) {
  for tree in tokens {
    match tree {
      TokenTree::Group(group) => collect_token_idents(group.stream(), out),
      TokenTree::Ident(ident) => {
        out.insert(ident.to_string());
      }
      TokenTree::Punct(_) | TokenTree::Literal(_) => {}
    }
  }
}

/// The pool member rule's failures: each production function that serializes a session record, or writes the
/// `pool_member` key, and names no display filter. The store builds the raw record for its callers, so its own
/// functions are not responses.
fn pool_member_failures(workspace: &Workspace) -> Vec<String> {
  let mut failures = BTreeSet::new();
  for item in &workspace.crates {
    for target in &item.targets {
      for module in target.modules.values() {
        let file = rel(&workspace.root, &module.file);
        for function in &module.functions {
          if shows_pool_member(function) {
            continue;
          }
          if item.key() != "runtime/store"
            && POOL_MEMBER_RAW_RECORDS.iter().any(|name| function.calls.contains(*name))
          {
            failures.insert(format!(
              "{file}:{}: `{}` serializes a session record without a pool member filter. Show the record through \
               `charliebot_agents::pool_display::session_metadata_shown` or `session_detail_shown`.",
              function.line, function.name
            ));
          }
          if function.json_names.contains(POOL_MEMBER_KEY) {
            failures.insert(format!(
              "{file}:{}: `{}` writes the `pool_member` key without a pool member filter. Pass the member through \
               `BackendsConfig::display_pool_member` first.",
              function.line, function.name
            ));
          }
        }
      }
    }
  }
  failures.into_iter().collect()
}

/// The format rule's failures: each production function outside a file kind's owner that names one of the kind's
/// `names`. The function also makes a decode or an encode call in its body. Each failure gives the function's
/// `file:line`, the kind, the calls and the owner's hint.
fn format_failures(workspace: &Workspace, table: &[FormatRow]) -> Vec<String> {
  let mut failures = BTreeSet::new();
  for item in &workspace.crates {
    for target in &item.targets {
      for module in target.modules.values() {
        let file = rel(&workspace.root, &module.file);
        for function in &module.functions {
          for row in table {
            let named = function.names.iter().any(|name| row.names.contains(&name.as_str()));
            let codecs = !function.decodes.is_empty() || !function.encodes.is_empty();
            if item.key() != row.owner && named && codecs {
              failures.insert(format_failure(&file, function, row));
            }
          }
        }
      }
    }
  }
  failures.into_iter().collect()
}

/// One failure line: the function's `file:line`, its verb and the calls it makes, the file kind and the owner's hint.
fn format_failure(file: &str, function: &FunctionRecord, row: &FormatRow) -> String {
  let verb = match (function.decodes.is_empty(), function.encodes.is_empty()) {
    (false, true) => "decodes",
    (true, false) => "encodes",
    (false, false) => "decodes and encodes",
    (true, true) => {
      unreachable!("a function fails the format rule only when it makes a codec call")
    }
  };
  let calls: BTreeSet<&String> = function.decodes.union(&function.encodes).collect();
  let calls: Vec<String> = calls.into_iter().map(|call| format!("`{call}`")).collect();
  let calls = calls.join(", ");
  format!(
    "{file}:{}: `{}` {verb} the {} itself ({calls}). {}",
    function.line, function.name, row.kind, row.hint
  )
}

// ---------------------------------------------------------------------------------------------------------------------
// The global-state rule.

/// The process-environment writers. A production call whose callee path ends in one of these names changes the
/// environment, and so does a production `use` that imports one.
const ENVIRONMENT_WRITERS: [&str; 6] =
  ["set_var", "remove_var", "setenv", "unsetenv", "putenv", "clearenv"];

/// The one file whose production code may change the process environment.
const ENVIRONMENT_OWNER: &str = "runtime/agents/src/agent_environment.rs";

const PRIVATE_STATIC_HINT: &str = "Remove the visibility modifier: the module exposes mutable state through \
                                   functions, and shared data that never changes is a `const` or an access function.";

const OWNED_ENVIRONMENT_HINT: &str =
  "Change the process environment only in `runtime/agents/src/agent_environment.rs`.";

/// A production `static` declaration: its name, its line and whether it carries a visibility modifier.
struct StaticRecord {
  name: String,
  line: usize,
  has_visibility: bool,
}

/// A production `use` that imports a process-environment writer.
struct EnvironmentUse {
  writer: String,
  line: usize,
}

/// A call in a production function whose callee path ends in a process-environment writer.
struct EnvironmentWrite {
  writer: String,
  line: usize,
}

/// The global-state rule's failures: each production `static` with a visibility modifier, and each production place
/// outside the owner file that changes the process environment, sorted by file and line.
fn global_state_failures(workspace: &Workspace) -> Vec<String> {
  let mut failures: Vec<(String, usize, String)> = Vec::new();
  for item in &workspace.crates {
    for target in &item.targets {
      for module in target.modules.values() {
        let file = rel(&workspace.root, &module.file);
        for record in &module.statics {
          if record.has_visibility {
            failures.push((
              file.clone(),
              record.line,
              format!(
                "{file}:{}: `{}` is a production `static` with a visibility modifier. {PRIVATE_STATIC_HINT}",
                record.line, record.name
              ),
            ));
          }
        }
        if file.ends_with(ENVIRONMENT_OWNER) {
          continue;
        }
        for record in &module.environment_uses {
          failures.push((
            file.clone(),
            record.line,
            format!(
              "{file}:{}: a `use` imports the process-environment writer `{}`. {OWNED_ENVIRONMENT_HINT}",
              record.line, record.writer
            ),
          ));
        }
        for function in &module.functions {
          for write in &function.environment_writes {
            failures.push((
              file.clone(),
              write.line,
              format!(
                "{file}:{}: `{}` calls the process-environment writer `{}`. {OWNED_ENVIRONMENT_HINT}",
                write.line, function.name, write.writer
              ),
            ));
          }
        }
      }
    }
  }
  failures.sort_by(|left, right| (&left.0, left.1).cmp(&(&right.0, right.1)));
  failures.into_iter().map(|(_, _, message)| message).collect()
}

/// The collector of a module's production statics and production `use` items importing a process-environment writer.
#[derive(Default)]
struct GlobalStateCollector {
  statics: Vec<StaticRecord>,
  environment_uses: Vec<EnvironmentUse>,
}

impl<'ast> Visit<'ast> for GlobalStateCollector {
  fn visit_item(&mut self, node: &'ast Item) {
    if !is_cfg_test(item_attrs(node)) {
      syn::visit::visit_item(self, node);
    }
  }

  fn visit_item_mod(&mut self, _node: &'ast ItemMod) {
    // An inline module is its own scope, and `process_scope` reads it.
  }

  fn visit_item_static(&mut self, node: &'ast ItemStatic) {
    self.statics.push(StaticRecord {
      name: node.ident.to_string(),
      line: node.ident.span().start().line,
      has_visibility: !matches!(node.vis, Visibility::Inherited),
    });
  }

  fn visit_item_use(&mut self, node: &'ast ItemUse) {
    let line = node.use_token.span.start().line;
    let mut flattened = Vec::new();
    flatten_use(&node.tree, &mut Vec::new(), &mut flattened);
    for item in flattened {
      let FlatUse::Name { path, .. } = item else { continue };
      if let Some(writer) =
        path.last().filter(|writer| ENVIRONMENT_WRITERS.contains(&writer.as_str()))
      {
        self.environment_uses.push(EnvironmentUse { writer: writer.clone(), line });
      }
    }
  }

  fn visit_macro(&mut self, node: &'ast Macro) {
    collect_macro_statics(node.tokens.clone(), &mut self.statics);
    syn::visit::visit_macro(self, node);
  }
}

/// The `static` declarations that a macro invocation's tokens spell with a visibility modifier. Syn expands no macro,
/// so a `thread_local!` block's `pub static` is read from its tokens.
fn collect_macro_statics(tokens: TokenStream, statics: &mut Vec<StaticRecord>) {
  let trees: Vec<TokenTree> = tokens.into_iter().collect();
  let indexed_trees = trees.iter().enumerate();
  for (index, tree) in indexed_trees {
    match tree {
      TokenTree::Group(group) => collect_macro_statics(group.stream(), statics),
      TokenTree::Ident(ident) if ident == "static" && has_visibility_before(&trees, index) => {
        if let Some(TokenTree::Ident(name)) = trees.get(index + 1) {
          statics.push(StaticRecord {
            name: name.to_string(),
            line: ident.span().start().line,
            has_visibility: true,
          });
        }
      }
      TokenTree::Ident(_) | TokenTree::Punct(_) | TokenTree::Literal(_) => {}
    }
  }
}

/// Whether the tokens before `trees[index]` hold a visibility modifier: `pub`, or `pub` and its `(..)` group.
fn has_visibility_before(trees: &[TokenTree], index: usize) -> bool {
  let before = index.checked_sub(1).and_then(|position| trees.get(position));
  let group_before = index.checked_sub(2).and_then(|position| trees.get(position));
  match before {
    Some(TokenTree::Ident(ident)) => ident == "pub",
    Some(TokenTree::Group(group)) => {
      matches!(group_before, Some(TokenTree::Ident(ident)) if ident == "pub")
        && group.delimiter() == Delimiter::Parenthesis
    }
    Some(TokenTree::Punct(_) | TokenTree::Literal(_)) | None => false,
  }
}

/// The production statics and process-environment imports of a module's items.
fn production_global_state(items: &[Item]) -> (Vec<StaticRecord>, Vec<EnvironmentUse>) {
  let mut collector = GlobalStateCollector::default();
  for item in items {
    collector.visit_item(item);
  }
  (collector.statics, collector.environment_uses)
}

// ---------------------------------------------------------------------------------------------------------------------
// The product UI language.
//
// Three surfaces carry text to a browser: the tracked files under `web/`, the Rust production string literals, and the
// files that production code embeds with `include_str!`. A line of a surface that holds a Han, kana or Hangul letter
// fails, unless its file is in `UI_TEXT_EXEMPTIONS`.

/// The Integration selection file, and the filter text of the entries that run this check.
const INTEGRATION_PATHS: &str = "dev/integration-paths.toml";
const STRUCTURE_BINARY: &str = "binary_id(charliebot-structure::structure)";

/// A file the product-UI check skips, with the reason it holds such letters.
struct UiTextExemption {
  file: &'static str,
  reason: &'static str,
}

/// The files whose Han, kana or Hangul letters are text that a model, a user or a segmenter reads, not product UI
/// text. Each row names that reader. Product UI text is translated instead; the one exception is a language's own name
/// that marks content written in that language. A row whose file holds no such letter fails, so the table lists only
/// live exemptions.
const UI_TEXT_EXEMPTIONS: &[UiTextExemption] = &[
  UiTextExemption {
    file: "web/features/artifacts/templates/artifacts/page-picker.js",
    reason: "The language name a user reads on the row of a page whose title is Chinese, beside EN on the others.",
  },
  UiTextExemption {
    file: "rust/crates/features/english/src/english_line_prompt.md",
    reason: "The Chinese example of a noted reading, which the English-line model reads.",
  },
  UiTextExemption {
    file: "rust/crates/features/voice/src/talk/trial.rs",
    reason: "The unnamed user's word in the voice front's instruction, which the front model reads.",
  },
  UiTextExemption {
    file: "rust/crates/features/voice/src/talk/judge.rs",
    reason: "The labels of the talk's lines in the question, which the judge model reads beside its Chinese rules.",
  },
  UiTextExemption {
    file: "rust/crates/features/voice/src/talk/facts.rs",
    reason: "The headings and fixed words of the page of facts, which the front model reads beside its Chinese rules.",
  },
  UiTextExemption {
    file: "web/features/talk/static/talk-trial-frames.js",
    reason: "The marks of the opening note and of a back text, and the recent talk's heading, which the front model reads.",
  },
  UiTextExemption {
    file: "web/features/talk/static/talk-trial-drop.js",
    reason: "The skip word the front model says, which the page matches in its transcript.",
  },
  UiTextExemption {
    file: "rust/crates/app/mock-home/src/text.rs",
    reason: "The demo home's sample conversation, which a user reads as chat content.",
  },
  UiTextExemption {
    file: "rust/crates/features/artifacts/src/artifact_check.rs",
    reason: "Patterns that parse the Chinese plan pages a model writes, and the Chinese numerals in them.",
  },
  UiTextExemption {
    file: "rust/crates/features/artifacts/src/chart_words.rs",
    reason: "The words of a chart figure in a report page, Chinese when the report's author writes Chinese.",
  },
  UiTextExemption {
    file: "rust/crates/features/artifacts/src/claim_labels.rs",
    reason: "The Chinese label forms and basis markers that a Chinese page writes, which the check reads.",
  },
  UiTextExemption {
    file: "prompts/sitrep_template.html",
    reason: "The Chinese label forms that a Chinese page writes, which the template states once for the model.",
  },
  UiTextExemption {
    file: "prompts/explain_template.html",
    reason: "The Chinese label forms that a Chinese page writes, which the template states once for the model.",
  },
  UiTextExemption {
    file: "prompts/debug_template.html",
    reason: "The Chinese label forms that a Chinese page writes, which the template states once for the model.",
  },
  UiTextExemption {
    file: "prompts/plan_template.html",
    reason: "The Chinese label forms that a Chinese page writes, which the template states once for the model.",
  },
  UiTextExemption {
    file: "rust/crates/runtime/tasks/src/cold_read_shorthand.rs",
    reason: "The Chinese words that a model writes on its CODES line for none, which the parser reads.",
  },
  UiTextExemption {
    file: "rust/crates/features/taste/src/citation_check.rs",
    reason: "The Chinese historical-status words that a page writes beside a cited precedent, and the GPU terms.",
  },
  UiTextExemption {
    file: "rust/crates/features/taste/src/gloss_check.rs",
    reason: "The Chinese month unit that a gloss's UTC date joins its month and day with, in text a user reads.",
  },
  UiTextExemption {
    file: "rust/crates/features/chat_threads/src/listener/operator_dm_unreceived.rs",
    reason: "The lines the operator reads in a chat thread, Chinese when the thread is Chinese.",
  },
  UiTextExemption {
    file: "rust/crates/features/chat_threads/src/thread_contract.rs",
    reason: "The list of a session's places in the thread contract, which a model reads; its Chinese text is the instruction.",
  },
  UiTextExemption {
    file: "rust/crates/features/chat_threads/src/platforms/slack/thread_contract.rs",
    reason: "The Slack thread contract a model reads on each turn; its Chinese text is the instruction.",
  },
  UiTextExemption {
    file: "rust/crates/features/chat_threads/src/platforms/feishu/thread_contract.rs",
    reason: "The Feishu thread contract a model reads on each turn; its Chinese text is the instruction.",
  },
  UiTextExemption {
    file: "rust/crates/features/chat_threads/src/platforms/discord/thread_contract.rs",
    reason: "The Discord thread contract a model reads on each turn; its Chinese text is the instruction.",
  },
  UiTextExemption {
    file: "rust/crates/features/web_reply/src/reply.rs",
    reason: "The Han-character pattern that detects Chinese in reply text a user or a model writes.",
  },
  UiTextExemption {
    file: "rust/crates/features/web_reply/src/remaining_reminder.rs",
    reason: "The Chinese no-answers 否, 不是 and 不完整 that a cold read writes, which the reminder matches.",
  },
  UiTextExemption {
    file: "rust/crates/runtime/tasks/src/cold_read_answer.rs",
    reason: "Accepted clean verdicts a model writes for Chinese cold reads; no browser shows these parser tokens.",
  },
  UiTextExemption {
    file: "rust/crates/runtime/user_text_checks/src/api.rs",
    reason: "Rule-defined terms a user may write in a reply; the checker reports them to the agent, not the browser.",
  },
  UiTextExemption {
    file: "rust/crates/runtime/tasks/src/cold_read_segment.rs",
    reason: "The compound words that the pinned segmenter reads when it cuts Chinese text; no page or user shows them.",
  },
  UiTextExemption {
    file: "rust/crates/runtime/tasks/src/cold_read_context.rs",
    reason: "The naming phrases 名为, 称为 and 叫 that the context check matches in the visible text; no page shows them.",
  },
  UiTextExemption {
    file: "rust/crates/features/chat_threads/src/platforms/slack/auto_reply/fixed_text.rs",
    reason: "The two fixed Chinese replies a colleague reads in Slack, which is a chat message and not CharlieBot page text.",
  },
  UiTextExemption {
    file: "rust/crates/runtime/tasks/src/delivery_mode_merge.rs",
    reason: "The Chinese route verbs and negations in a task spec, which the merge-script check reads; no browser shows them.",
  },
];

/// One line of a surface that holds a Han, kana or Hangul letter.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct UiHit {
  file: String,
  line: usize,
  text: String,
}

/// The files one surface read, and the lines of them that hold a letter from `UI_TEXT_RANGES`.
struct UiSurface {
  name: &'static str,
  files_read: usize,
  hits: Vec<UiHit>,
}

/// A file that production code embeds with `include_str!`, and the call that names it.
struct EmbeddedFile {
  file: String,
  declared_at: String,
}

/// The lines of `text` that hold a letter from `UI_TEXT_RANGES`, each with its 1-based number.
fn ui_text_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
  text
    .lines()
    .enumerate()
    .filter(|(_, line)| line.chars().any(is_ui_text))
    .map(|(index, line)| (index + 1, line))
}

/// The hits of one tracked file read as UTF-8, or `None` when its bytes are not UTF-8. The web surface reads every
/// tracked file under `web/`, among them binary assets (a font, a precompressed copy) that hold no readable UI text.
/// The embedded surface's files are `include_str!`'d, so the caller treats a `None` there as the defect it is.
fn text_file_hits(repo: &Path, file: &str) -> Option<Vec<UiHit>> {
  let text = fs::read_to_string(repo.join(file)).ok()?;
  Some(
    ui_text_lines(&text)
      .map(|(line, text)| UiHit { file: file.to_string(), line, text: text.trim().to_string() })
      .collect(),
  )
}

/// The web surface: every tracked file under `web/` except the tests under `web/tests/`.
fn web_surface(repo: &Path) -> UiSurface {
  let output = Command::new("git")
    .arg("-C")
    .arg(repo)
    .args(["ls-files", "-z", "--", "web"])
    .output()
    .unwrap_or_else(|error| panic!("cannot run git ls-files in {}: {error}", repo.display()));
  assert!(
    output.status.success(),
    "git ls-files in {} failed: {}",
    repo.display(),
    String::from_utf8_lossy(&output.stderr)
  );
  let mut surface = UiSurface { name: "web", files_read: 0, hits: Vec::new() };
  let files = output.stdout.split(|byte| *byte == 0).filter(|file| !file.is_empty());
  for file in files {
    let file = std::str::from_utf8(file).expect("a tracked path is UTF-8");
    if file.starts_with("web/tests/") {
      continue;
    }
    surface.files_read += 1;
    surface.hits.extend(text_file_hits(repo, file).unwrap_or_default());
  }
  surface
}

/// The Rust surface: the string literals of every module's production code. It also returns the files those modules
/// embed with `include_str!`, which the embedded surface reads.
fn rust_surface(repo: &Path, workspace: &Workspace) -> (UiSurface, Vec<EmbeddedFile>) {
  let mut surface = UiSurface { name: "rust", files_read: 0, hits: Vec::new() };
  let mut read = BTreeSet::new();
  let mut embedded = BTreeMap::new();
  for krate in &workspace.crates {
    for target in &krate.targets {
      for module in target.modules.values() {
        let file = rel(repo, &module.file);
        if !module.literals.is_empty() {
          read.insert(file.clone());
        }
        for literal in &module.literals {
          for (_, line) in ui_text_lines(&literal.value) {
            surface.hits.push(UiHit {
              file: file.clone(),
              line: literal.line,
              text: line.trim().to_string(),
            });
          }
        }
        let directory = module.file.parent().expect("a source file has a parent directory");
        for embed in &module.embeds {
          let embedded_file = rel(repo, &normalize(&directory.join(&embed.path)));
          embedded.entry(embedded_file).or_insert_with(|| format!("{file}:{}", embed.line));
        }
      }
    }
  }
  surface.files_read = read.len();
  surface.hits.sort();
  surface.hits.dedup();
  let embedded =
    embedded.into_iter().map(|(file, declared_at)| EmbeddedFile { file, declared_at }).collect();
  (surface, embedded)
}

/// The embedded surface: the files that production code embeds with `include_str!`. Such a file is UTF-8 by
/// construction, so a read that fails names a real defect.
fn embedded_surface(repo: &Path, embedded: &[EmbeddedFile]) -> UiSurface {
  let mut surface = UiSurface { name: "embedded", files_read: embedded.len(), hits: Vec::new() };
  for file in embedded {
    let hits = text_file_hits(repo, &file.file).unwrap_or_else(|| {
      panic!(
        "read {} as UTF-8 text: a file include_str! embeds is UTF-8",
        repo.join(&file.file).display()
      )
    });
    surface.hits.extend(hits);
  }
  surface
}

/// The path globs of the Integration entries whose `rust` filter selects the structure test binary.
fn structure_selection(repo: &Path) -> Vec<String> {
  let path = repo.join(INTEGRATION_PATHS);
  let text =
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
  let document: Table =
    toml::from_str(&text).unwrap_or_else(|error| panic!("parse {}: {error}", path.display()));
  let entries = document
    .get("entry")
    .and_then(toml::Value::as_array)
    .unwrap_or_else(|| panic!("{} holds no [[entry]] tables", path.display()));
  let mut globs = Vec::new();
  for entry in entries {
    let entry = entry.as_table().expect("an [[entry]] is a table");
    let filter = entry.get("rust").and_then(toml::Value::as_str).unwrap_or("");
    if !filter.contains(STRUCTURE_BINARY) {
      continue;
    }
    let paths = entry.get("paths").and_then(toml::Value::as_array).expect("an entry holds paths");
    globs
      .extend(paths.iter().map(|glob| glob.as_str().expect("a path glob is a string").to_string()));
  }
  globs
}

/// Whether one of `globs` selects `file`. A `*` stays within one path component, and a `**` crosses them.
fn selects(globs: &[String], file: &str) -> bool {
  let options = MatchOptions { require_literal_separator: true, ..MatchOptions::new() };
  globs
    .iter()
    .any(|glob| Pattern::new(glob).expect("a path glob parses").matches_with(file, options))
}

/// The product-UI failures: a surface that read no file, an embedded file outside `selection`, an exemption whose
/// file holds no such letter, and each flagged line outside `exemptions`.
fn judge_product_ui(
  surfaces: &[UiSurface],
  embedded: &[EmbeddedFile],
  selection: &[String],
  exemptions: &[UiTextExemption],
) -> Vec<String> {
  let mut failures = Vec::new();
  if selection.is_empty() {
    failures
      .push(format!("no Integration entry in {INTEGRATION_PATHS} selects {STRUCTURE_BINARY}"));
  }
  for surface in surfaces {
    if surface.files_read == 0 {
      failures
        .push(format!("the {} surface read no files, so its scan proves nothing", surface.name));
    }
  }
  for file in embedded {
    if !selects(selection, &file.file) {
      failures.push(format!(
        "{} (embedded at {}) is outside the structure check's Integration selection; add its path to the entry in \
         {INTEGRATION_PATHS} that selects {STRUCTURE_BINARY}",
        file.file, file.declared_at
      ));
    }
  }
  let hit_files: BTreeSet<&str> =
    surfaces.iter().flat_map(|surface| surface.hits.iter().map(|hit| hit.file.as_str())).collect();
  for exemption in exemptions {
    if !hit_files.contains(exemption.file) {
      failures.push(format!(
        "the exemption for {} ({}) names no line with a Han, kana or Hangul letter; delete its row",
        exemption.file, exemption.reason
      ));
    }
  }
  // A line can hold several flagged strings, and each one is listed on the line's row.
  let exempt = |file: &str| exemptions.iter().any(|exemption| exemption.file == file);
  let mut flagged: BTreeMap<(&str, usize), BTreeSet<&str>> = BTreeMap::new();
  let hits = surfaces.iter().flat_map(|surface| &surface.hits).filter(|hit| !exempt(&hit.file));
  for hit in hits {
    flagged.entry((hit.file.as_str(), hit.line)).or_default().insert(hit.text.as_str());
  }
  if !flagged.is_empty() {
    let rows: Vec<String> = flagged
      .iter()
      .map(|((file, line), texts)| {
        format!("{file}:{line}: {}", texts.iter().copied().collect::<Vec<_>>().join(" | "))
      })
      .collect();
    failures.push(format!(
      "{} lines outside the exemption table carry Han, kana or Hangul letters\n{}",
      rows.len(),
      rows.join("\n")
    ));
  }
  failures
}

/// The product-UI failures of the repository at `repo`, whose Rust crates are in `workspace`.
fn product_ui_failures(repo: &Path, workspace: &Workspace) -> Vec<String> {
  let (rust, embedded) = rust_surface(repo, workspace);
  let surfaces = [web_surface(repo), rust, embedded_surface(repo, &embedded)];
  judge_product_ui(&surfaces, &embedded, &structure_selection(repo), UI_TEXT_EXEMPTIONS)
}

// ---------------------------------------------------------------------------------------------------------------------
// The real workspace.

fn real_workspace() -> &'static Workspace {
  static WORKSPACE: OnceLock<Workspace> = OnceLock::new();
  WORKSPACE.get_or_init(|| load_workspace(Path::new(env!("CARGO_MANIFEST_DIR"))))
}

#[test]
#[ignore = "integration"]
fn every_crate_is_in_a_group() {
  let failures = group_failures(real_workspace());
  assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
#[ignore = "integration"]
fn dependencies_follow_the_group_directions() {
  let failures = direction_failures(real_workspace());
  assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `charliebot-core` reaches no Starlark crate: nearly every test binary links it, and each one would link the
/// evaluator. A program hands it over through `set_config_star_evaluator`. Core's own dev-dependencies count, since its
/// test binaries link them.
#[test]
#[ignore = "integration"]
fn charliebot_core_reaches_no_starlark_crate() {
  let metadata = cargo_metadata(Path::new(env!("CARGO_MANIFEST_DIR")));
  let packages: BTreeMap<&str, &serde_json::Value> = metadata["packages"]
    .as_array()
    .expect("cargo metadata holds packages")
    .iter()
    .map(|package| (package["name"].as_str().expect("a package has a name"), package))
    .collect();
  let mut seen = BTreeSet::new();
  let mut pending = vec!["charliebot-core"];
  while let Some(name) = pending.pop() {
    let package = packages[name];
    for dep in package["dependencies"].as_array().expect("a package holds dependencies") {
      let dep_name = dep["name"].as_str().expect("a dependency has a name");
      assert!(!dep_name.starts_with("starlark"), "{name} depends on {dep_name}");
      if dep["kind"].as_str() == Some("dev") && name != "charliebot-core" {
        continue;
      }
      if packages.contains_key(dep_name) && seen.insert(dep_name) {
        pending.push(dep_name);
      }
    }
  }
}

#[test]
#[ignore = "integration"]
fn no_runtime_crate_depends_on_a_higher_layer() {
  let failures = layer_break_failures(real_workspace());
  assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
#[ignore = "integration"]
fn every_runtime_crate_has_a_layer() {
  let failures = unplaced_runtime_failures(real_workspace());
  assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
#[ignore = "integration"]
fn every_layer_names_a_runtime_crate() {
  let failures = stale_layer_failures(real_workspace());
  assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
#[ignore = "integration"]
fn no_crate_has_a_module_cycle() {
  let failures = cycle_failures(real_workspace());
  assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
#[ignore = "integration"]
fn no_production_path_attribute_reaches_outside_its_crate() {
  let failures = &real_workspace().path_failures;
  assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
#[ignore = "integration"]
fn no_name_is_spelled_outside_its_owner() {
  let workspace = real_workspace();
  let rows: Vec<OwnerRow> = OWNER_TABLE.iter().copied().chain(event_name_rows(workspace)).collect();
  let failures = owner_failures(workspace, &rows, SPELLING_CLASSES);
  assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
#[ignore = "integration"]
fn every_file_kind_is_read_and_written_by_its_owner() {
  let failures = format_failures(real_workspace(), FORMAT_TABLE);
  assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
#[ignore = "integration"]
fn every_response_shows_the_pool_member_its_pool_lists() {
  let failures = pool_member_failures(real_workspace());
  assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
#[ignore = "integration"]
fn the_pool_member_rule_finds_each_unfiltered_send() {
  let dir = tempfile::tempdir().expect("create a temporary directory");
  let root = dir.path();
  let source = r##"pub fn unfiltered_record(store: &Store, meta: &SessionMetadata) -> Value {
  store.session_metadata_value(meta)
}

pub fn filtered_record(store: &Store, meta: &SessionMetadata) -> Value {
  session_metadata_shown(store, meta)
}

pub fn unfiltered_row(member: &str) -> Value {
  json!({ (POOL_MEMBER_FIELD): member })
}

pub fn filtered_row(backends: &BackendsConfig, member: &str) -> Value {
  json!({ (POOL_MEMBER_FIELD): backends.display_pool_member("pool", member) })
}
"##;
  write_tree(
    root,
    &[
      ("Cargo.toml", workspace_manifest(&["crates/features/responder"])),
      ("crates/features/responder/Cargo.toml", crate_manifest("charliebot-responder", &[], &[])),
      ("crates/features/responder/src/lib.rs", source.to_string()),
    ],
  );
  let failures = pool_member_failures(&load_workspace(root));
  assert_eq!(failures.len(), 2, "{}", failures.join("\n"));
  assert!(
    failures[0].starts_with("crates/features/responder/src/lib.rs:1: `unfiltered_record`"),
    "{}",
    failures[0]
  );
  assert!(
    failures[1].starts_with("crates/features/responder/src/lib.rs:9: `unfiltered_row`"),
    "{}",
    failures[1]
  );
}

#[test]
#[ignore = "integration"]
fn no_global_state_outside_its_owner() {
  let failures = global_state_failures(real_workspace());
  assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
#[ignore = "integration"]
fn product_ui_strings_hold_no_han_kana_or_hangul() {
  let repo = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("the repository root");
  let failures = product_ui_failures(repo, real_workspace());
  assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// ---------------------------------------------------------------------------------------------------------------------
// The synthetic workspaces.

fn write_tree<S: AsRef<str>>(root: &Path, files: &[(S, String)]) {
  for (relative, content) in files {
    let path = root.join(relative.as_ref());
    fs::create_dir_all(path.parent().expect("a source file has a parent directory"))
      .expect("create a directory");
    fs::write(&path, content).expect("write a file");
  }
}

fn workspace_manifest(members: &[&str]) -> String {
  let mut text = String::from("[workspace]\nresolver = \"2\"\nmembers = [\n");
  for member in members {
    text.push_str(&format!("  \"{member}\",\n"));
  }
  text.push_str("]\n");
  text
}

fn crate_manifest(name: &str, deps: &[(&str, &str)], dev_deps: &[(&str, &str)]) -> String {
  let mut text = format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
  if !deps.is_empty() {
    text.push_str("\n[dependencies]\n");
    for (dep, path) in deps {
      text.push_str(&format!("{dep} = {{ path = \"{path}\" }}\n"));
    }
  }
  if !dev_deps.is_empty() {
    text.push_str("\n[dev-dependencies]\n");
    for (dep, path) in dev_deps {
      text.push_str(&format!("{dep} = {{ path = \"{path}\" }}\n"));
    }
  }
  text
}

fn cycle_of<'a>(cycles: &'a [Cycle], package: &str) -> Option<&'a Cycle> {
  cycles.iter().find(|cycle| cycle.package == package)
}

/// One test builds small synthetic workspaces and checks one failure per case. A check that skips a form of break
/// would let that break into the workspace unseen.
#[test]
#[ignore = "integration"]
fn the_checks_find_each_break() {
  let groups_dir = tempfile::tempdir().expect("create a temporary directory");
  let groups_root = groups_dir.path();
  let groups_members = [
    "crates/features/alpha",
    "crates/features/beta",
    "crates/runtime/store",
    "crates/runtime/services",
    "crates/runtime/backend_check",
    "crates/runtime/agents",
    "crates/runtime/tasks",
    "crates/runtime/triggers",
    "crates/runtime/mystery",
    "crates/misc/loose",
  ];
  let mut groups_files: Vec<(String, String)> =
    vec![("Cargo.toml".to_string(), workspace_manifest(&groups_members))];
  for member in groups_members {
    groups_files.push((format!("{member}/src/lib.rs"), String::new()));
  }
  groups_files.extend(
    [
      ("crates/features/alpha/Cargo.toml", crate_manifest("alpha", &[("beta", "../beta")], &[])),
      ("crates/features/beta/Cargo.toml", crate_manifest("beta", &[], &[])),
      (
        "crates/runtime/store/Cargo.toml",
        crate_manifest("store-crate", &[("triggers-crate", "../triggers")], &[]),
      ),
      ("crates/runtime/services/Cargo.toml", crate_manifest("registry-crate", &[], &[])),
      ("crates/runtime/backend_check/Cargo.toml", crate_manifest("backend-check-crate", &[], &[])),
      ("crates/runtime/agents/Cargo.toml", crate_manifest("agents-crate", &[], &[])),
      ("crates/runtime/tasks/Cargo.toml", crate_manifest("tasks-crate", &[], &[])),
      ("crates/runtime/triggers/Cargo.toml", crate_manifest("triggers-crate", &[], &[])),
      ("crates/runtime/mystery/Cargo.toml", crate_manifest("mystery-crate", &[], &[])),
      ("crates/misc/loose/Cargo.toml", crate_manifest("loose-crate", &[], &[])),
    ]
    .map(|(path, content)| (path.to_string(), content)),
  );
  write_tree(groups_root, &groups_files);
  let groups = load_workspace(groups_root);

  assert_eq!(
    direction_failures(&groups),
    vec![
      "crates/features/alpha/Cargo.toml: group features.alpha depends on beta (group features.beta), and \
       features.alpha may depend only on features.alpha, infra, runtime. Depend on the registry: the imported crate \
       registers its implementation, and the importer looks it up there."
        .to_string()
    ],
    "case 1: a feature that depends on another feature"
  );
  assert_eq!(
    layer_break_failures(&groups),
    vec![format!(
      "crates/runtime/store/Cargo.toml: layer 1 (store) crate store-crate depends on triggers-crate (layer 6, \
       triggers); layer 1 may depend only on layers 1 to 1. {FIX_THE_UPWARD_IMPORT}"
    )],
    "case 2: a runtime crate that depends on a higher layer"
  );
  assert_eq!(
    group_failures(&groups),
    vec![
      "crates/misc/loose/Cargo.toml: sits outside the groups rust/crates/infra, rust/crates/runtime, \
       rust/crates/backends/<name>, rust/crates/features/<name>, rust/crates/app; move it into one."
        .to_string()
    ],
    "case 3: a crate outside every group"
  );
  assert_eq!(
    unplaced_runtime_failures(&groups),
    vec![
      "crates/runtime/mystery/Cargo.toml: no layer in the runtime layer table; add it to the layer of the modules it \
       serves."
        .to_string()
    ],
    "case 4: the layer table misses a runtime crate"
  );
  assert_eq!(
    stale_layer_failures(&groups),
    vec![
      "state-db: names no runtime module; remove it from the layer table.".to_string(),
      "user_text_checks: names no runtime module; remove it from the layer table.".to_string(),
      "session-api: names no runtime module; remove it from the layer table.".to_string(),
    ],
    "case 5: the layer table names a crate that does not exist"
  );

  let modules_dir = tempfile::tempdir().expect("create a temporary directory");
  let modules_root = modules_dir.path();
  let mut files = vec![(
    "Cargo.toml",
    workspace_manifest(&[
      "crates/infra/file_cycle",
      "crates/infra/inline_cycle",
      "crates/infra/macro_cycle",
      "crates/infra/reexport_only",
      "crates/features/path_outer",
      "crates/features/path_inner",
      "crates/features/dev_dep",
      "crates/features/another_feature",
    ]),
  )];
  files.push(("crates/infra/file_cycle/Cargo.toml", crate_manifest("file-cycle", &[], &[])));
  files.push(("crates/infra/file_cycle/src/lib.rs", "mod a;\nmod b;\n".to_string()));
  files.push((
    "crates/infra/file_cycle/src/a.rs",
    "use crate::b::B;\n\npub struct A;\n\npub fn touch(_: B) {}\n".to_string(),
  ));
  files.push((
    "crates/infra/file_cycle/src/b.rs",
    "use crate::a::A;\n\npub struct B;\n\npub fn touch(_: A) {}\n".to_string(),
  ));
  files.push(("crates/infra/inline_cycle/Cargo.toml", crate_manifest("inline-cycle", &[], &[])));
  files.push((
    "crates/infra/inline_cycle/src/lib.rs",
    "mod helper;\n\n#[cfg(test)]\nmod tests {\n  use crate::helper::Helper;\n  pub struct Thing;\n}\n".to_string(),
  ));
  files.push((
    "crates/infra/inline_cycle/src/helper.rs",
    "use crate::tests::Thing;\n\npub struct Helper;\n\npub fn touch(_: Thing) {}\n".to_string(),
  ));
  files.push(("crates/infra/macro_cycle/Cargo.toml", crate_manifest("macro-cycle", &[], &[])));
  files.push(("crates/infra/macro_cycle/src/lib.rs", "mod m;\nmod n;\n".to_string()));
  files.push((
    "crates/infra/macro_cycle/src/m.rs",
    "pub struct M;\n\npub fn f() {\n  some_macro!(crate::n::N);\n}\n".to_string(),
  ));
  files.push((
    "crates/infra/macro_cycle/src/n.rs",
    "pub struct N;\n\npub fn g() {\n  let _ = crate::m::M;\n}\n".to_string(),
  ));
  files.push(("crates/infra/reexport_only/Cargo.toml", crate_manifest("reexport-only", &[], &[])));
  files.push(("crates/infra/reexport_only/src/lib.rs", "pub mod a;\npub mod b;\n".to_string()));
  files.push((
    "crates/infra/reexport_only/src/a.rs",
    "pub use crate::b::Thing;\n\npub const SOMETHING: u32 = 1;\n".to_string(),
  ));
  files.push((
    "crates/infra/reexport_only/src/b.rs",
    "use crate::a::SOMETHING;\n\npub struct Thing;\n\npub fn touch() {\n  let _ = SOMETHING;\n}\n"
      .to_string(),
  ));
  files.push(("crates/features/path_outer/Cargo.toml", crate_manifest("path-outer", &[], &[])));
  files.push((
    "crates/features/path_outer/src/lib.rs",
    "#[path = \"../../path_inner/src/shared.rs\"]\nmod shared;\n\npub fn f() -> u32 {\n  shared::VALUE\n}\n"
      .to_string(),
  ));
  files.push(("crates/features/path_inner/Cargo.toml", crate_manifest("path-inner", &[], &[])));
  files.push(("crates/features/path_inner/src/lib.rs", String::new()));
  files
    .push(("crates/features/path_inner/src/shared.rs", "pub const VALUE: u32 = 7;\n".to_string()));
  files.push((
    "crates/features/dev_dep/Cargo.toml",
    crate_manifest("dev-dep", &[], &[("another-feature", "../another_feature")]),
  ));
  files.push(("crates/features/dev_dep/src/lib.rs", String::new()));
  files.push((
    "crates/features/another_feature/Cargo.toml",
    crate_manifest("another-feature", &[], &[]),
  ));
  files.push(("crates/features/another_feature/src/lib.rs", String::new()));
  write_tree(modules_root, &files);
  let modules = load_workspace(modules_root);
  let cycles = detect_cycles(&modules);

  assert_eq!(
    cycle_of(&cycles, "file-cycle").map(Cycle::message),
    Some(
      "module cycle in file-cycle among 2 modules: a, b\n  \
       crates/infra/file_cycle/src/a.rs:1 a -> b\n  \
       crates/infra/file_cycle/src/b.rs:1 b -> a\n\
       Move the shared definitions to a leaf module that both use, or merge the modules."
        .to_string()
    ),
    "case 6: a cycle of file modules"
  );
  assert_eq!(
    cycle_of(&cycles, "inline-cycle").map(Cycle::message),
    Some(
      "module cycle in inline-cycle among 2 modules: helper, tests\n  \
       crates/infra/inline_cycle/src/helper.rs:1 helper -> tests\n  \
       crates/infra/inline_cycle/src/lib.rs:5 tests -> helper\n\
       Move the shared definitions to a leaf module that both use, or merge the modules."
        .to_string()
    ),
    "case 7: a cycle through an inline #[cfg(test)] module"
  );
  assert_eq!(
    cycle_of(&cycles, "macro-cycle").map(Cycle::message),
    Some(
      "module cycle in macro-cycle among 2 modules: m, n\n  \
       crates/infra/macro_cycle/src/m.rs:4 m -> n\n  \
       crates/infra/macro_cycle/src/n.rs:4 n -> m\n\
       Move the shared definitions to a leaf module that both use, or merge the modules."
        .to_string()
    ),
    "case 8: a cycle through a path inside a macro call"
  );
  assert!(
    cycle_of(&cycles, "reexport-only").is_none(),
    "case 9: a module that only re-exports adds no cycle"
  );
  assert_eq!(
    modules.path_failures,
    vec![
      "crates/features/path_outer/src/lib.rs:1: #[path] names crates/features/path_inner/src/shared.rs, which is \
       outside the crate directory crates/features/path_outer; move the file into the crate."
        .to_string()
    ],
    "case 10: a production #[path] that names a file in another crate"
  );
  assert!(
    !direction_failures(&modules)
      .iter()
      .any(|failure| failure.contains("crates/features/dev_dep/Cargo.toml")),
    "case 11: a dev-dependency across groups passes"
  );
}

/// The owner rule on a synthetic workspace. The owner crate spells its names. The writer crate spells them outside
/// it, and spells one environment name that the reader crate also spells. Each break fails with its sites and its hint.
/// Each form the rule allows passes: an owner literal, a named const, a JSON key, prose, and a `#[cfg(test)]` item.
/// A route path that holds a layout name and a test target also pass. Each line number below is the line of the
/// fixture text.
#[test]
#[ignore = "integration"]
fn the_owner_rule_finds_each_break() {
  let owner_dir = tempfile::tempdir().expect("create a temporary directory");
  let owner_root = owner_dir.path();
  let owner_lib = r##"pub const SESSIONS: &str = "sessions";
pub const EVENTS_FILE: &str = "chat_events.jsonl";
pub const RUN_EVENTS: &str = "events.jsonl";
pub const SESSION_ID_ENV: &str = "CHARLIEBOT_SESSION_ID";
"##;
  let writer_lib = r##"use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[cfg(test)]
use std::fmt;

pub struct Probe {
  #[cfg(test)]
  pub scratch: u8,
  #[serde(rename = "chat_events.jsonl")]
  pub name: &'static str,
  pub label: &'static str,
}

pub fn sessions_dir(home: &Path) -> PathBuf {
  home.join(owner_crate::SESSIONS)
}

pub fn archive(home: &Path) -> PathBuf {
  home.join("sessions")
}

pub fn event_file(home: &Path) -> PathBuf {
  home.join("data/chat_events.jsonl")
}

pub fn archive_path() -> &'static str {
  "archive/sessions/x.json"
}

pub fn lookup(map: &HashMap<&str, u8>) -> u8 {
  map["data"]
}

pub fn probe() -> Probe {
  Probe {
    #[cfg(test)]
    name: "chat_events.jsonl",
    label: "chat_events.jsonl",
  }
}

pub fn token_names() -> [&'static str; 1] {
  ["CHARLIEBOT_RUN_TOKEN"]
}

pub fn help() -> &'static str {
  "Session ID (optional; taken from the CHARLIEBOT_SESSION_ID the server writes)"
}

pub fn trace(home: &Path) {
  #[cfg(test)]
  let _probe = home.join("sessions");
  let _ = home.join("sessions");
  #[cfg(test)]
  drop(Path::new("chat_events.jsonl"));
}

#[cfg(test)]
fn fixture() -> &'static str {
  "chat_events.jsonl"
}

#[cfg(test)]
mod tests {
  pub const NAME: &str = "sessions";
}
"##;
  let reader_lib = r##"pub fn token_env() -> &'static str {
  "CHARLIEBOT_RUN_TOKEN="
}

pub fn routes() -> [&'static str; 2] {
  ["/api/sessions/{session_id}/events.jsonl", "/api/sessions/{session_id}/data/chat_events.jsonl"]
}

#[cfg(test)]
mod tests {
  pub const TOKEN: &str = "CHARLIEBOT_RUN_TOKEN";
}
"##;
  let writer_fixture = r##"pub const FIXTURE: [&str; 2] = ["CHARLIEBOT_RUN_TOKEN", "chat_events.jsonl"];
"##;
  write_tree(
    owner_root,
    &[
      (
        "Cargo.toml",
        workspace_manifest(&[
          "crates/infra/owner",
          "crates/features/writer",
          "crates/features/reader",
        ]),
      ),
      ("crates/infra/owner/Cargo.toml", crate_manifest("owner-crate", &[], &[])),
      ("crates/infra/owner/src/lib.rs", owner_lib.to_string()),
      (
        "crates/features/writer/Cargo.toml",
        crate_manifest("writer", &[("owner-crate", "../../infra/owner")], &[]),
      ),
      ("crates/features/writer/src/lib.rs", writer_lib.to_string()),
      ("crates/features/writer/tests/fixture.rs", writer_fixture.to_string()),
      ("crates/features/reader/Cargo.toml", crate_manifest("reader", &[], &[])),
      ("crates/features/reader/src/lib.rs", reader_lib.to_string()),
    ],
  );
  let workspace = load_workspace(owner_root);
  let rows = [
    OwnerRow {
      name: "chat_events.jsonl",
      owner: "infra/owner",
      hint: "Use `owner_crate::EVENTS_FILE`.",
    },
    OwnerRow { name: "sessions", owner: "infra/owner", hint: "Use `owner_crate::SESSIONS`." },
    OwnerRow { name: "events.jsonl", owner: "infra/owner", hint: "Use `owner_crate::RUN_EVENTS`." },
  ];

  assert_eq!(
    owner_failures(&workspace, &rows, SPELLING_CLASSES),
    vec![
      [
        "chat_events.jsonl: owner infra/owner; spelled outside it at:",
        "  crates/features/writer/src/lib.rs:10",
        "  crates/features/writer/src/lib.rs:24",
        "  crates/features/writer/src/lib.rs:39",
        "Use `owner_crate::EVENTS_FILE`.",
      ]
      .join("\n"),
      [
        "sessions: owner infra/owner; spelled outside it at:",
        "  crates/features/writer/src/lib.rs:20",
        "  crates/features/writer/src/lib.rs:28",
        "  crates/features/writer/src/lib.rs:54",
        "Use `owner_crate::SESSIONS`.",
      ]
      .join("\n"),
      [
        "CHARLIEBOT_RUN_TOKEN: spelled in 2 crates at:",
        "  crates/features/reader/src/lib.rs:2",
        "  crates/features/writer/src/lib.rs:44",
        ENVIRONMENT_HINT,
      ]
      .join("\n"),
    ],
    "the owner rule finds each break with its sites and hint, and passes the forms it allows"
  );
}

/// The route rule on a synthetic workspace. A path that two crates spell fails once, with each site and the hint. Two
/// spellings that differ only in a parameter's name count as one path, and a `strip_prefix` or `starts_with` argument
/// names no path, so the reader crate passes.
#[test]
#[ignore = "integration"]
fn the_route_rule_finds_each_break() {
  let dir = tempfile::tempdir().expect("create a temporary directory");
  let root = dir.path();
  let owner_lib = r##"pub const THING: &str = "/api/things/{id}";
"##;
  let writer_lib = r##"pub fn send() -> &'static str {
  "/api/things/{thing_id}?verbose=1"
}
"##;
  let reader_lib = r##"pub fn claims(path: &str) -> bool {
  path.strip_prefix("/api/things/").is_some() || path.starts_with("/api/things/")
}
"##;
  write_tree(
    root,
    &[
      (
        "Cargo.toml",
        workspace_manifest(&[
          "crates/infra/owner",
          "crates/features/writer",
          "crates/features/reader",
        ]),
      ),
      ("crates/infra/owner/Cargo.toml", crate_manifest("owner-crate", &[], &[])),
      ("crates/infra/owner/src/lib.rs", owner_lib.to_string()),
      ("crates/features/writer/Cargo.toml", crate_manifest("writer", &[], &[])),
      ("crates/features/writer/src/lib.rs", writer_lib.to_string()),
      ("crates/features/reader/Cargo.toml", crate_manifest("reader", &[], &[])),
      ("crates/features/reader/src/lib.rs", reader_lib.to_string()),
    ],
  );
  let workspace = load_workspace(root);

  assert_eq!(
    owner_failures(&workspace, &[], SPELLING_CLASSES),
    vec![
      [
        "/api/things/{}: spelled in 2 crates at:",
        "  crates/features/writer/src/lib.rs:2",
        "  crates/infra/owner/src/lib.rs:1",
        ROUTE_HINT,
      ]
      .join("\n"),
    ],
    "the route rule fails the path that two crates spell, and passes the prefix arguments"
  );
}

/// The package rule on a synthetic workspace. A backend crate and a feature crate export their labels, and a
/// composition crate that references those consts passes. A composition crate that spells a label itself fails with
/// each site and the hint, so the label cannot drift between the two crates.
#[test]
#[ignore = "integration"]
fn the_package_label_rule_finds_each_break() {
  let dir = tempfile::tempdir().expect("create a temporary directory");
  let root = dir.path();
  let backend_lib = r##"pub const PACKAGE: &str = "backends.thing";
"##;
  let feature_lib = r##"pub const PACKAGE: &str = "features.widget";
"##;
  let composer_lib = r##"pub const FROM_THE_BACKEND: &str = thing_crate::PACKAGE;
pub const SPELLED: &str = "backends.thing";
pub const SPELLED_FEATURE: &str = "features.widget";
"##;
  write_tree(
    root,
    &[
      (
        "Cargo.toml",
        workspace_manifest(&[
          "crates/backends/thing",
          "crates/features/widget",
          "crates/app/composer",
        ]),
      ),
      ("crates/backends/thing/Cargo.toml", crate_manifest("thing-crate", &[], &[])),
      ("crates/backends/thing/src/lib.rs", backend_lib.to_string()),
      ("crates/features/widget/Cargo.toml", crate_manifest("widget-crate", &[], &[])),
      ("crates/features/widget/src/lib.rs", feature_lib.to_string()),
      (
        "crates/app/composer/Cargo.toml",
        crate_manifest(
          "composer",
          &[("thing-crate", "../../backends/thing"), ("widget-crate", "../../features/widget")],
          &[],
        ),
      ),
      ("crates/app/composer/src/lib.rs", composer_lib.to_string()),
    ],
  );
  let workspace = load_workspace(root);

  assert_eq!(
    owner_failures(&workspace, &[], SPELLING_CLASSES),
    vec![
      [
        "backends.thing: spelled in 2 crates at:",
        "  crates/app/composer/src/lib.rs:2",
        "  crates/backends/thing/src/lib.rs:1",
        PACKAGE_HINT,
      ]
      .join("\n"),
      [
        "features.widget: spelled in 2 crates at:",
        "  crates/app/composer/src/lib.rs:3",
        "  crates/features/widget/src/lib.rs:1",
        PACKAGE_HINT,
      ]
      .join("\n"),
    ],
    "the package rule fails each label that two crates spell, and passes the const references"
  );
}

/// The event names of `event_types.rs` become owner rows with no table edit. The derived set holds the values with
/// `_`, but not the names the backend output formats also use, nor any single word. A writer crate spelling the
/// protected name fails with its `file:line` and hint. Its spellings of the unprotected ones pass.
#[test]
#[ignore = "integration"]
fn the_event_names_of_event_types_are_protected() {
  let dir = tempfile::tempdir().expect("create a temporary directory");
  let root = dir.path();
  write_tree(
    root,
    &[
      ("Cargo.toml", workspace_manifest(&["crates/infra/core", "crates/features/writer"])),
      ("crates/infra/core/Cargo.toml", crate_manifest("core-crate", &[], &[])),
      ("crates/infra/core/src/lib.rs", "pub mod event_types;\n".to_string()),
      (
        "crates/infra/core/src/event_types.rs",
        "pub const CHILD_REPORT: &str = \"child_report\";\n\
         pub const TOOL_USE: &str = \"tool_use\";\n\
         pub const USER: &str = \"user\";\n"
          .to_string(),
      ),
      ("crates/features/writer/Cargo.toml", crate_manifest("writer", &[], &[])),
      (
        "crates/features/writer/src/lib.rs",
        "pub fn reported() -> &'static str {\n  \"child_report\"\n}\n\n\
         pub fn tool_output() -> &'static str {\n  \"tool_use\"\n}\n\n\
         pub fn word() -> &'static str {\n  \"user\"\n}\n"
          .to_string(),
      ),
    ],
  );
  // The rows borrow the literal values, so the workspace outlives the test the way the real one does.
  let workspace: &'static Workspace = Box::leak(Box::new(load_workspace(root)));
  let rows = event_name_rows(workspace);

  assert_eq!(
    rows.iter().map(|row| row.name).collect::<Vec<_>>(),
    ["child_report"],
    "the value with `_` that the backend output formats do not use is the only protected name"
  );
  assert_eq!(
    owner_failures(workspace, &rows, &[]),
    vec![
      "child_report: owner infra/core; spelled outside it at:\n  crates/features/writer/src/lib.rs:2\n\
       Reference the const in `charliebot_core::event_types` that holds this name."
        .to_string()
    ],
    "the owner rule fails the spelled name with its file:line and hint, and passes the unprotected words"
  );
}

/// An exact config-key literal in another crate fails, while a longer identifier that contains the word passes.
#[test]
#[ignore = "integration"]
fn a_plain_config_key_owner_name_matches_an_exact_literal_only() {
  let dir = tempfile::tempdir().expect("create a temporary directory");
  let root = dir.path();
  write_tree(
    root,
    &[
      ("Cargo.toml", workspace_manifest(&["crates/infra/core", "crates/features/writer"])),
      ("crates/infra/core/Cargo.toml", crate_manifest("core-crate", &[], &[])),
      (
        "crates/infra/core/src/lib.rs",
        "pub const CREDENTIAL_KEY: &str = \"credential\";\n".to_string(),
      ),
      ("crates/features/writer/Cargo.toml", crate_manifest("writer", &[], &[])),
      (
        "crates/features/writer/src/lib.rs",
        "pub fn field() -> &'static str {\n  \"credential\"\n}\n\n\
         pub fn longer_name() -> &'static str {\n  \"credential_suffix\"\n}\n"
          .to_string(),
      ),
    ],
  );
  let workspace = load_workspace(root);

  assert_eq!(
    owner_failures(&workspace, &[], &[]),
    vec![
      "credential: owner infra/core; spelled outside it at:\n  crates/features/writer/src/lib.rs:2\n\
       Use `charliebot_core::config::CREDENTIAL_KEY`."
        .to_string()
    ],
    "the owner rule catches the exact config key and passes the longer identifier"
  );
}

/// A name holding an uppercase letter on a synthetic workspace. The writer crate fails on a literal equal to the name,
/// and passes on a longer literal that only holds its letters.
#[test]
#[ignore = "integration"]
fn a_camel_case_owner_name_matches_an_exact_literal_only() {
  let dir = tempfile::tempdir().expect("create a temporary directory");
  let root = dir.path();
  write_tree(
    root,
    &[
      ("Cargo.toml", workspace_manifest(&["crates/infra/owner", "crates/features/writer"])),
      ("crates/infra/owner/Cargo.toml", crate_manifest("owner-crate", &[], &[])),
      (
        "crates/infra/owner/src/lib.rs",
        "pub const HOOK_EVENT: &str = \"PreToolUse\";\n".to_string(),
      ),
      ("crates/features/writer/Cargo.toml", crate_manifest("writer", &[], &[])),
      (
        "crates/features/writer/src/lib.rs",
        "pub fn event_name() -> &'static str {\n  \"PreToolUse\"\n}\n\n\
         pub fn longer_name() -> &'static str {\n  \"PreToolUseLater\"\n}\n"
          .to_string(),
      ),
    ],
  );
  let workspace = load_workspace(root);
  let rows =
    [OwnerRow { name: "PreToolUse", owner: "infra/owner", hint: "Use `owner_crate::HOOK_EVENT`." }];

  assert_eq!(
    owner_failures(&workspace, &rows, &[]),
    vec![
      "PreToolUse: owner infra/owner; spelled outside it at:\n  crates/features/writer/src/lib.rs:2\n\
       Use `owner_crate::HOOK_EVENT`."
        .to_string()
    ],
    "the owner rule fails the exact literal and passes the longer one"
  );
}

/// A lowercase hyphenated name on a synthetic workspace. The writer crate fails on a literal equal to the name. It
/// passes on a longer literal that only holds the name as a prefix, because the name matches no path segment.
#[test]
#[ignore = "integration"]
fn a_hyphenated_owner_name_matches_an_exact_literal_only() {
  let dir = tempfile::tempdir().expect("create a temporary directory");
  let root = dir.path();
  write_tree(
    root,
    &[
      ("Cargo.toml", workspace_manifest(&["crates/infra/owner", "crates/features/writer"])),
      ("crates/infra/owner/Cargo.toml", crate_manifest("owner-crate", &[], &[])),
      (
        "crates/infra/owner/src/lib.rs",
        "pub const CATEGORY: &str = \"claude-transcripts\";\n".to_string(),
      ),
      ("crates/features/writer/Cargo.toml", crate_manifest("writer", &[], &[])),
      (
        "crates/features/writer/src/lib.rs",
        "pub fn category() -> &'static str {\n  \"claude-transcripts\"\n}\n\n\
         pub fn longer_name() -> &'static str {\n  \"claude-transcripts-old\"\n}\n"
          .to_string(),
      ),
    ],
  );
  let workspace = load_workspace(root);
  let rows = [OwnerRow {
    name: "claude-transcripts",
    owner: "infra/owner",
    hint: "Use `owner_crate::CATEGORY`.",
  }];

  assert_eq!(
    owner_failures(&workspace, &rows, &[]),
    vec![
      "claude-transcripts: owner infra/owner; spelled outside it at:\n  crates/features/writer/src/lib.rs:2\n\
       Use `owner_crate::CATEGORY`."
        .to_string()
    ],
    "the owner rule fails the exact literal and passes the longer one"
  );
}

/// The format rule on a synthetic workspace. The owner decodes its own file, which passes. The writer's function that
/// decodes the file fails, and so does the one that encodes a line next to the path inside a macro call. A function
/// that only passes the path on passes, and so does a test-only function. Each failure gives its `file:line`, the kind
/// and the hint.
#[test]
#[ignore = "integration"]
fn the_format_rule_finds_each_break() {
  let dir = tempfile::tempdir().expect("create a temporary directory");
  let root = dir.path();
  let owner_lib = r##"use std::path::{Path, PathBuf};

pub fn log_path(home: &Path) -> PathBuf {
  home.join("chat_events.jsonl")
}

pub fn read_lines(home: &Path) -> Vec<String> {
  std::fs::read_to_string(log_path(home)).unwrap().lines().map(str::to_string).collect()
}
"##;
  let writer_lib = r##"use std::path::{Path, PathBuf};

pub fn decode_break(home: &Path) -> usize {
  let text = std::fs::read_to_string(owner_crate::log_path(home)).unwrap();
  text.lines().count()
}

pub fn encode_break(home: &Path) -> String {
  let event = serde_json::json!({"type": "task_closed"});
  format!("{}\n{}", owner_crate::log_path(home).display(), serde_json::to_string(&event).unwrap())
}

pub fn pass_on(home: &Path) -> PathBuf {
  owner_crate::log_path(home)
}

pub fn count_at(path: &Path) -> usize {
  std::fs::read_to_string(path).unwrap().lines().count()
}

pub fn pass_through_helper(home: &Path) -> usize {
  count_at(&owner_crate::log_path(home))
}

#[cfg(test)]
fn fixture_count(home: &Path) -> usize {
  std::fs::read_to_string(owner_crate::log_path(home)).unwrap().lines().count()
}
"##;
  write_tree(
    root,
    &[
      ("Cargo.toml", workspace_manifest(&["crates/infra/owner", "crates/features/writer"])),
      ("crates/infra/owner/Cargo.toml", crate_manifest("owner-crate", &[], &[])),
      ("crates/infra/owner/src/lib.rs", owner_lib.to_string()),
      ("crates/features/writer/Cargo.toml", crate_manifest("writer", &[], &[])),
      ("crates/features/writer/src/lib.rs", writer_lib.to_string()),
    ],
  );
  let workspace = load_workspace(root);
  let table = [FormatRow {
    kind: "owner file",
    owner: "infra/owner",
    names: &["log_path"],
    hint: "Read it through `owner_crate::read_lines`.",
  }];

  assert_eq!(
    format_failures(&workspace, &table),
    vec![
      "crates/features/writer/src/lib.rs:3: `decode_break` decodes the owner file itself (`lines`). Read it through \
       `owner_crate::read_lines`."
        .to_string(),
      "crates/features/writer/src/lib.rs:8: `encode_break` encodes the owner file itself (`serde_json::to_string`). \
       Read it through `owner_crate::read_lines`."
        .to_string(),
    ],
    "the format rule fails each decode and encode outside the owner, and passes the owner, a pass-on and a test fn"
  );
}

/// The global-state rule on a synthetic workspace. Each public static fails: the one whose type is a type alias of a
/// `Mutex`, the plain `&str` one, and the `pub(crate)`, `pub(super)` and `pub(in ..)` forms. The `pub static` inside
/// `thread_local!` fails too. The production calls to `set_var` and `setenv` fail, and so does the aliased `use`.
/// A private static and a `#[cfg(test)]` function pass. Each line number below is the line of the fixture text.
#[test]
#[ignore = "integration"]
fn the_global_state_rule_finds_each_break() {
  let dir = tempfile::tempdir().expect("create a temporary directory");
  let root = dir.path();
  let lib = r##"use std::sync::{Mutex, OnceLock};

pub type Shared = Mutex<u8>;

pub static SHARED: OnceLock<Shared> = OnceLock::new();

pub(crate) static PLAIN: &str = "synthetic";

pub(super) static SUPER: &str = "synthetic";

pub(in crate) static IN_CRATE: &str = "synthetic";

static PRIVATE: OnceLock<u8> = OnceLock::new();

thread_local! {
  pub static STEPS: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub fn write_std() {
  std::env::set_var("SYNTHETIC_NAME", "synthetic");
}

pub fn write_libc() {
  unsafe { libc::setenv("SYNTHETIC_NAME", "synthetic", 1) };
}

use std::env::set_var as other_name;

#[cfg(test)]
fn test_write() {
  std::env::set_var("SYNTHETIC_NAME", "synthetic");
}
"##;
  write_tree(
    root,
    &[
      ("Cargo.toml", workspace_manifest(&["crates/infra/owner"])),
      ("crates/infra/owner/Cargo.toml", crate_manifest("owner-crate", &[], &[])),
      ("crates/infra/owner/src/lib.rs", lib.to_string()),
    ],
  );
  let workspace = load_workspace(root);
  let file = "crates/infra/owner/src/lib.rs";

  assert_eq!(
    global_state_failures(&workspace),
    vec![
      format!(
        "{file}:5: `SHARED` is a production `static` with a visibility modifier. {PRIVATE_STATIC_HINT}"
      ),
      format!(
        "{file}:7: `PLAIN` is a production `static` with a visibility modifier. {PRIVATE_STATIC_HINT}"
      ),
      format!(
        "{file}:9: `SUPER` is a production `static` with a visibility modifier. {PRIVATE_STATIC_HINT}"
      ),
      format!(
        "{file}:11: `IN_CRATE` is a production `static` with a visibility modifier. {PRIVATE_STATIC_HINT}"
      ),
      format!(
        "{file}:16: `STEPS` is a production `static` with a visibility modifier. {PRIVATE_STATIC_HINT}"
      ),
      format!(
        "{file}:20: `write_std` calls the process-environment writer `set_var`. {OWNED_ENVIRONMENT_HINT}"
      ),
      format!(
        "{file}:24: `write_libc` calls the process-environment writer `setenv`. {OWNED_ENVIRONMENT_HINT}"
      ),
      format!(
        "{file}:27: a `use` imports the process-environment writer `set_var`. {OWNED_ENVIRONMENT_HINT}"
      ),
    ],
    "the global-state rule fails each public static and each environment write, and passes a private static and a \
     cfg(test) function"
  );
}

#[test]
fn the_product_ui_rule_finds_each_break() {
  // A line with a Han letter is reported with its number. A line of CJK punctuation alone is not.
  let text = "let a = 1;\nlet b = \"每日\";\nsee 「quoted」。\n";
  assert_eq!(ui_text_lines(text).collect::<Vec<_>>(), vec![(2, "let b = \"每日\";")]);

  let selection = ["web/**".to_string(), "rust/crates/**/*.rs".to_string()];
  let embedded = [
    EmbeddedFile {
      file: "rust/crates/a/src/page.html".to_string(),
      declared_at: "rust/crates/a/src/lib.rs:3".to_string(),
    },
    EmbeddedFile {
      file: "rust/crates/a/src/part.rs".to_string(),
      declared_at: "rust/crates/a/src/lib.rs:4".to_string(),
    },
  ];
  let hit =
    |file: &str, line| UiHit { file: file.to_string(), line, text: "\"每日\"".to_string() };
  let exemption = UiTextExemption { file: "rust/crates/b/src/text.rs", reason: "synthetic" };
  let surfaces = [
    UiSurface { name: "web", files_read: 1, hits: Vec::new() },
    UiSurface {
      name: "rust",
      files_read: 2,
      hits: vec![hit("rust/crates/a/src/lib.rs", 2), hit("rust/crates/b/src/text.rs", 5)],
    },
    UiSurface { name: "embedded", files_read: 1, hits: Vec::new() },
  ];

  let failures = judge_product_ui(&surfaces, &embedded, &selection, &[exemption]);

  // The embedded page is outside the selection, the part is inside it, the Han line in lib.rs is flagged, the
  // exempt hit passes, and the exemption holds a live hit.
  assert_eq!(failures.len(), 2, "{}", failures.join("\n"));
  assert!(
    failures[0].starts_with("rust/crates/a/src/page.html (embedded at rust/crates/a/src/lib.rs:3)")
  );
  assert_eq!(
    failures[1],
    "1 lines outside the exemption table carry Han, kana or Hangul letters\nrust/crates/a/src/lib.rs:2: \"每日\""
  );

  // An empty surface and an exemption with no hit each fail.
  let surfaces = [UiSurface { name: "web", files_read: 0, hits: Vec::new() }];
  let failures = judge_product_ui(
    &surfaces,
    &[],
    &selection,
    &[UiTextExemption { file: "rust/crates/c/src/x.rs", reason: "synthetic" }],
  );
  assert_eq!(failures.len(), 2, "{}", failures.join("\n"));
  assert!(failures[0].contains("the web surface read no files"));
  assert!(failures[1].contains("rust/crates/c/src/x.rs"));
}

// ---------------------------------------------------------------------------------------------------------------------
// Parsing helpers.

#[derive(Default)]
struct Collector {
  defs: BTreeSet<String>,
  reexports: BTreeMap<String, Vec<String>>,
  globs: Vec<Vec<String>>,
  uses: Vec<UseRecord>,
  paths: Vec<PathRecord>,
  macro_paths: Vec<PathRecord>,
  idents: BTreeSet<String>,
  child_mods: Vec<ItemMod>,
}

impl Collector {
  fn record_use(&mut self, node: &ItemUse) {
    let is_pub = !matches!(node.vis, Visibility::Inherited);
    let line = node.use_token.span.start().line;
    let mut flattened = Vec::new();
    flatten_use(&node.tree, &mut Vec::new(), &mut flattened);
    for item in flattened {
      match item {
        FlatUse::Name { path, name } => {
          self.reexports.insert(name.clone(), path.clone());
          self.uses.push(UseRecord { path, name: Some(name), glob: false, is_pub, line });
        }
        FlatUse::Glob { path } => {
          self.globs.push(path.clone());
          self.uses.push(UseRecord { path, name: None, glob: true, is_pub, line });
        }
      }
    }
  }
}

impl<'ast> Visit<'ast> for Collector {
  fn visit_item_mod(&mut self, node: &'ast ItemMod) {
    // The `mod` declaration is no edge, and an inline block is its own module.
    self.child_mods.push(node.clone());
  }

  fn visit_visibility(&mut self, _node: &'ast Visibility) {
    // `pub(crate)` and `pub(super)` hold a path that names no module reference.
  }

  fn visit_item_use(&mut self, node: &'ast ItemUse) {
    self.record_use(node);
  }

  fn visit_path(&mut self, path: &'ast syn::Path) {
    let segs = path_segments(path);
    if !segs.is_empty() {
      self.idents.extend(segs.iter().cloned());
      self.paths.push(PathRecord { segs, line: path.span().start().line });
    }
    syn::visit::visit_path(self, path);
  }

  fn visit_macro(&mut self, node: &'ast Macro) {
    let line = node.path.span().start().line;
    scan_tokens(&node.tokens, line, &mut self.macro_paths, &mut self.idents);
    syn::visit::visit_macro(self, node);
  }

  fn visit_item_fn(&mut self, node: &'ast ItemFn) {
    self.defs.insert(node.sig.ident.to_string());
    syn::visit::visit_item_fn(self, node);
  }

  fn visit_item_struct(&mut self, node: &'ast ItemStruct) {
    self.defs.insert(node.ident.to_string());
    syn::visit::visit_item_struct(self, node);
  }

  fn visit_item_enum(&mut self, node: &'ast ItemEnum) {
    self.defs.insert(node.ident.to_string());
    syn::visit::visit_item_enum(self, node);
  }

  fn visit_item_trait(&mut self, node: &'ast ItemTrait) {
    self.defs.insert(node.ident.to_string());
    syn::visit::visit_item_trait(self, node);
  }

  fn visit_item_trait_alias(&mut self, node: &'ast ItemTraitAlias) {
    self.defs.insert(node.ident.to_string());
    syn::visit::visit_item_trait_alias(self, node);
  }

  fn visit_item_type(&mut self, node: &'ast ItemType) {
    self.defs.insert(node.ident.to_string());
    syn::visit::visit_item_type(self, node);
  }

  fn visit_item_const(&mut self, node: &'ast ItemConst) {
    self.defs.insert(node.ident.to_string());
    syn::visit::visit_item_const(self, node);
  }

  fn visit_item_static(&mut self, node: &'ast ItemStatic) {
    self.defs.insert(node.ident.to_string());
    syn::visit::visit_item_static(self, node);
  }

  fn visit_item_union(&mut self, node: &'ast ItemUnion) {
    self.defs.insert(node.ident.to_string());
    syn::visit::visit_item_union(self, node);
  }

  fn visit_item_macro(&mut self, node: &'ast ItemMacro) {
    if let Some(ident) = &node.ident {
      self.defs.insert(ident.to_string());
    }
    syn::visit::visit_item_macro(self, node);
  }

  fn visit_foreign_item_fn(&mut self, node: &'ast ForeignItemFn) {
    self.defs.insert(node.sig.ident.to_string());
    syn::visit::visit_foreign_item_fn(self, node);
  }

  fn visit_foreign_item_static(&mut self, node: &'ast ForeignItemStatic) {
    self.defs.insert(node.ident.to_string());
    syn::visit::visit_foreign_item_static(self, node);
  }

  fn visit_foreign_item_type(&mut self, node: &'ast ForeignItemType) {
    self.defs.insert(node.ident.to_string());
    syn::visit::visit_foreign_item_type(self, node);
  }
}

enum FlatUse {
  Name { path: Vec<String>, name: String },
  Glob { path: Vec<String> },
}

fn flatten_use(tree: &UseTree, prefix: &mut Vec<String>, out: &mut Vec<FlatUse>) {
  match tree {
    UseTree::Path(path) => {
      prefix.push(path.ident.to_string());
      flatten_use(&path.tree, prefix, out);
      prefix.pop();
    }
    UseTree::Name(name) => {
      if name.ident == "self" {
        if let Some(last) = prefix.last() {
          out.push(FlatUse::Name { path: prefix.clone(), name: last.clone() });
        }
      } else {
        let mut path = prefix.clone();
        path.push(name.ident.to_string());
        out.push(FlatUse::Name { path, name: name.ident.to_string() });
      }
    }
    UseTree::Rename(rename) => {
      let path = if rename.ident == "self" {
        prefix.clone()
      } else {
        let mut path = prefix.clone();
        path.push(rename.ident.to_string());
        path
      };
      if !path.is_empty() {
        out.push(FlatUse::Name { path, name: rename.rename.to_string() });
      }
    }
    UseTree::Glob(_) => out.push(FlatUse::Glob { path: prefix.clone() }),
    UseTree::Group(group) => {
      for item in &group.items {
        flatten_use(item, prefix, out);
      }
    }
  }
}

fn path_segments(path: &syn::Path) -> Vec<String> {
  path.segments.iter().map(|segment| segment.ident.to_string()).collect()
}

/// The scan for every `crate::`, `super::` and `self::` sequence in a macro call's tokens. Syn expands no macro.
fn scan_tokens(
  tokens: &TokenStream,
  line: usize,
  paths: &mut Vec<PathRecord>,
  idents: &mut BTreeSet<String>,
) {
  let trees: Vec<TokenTree> = tokens.clone().into_iter().collect();
  let mut index = 0;
  while index < trees.len() {
    match &trees[index] {
      TokenTree::Ident(ident) => {
        let text = ident.to_string();
        idents.insert(text.clone());
        let dollar_prefixed = index > 0
          && matches!(&trees[index - 1], TokenTree::Punct(punct) if punct.as_char() == '$');
        if !dollar_prefixed && matches!(text.as_str(), "crate" | "super" | "self") {
          let mut segs = vec![text];
          let mut cursor = index + 1;
          while cursor + 2 < trees.len() && is_path_separator(&trees[cursor], &trees[cursor + 1]) {
            let TokenTree::Ident(next) = &trees[cursor + 2] else { break };
            idents.insert(next.to_string());
            segs.push(next.to_string());
            cursor += 3;
          }
          if segs.len() > 1 {
            paths.push(PathRecord { segs, line });
          }
        }
      }
      TokenTree::Group(group) => scan_tokens(&group.stream(), line, paths, idents),
      TokenTree::Punct(_) | TokenTree::Literal(_) => {}
    }
    index += 1;
  }
}

fn is_path_separator(first: &TokenTree, second: &TokenTree) -> bool {
  matches!(first, TokenTree::Punct(punct) if punct.as_char() == ':' && punct.spacing() == Spacing::Joint)
    && matches!(second, TokenTree::Punct(punct) if punct.as_char() == ':')
}

fn is_cfg_test(attrs: &[Attribute]) -> bool {
  attrs.iter().any(|attr| {
    attr.path().is_ident("cfg")
      && match &attr.meta {
        Meta::List(list) => list.tokens.to_string().replace(' ', "") == "test",
        Meta::Path(_) | Meta::NameValue(_) => false,
      }
  })
}

fn path_attr(attrs: &[Attribute]) -> Option<(String, usize)> {
  for attr in attrs {
    if !attr.path().is_ident("path") {
      continue;
    }
    let Meta::NameValue(name_value) = &attr.meta else { continue };
    let Expr::Lit(ExprLit { lit: Lit::Str(value), .. }) = &name_value.value else {
      continue;
    };
    return Some((value.value(), attr.path().span().start().line));
  }
  None
}

/// The string literals and `include_str!` calls of a module's production items. Each `#[cfg(test)]` item is skipped,
/// and an inline module is read in its own scope, so the visitor does not enter it.
#[derive(Default)]
struct LiteralCollector {
  literals: Vec<Literal>,
  embeds: Vec<Embed>,
  /// The start positions of the literals that are the argument of `.join(..)`, `Path::new(..)` or `PathBuf::from(..)`.
  path_args: BTreeSet<(usize, usize)>,
  /// The start positions of the literals that are the argument of `.strip_prefix(..)` or `.starts_with(..)`.
  prefix_args: BTreeSet<(usize, usize)>,
}

fn production_literals(items: &[Item]) -> (Vec<Literal>, Vec<Embed>) {
  let mut collector = LiteralCollector::default();
  for item in items {
    collector.visit_item(item);
  }
  (collector.literals, collector.embeds)
}

/// The start positions of the string literals among `args`.
fn literal_positions<'a>(
  args: impl Iterator<Item = &'a Expr> + 'a,
) -> impl Iterator<Item = (usize, usize)> + 'a {
  args.filter_map(|arg| match arg {
    Expr::Lit(ExprLit { lit: Lit::Str(value), .. }) => {
      let start = value.span().start();
      Some((start.line, start.column))
    }
    _ => None,
  })
}

impl<'ast> Visit<'ast> for LiteralCollector {
  fn visit_item(&mut self, node: &'ast Item) {
    if !is_cfg_test(item_attrs(node)) {
      syn::visit::visit_item(self, node);
    }
  }

  fn visit_item_mod(&mut self, _node: &'ast ItemMod) {
    // An inline module is its own scope, and `process_scope` reads it.
  }

  fn visit_impl_item(&mut self, node: &'ast ImplItem) {
    if !is_cfg_test(impl_item_attrs(node)) {
      syn::visit::visit_impl_item(self, node);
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

  fn visit_expr(&mut self, node: &'ast Expr) {
    if !is_cfg_test(expr_attrs(node)) {
      syn::visit::visit_expr(self, node);
    }
  }

  fn visit_attribute(&mut self, node: &'ast Attribute) {
    // A `doc` attribute holds documentation text, not code.
    if node.path().is_ident("doc") {
      return;
    }
    match &node.meta {
      Meta::Path(_) => {}
      Meta::List(list) => collect_token_literals(list.tokens.clone(), &mut self.literals),
      Meta::NameValue(_) => syn::visit::visit_attribute(self, node),
    }
  }

  fn visit_macro(&mut self, node: &'ast Macro) {
    // Syn does not parse a macro call's tokens, so their literals are read from the tokens.
    collect_token_literals(node.tokens.clone(), &mut self.literals);
    if node.path.segments.last().is_some_and(|segment| segment.ident == "include_str") {
      let path: LitStr =
        syn::parse2(node.tokens.clone()).expect("include_str! takes one string literal");
      self.embeds.push(Embed { path: path.value(), line: path.span().start().line });
    }
  }

  fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
    if node.method == "join" {
      self.path_args.extend(literal_positions(node.args.iter()));
    } else if node.method == "strip_prefix" || node.method == "starts_with" {
      self.prefix_args.extend(literal_positions(node.args.iter()));
    }
    syn::visit::visit_expr_method_call(self, node);
  }

  fn visit_expr_call(&mut self, node: &'ast ExprCall) {
    if let Expr::Path(callee) = &*node.func
      && is_path_constructor(&callee.path)
    {
      self.path_args.extend(literal_positions(node.args.iter()));
    }
    syn::visit::visit_expr_call(self, node);
  }

  fn visit_lit_str(&mut self, node: &'ast LitStr) {
    let start = node.span().start();
    let position = (start.line, start.column);
    let path_arg = self.path_args.contains(&position);
    let prefix_arg = self.prefix_args.contains(&position);
    self.literals.push(Literal { value: node.value(), line: start.line, path_arg, prefix_arg });
  }
}

/// The string literals in a token stream, nested groups included.
fn collect_token_literals(tokens: TokenStream, literals: &mut Vec<Literal>) {
  for tree in tokens {
    match tree {
      TokenTree::Group(group) => collect_token_literals(group.stream(), literals),
      TokenTree::Literal(literal) => {
        let parsed: Lit =
          syn::parse_str(&literal.to_string()).expect("a literal token parses as a syn literal");
        if let Lit::Str(value) = parsed {
          literals.push(Literal {
            value: value.value(),
            line: literal.span().start().line,
            path_arg: false,
            prefix_arg: false,
          });
        }
      }
      TokenTree::Ident(_) | TokenTree::Punct(_) => {}
    }
  }
}

/// Whether a callee is `Path::new` or `PathBuf::from`, by its last two segments.
fn is_path_constructor(path: &syn::Path) -> bool {
  match path_segments(path).as_slice() {
    [.., owner, function] => {
      matches!((owner.as_str(), function.as_str()), ("Path", "new") | ("PathBuf", "from"))
    }
    [] | [_] => false,
  }
}

/// The attributes of an item. Syn keeps them on each variant. A variant that Syn adds later fails here, not silently.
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
    _ => panic!("syn added an Item variant; the owner rule must read its attributes"),
  }
}

/// The attributes of an impl item. See `item_attrs`.
fn impl_item_attrs(item: &ImplItem) -> &[Attribute] {
  match item {
    ImplItem::Const(node) => &node.attrs,
    ImplItem::Fn(node) => &node.attrs,
    ImplItem::Type(node) => &node.attrs,
    ImplItem::Macro(node) => &node.attrs,
    ImplItem::Verbatim(_) => &[],
    _ => panic!("syn added an ImplItem variant; the owner rule must read its attributes"),
  }
}

/// The attributes of an expression. See `item_attrs`. A statement's attributes sit on its expression.
fn expr_attrs(expr: &Expr) -> &[Attribute] {
  match expr {
    Expr::Array(node) => &node.attrs,
    Expr::Assign(node) => &node.attrs,
    Expr::Async(node) => &node.attrs,
    Expr::Await(node) => &node.attrs,
    Expr::Binary(node) => &node.attrs,
    Expr::Block(node) => &node.attrs,
    Expr::Break(node) => &node.attrs,
    Expr::Call(node) => &node.attrs,
    Expr::Cast(node) => &node.attrs,
    Expr::Closure(node) => &node.attrs,
    Expr::Const(node) => &node.attrs,
    Expr::Continue(node) => &node.attrs,
    Expr::Field(node) => &node.attrs,
    Expr::ForLoop(node) => &node.attrs,
    Expr::Group(node) => &node.attrs,
    Expr::If(node) => &node.attrs,
    Expr::Index(node) => &node.attrs,
    Expr::Infer(node) => &node.attrs,
    Expr::Let(node) => &node.attrs,
    Expr::Lit(node) => &node.attrs,
    Expr::Loop(node) => &node.attrs,
    Expr::Macro(node) => &node.attrs,
    Expr::Match(node) => &node.attrs,
    Expr::MethodCall(node) => &node.attrs,
    Expr::Paren(node) => &node.attrs,
    Expr::Path(node) => &node.attrs,
    Expr::Range(node) => &node.attrs,
    Expr::RawAddr(node) => &node.attrs,
    Expr::Reference(node) => &node.attrs,
    Expr::Repeat(node) => &node.attrs,
    Expr::Return(node) => &node.attrs,
    Expr::Struct(node) => &node.attrs,
    Expr::Try(node) => &node.attrs,
    Expr::TryBlock(node) => &node.attrs,
    Expr::Tuple(node) => &node.attrs,
    Expr::Unary(node) => &node.attrs,
    Expr::Unsafe(node) => &node.attrs,
    Expr::Verbatim(_) => &[],
    Expr::While(node) => &node.attrs,
    Expr::Yield(node) => &node.attrs,
    _ => panic!("syn added an Expr variant; the owner rule must read its attributes"),
  }
}

// ---------------------------------------------------------------------------------------------------------------------
// Path helpers.

/// The logical directory a module's child declarations resolve against: a `mod.rs` file owns its own directory, and
/// any other module file owns the directory named after it.
fn module_logical_dir(file: &Path) -> PathBuf {
  if file.file_name().is_some_and(|name| name == "mod.rs") {
    return file.parent().expect("a module file has a parent directory").to_path_buf();
  }
  let stem = file.file_stem().expect("a module file has a stem");
  file.parent().expect("a module file has a parent directory").join(stem)
}

fn is_inside(directory: &Path, file: &Path) -> bool {
  normalize(file).starts_with(normalize(directory))
}

fn normalize(path: &Path) -> PathBuf {
  let mut normalized = PathBuf::new();
  for component in path.components() {
    match component {
      Component::CurDir => {}
      Component::ParentDir => {
        normalized.pop();
      }
      other => normalized.push(other.as_os_str()),
    }
  }
  normalized
}

fn rel(root: &Path, path: &Path) -> String {
  path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
}
