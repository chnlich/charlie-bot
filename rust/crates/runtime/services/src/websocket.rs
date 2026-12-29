//! Router, service, and request wiring contracts.

pub use crate::hooks::{
  CheckFn, DiffRootFn, FileView, PathClaim, PathMatch, Phase, RouterBuilder, RouterRegistration,
  ScheduledHandlerFn, Service, ServiceContext, StartupCheckFn, WebSocketAdmission,
  WebSocketHandler, WebSocketMatch, WebSocketRequest,
};
pub use crate::service_task::cancel_and_wait;
