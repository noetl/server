//! Service layer for the NoETL Control Plane.
//!
//! Services encapsulate business logic and coordinate
//! between handlers and database queries.

pub mod archive_store;
pub mod await_park;
pub mod catalog;
pub mod catalog_cas;
pub mod catalog_peer;
pub mod catalog_remote;
pub mod catalog_sources;
pub mod cell_registry;
pub mod certified_fold;
pub mod credential;
pub mod drive_fence;
pub mod event;
pub mod event_archive;
pub mod execution;
pub mod gcs_substrate;
pub mod internal;
pub mod keychain;
pub mod keychain_refresh;
pub mod object_backend;
pub mod orch_snapshot;
pub mod permanent_log_lean;
pub mod registry;
pub mod replay;
pub mod replica_reality;
pub mod result_store;
pub mod result_tier_gc;
pub mod runtime;
pub mod secret_audit;
pub mod secret_material;
pub mod sm_sourced;
pub mod ui_schema;
pub mod wallet_rotate;

pub use catalog::CatalogService;
pub use credential::CredentialService;
pub use event::EventService;
pub use execution::ExecutionService;
pub use keychain::KeychainService;
pub use registry::RegistryService;
pub use replay::ReplayService;
pub use result_store::ResultStoreService;
pub use runtime::RuntimeService;
pub use secret_audit::SecretAuditService;
