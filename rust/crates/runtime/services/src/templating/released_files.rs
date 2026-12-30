//! The static files of earlier releases, read from git, for the pages those releases served.
//!
//! A page carries its release's asset version on every script and stylesheet URL and runs a script only under that
//! version. After a newer release starts, the files of an open page come from git: every version stays there, while a
//! release directory lasts a few hours. The static route needs no login, so what a request can reach is narrow. Its
//! version must have the version form. Its commit is matched against the running release's own history, and only a full
//! sha from that list reaches git. Its file is served only when that commit's static trees have the asked digest. The
//! requested path is only a key into that commit's static file list.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, anyhow, ensure};
use bytes::Bytes;
use charliebot_compat::static_files::{BROTLI_SUFFIX, HeldFile};
use charliebot_core::git;
use sha1::{Digest, Sha1};

/// How far back a version's commit may lie. An open page reaches about two days back, a few hundred commits.
const HISTORY_LIMIT: &str = "--max-count=5000";
/// The file lists kept, one per commit that was served.
const TREES_KEPT: usize = 16;
/// The file bytes kept, shared by the commits that hold the same file.
const FILE_BYTES_KEPT: usize = 32 * 1024 * 1024;

/// A static asset version as a request names it: `<short sha>-<MM-DD>-<12 hex digest>`.
pub struct AssetVersion(String);

impl AssetVersion {
  /// The version the `v` of a query string names; `None` when there is none or it does not have the form.
  pub fn asked_by(query: &str) -> Option<AssetVersion> {
    let text = query.split('&').find_map(|pair| pair.strip_prefix("v="))?;
    let hex = |part: &str| part.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let two_digits = |part: &str| part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit());
    let parts: Vec<&str> = text.split('-').collect();
    let [commit, month, day, digest] = parts[..] else { return None };
    let valid = (4..=40).contains(&commit.len())
      && hex(commit)
      && two_digits(month)
      && two_digits(day)
      && digest.len() == 12
      && hex(digest);
    valid.then(|| AssetVersion(text.to_string()))
  }

  pub fn as_str(&self) -> &str {
    &self.0
  }

  /// Whether `version` names the same static files: the same digest.
  pub fn names_tree_of(&self, version: &str) -> bool {
    version.rsplit_once('-').is_some_and(|(_, digest)| digest == self.digest())
  }

  fn commit(&self) -> &str {
    self.0.split_once('-').expect("a parsed version has four parts").0
  }

  fn digest(&self) -> &str {
    self.0.rsplit_once('-').expect("a parsed version has four parts").1
  }
}

/// One static file of an earlier release.
pub struct ReleasedFile {
  /// The file's repository path, whose name gives the content type.
  pub path: PathBuf,
  pub plain: HeldFile,
  /// The `.br` sibling the release holds beside the file.
  pub brotli: Option<HeldFile>,
}

/// Repository path to blob id, for every static file of one commit.
type Tree = HashMap<String, String>;

#[derive(Default)]
pub(super) struct History {
  /// The full shas of the running release's commit and its ancestors, read at the first need.
  commits: Vec<String>,
  /// The static digest of each commit read so far, so a request with a wrong digest reads nothing again.
  digests: HashMap<String, String>,
  /// The file lists of the commits last served, the oldest first.
  trees: VecDeque<(String, Arc<Tree>)>,
  /// The content sha1 of each blob read so far.
  sha1s: HashMap<String, [u8; 20]>,
  files: HashMap<String, HeldFile>,
  file_bytes: usize,
}

impl History {
  pub(super) async fn file(
    &mut self,
    repo: &Path,
    head: &str,
    asked: &AssetVersion,
    path: &str,
  ) -> anyhow::Result<Option<ReleasedFile>> {
    let Some(tree) = self.release(repo, head, asked).await? else { return Ok(None) };
    let Some(oid) = tree.get(path) else { return Ok(None) };
    let plain = self.blob(repo, oid).await?;
    let brotli = match tree.get(&format!("{path}{BROTLI_SUFFIX}")) {
      Some(oid) => Some(self.blob(repo, oid).await?),
      None => None,
    };
    Ok(Some(ReleasedFile { path: PathBuf::from(path), plain, brotli }))
  }

  /// The file list of the commit `asked` names, when its static files have the asked digest.
  async fn release(
    &mut self,
    repo: &Path,
    head: &str,
    asked: &AssetVersion,
  ) -> anyhow::Result<Option<Arc<Tree>>> {
    if self.commits.is_empty() {
      let listed = run(repo, &["rev-list", HISTORY_LIMIT, head, "--"], None).await?;
      self.commits = String::from_utf8(listed)?.lines().map(str::to_string).collect();
    }
    let named: Vec<String> =
      self.commits.iter().filter(|sha| sha.starts_with(asked.commit())).cloned().collect();
    for commit in named {
      if self.digests.get(&commit).is_some_and(|digest| digest != asked.digest()) {
        continue;
      }
      let tree = self.tree(repo, &commit).await?;
      if self.digests[&commit] == asked.digest() {
        return Ok(Some(tree));
      }
    }
    Ok(None)
  }

  /// The file list of `commit`, which also records the commit's static digest.
  async fn tree(&mut self, repo: &Path, commit: &str) -> anyhow::Result<Arc<Tree>> {
    if let Some((_, tree)) = self.trees.iter().find(|(kept, _)| kept == commit) {
      return Ok(Arc::clone(tree));
    }
    let args = ["ls-tree", "-r", "-z", "--full-tree", commit, "--", "web"];
    let listed = String::from_utf8(run(repo, &args, None).await?)?;
    let mut tree = Tree::new();
    let mut urls: Vec<(String, String)> = Vec::new();
    for entry in listed.split_terminator('\0') {
      let (meta, path) = entry.split_once('\t').context("a ls-tree entry has no path")?;
      let Some(url) = url_path(path) else { continue };
      if !meta.starts_with("100") {
        continue;
      }
      let oid = meta.rsplit(' ').next().context("a ls-tree entry has no object")?;
      tree.insert(path.to_string(), oid.to_string());
      urls.push((url, oid.to_string()));
    }
    urls.sort();
    let unread: Vec<&str> = urls
      .iter()
      .map(|(_, oid)| oid.as_str())
      .filter(|oid| !self.sha1s.contains_key(*oid))
      .collect();
    self.read(repo, &unread).await?;
    let digest = tree_digest(urls.iter().map(|(url, oid)| (url.as_str(), self.sha1s[oid])));
    self.digests.insert(commit.to_string(), digest);
    let tree = Arc::new(tree);
    if self.trees.len() >= TREES_KEPT {
      self.trees.pop_front();
    }
    self.trees.push_back((commit.to_string(), Arc::clone(&tree)));
    Ok(tree)
  }

  async fn blob(&mut self, repo: &Path, oid: &str) -> anyhow::Result<HeldFile> {
    if let Some(file) = self.files.get(oid) {
      return Ok(file.clone());
    }
    self.read(repo, &[oid]).await?.pop().ok_or_else(|| anyhow!("git gave no blob {oid}"))
  }

  /// Reads the blobs `oids` with one git process, records their sha1s and keeps their bytes up to the bound.
  async fn read(&mut self, repo: &Path, oids: &[&str]) -> anyhow::Result<Vec<HeldFile>> {
    if oids.is_empty() {
      return Ok(Vec::new());
    }
    let names: String = oids.iter().map(|oid| format!("{oid}\n")).collect();
    let mut rest =
      Bytes::from(run(repo, &["cat-file", "--batch"], Some(names.into_bytes())).await?);
    let mut read = Vec::new();
    for oid in oids {
      let end = rest.iter().position(|byte| *byte == b'\n').context("cat-file gave no header")?;
      let header = String::from_utf8(rest.split_to(end + 1)[..end].to_vec())?;
      let size: usize = header
        .strip_prefix(&format!("{oid} blob "))
        .with_context(|| format!("cat-file gave {header:?} for blob {oid}"))?
        .parse()?;
      ensure!(rest.len() > size, "cat-file cut blob {oid} short");
      // A copy of its own, so a kept file does not hold the whole batch.
      let file = HeldFile::new(Bytes::copy_from_slice(&rest.split_to(size + 1)[..size]));
      self.sha1s.insert((*oid).to_string(), Sha1::digest(&file.bytes).into());
      if self.file_bytes + size > FILE_BYTES_KEPT {
        self.files.clear();
        self.file_bytes = 0;
      }
      if self.files.insert((*oid).to_string(), file.clone()).is_none() {
        self.file_bytes += size;
      }
      read.push(file);
    }
    Ok(read)
  }
}

/// The digest of one static tree: sha1 over each file's URL path and content sha1, given in path order, as 12 hex
/// digits.
pub(super) fn tree_digest<'a>(files: impl Iterator<Item = (&'a str, [u8; 20])>) -> String {
  let mut combined = Sha1::new();
  for (rel, content) in files {
    combined.update(rel.as_bytes());
    combined.update(b"\0");
    combined.update(content);
  }
  combined.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>()[..12].to_string()
}

/// The path the asset digest gives the static file at the repository path `path`; `None` for a file of no static tree.
fn url_path(path: &str) -> Option<String> {
  let path = path.strip_prefix("web/")?;
  if let Some(rest) = path.strip_prefix("static/") {
    return Some(rest.to_string());
  }
  let mut parts = path.splitn(4, '/');
  match (parts.next()?, parts.next()?, parts.next()?, parts.next()?) {
    (kind @ ("features" | "backends"), name, "static", rest) => {
      Some(format!("{kind}/{name}/{rest}"))
    }
    _ => None,
  }
}

async fn run(repo: &Path, args: &[&str], stdin: Option<Vec<u8>>) -> anyhow::Result<Vec<u8>> {
  let output = git::output_within(repo, args, stdin, &[], git::VERSION_TIMEOUT)
    .await?
    .with_context(|| format!("git {} timed out", args[0]))?;
  ensure!(
    output.status.success(),
    "git {} failed: {}",
    args[0],
    String::from_utf8_lossy(&output.stderr).trim()
  );
  Ok(output.stdout)
}
