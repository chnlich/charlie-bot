//! The load of a `config.star` value that is not in use, with the checks of the home's own load.

use std::path::Path;

use charliebot_core::config::source::CONFIG_STAR_FILENAME;
use charliebot_core::config::{CharlieBotConfig, ConfigError};
use serde_yaml::Value;

use super::runtime_hooks::RuntimeHooks;

impl RuntimeHooks {
  /// [`Self::load_config`] for `document`, the value of a `config.star` of `home` that is not in use.
  pub fn load_config_document(
    &self,
    home: &Path,
    document: &Value,
  ) -> Result<CharlieBotConfig, ConfigError> {
    let cfg = charliebot_core::config::load_config_document(home, document, &self.config_schema())?;
    self.check_loaded(cfg, &home.join(CONFIG_STAR_FILENAME))
  }
}
