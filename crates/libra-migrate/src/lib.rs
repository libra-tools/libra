//! Two-phase journaled-fence bidirectional storage migration engine (`ADR-RB-07`, `MEM16-03`).
//!
//! Compiled as an empty shell unless both `storage-sqlite` and `storage-redb`
//! features are enabled simultaneously.

#[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))]
pub mod storage {
    pub mod migrate;
}
