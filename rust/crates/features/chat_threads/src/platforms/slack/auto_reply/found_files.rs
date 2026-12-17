//! The repository files that the searches of one decision found, ranked by how well the searches
//! single them out. A search that finds two files says more about each than one that finds fifty,
//! so each search shares one point between its files.

use super::github::RepoFile;

/// The most files one decision reads.
const MAX_FILES: usize = 6;
/// What a document counts against code: a document states what the code only implies.
const DOCUMENT_WEIGHT: f64 = 2.0;

struct Found {
  file: RepoFile,
  points: f64,
}

#[derive(Default)]
pub struct FoundFiles(Vec<Found>);

impl FoundFiles {
  /// Adds the files of one search.
  pub fn add(&mut self, files: Vec<RepoFile>) {
    let share = 1.0 / files.len().max(1) as f64;
    for file in files {
      let points = if file.path.ends_with(".md") { share * DOCUMENT_WEIGHT } else { share };
      match self.0.iter_mut().find(|f| f.file == file) {
        Some(found) => found.points += points,
        None => self.0.push(Found { file, points }),
      }
    }
  }

  /// The files to read, the best first.
  pub fn best(mut self) -> Vec<RepoFile> {
    self.0.sort_by(|a, b| b.points.total_cmp(&a.points));
    self.0.into_iter().take(MAX_FILES).map(|found| found.file).collect()
  }
}

#[cfg(test)]
mod tests {
  use super::{FoundFiles, RepoFile};

  fn file(path: &str) -> RepoFile {
    RepoFile { full_name: "example-org/tools".to_string(), path: path.to_string() }
  }

  #[test]
  fn a_file_that_a_narrow_search_finds_comes_before_the_files_of_a_wide_one() {
    let mut found = FoundFiles::default();
    found.add((0..20).map(|n| file(&format!("src/{n}.rs"))).collect());
    found.add(vec![file("src/19.rs"), file("docs/guide.md")]);
    let best = found.best();
    assert_eq!(best.len(), super::MAX_FILES);
    assert_eq!(best[0].path, "docs/guide.md");
    assert_eq!(best[1].path, "src/19.rs");
  }
}
