//! HTML tokenizer, character-reference, page-open fold primitives, the heading that names a page, and the page
//! assembly of a genre template.

mod comment;
pub mod dom;
pub mod draft_card;
mod elements;
mod entities;
mod fold;
pub mod fork_options;
mod heading;
mod page_assembly;
mod parser;
pub mod script_policy;
mod script_spelling;
pub mod tag_balance;

pub use comment::comment_close;
pub use elements::{BLOCK_TAGS, VOID_TAGS};
pub use entities::{EscapeContext, escape, unescape};
pub use fold::folds_at_open;
pub use heading::heading_text;
pub use page_assembly::{assemble_page, template_body};
pub use parser::{Event, EventKind, ParseError, StreamEvent, parse, parse_with};
