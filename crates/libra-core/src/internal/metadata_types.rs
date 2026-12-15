//! Pure metadata constants and enums shared between `libra-core` and AI capture/history layers.

use anyhow::{Result, bail};

/// Orphan Git ref that stores AI workflow history artefacts.
pub const AI_REF: &str = "libra/intent";

/// Maximum encoded size (in bytes) of a reasoning artifact manifest.
pub const REASONING_ARTIFACT_MANIFEST_MAX_BYTES: usize = 256 * 1024;

/// MAC purpose discriminant for private reasoning identity records and descriptors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReasoningIdentityMacPurpose {
    /// Frozen identity-v1 descriptor/turn-slot purpose.
    Descriptor,
    /// Frozen identity-v1 record and whole-map purpose.
    Record,
    DescriptorV2,
    RecordV2,
    SessionMapV2,
}

impl ReasoningIdentityMacPurpose {
    /// Select the descriptor MAC purpose for an untrusted schema version.
    pub fn descriptor_for_schema_version(version: i64) -> Result<Self> {
        match version {
            1 => Ok(Self::Descriptor),
            2 => Ok(Self::DescriptorV2),
            _ => bail!("unsupported private reasoning identity version; run libra agent doctor"),
        }
    }

    /// Select the record MAC purpose for an untrusted schema version.
    pub fn record_for_schema_version(version: i64) -> Result<Self> {
        match version {
            1 => Ok(Self::Record),
            2 => Ok(Self::RecordV2),
            _ => bail!("unsupported private reasoning identity version; run libra agent doctor"),
        }
    }

    /// Select the retained session-map MAC purpose for an untrusted schema version.
    pub fn map_for_schema_version(version: i64) -> Result<Self> {
        match version {
            // identity-v1 deliberately used the Record purpose for its map.
            1 => Ok(Self::Record),
            2 => Ok(Self::SessionMapV2),
            _ => bail!("unsupported private reasoning identity version; run libra agent doctor"),
        }
    }

    /// Return the wire tag prefix for this MAC purpose.
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Descriptor => "reasoning-identity/hmac-v1/",
            Self::Record => "reasoning-record/hmac-v1/",
            Self::DescriptorV2 => "reasoning-identity/hmac-v2/",
            Self::RecordV2 => "reasoning-record/hmac-v2/",
            Self::SessionMapV2 => "reasoning-map/hmac-v2/",
        }
    }
}
