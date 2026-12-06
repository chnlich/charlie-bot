//! Shared names for paged list responses.

/// The key of a paged list response's next-page cursor. The response holds `null` on its last page. Each writer and
/// reader of a paged list response names the key here.
pub const NEXT_CURSOR: &str = "next_cursor";
