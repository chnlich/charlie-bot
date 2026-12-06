//! Shared names for paged list responses.

/// The key of a paged list response's next-page cursor. The response holds `null` on its last page. A writer or reader
/// that spells the key as a string literal names it here. A serde struct that carries the key as its field name keeps
/// that field name, because serde takes a field's wire name from the identifier and not from a constant.
pub const NEXT_CURSOR: &str = "next_cursor";
