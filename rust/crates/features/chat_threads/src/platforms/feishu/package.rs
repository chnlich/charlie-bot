//! The Feishu package's name: the one spelling its wiring keys share.

/// The Feishu name. The config section, the credentials section, the metadata slot owner, the registry's
/// contribution key, the channel service's name and the thread platform key all spell it. A reader that
/// disagrees with a writer finds nothing, so it is spelled here once.
pub(crate) const NAME: &str = charliebot_core::event_types::FEISHU_PLATFORM_KEY;
