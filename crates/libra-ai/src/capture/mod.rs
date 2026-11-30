//! Provider-neutral capture foundation.
//!
//! The modules in this tree own the shared capture seams used by live hooks
//! and historical import. They intentionally depend on the canonical hook
//! contracts and observed-agent source contracts, but never on provider
//! implementations. Pure ingress/reducer modules have no durable-store
//! dependency; the catalog module is the narrow, typed exception that owns
//! scope-fenced `agent_session` mutations without knowing ref topology.
//! The diagnostics owner separately writes a best-effort, content-free hook
//! observation journal; it never writes capture facts or recovery receipts.

#[doc(hidden)]
pub mod catalog;
#[doc(hidden)]
pub mod checkpoint;
pub(crate) mod coordinator;
pub mod detach;
#[doc(hidden)]
pub mod diagnostics;
#[doc(hidden)]
pub mod drain;
pub(crate) mod extraction;
pub use extraction::deadline_provider_extraction_summary;
#[doc(hidden)]
pub mod finalizer;
pub mod ingress;
#[doc(hidden)]
pub mod key;
#[doc(hidden)]
pub mod live;
#[doc(hidden)]
pub mod live_checkpoint;
// This oracle uses Unix shell fixtures. Native Windows primitives have their
// own tests and the OpenCode CLI workflow is validated locally on Windows.
#[cfg(all(test, unix))]
mod live_oracle_tests;
/// Non-Unix stand-in so the oracle's verification gate reports `skipped`
/// instead of silently matching no test.
#[cfg(all(test, not(unix)))]
mod live_oracle_tests {
    #[test]
    fn live_checkpoint_metadata_shape_is_stable() {
        eprintln!("skipped (the live checkpoint oracle requires a Unix host)");
    }
}
#[doc(hidden)]
pub mod live_pipeline;
#[doc(hidden)]
pub mod pending;
#[doc(hidden)]
pub mod pending_identity;
pub(crate) mod pending_payload;
#[doc(hidden)]
pub mod recovery;
pub(crate) mod runtime_scope;
#[doc(hidden)]
pub mod scope_binding;
pub mod snapshot;
#[doc(hidden)]
pub mod spool;
#[doc(hidden)]
pub mod state;
pub mod store;
#[doc(hidden)]
pub mod summary;
#[doc(hidden)]
pub mod test_support;
#[doc(hidden)]
pub mod worker;
