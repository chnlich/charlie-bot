//! One `backends.options` entry as the loader holds it, and the names the `backends:` section is written with. A leaf
//! module: the pool checks and the account expansion build on it without reaching back into the loader.

use serde::Deserialize;
use serde_yaml::Mapping;

/// The top-level `backends` section.
pub const BACKENDS_KEY: &str = "backends";

// The shared keys of a `backends.options[]` entry: every key each entry carries beside its backend type's own fields.
// The entry's writer and reader and the CLI's `config get backends` renderer import these names instead of each
// spelling them.

/// The `id` key of a `backends.options[]` entry: the name a `backends.calls` key and a pool member name the entry by.
pub const OPTION_ID_KEY: &str = "id";

/// The `label` key of a `backends.options[]` entry: the name a picker and a row show the entry under.
pub const OPTION_LABEL_KEY: &str = "label";

/// The `model` key of a `backends.options[]` entry: the model the entry runs.
pub const OPTION_MODEL_KEY: &str = "model";

/// The `type` key of a `backends.options[]` entry: the registered backend type that reads the entry's other keys.
pub const OPTION_TYPE_KEY: &str = "type";

/// The `prompt_overlay` key of a `backends.options[]` entry: the overlay text a run composes its prompt with.
pub const OPTION_PROMPT_OVERLAY_KEY: &str = "prompt_overlay";

/// Every pool member's option needs `billing`.
pub const OPTION_BILLING_KEY: &str = "billing";

/// The `visible` key of a `backends.options[]` entry: whether the web pickers list the entry, true by default.
pub const OPTION_VISIBLE_KEY: &str = "visible";

/// The `manager_turns_only` key of a `backends.options[]` entry: whether only a manager session's turns may run on the
/// entry, false by default.
pub const OPTION_MANAGER_TURNS_ONLY_KEY: &str = "manager_turns_only";

/// The `members` key of a `backends.pools[]` entry.
pub const POOL_MEMBERS_KEY: &str = "members";

/// The keys of the `backends:` mapping: `routing`, `options`, `pools`, `calls`.
pub const BACKENDS_ROUTING_KEY: &str = "routing";
pub const BACKENDS_OPTIONS_KEY: &str = "options";
pub const BACKENDS_POOLS_KEY: &str = "pools";
pub const BACKENDS_CALLS_KEY: &str = "calls";
/// The keys of `backends`; `parse_backends` refuses any other.
pub const BACKENDS_FIELD_NAMES: &[&str] =
  &[BACKENDS_ROUTING_KEY, BACKENDS_OPTIONS_KEY, BACKENDS_POOLS_KEY, BACKENDS_CALLS_KEY];
/// The keys `parse_option` reads itself on every `backends.options` entry; every other key goes to the entry's backend
/// type.
pub const OPTION_SHARED_FIELD_NAMES: &[&str] = &[
  OPTION_ID_KEY,
  OPTION_LABEL_KEY,
  OPTION_MODEL_KEY,
  OPTION_TYPE_KEY,
  OPTION_PROMPT_OVERLAY_KEY,
  OPTION_BILLING_KEY,
  OPTION_VISIBLE_KEY,
  OPTION_MANAGER_TURNS_ONLY_KEY,
];

/// The `credential` key of a `backends.options[]` entry: the `credentials.yaml` section whose `api_key` authenticates
/// the entry. The option schemas and the CLI's readers import this name instead of each spelling it.
pub const CREDENTIAL_KEY: &str = "credential";

/// One `backends.options[]` entry: the fields every backend type shares, plus its type's own fields.
#[derive(Debug, Clone, PartialEq)]
pub struct BackendOption {
  /// The name that a `backends.calls` target, a pool member and a session's backend use for this entry. Options and
  /// pools share one id space, so a `backends.calls` target may name either.
  pub id: String,
  /// The name that the web pickers and the rows show for this entry. Changing it changes only that name. Calls and
  /// pools still name the entry by its id.
  pub label: String,
  /// The model that this entry's runs use. When it is empty, a run that needs a default model is refused with
  /// `<subject> '<id>' has no default model`.
  pub model: String,
  /// The name of the prompt overlay that this entry's runs compose their prompt with. `none` composes the prompt with
  /// no overlay.
  pub prompt_overlay: Option<String>,
  /// How this option is paid for, required on every pool member.
  pub billing: Option<PoolBilling>,
  /// The registered backend type, one of [`ConfigSchema::backend_types`].
  pub backend_type: String,
  /// The type-specific keys, raw until the backend package parses them.
  pub type_fields: Mapping,
  /// Whether the web pickers list the entry (`visible: true`, the default). A hidden entry keeps its
  /// label everywhere a label renders and still serves pool membership, `backends.calls` targets and
  /// the switch route; only what a picker offers changes.
  pub visible: bool,
  /// Whether only a manager session's turns may run on the entry (`manager_turns_only: true`). Every other run skips it.
  pub manager_turns_only: bool,
}

impl BackendOption {
  /// Whether a native conversation that ran on `other` can continue on this entry: both have the same backend type,
  /// model and type fields apart from the credential. The other type fields name the conversation store, the account
  /// login and the endpoint; the id, label, visibility, billing and prompt overlay do not.
  pub fn shares_conversation_with(&self, other: &BackendOption) -> bool {
    let without_credential = |option: &BackendOption| {
      let mut fields = option.type_fields.clone();
      fields.remove(CREDENTIAL_KEY);
      fields
    };
    self.backend_type == other.backend_type
      && self.model == other.model
      && without_credential(self) == without_credential(other)
  }

  /// The option's configured model, or the refusal for an option that leaves it empty.
  ///
  /// `subject` names what needs the model, and the refusal reads `<subject> '<id>' has no default model`.
  pub fn required_model(&self, subject: &str) -> Result<String, String> {
    if self.model.is_empty() {
      return Err(format!("{subject} '{}' has no default model", self.id));
    }
    Ok(self.model.clone())
  }

  /// The entry as `backends.options` writes it: the shared keys, then the type's own keys. The type's keys hold a
  /// credential's name, never its key, so the record can be printed. [`parse_backend_record`] reads it back.
  pub fn record(&self) -> Mapping {
    let mut record = Mapping::new();
    record.insert(OPTION_ID_KEY.into(), self.id.clone().into());
    record.insert(OPTION_LABEL_KEY.into(), self.label.clone().into());
    record.insert(OPTION_TYPE_KEY.into(), self.backend_type.clone().into());
    record.insert(OPTION_MODEL_KEY.into(), self.model.clone().into());
    if let Some(overlay) = &self.prompt_overlay {
      record.insert(OPTION_PROMPT_OVERLAY_KEY.into(), overlay.clone().into());
    }
    if let Some(billing) = self.billing {
      record.insert(OPTION_BILLING_KEY.into(), billing.key().into());
    }
    record.insert(OPTION_VISIBLE_KEY.into(), self.visible.into());
    if self.manager_turns_only {
      record.insert(OPTION_MANAGER_TURNS_ONLY_KEY.into(), true.into());
    }
    for (key, value) in &self.type_fields {
      record.insert(key.clone(), value.clone());
    }
    record
  }
}

/// The word a `backends.calls` key takes to mean the session that starts the call. It shares the id namespace with
/// `backends.options` and `backends.pools`, so neither may use it as an id.
pub const SESSION_CALL_TARGET: &str = "session";

/// How a `backends.options` entry is paid for: `billing: subscription | payg`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PoolBilling {
  /// A subscription seat with quota windows.
  Subscription,
  /// Pay-as-you-go credit.
  Payg,
}

impl PoolBilling {
  /// The value the config writes for this billing.
  pub const fn key(self) -> &'static str {
    match self {
      PoolBilling::Subscription => "subscription",
      PoolBilling::Payg => "payg",
    }
  }
}
