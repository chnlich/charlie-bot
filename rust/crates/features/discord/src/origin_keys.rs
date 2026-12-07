//! The id keys of a Discord thread origin: the origin block a session stores, the listener file key a thread's
//! listener names, and the gateway message fields that carry the same ids.

/// The guild id key.
pub(crate) const GUILD_ID: &str = "guild_id";
/// The parent channel id key, which a thread origin names beside its guild.
pub(crate) const PARENT_CHANNEL_ID: &str = "parent_channel_id";
/// The channel id key.
pub(crate) const CHANNEL_ID: &str = "channel_id";
/// The thread id key, which keys a thread's read point.
pub(crate) const THREAD_ID: &str = "thread_id";
