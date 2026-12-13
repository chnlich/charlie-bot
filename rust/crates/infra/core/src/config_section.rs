//! One registered section of `config.yaml`, read on its own.
//!
//! A reader whose verdict depends only on its own section loads that section through [`load_section`]. The file's other
//! sections, its retired and unknown keys and the registry's config checks do not reach that reader, so a defect in
//! another section does not fail it. The full load ([`crate::config::load_config`]) still refuses that file for the
//! server's hot reload. A file that is not a YAML mapping fails here too, since no section can be read from it.

use std::path::Path;

use serde_yaml::{Mapping, Value};

use crate::config::{CONFIG_FILENAME, ConfigError, ConfigSection, SectionValue, read_yaml_mapping};
use crate::paths;

/// The parsed value of `section` in `<home>/config.yaml`, with the section's own parser. An omitted section, or a
/// missing file, parses as the empty mapping, so the section's defaults apply as they do in the full load. A parse
/// error names the file and the key, as the full load does.
pub fn load_section(home: &Path, section: &ConfigSection) -> Result<SectionValue, ConfigError> {
  let config_path = home.join(CONFIG_FILENAME);
  let data = read_yaml_mapping(&config_path)?;
  let raw = data.get(section.key).cloned().unwrap_or_else(|| Value::Mapping(Mapping::new()));
  (section.parse)(&raw).map_err(|message| {
    ConfigError(format!(
      "{}: invalid config key {}: {message}",
      paths::display(&config_path),
      section.key
    ))
  })
}
