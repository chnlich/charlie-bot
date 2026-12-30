//! `web/features/drafts` holds the card of a message or publication in the operator's name and the send route. An
//! operator may send any registered draft; a session may send only a body starting with the shared auto-reply
//! prefix, or the operator's own decision on the words that `asked_by` names. The program may also send a draft that
//! has a `reply_to`, after the check its caller passes in. The package also holds the withdrawal of an unsent draft, the
//! per-draft send lock and the four session events (`draft_registered`, `draft_sent`, `draft_failed`,
//! `draft_withdrawn`, `draft_held`).
//!
//! A platform's target validation and sender live in that platform's own feature module and reach this package only
//! through the [`charliebot_services::draft::DraftPlatform`] trait. A new platform adds only its own module.

mod api;
mod asked;
mod asked_message;
mod asked_route;
mod asked_seen;
mod card;
#[cfg(test)]
mod card_tests;
#[cfg(test)]
mod copy_tests;
mod decision;
#[cfg(test)]
mod decision_tests;
mod entry;
mod error;
mod lock;
mod log;
mod ops;
mod page_close;
mod registration;
mod send;
mod send_guard;
mod turn_contribution;
mod view;
mod withdraw;
#[cfg(test)]
mod withdraw_tests;

pub use entry::register;
pub use error::DraftError;

#[cfg(test)]
mod test_support;
