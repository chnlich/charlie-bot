//! The artifacts package's label. It is a leaf module, so the CLI modules name it without reaching back into the entry
//! module that calls them.

/// The package label the composition list registers this crate's package under.
pub const PACKAGE: &str = "features.artifacts";
