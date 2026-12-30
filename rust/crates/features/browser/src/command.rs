//! One command, as the CLI sends it to the server and the server sends it to the extension.

use std::path::PathBuf;

use clap::Subcommand;
use serde::{Deserialize, Serialize};

#[derive(Clone, Deserialize, Serialize, Subcommand)]
#[serde(tag = "do", rename_all = "lowercase")]
pub(crate) enum Action {
  /// Open the address in the site's tab.
  Open { url: String },
  /// Write a picture of the tab to FILE. Its pixels are the X and Y of the other verbs.
  #[command(name = "shot")]
  Shot {
    /// The PNG file to write. It stays in the CLI process.
    #[serde(skip)]
    file: PathBuf,
  },
  /// Print the title, address and visible text of the tab.
  Text,
  /// Click at X Y.
  Click { x: i32, y: i32 },
  /// Drag from X Y to X2 Y2.
  Drag { x: i32, y: i32, x2: i32, y2: i32 },
  /// Scroll at X Y. A positive STEPS goes down.
  Scroll {
    x: i32,
    y: i32,
    #[arg(allow_negative_numbers = true)]
    steps: i32,
  },
  /// Type what standard input holds, in any language.
  Type {
    /// Read from standard input, never an argument.
    #[arg(skip)]
    text: String,
  },
  /// Press a key: Enter, Tab, Shift+Tab, Control+a, Escape, Backspace, ArrowDown and the like. Control+w closes a
  /// second tab that the site opened.
  Key { key: String },
  /// Bring the tab to the front with TEXT, and wait for the user.
  Ask { task: String },
  /// Wait again: the user is not finished.
  Wait,
  /// Close the site's tabs.
  Close,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Command {
  pub site: String,
  /// The step ticket of a `wait` whose run may have ended.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub ticket: Option<String>,
  #[serde(flatten)]
  pub action: Action,
}

/// Whether `site` is a short lower-case name. The extension applies the same rule.
pub(crate) fn valid_site(site: &str) -> bool {
  let mut chars = site.chars();
  chars.next().is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
    && site.len() <= 41
    && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}
