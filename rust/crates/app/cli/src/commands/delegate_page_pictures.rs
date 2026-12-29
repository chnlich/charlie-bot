//! The page look of `charliebot delegate` for a verify task: whether an HTML page the brief names holds pictures. The
//! brief alone does not tell what its page shows, so the files are read here, with no model.

use std::fs;
use std::path::Path;

use charliebot_cli_common::exit::CliExit;
use charliebot_core::home::DISPLAY_HOME;
use serde_json::Value;

/// The first page `spec` names that holds `<img` or `data:image`. A page is an absolute `.html` or `.htm` path, written
/// from `/` or from `$CHARLIEBOT_HOME`, as a whole list line or a token of the text. A file that cannot be read is
/// passed over.
pub fn page_with_pictures(spec: &str, home: &Path) -> Option<String> {
  let spec = spec.replace(DISPLAY_HOME, &home.to_string_lossy());
  // A list line keeps a path with spaces whole.
  let list_entries = spec.lines().filter_map(|line| line.trim().strip_prefix("- "));
  let tokens =
    spec.split(|c: char| c.is_whitespace() || "`'\"()[]<>{}「」（），。、；：".contains(c));
  list_entries
    .chain(tokens)
    .filter_map(page_path)
    .find(|path| holds_pictures(Path::new(path)))
    .map(str::to_string)
}

/// A failed dispatch that the command gave --needs-images: its error also names the page that asked for it, because the
/// caller did not set the flag that the server's refusal is about.
pub fn name_pictured_page(mut exit: CliExit, page: &str) -> CliExit {
  if let Some(Value::String(error)) = exit.body.get_mut("error") {
    error.push_str(&format!("\n--needs-images was added because {page} holds pictures."));
  }
  exit
}

/// The page path at the start of `text`, cut after its extension so that punctuation and anchors drop off. Text ahead
/// of the first `/` is dropped when it is not ASCII, as in a sentence written without spaces.
fn page_path(text: &str) -> Option<&str> {
  let text = text.trim_start_matches(|c: char| !c.is_ascii());
  if !text.starts_with('/') {
    return None;
  }
  let end = [".html", ".htm"]
    .iter()
    .filter_map(|extension| text.rfind(extension).map(|start| start + extension.len()))
    .max()?;
  Some(&text[..end])
}

fn holds_pictures(path: &Path) -> bool {
  // Only a regular file is opened: a read of a pipe would not return.
  path.is_file()
    && fs::read(path).is_ok_and(|bytes| {
      let page = String::from_utf8_lossy(&bytes);
      page.contains("<img") || page.contains("data:image")
    })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_named_page_counts_only_when_it_holds_a_picture() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, content: &str| {
      let path = dir.path().join(name);
      fs::write(&path, content).unwrap();
      path.display().to_string()
    };
    let drawing = write("drawing.html", "<svg></svg>");
    let tagged = write("with space.html", "<p><img src=a.png></p>");
    let inline = write("inline.htm", "<div style='background:url(data:image/png;base64,AA)'>");
    let missing = dir.path().join("gone.html").display().to_string();
    let find = |spec: &str| page_with_pictures(spec, dir.path());

    assert_eq!(find(&format!("- {drawing}\n- {missing}\n- (none)")), None);
    assert_eq!(find(&format!("- {drawing}\n- {tagged}")), Some(tagged));
    assert_eq!(find(&format!("核对页面{inline}。")), Some(inline.clone()));
    assert_eq!(find("Read `$CHARLIEBOT_HOME/inline.htm#top`."), Some(inline));
  }
}
