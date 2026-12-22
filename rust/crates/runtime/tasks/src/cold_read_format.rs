//! JSON formatting shared by the Remaining list and its Waiting on you block.

use charliebot_core::text_repr::JsonStyle;

/// Cold-read item JSON uses unescaped non-ASCII characters and two-space indentation.
pub(crate) const ITEM_JSON: JsonStyle = JsonStyle {
  ensure_ascii: false,
  sort_keys: false,
  item_separator: ",",
  key_separator: ": ",
  indent: Some(2),
};
