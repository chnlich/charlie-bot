//! The contract one write guard applies to every write target the `metadata_write` traversal finds: the judgment, the
//! substring an embedded script must hold to be scanned (`None` scans every script), and the refusal for a command it
//! cannot read. `metadata_write` and `script` both use these definitions, so they live in this leaf.

use super::location::Roots;

/// Judges one write-target path text: `Some(reason)` refuses the write, `None` allows it or the path names no known
/// location. `dir` is the directory a relative target resolves against, `roots` the expansion roots.
pub type WriteJudge<'a> = dyn Fn(&str, Option<&str>, &Roots) -> Option<String> + 'a;

/// The shell-level recursion an embedded script's `system(...)` argument or backtick body runs through.
pub type CheckShell<'a> = dyn Fn(&str, Option<&str>, &Roots, usize) -> Option<String> + 'a;

/// What one write guard applies to every write target the traversal finds. `probe` lists the substrings an embedded
/// script must hold to be analysed (`None` analyses every script). `for_loops` reads a `for`/`select` loop over
/// plain words once per item and judges each resulting write-target path.
pub struct WriteRule<'a> {
  pub judge: &'a WriteJudge<'a>,
  pub probe: Option<&'a [&'a str]>,
  pub unreadable: &'static str,
  pub for_loops: bool,
}

impl WriteRule<'_> {
  /// The rule's judgment of one write-target path text.
  pub fn judge(&self, text: &str, dir: Option<&str>, roots: &Roots) -> Option<String> {
    (self.judge)(text, dir, roots)
  }
}
