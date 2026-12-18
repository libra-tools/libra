//! Internal layer for the Libra runtime.
//!
//! Core repository, database, and metadata modules live in `crates/libra-core`
//! (with SeaORM entities in `crates/libra-model`), AI capture/bridge/review
//! modules live in `crates/libra-ai`, and Git transport/wire protocol clients
//! live in `crates/libra-protocol`. All are transparently re-exported here
//! alongside the root-owned `completion`, `repo_hooks`, and `symbolic_ref`
//! modules.

pub use libra_ai as ai;
pub use libra_core::internal::{
    account, alternates, auth, branch, change, config, config_file, config_ownership, db, deps,
    dirty, filter_process, head, layer, log, maintenance_lock, merge_base, metadata, model,
    mutable_state_ownership, notes, object_format, obliteration, operation, pack_writer,
    patch_mode, process_terminate, pseudo_ref, reflog, revision_ordinal, sequencer, shallow,
    sparse, sparse_checkout, tag, tree_plumbing, upgrade, vault, workspace, worktree_io,
    worktree_scope,
};

pub mod completion;
pub mod gitmodules;
/// Thin compatibility re-export of `crates/libra-protocol` preserving the exact
/// original public API surface without leaking crate-internal helpers (`MEM16-04`).
pub mod protocol {
    #[cfg(test)]
    pub(crate) use libra_protocol::{ChangedShallowAdvertisement, MissingShallowCapability};
    pub use libra_protocol::{
        DiscRef, DiscoveredReference, DiscoveryResult, FILTER_NOT_RECOGNIZED_WARNING, FetchStream,
        ObjectFilter, PROTOCOL_V2_UNSUPPORTED_HINT, PROTOCOL_V2_UNSUPPORTED_MESSAGE,
        PROTOCOL_V2_UNSUPPORTED_SIGNAL, ProtocolClient, ProtocolVersion, agent_capture,
        allow_policy, bundle_client, ext_template, generate_upload_pack_content,
        generate_upload_pack_content_with_capabilities, get_wire_hash_kind, git_client,
        is_protocol_v2_unsupported, mega2_auth, mega2_blob, mega2_diag, mega2_entry, mega2_mutate,
        mega2_tag, mega2_traces, mega2_traces_git, mega2_tree, namespace, packet_trace,
        parse_discovered_references, repository_arg, server_advertises_filter, set_wire_hash_kind,
        v2, with_active_network_filter,
    };
    pub(crate) use libra_protocol::{
        is_missing_shallow_capability, is_shallow_advertisement_changed,
    };

    pub mod https_client {
        use std::{future::Future, time::Duration};

        use git_internal::errors::GitError;
        use libra_protocol::{DiscoveryResult, FetchStream, git_protocol::ServiceType};
        use reqwest::{RequestBuilder, Response};
        use url::Url;

        /// Root-crate compatibility wrapper around
        /// `libra_protocol::https_client::BasicAuth` that ensures the root CLI
        /// BasicAuth prompter is installed before `BasicAuth::send` without
        /// exposing internal credential fields (`MEM16-04`).
        #[derive(Debug, Clone, PartialEq)]
        pub struct BasicAuth(libra_protocol::https_client::BasicAuth);

        impl BasicAuth {
            pub(crate) fn new(username: String, password: String) -> Self {
                Self(libra_protocol::root_internal::new_basic_auth(
                    username, password,
                ))
            }

            pub(crate) fn into_inner(self) -> libra_protocol::https_client::BasicAuth {
                self.0
            }

            pub async fn set_auth(auth: BasicAuth) {
                libra_protocol::https_client::BasicAuth::set_auth(auth.0).await;
            }

            pub async fn send<Fut>(
                request_builder: impl Fn() -> Fut,
            ) -> Result<Response, reqwest::Error>
            where
                Fut: Future<Output = RequestBuilder>,
            {
                crate::command::ensure_lazy_fetch_port_registered();
                libra_protocol::https_client::BasicAuth::send(request_builder).await
            }
        }

        /// Root-crate compatibility wrapper around
        /// `libra_protocol::https_client::HttpsClient` that installs the root
        /// CLI BasicAuth prompter on construction while keeping the standalone
        /// `libra-protocol` crate non-interactive by default (`MEM16-04`).
        pub struct HttpsClient(libra_protocol::https_client::HttpsClient);

        impl HttpsClient {
            pub fn from_url_with_timeouts(
                url: &Url,
                connect_timeout: Duration,
                read_timeout: Duration,
            ) -> Result<Self, String> {
                crate::command::ensure_lazy_fetch_port_registered();
                libra_protocol::https_client::HttpsClient::from_url_with_timeouts(
                    url,
                    connect_timeout,
                    read_timeout,
                )
                .map(Self)
            }

            pub fn with_timeouts(
                self,
                connect_timeout: Duration,
                read_timeout: Duration,
            ) -> Result<Self, String> {
                self.0
                    .with_timeouts(connect_timeout, read_timeout)
                    .map(Self)
            }

            pub async fn discovery_reference(
                &self,
                service: ServiceType,
            ) -> Result<DiscoveryResult, GitError> {
                self.0.discovery_reference(service).await
            }

            pub async fn fetch_objects(
                &self,
                have: &[String],
                want: &[String],
                shallow: &[String],
                depth: Option<usize>,
            ) -> Result<FetchStream, std::io::Error> {
                self.0.fetch_objects(have, want, shallow, depth).await
            }

            pub async fn send_pack(&self, data: bytes::Bytes) -> Result<Response, reqwest::Error> {
                self.0.send_pack(data).await
            }

            pub(crate) async fn fetch_bundle_uri_list(
                &self,
            ) -> Result<Vec<(String, String)>, GitError> {
                self.0.fetch_bundle_uri_list().await
            }

            pub(crate) async fn post_upload_pack(
                &self,
                body: bytes::Bytes,
            ) -> Result<FetchStream, std::io::Error> {
                self.0.post_upload_pack(body).await
            }

            #[allow(clippy::too_many_arguments)]
            pub(crate) async fn fetch_objects_with_capabilities_and_filter(
                &self,
                have: &[String],
                want: &[String],
                shallow: &[String],
                depth: Option<usize>,
                advertised_capabilities: &[String],
                version: libra_protocol::ProtocolVersion,
                hash_kind: git_internal::hash::HashKind,
                filter: Option<&str>,
            ) -> Result<FetchStream, std::io::Error> {
                self.0
                    .fetch_objects_with_capabilities_and_filter(
                        have,
                        want,
                        shallow,
                        depth,
                        advertised_capabilities,
                        version,
                        hash_kind,
                        filter,
                    )
                    .await
            }
        }

        impl libra_protocol::ProtocolClient for HttpsClient {
            fn from_url(url: &Url) -> Self {
                crate::command::ensure_lazy_fetch_port_registered();
                Self(libra_protocol::https_client::HttpsClient::from_url(url))
            }
        }
    }

    pub mod lfs_client {
        use std::path::Path;

        use git_internal::internal::pack::entry::Entry;
        pub use libra_protocol::lfs_client::{
            LfsBatchResponse, LfsPushError, LfsRequestError, LockListError,
        };
        use libra_protocol::lfs_structs::{
            LockList, LockListQuery, ResponseObject, VerifiableLockList, VerifiableLockRequest,
        };
        use reqwest::{Client, StatusCode};
        use tokio::sync::OnceCell;
        use url::Url;

        static ROOT_LFS_CLIENT: OnceCell<LFSClient> = OnceCell::const_new();

        /// Root-crate compatibility wrapper around
        /// `libra_protocol::lfs_client::LFSClient` preserving the exact three
        /// public named fields (`batch_url`, `lfs_url`, `client`) while
        /// ensuring the root CLI BasicAuth prompter is installed before any
        /// LFS request (`MEM16-04`).
        #[derive(Debug)]
        pub struct LFSClient {
            pub batch_url: Url,
            pub lfs_url: Url,
            pub client: Client,
        }

        impl LFSClient {
            fn from_inner(inner: libra_protocol::lfs_client::LFSClient) -> Self {
                Self {
                    batch_url: inner.batch_url,
                    lfs_url: inner.lfs_url,
                    client: inner.client,
                }
            }

            fn to_inner(&self) -> libra_protocol::lfs_client::LFSClient {
                crate::command::ensure_lazy_fetch_port_registered();
                libra_protocol::lfs_client::LFSClient {
                    batch_url: self.batch_url.clone(),
                    lfs_url: self.lfs_url.clone(),
                    client: self.client.clone(),
                }
            }

            pub async fn get() -> anyhow::Result<&'static LFSClient> {
                crate::command::ensure_lazy_fetch_port_registered();
                ROOT_LFS_CLIENT
                    .get_or_try_init(|| async { Self::new().await })
                    .await
            }

            pub async fn new() -> anyhow::Result<Self> {
                crate::command::ensure_lazy_fetch_port_registered();
                libra_protocol::lfs_client::LFSClient::new()
                    .await
                    .map(Self::from_inner)
            }

            pub fn from_remote_url(url: &str) -> anyhow::Result<Self> {
                crate::command::ensure_lazy_fetch_port_registered();
                libra_protocol::lfs_client::LFSClient::from_remote_url(url).map(Self::from_inner)
            }

            pub async fn push_objects<'a, I>(&self, objs: I) -> Result<usize, LfsPushError>
            where
                I: IntoIterator<Item = &'a Entry>,
            {
                self.to_inner().push_objects(objs).await
            }

            pub async fn push_object(&self, oid: &str, file: &Path) -> Result<bool, LfsPushError> {
                self.to_inner().push_object(oid, file).await
            }

            pub async fn upload_object(
                &self,
                object: ResponseObject,
                file: &Path,
            ) -> Result<bool, LfsPushError> {
                self.to_inner().upload_object(object, file).await
            }

            #[allow(clippy::type_complexity)]
            pub async fn download_object(
                &self,
                oid: &str,
                size: u64,
                path: impl AsRef<Path>,
                reporter: Option<(&mut (dyn FnMut(f64) -> anyhow::Result<()> + Send), f64)>,
            ) -> anyhow::Result<()> {
                self.to_inner()
                    .download_object(oid, size, path, reporter)
                    .await
            }

            pub async fn get_locks(&self, query: LockListQuery) -> Result<LockList, LockListError> {
                self.to_inner().get_locks(query).await
            }

            pub async fn lock(
                &self,
                path: String,
                refspec: String,
            ) -> Result<StatusCode, LfsRequestError> {
                self.to_inner().lock(path, refspec).await
            }

            pub async fn unlock(
                &self,
                id: String,
                refspec: String,
                force: bool,
            ) -> Result<StatusCode, LfsRequestError> {
                self.to_inner().unlock(id, refspec, force).await
            }

            pub async fn verify_locks(
                &self,
                query: VerifiableLockRequest,
            ) -> Result<(StatusCode, VerifiableLockList), LfsRequestError> {
                self.to_inner().verify_locks(query).await
            }
        }

        impl libra_protocol::ProtocolClient for LFSClient {
            fn from_url(url: &Url) -> Self {
                crate::command::ensure_lazy_fetch_port_registered();
                Self::from_inner(libra_protocol::lfs_client::LFSClient::from_url(url))
            }
        }
    }

    pub mod local_client {
        use std::path::Path;

        use git_internal::errors::GitError;
        pub use libra_protocol::local_client::{
            GitSourceConfigError, GitSourceObjectFormatError, parse_git_source_objectformat,
        };
        pub(crate) use libra_protocol::local_client::{
            SparseFilterResolveError, UploadPackFilterPolicy, git_repo_hash_kind,
            load_libra_upload_pack_filter_policy, populate_sparse_filter_rules_with_storage,
            read_git_repo_receive_cert_nonce_seed, read_git_source_objectformat,
            resolve_sparse_filter_rules,
        };
        use libra_protocol::{
            DiscoveryResult, FetchStream, ObjectFilter, git_protocol::ServiceType,
        };
        use url::Url;

        /// Root-crate compatibility wrapper around
        /// `libra_protocol::local_client::LocalClient` that ensures the root
        /// promisor lazy-fetch port is registered before any object lookup and
        /// forwards all original public methods (preserving associated-function
        /// call syntax like `LocalClient::repo_path`).
        #[derive(Debug, Clone)]
        pub struct LocalClient(libra_protocol::local_client::LocalClient);

        impl LocalClient {
            pub fn from_path(path: impl AsRef<Path>) -> Result<Self, std::io::Error> {
                crate::command::ensure_lazy_fetch_port_registered();
                libra_protocol::local_client::LocalClient::from_path(path).map(Self)
            }

            pub fn is_libra_source(&self) -> bool {
                self.0.is_libra_source()
            }

            pub fn repo_path(&self) -> &Path {
                self.0.repo_path()
            }

            pub async fn export_deps_notes(
                &self,
            ) -> Result<(Vec<(String, String)>, Vec<String>), GitError> {
                self.0.export_deps_notes().await
            }

            pub async fn discovery_reference(
                &self,
                service: ServiceType,
            ) -> Result<DiscoveryResult, GitError> {
                self.0.discovery_reference(service).await
            }

            pub async fn fetch_objects(
                &self,
                have: &[String],
                want: &[String],
                shallow: &[String],
                depth: Option<usize>,
                filter: Option<ObjectFilter>,
            ) -> Result<FetchStream, std::io::Error> {
                self.0
                    .fetch_objects(have, want, shallow, depth, filter)
                    .await
            }

            pub(crate) fn with_upload_pack(self, upload_pack: Option<String>) -> Self {
                Self(self.0.with_upload_pack(upload_pack))
            }

            pub(crate) fn uses_custom_upload_pack(&self) -> bool {
                self.0.uses_custom_upload_pack()
            }

            pub(crate) fn object_storage_dir(&self) -> std::path::PathBuf {
                self.0.object_storage_dir()
            }

            pub(crate) fn resolve_commit_oid(
                &self,
                oid: &git_internal::hash::ObjectHash,
                hash_kind: git_internal::hash::HashKind,
            ) -> Option<git_internal::hash::ObjectHash> {
                self.0.resolve_commit_oid(oid, hash_kind)
            }

            pub(crate) async fn fetch_objects_with_unshallow(
                &self,
                have: &[String],
                want: &[String],
                shallow: &[String],
                depth: Option<usize>,
                unshallow: bool,
                filter: Option<ObjectFilter>,
            ) -> Result<FetchStream, std::io::Error> {
                self.0
                    .fetch_objects_with_unshallow(have, want, shallow, depth, unshallow, filter)
                    .await
            }
        }

        impl libra_protocol::ProtocolClient for LocalClient {
            fn from_url(url: &Url) -> Self {
                crate::command::ensure_lazy_fetch_port_registered();
                Self(libra_protocol::local_client::LocalClient::from_url(url))
            }
        }
    }

    pub mod ssh_client {
        #[cfg(test)]
        pub(crate) use libra_protocol::ssh_client::SshConnectionFailureKind;
        pub(crate) use libra_protocol::ssh_client::{
            HostKeyConfirmation, SSH_HOST_KEY_CHANGED_GUIDANCE, SSH_HOST_KEY_CHANGED_SIGNAL,
            SSH_HOST_KEY_GUIDANCE, SSH_HOST_KEY_UNCONFIRMED_SIGNAL,
            SSH_PUBLIC_KEY_AUTHENTICATION_HINT, SSH_PUBLIC_KEY_AUTHENTICATION_MESSAGE,
            configured_git_ssh_invocation, host_key_confirmation_for_output,
            is_ssh_connection_failed, is_ssh_public_key_authentication_failed,
            ssh_connection_failed,
        };
        pub use libra_protocol::ssh_client::{SshClient, SshConnectionFailed, is_ssh_spec};
    }

    pub mod local_push {
        pub(crate) use libra_protocol::local_push::{
            LocalPushCert, apply_local_push_to_libra_with_cert, generate_cert_nonce,
            resolve_target_hooks_dir, run_post_receive_hook, run_pre_receive_hook, run_update_hook,
            verify_and_store_push_cert,
        };
    }

    pub mod local_push_git {
        pub(crate) use libra_protocol::local_push_git::apply_local_push_to_git;
    }
}
pub mod ref_storage_format;
pub mod repo_hooks;
pub mod symbolic_ref;

#[cfg(test)]
#[path = "../../crates/libra-core/src/internal/source_scan.rs"]
pub mod source_scan;

#[cfg(test)]
mod ai_root_tests;
#[cfg(test)]
mod metadata_ai_tests;
#[cfg(test)]
pub(crate) mod protocol_root_tests;
