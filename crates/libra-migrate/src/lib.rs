//! Two-phase journaled-fence bidirectional storage migration engine (`ADR-RB-07`, `MEM16-03`).
//!
//! Compiled as an empty shell unless both `storage-sqlite` and `storage-redb`
//! features are enabled simultaneously.
//!
//! [`approval`] is deliberately independent of the storage backends: the
//! offline approval contract (`SQR-55`) must compile and be verifiable under
//! every single-backend feature combination.
//!
//! The approval module is an **authorization boundary**: a verified outcome is
//! opaque, can only be produced by the verifier, and can only be turned into an
//! authorized action through a token that borrows a live migration lock guard.

pub mod approval;

#[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))]
pub mod storage {
    pub mod legacy_symbolic;
    pub mod migrate;
}
