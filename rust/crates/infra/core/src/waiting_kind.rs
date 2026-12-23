//! The names of the user-only kinds that the Status Block of `prompts/master.md` lists. A Waiting on you item states
//! one as its kind; an open question of a plan page states a decision kind in its `data-kind`.

/// The take off of a high-consequence step, or an explicit user approval that a rule requires.
pub const TAKEOFF: &str = "takeoff";
/// An action or a fact that only the user has.
pub const USER_ACTION: &str = "user_action";
/// The review of a product that affects other people or cannot be undone.
pub const REVIEW: &str = "review";
/// A page or document the session handed the user to read.
pub const READ: &str = "read";
/// The user-only kinds, in the order the Status Block lists them.
pub const USER_ONLY_KINDS: [&str; 4] = [TAKEOFF, USER_ACTION, REVIEW, READ];
