//! The session listener: the chat places (Slack, Discord or Feishu channels or threads) that a session listens to, any
//! number of them; each place belongs to one session. The listener file of a place names the session and holds each
//! thread's read point. A message lands in the listening session under the store's lock (`arrival`), a connect or a
//! reopen catches the threads up (`backfill`), an `@` in a listened place is taken as a message (`mention`), and a reply
//! goes to the thread `thread_choice` picks, through the freshness gate (`reply`). An archived listener takes a live
//! message (`live`) or an `@` only where `own_thread` and `operator_dm` say so. The open trade-offs are answered at one
//! switch point each (`policy`).

pub mod api;
pub mod arrival;
pub mod attach;
pub mod backfill;
pub mod catch_up;
pub(crate) mod catch_up_hold;
pub mod catch_up_retry;
pub(crate) mod clock;
pub mod hook;
pub mod listening_start;
pub(crate) mod live;
pub mod mention;
pub mod operator_dm;
pub mod operator_dm_place;
#[cfg(test)]
pub(crate) mod operator_dm_scenarios;
pub mod operator_dm_unreceived;
pub mod own_post;
pub(crate) mod own_thread;
pub mod place;
pub mod policy;
pub mod post_heirs;
pub(crate) mod reopen;
pub mod reply;
pub mod reply_list;
pub mod sender_opener;
pub mod sender_role;
pub mod session_place;
pub mod skip_log;
pub mod thread_choice;
pub mod turn;
