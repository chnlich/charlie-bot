//! The page-genre reader: the artifact genre that a page's file name carries. `features/artifacts` registers it once at
//! startup, and `features/web_reply` reads it to check the links of Waiting on you items, so neither feature depends on
//! the other's crate. The reader names only a path and a genre name, so this module depends on no feature type.

use crate::registry::{PageGenreFn, Registry, RegistryError};

impl Registry {
  /// The registration of the page-genre reader, which `features/artifacts` makes once at startup.
  pub fn page_genre(&mut self, genre: PageGenreFn) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.page_genre.insert_single(package, "page_genre", genre)
  }

  /// The registered page-genre reader; a registry with none fails rather than judging a page's genre without it.
  pub fn page_genre_reader(&self) -> anyhow::Result<PageGenreFn> {
    self
      .page_genre
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("no package registers the page genre reader"))
  }
}
