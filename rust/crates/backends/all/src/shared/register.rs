//! The registration of one backend type, declared as a value. A driver's `register_with_host` builds a
//! [`TypeRegistration`] for its type and passes it to [`register_type`], which makes the registry calls in one fixed
//! order: the type and its option schema, then its account provider, usage resolver, and usage source with its
//! attribution.

use std::sync::Arc;

use charliebot_core::config::OptionField;
use charliebot_services::account_usage::AccountProvider;
use charliebot_services::backend::{
  BackendFactory, BackendLifecycle, BackendTraits, BackendTypeRegistration, ResumeStyle,
  ReviewImageReads,
};
use charliebot_services::hooks::{OptionModel, UsageResolverConstructor};
use charliebot_services::usage::UsageSource;
use charliebot_services::{HookError, RuntimeHooks};

/// The traits of a backend type that keeps the common defaults: one process per run, restart re-attach, no family id,
/// no manual compaction, and a resumed manager conversation that reloads its instructions. A resumed worker conversation
/// is not shown to reload them until a type says so. A type that differs sets its fields
/// over this value with struct update syntax. Each registration also spells `restart_reattach: <bool>,` on its own line
/// in its `BackendTraits` literal: the switch helper's scan reads that line from each build's source, and this default
/// does not appear there.
pub const fn default_traits(resume: ResumeStyle) -> BackendTraits {
  BackendTraits {
    resume,
    restart_reattach: true,
    preassigned_session_id: false,
    family_prefix: None,
    manual_compact: false,
    compact_hint: None,
    resume_reloads_instructions: true,
    worker_resume_reloads_instructions: false,
    review_image_reads: ReviewImageReads::None,
  }
}

/// Where a backend type's usage is read.
pub enum Usage {
  /// The type reads no usage source of its own.
  None,
  /// The type's own usage source, to which the type is attributed.
  Own(UsageSource),
  /// Another type's usage source, to which this type is attributed. The source belongs to that type's package.
  Attributed(&'static str),
}

/// One backend type's registration: its traits, option model and schema, factory and lifecycle, and the account,
/// usage resolver and usage source that serve it.
pub struct TypeRegistration {
  pub type_name: &'static str,
  pub traits: BackendTraits,
  pub option_model: OptionModel,
  pub schema: &'static [OptionField],
  pub factory: Arc<dyn BackendFactory>,
  pub lifecycle: Option<Arc<dyn BackendLifecycle>>,
  pub translate_fallback: bool,
  pub account_provider: Option<Arc<dyn AccountProvider>>,
  pub usage_resolver: Option<UsageResolverConstructor>,
  pub usage: Usage,
}

/// Registers one backend type in the registry's fixed order. The call fails with the registry's error on the first
/// refused entry, as the registry's own calls do.
pub fn register_type(
  registry: &mut RuntimeHooks,
  registration: TypeRegistration,
) -> Result<(), HookError> {
  let type_name = registration.type_name;
  registry.backend_type(BackendTypeRegistration {
    type_name,
    traits: registration.traits,
    option_model: registration.option_model,
    factory: registration.factory,
    lifecycle: registration.lifecycle,
    translate_fallback: registration.translate_fallback,
  })?;
  registry.option_schema(type_name, registration.schema)?;
  if let Some(provider) = registration.account_provider {
    registry.account_provider(type_name, provider)?;
  }
  if let Some(resolver) = registration.usage_resolver {
    registry.usage_resolver(type_name, resolver)?;
  }
  match registration.usage {
    Usage::None => Ok(()),
    Usage::Own(source) => {
      let name = source.name;
      registry.usage_source(source)?;
      registry.attribute_backend_type(type_name, name)
    }
    Usage::Attributed(name) => registry.attribute_backend_type(type_name, name),
  }
}
