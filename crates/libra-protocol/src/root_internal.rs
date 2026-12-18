//! Internal cross-crate entry points consumed exclusively by the root `libra`
//! crate (`MEM16-04`).
//!
//! Never re-exported by `libra::internal::protocol`, so none of these helpers
//! expand the root crate's public API surface.

use std::io::Error as IoError;

use bytes::Bytes;
use git_internal::hash::HashKind;

use crate::{
    DiscoveredReference, FetchStream, ProtocolVersion,
    git_client::GitClient,
    https_client::{BasicAuth, HttpsClient},
    ssh_client::{HostKeyConfirmation, SshClient, SshConnectionFailed},
};

pub fn new_discovered_reference(hash: String, name: String) -> DiscoveredReference {
    DiscoveredReference {
        _hash: hash,
        _ref: name,
    }
}

pub fn new_basic_auth(username: String, password: String) -> BasicAuth {
    BasicAuth { username, password }
}

pub async fn git_fetch_objects_with_expected_shallow_boundaries(
    client: &GitClient,
    have: &[String],
    want: &[String],
    shallow: &[String],
    depth: Option<usize>,
    expected_boundaries: Option<&[String]>,
) -> Result<FetchStream, IoError> {
    client
        .fetch_objects_with_expected_shallow_boundaries(
            have,
            want,
            shallow,
            depth,
            expected_boundaries,
        )
        .await
}

#[allow(clippy::too_many_arguments)]
pub async fn https_fetch_objects_with_capabilities(
    client: &HttpsClient,
    have: &[String],
    want: &[String],
    shallow: &[String],
    depth: Option<usize>,
    advertised_capabilities: &[String],
    version: ProtocolVersion,
    hash_kind: HashKind,
) -> Result<FetchStream, IoError> {
    client
        .fetch_objects_with_capabilities(
            have,
            want,
            shallow,
            depth,
            advertised_capabilities,
            version,
            hash_kind,
        )
        .await
}

pub async fn https_post_upload_pack(
    client: &HttpsClient,
    body: Bytes,
) -> Result<FetchStream, IoError> {
    client.post_upload_pack(body).await
}

pub fn ssh_with_literal_repo_path(client: SshClient, path: String) -> SshClient {
    client.with_literal_repo_path(path)
}

pub fn ssh_with_host_key_confirmation(
    client: SshClient,
    confirmation: HostKeyConfirmation,
) -> SshClient {
    client.with_host_key_confirmation(confirmation)
}

pub async fn ssh_fetch_objects_with_expected_shallow_boundaries(
    client: &SshClient,
    have: &[String],
    want: &[String],
    shallow: &[String],
    depth: Option<usize>,
    expected_boundaries: Option<&[String]>,
) -> Result<FetchStream, IoError> {
    client
        .fetch_objects_with_expected_shallow_boundaries(
            have,
            want,
            shallow,
            depth,
            expected_boundaries,
        )
        .await
}

pub async fn ssh_upload_pack_raw(client: &SshClient, body: Bytes) -> Result<FetchStream, IoError> {
    client.upload_pack_raw(body).await
}

pub const fn ssh_connection_failed_hint(failure: SshConnectionFailed) -> &'static str {
    failure.hint()
}

pub const fn ssh_connection_failed_message(failure: SshConnectionFailed) -> &'static str {
    failure.message()
}

#[cfg(any(test, feature = "test-support"))]
pub const fn ssh_connection_failed_new(
    kind: crate::ssh_client::SshConnectionFailureKind,
) -> SshConnectionFailed {
    SshConnectionFailed::new(kind)
}
