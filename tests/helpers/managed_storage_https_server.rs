//! Shared isolated loopback HTTPS server fixture for CS-11, CS-12, and CS-12d CLI tests.
//!
//! - Generates a fresh ephemeral root CA and loopback leaf certificate (`DNS:localhost, IP:127.0.0.1`)
//!   using `openssl` (vendored dependency) and serves genuine TLS over `127.0.0.1:0`.
//! - Writes the CA certificate PEM to a temporary file so the tested `libra` CLI trusts ONLY that
//!   isolated CA via `LIBRA_MANAGED_CA_CERT` while keeping full TLS certificate and hostname checks active.
//! - Implements the exact `/api/repository-storage/{repositories,sessions,chunks,commit,restore,delete}`
//!   wire contract of `libra-backend` in memory, with configurable fault-injection knobs and
//!   support for serving arbitrary pre-exported frozen snapshot directories (reusable for CS-14b).

#![allow(dead_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use libra::command::cloud::managed_snapshot::{
    compute_manifest_chains, object_map_next, object_map_start, parse_canonical_manifest_page,
    sha256_hex,
};
use openssl::{
    asn1::Asn1Time,
    bn::BigNum,
    hash::MessageDigest,
    pkey::PKey,
    rsa::Rsa,
    ssl::{SslAcceptor, SslMethod},
    x509::{
        X509, X509NameBuilder,
        extension::{BasicConstraints, ExtendedKeyUsage, KeyUsage, SubjectAlternativeName},
    },
};
use tempfile::TempDir;

pub const TEST_FROZEN_DOC_SHA256: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
pub const TEST_PROFILE_DIGEST: &str =
    "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

#[derive(Debug, Clone)]
pub struct SubjectFixture {
    pub subject_id: String,
    pub display_name: String,
    /// Map of `token -> role` (`"owner"`, `"writer"`, `"reader"`).
    pub members: BTreeMap<String, String>,
    pub limit_bytes: u64,
    pub used_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct StoredGeneration {
    pub generation: u64,
    pub profile_id: String,
    pub profile_revision: String,
    pub manifest_root: String,
    pub object_map_digest: String,
    pub seal_id: String,
    pub logical_bytes: u64,
    pub page_count: u64,
    pub occurrence_count: u64,
    pub pages: BTreeMap<u64, Vec<u8>>,
    pub chunks: BTreeMap<u64, (Vec<u8>, String)>, // occ -> (bytes, object_version)
}

#[derive(Debug, Clone)]
pub struct RepoFixture {
    pub subject_id: String,
    pub repository_id: String,
    pub display_name: String,
    pub incarnation: u64,
    pub fencing_epoch: u64,
    pub state: String, // "active" | "deleting"
    pub current_generation: Option<u64>,
    pub generations: BTreeMap<u64, StoredGeneration>,
    pub delete_receipt: Option<(String, String, serde_json::Value)>, // (idem_key, req_digest, receipt)
}

#[derive(Debug, Clone)]
pub struct UploadSessionState {
    pub upload_id: String,
    pub subject_id: String,
    pub repository_id: String,
    pub incarnation: u64,
    pub generation: u64,
    pub base_generation: Option<u64>,
    pub profile_id: String,
    pub profile_revision: String,
    pub token: String,
    pub state: String, // "open" | "sealed" | "published" | "aborted" | "expired"
    pub expired: bool,
    pub result_handle: String,
    pub pages: BTreeMap<u64, Vec<u8>>,
    pub chunks: BTreeMap<u64, (Vec<u8>, String)>,
    pub staged_chunk_occs: BTreeSet<u64>,
    pub pending_chunk_occs: BTreeSet<u64>,
    pub pending_page_nos: BTreeSet<u64>,
    pub put_claims: BTreeMap<String, (String, u8)>, // idem_key -> (handle, pending_remaining)
    pub stage_receipts: BTreeMap<[u64; 2], ([u64; 2], String)>, // first_cursor -> (end_cursor, stage_digest)
    pub staged_cursor: [u64; 2],
    pub stage_digest: String,
    pub seal: Option<serde_json::Value>,
    pub publish_result: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct LeaseState {
    pub lease_id: String,
    pub token: String,
    pub subject_id: String,
    pub repository_id: String,
    pub incarnation: u64,
    pub generation: u64,
    pub released: bool,
    pub expired: bool,
    pub expires_at: String,
    pub absolute_deadline: String,
    pub renew_count: u64,
}

#[derive(Debug, Default)]
pub struct FaultInjection {
    pub write_closed: bool,
    pub drill_allowed_subject: Option<String>,
    pub advertise_candidate_capability: bool,
    pub unfrozen_protocol: bool,
    pub dialect_unsupported: bool,
    pub protocol_version_override: Option<String>,
    pub drop_first_publish_after_commit: bool,
    pub drop_first_delete_after_accept: bool,
    pub return_202_pending_once_on_put: bool,
    pub keep_put_pending_forever: bool,
    pub put_retry_after_header: Option<String>,
    pub drop_first_put_after_store: bool,
    pub fail_open_503_once: bool,
    pub drop_first_open_after_commit: bool,
    pub fail_stage_503_once: bool,
    pub drop_first_stage_after_commit: bool,
    pub tamper_stage_digest_once: bool,
    pub fail_seal_503_once: bool,
    pub negotiate_truncate_items: bool,
    pub put_409_override: Option<serde_json::Value>,
    pub commit_409_override: Option<serde_json::Value>,
    pub quota_exceeded_with_metadata: bool,
    pub force_duplicate_cursor: Option<String>,
    pub infinite_unique_cursors: bool,
    pub put_read_chunk_delay_ms: Option<u64>,
    pub put_stall_before_response_ms: Option<u64>,
    pub control_delay_ms: Option<u64>,
    pub truncate_first_chunk_get_bytes: Option<usize>,
    pub truncate_first_range_get_bytes: Option<usize>,
    pub unsolicited_206_on_full_get: bool,
    pub return_200_on_range_resume: bool,
    pub override_range_content_range: Option<String>,
    pub omit_range_content_range: bool,
    pub override_range_object_version: Option<String>,
    pub stream_oversized_chunked_page_bytes: Option<usize>,
    pub stream_oversized_page_with_content_length: Option<usize>,
    pub stream_oversized_chunked_occurrence_extra: Option<usize>,
    pub stall_chunk_get_after_bytes: Option<(usize, u64)>,
    pub corrupt_chunk_occurrence: Option<u64>,
    pub tamper_seal_manifest_root: bool,
    pub tamper_acquire_seal_field: Option<(String, String)>,
    pub tamper_reacquire_seal_field: Option<(String, String)>,
    pub tamper_reacquire_identity_subject: Option<String>,
    pub bump_generation_on_reacquire: bool,
    pub expire_first_lease_read_once: bool,
    pub initial_lease_ttl_secs: Option<i64>,
    pub renew_lease_ttl_secs: Option<i64>,
    pub lease_absolute_deadline_secs: Option<i64>,
    pub max_lease_renewals: Option<u64>,
    pub fail_renew_with_lease_limit: bool,
    pub fail_renew_with_lease_expired: bool,
    pub tamper_renew_seal: Option<serde_json::Value>,
    pub downgrade_renew_expires_at: bool,
    pub fail_release_503_attempts: u8,
    pub drop_first_release_after_delay_ms: Option<u64>,
    pub slow_drip_error_on_put_ms: Option<u64>,
    pub page_size_cap: Option<usize>,
    pub tamper_open_response: Option<serde_json::Value>,
    /// Answer every `open` with this `(HTTP status, JSON body)` refusal before creating any state.
    pub open_refusal_override: Option<(u16, serde_json::Value)>,
    pub tamper_inspect_response: Option<serde_json::Value>,
    pub return_202_on_publish: bool,
    pub tamper_publish_result_override: Option<serde_json::Value>,
}

#[derive(Default)]
pub struct ServerState {
    pub subjects: BTreeMap<String, SubjectFixture>,
    pub repos: BTreeMap<String, RepoFixture>,
    pub sessions: BTreeMap<String, UploadSessionState>,
    pub open_idempotency: BTreeMap<String, String>, // key -> upload_id
    pub leases: BTreeMap<String, LeaseState>,
    /// Content-addressed chunk store per `(subject_id, sha256)` for reuse testing.
    pub content_store: BTreeMap<(String, String), (Vec<u8>, String)>,
    pub revoked_tokens: BTreeSet<String>,
    pub faults: FaultInjection,
    pub request_log: Vec<String>,
    pub received_version_headers: Vec<(String, Option<String>)>,
    pub put_request_keys: Vec<(String, String)>, // (handle, idempotency_key)
    pub restore_ops_log: Vec<(String, String)>,  // (op, lease_id)
    pub restore_renew_count: u64,
    pub restore_acquire_count: u64,
    pub restore_range_headers: Vec<String>,
    pub oversized_page_bytes_written: usize,
    pub stalled_chunk_prefix_flushed: u64,
    pub synthetic_cursor_seq: u64,
    pub next_repo_seq: u64,
    pub next_phys_seq: u64,
}

pub struct LoopbackHttpsFixture {
    pub origin: String,
    pub ca_cert_path: PathBuf,
    pub state: Arc<Mutex<ServerState>>,
    stop: Arc<AtomicBool>,
    _dir: TempDir,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for LoopbackHttpsFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Poke the listener so accept wakes up promptly.
        if let Some(addr) = self.origin.strip_prefix("https://") {
            let _ = std::net::TcpStream::connect(addr);
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl LoopbackHttpsFixture {
    pub fn start(initial: ServerState) -> Self {
        let dir = tempfile::tempdir().expect("fixture tempdir");
        let (ca_pem, leaf_cert, leaf_key) = generate_loopback_tls_certs();
        let ca_cert_path = dir.path().join("test-ca.pem");
        fs::write(&ca_cert_path, &ca_pem).expect("write test CA pem");

        let mut acceptor_builder =
            SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).expect("ssl acceptor builder");
        acceptor_builder
            .set_private_key(&leaf_key)
            .expect("set leaf key");
        acceptor_builder
            .set_certificate(&leaf_cert)
            .expect("set leaf cert");
        acceptor_builder.check_private_key().expect("check key");
        let acceptor = Arc::new(acceptor_builder.build());

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        let port = listener.local_addr().expect("local addr").port();
        listener.set_nonblocking(true).expect("set nonblocking");
        let origin = format!("https://127.0.0.1:{port}");

        let state = Arc::new(Mutex::new(initial));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let state_bg = state.clone();

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if stop_bg.load(Ordering::SeqCst) {
                            break;
                        }
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(10)));
                        let acc = acceptor.clone();
                        let st = state_bg.clone();
                        thread::spawn(move || {
                            if let Ok(mut tls) = acc.accept(stream) {
                                handle_tls_connection(&mut tls, &st);
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            origin,
            ca_cert_path,
            state,
            stop,
            _dir: dir,
            handle: Some(handle),
        }
    }

    /// Load a pre-exported frozen snapshot directory (`pages/` + `chunks/` + `export-report.json`)
    /// directly into the fixture server as a restorable published generation (reusable for CS-14b!).
    pub fn seed_exported_snapshot(
        &self,
        subject_id: &str,
        repository_id: &str,
        display_name: &str,
        incarnation: u64,
        generation: u64,
        snapshot_dir: &Path,
    ) -> StoredGeneration {
        let report_raw =
            fs::read(snapshot_dir.join("export-report.json")).expect("read export-report.json");
        let report: serde_json::Value =
            serde_json::from_slice(&report_raw).expect("parse export-report.json");
        let page_count = report["page_count"].as_u64().expect("page_count");
        let chunk_count = report["chunk_count"].as_u64().expect("chunk_count");
        let logical_bytes = report["logical_bytes"].as_u64().expect("logical_bytes");
        let profile_id = report["profile_id"]
            .as_str()
            .unwrap_or("repository-v1")
            .to_string();

        let mut pages = BTreeMap::new();
        let mut parsed_pages = Vec::new();
        for pno in 0..page_count {
            let bytes = fs::read(snapshot_dir.join("pages").join(format!("page-{pno}.json")))
                .expect("page");
            let parsed = parse_canonical_manifest_page(&bytes, pno).expect("valid canonical page");
            parsed_pages.push(parsed);
            pages.insert(pno, bytes);
        }
        let (manifest_root, _, _) = compute_manifest_chains(&parsed_pages).expect("chains");

        let mut chunks = BTreeMap::new();
        let mut map = object_map_start();
        for occ in 0..chunk_count {
            let bytes = fs::read(snapshot_dir.join("chunks").join(format!("chunk-{occ}.bin")))
                .expect("chunk");
            let sha = sha256_hex(&bytes);
            let mut sha_raw = [0u8; 32];
            hex::decode_to_slice(&sha, &mut sha_raw).expect("hex");
            let ver = format!("{generation}.{occ}");
            map = object_map_next(&map, occ, &sha_raw, bytes.len() as u64, &ver);
            chunks.insert(occ, (bytes, ver));
        }

        let stored = StoredGeneration {
            generation,
            profile_id,
            profile_revision: "1".to_string(),
            manifest_root: manifest_root.clone(),
            object_map_digest: hex::encode(map),
            seal_id: format!("seal-{}", sha256_hex(manifest_root.as_bytes())),
            logical_bytes,
            page_count,
            occurrence_count: chunk_count,
            pages,
            chunks,
        };

        let mut st = self.state.lock().expect("lock state");
        let repo = st
            .repos
            .entry(repository_id.to_string())
            .or_insert_with(|| RepoFixture {
                subject_id: subject_id.to_string(),
                repository_id: repository_id.to_string(),
                display_name: display_name.to_string(),
                incarnation,
                fencing_epoch: 1,
                state: "active".to_string(),
                current_generation: Some(generation),
                generations: BTreeMap::new(),
                delete_receipt: None,
            });
        repo.incarnation = incarnation;
        repo.current_generation = Some(generation);
        repo.generations.insert(generation, stored.clone());
        stored
    }
}

fn generate_loopback_tls_certs() -> (Vec<u8>, X509, PKey<openssl::pkey::Private>) {
    let ca_rsa = Rsa::generate(2048).expect("gen ca rsa");
    let ca_key = PKey::from_rsa(ca_rsa).expect("ca key");
    let mut ca_name = X509NameBuilder::new().expect("ca name");
    ca_name
        .append_entry_by_text("CN", "Libra Test Isolated Root CA")
        .expect("cn");
    let ca_name = ca_name.build();

    let mut ca_builder = X509::builder().expect("ca x509");
    ca_builder.set_version(2).expect("v3");
    let serial = BigNum::from_u32(1)
        .expect("bn")
        .to_asn1_integer()
        .expect("int");
    ca_builder.set_serial_number(&serial).expect("serial");
    ca_builder.set_subject_name(&ca_name).expect("subj");
    ca_builder.set_issuer_name(&ca_name).expect("issuer");
    ca_builder.set_pubkey(&ca_key).expect("pubkey");
    ca_builder
        .set_not_before(&Asn1Time::days_from_now(0).expect("t0"))
        .expect("nb");
    ca_builder
        .set_not_after(&Asn1Time::days_from_now(30).expect("t1"))
        .expect("na");
    let bc = BasicConstraints::new().critical().ca().build().expect("bc");
    ca_builder.append_extension(bc).expect("append bc");
    let ku = KeyUsage::new()
        .critical()
        .key_cert_sign()
        .crl_sign()
        .build()
        .expect("ku");
    ca_builder.append_extension(ku).expect("append ku");
    ca_builder
        .sign(&ca_key, MessageDigest::sha256())
        .expect("sign ca");
    let ca_cert = ca_builder.build();

    let leaf_rsa = Rsa::generate(2048).expect("gen leaf rsa");
    let leaf_key = PKey::from_rsa(leaf_rsa).expect("leaf key");
    let mut leaf_name = X509NameBuilder::new().expect("leaf name");
    leaf_name
        .append_entry_by_text("CN", "localhost")
        .expect("cn");
    let leaf_name = leaf_name.build();

    let mut leaf_builder = X509::builder().expect("leaf x509");
    leaf_builder.set_version(2).expect("v3");
    let lserial = BigNum::from_u32(2)
        .expect("bn")
        .to_asn1_integer()
        .expect("int");
    leaf_builder.set_serial_number(&lserial).expect("serial");
    leaf_builder.set_subject_name(&leaf_name).expect("subj");
    leaf_builder.set_issuer_name(&ca_name).expect("issuer");
    leaf_builder.set_pubkey(&leaf_key).expect("pubkey");
    leaf_builder
        .set_not_before(&Asn1Time::days_from_now(0).expect("t0"))
        .expect("nb");
    leaf_builder
        .set_not_after(&Asn1Time::days_from_now(30).expect("t1"))
        .expect("na");
    let san = SubjectAlternativeName::new()
        .dns("localhost")
        .ip("127.0.0.1")
        .build(&leaf_builder.x509v3_context(Some(&ca_cert), None))
        .expect("san");
    leaf_builder.append_extension(san).expect("append san");
    let eku = ExtendedKeyUsage::new().server_auth().build().expect("eku");
    leaf_builder.append_extension(eku).expect("append eku");
    leaf_builder
        .sign(&ca_key, MessageDigest::sha256())
        .expect("sign leaf");
    let leaf_cert = leaf_builder.build();

    (ca_cert.to_pem().expect("ca pem"), leaf_cert, leaf_key)
}

struct ParsedHttpRequest {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn read_chunked_body<S: Read>(stream: &mut S) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let mut line = Vec::new();
        loop {
            match stream.read(&mut byte) {
                Ok(0) => return None,
                Ok(_) => {
                    line.push(byte[0]);
                    if line.ends_with(b"\r\n") {
                        break;
                    }
                    if line.len() > 1024 {
                        return None;
                    }
                }
                Err(_) => return None,
            }
        }
        let size_str = String::from_utf8_lossy(&line[..line.len() - 2]);
        let hex_part = size_str.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16).ok()?;
        if chunk_len == 0 {
            // Drain trailing CRLF (and any optional trailers).
            let mut trailer = [0u8; 2];
            let _ = stream.read_exact(&mut trailer);
            break;
        }
        let mut chunk = vec![0u8; chunk_len];
        stream.read_exact(&mut chunk).ok()?;
        out.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        stream.read_exact(&mut crlf).ok()?;
    }
    Some(out)
}

fn read_http_request<S: Read>(
    stream: &mut S,
    state: &Arc<Mutex<ServerState>>,
) -> Option<ParsedHttpRequest> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    let header_end;
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return None,
            Ok(_) => {
                buf.push(byte[0]);
                if buf.ends_with(b"\r\n\r\n") {
                    header_end = buf.len();
                    break;
                }
                if buf.len() > 64 * 1024 {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    let header_text = String::from_utf8_lossy(&buf[..header_end - 4]);
    let mut lines = header_text.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let body = if is_chunked {
        read_chunked_body(stream)?
    } else {
        let content_len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let put_delay_ms =
            if method == "PUT" && target.starts_with("/api/repository-storage/chunks") {
                state
                    .lock()
                    .ok()
                    .and_then(|st| st.faults.put_read_chunk_delay_ms)
            } else {
                None
            };
        let mut body = vec![0u8; content_len];
        if content_len > 0 {
            if let Some(delay_ms) = put_delay_ms {
                let mut offset = 0usize;
                while offset < content_len {
                    let take = (content_len - offset).min(64 * 1024);
                    stream.read_exact(&mut body[offset..offset + take]).ok()?;
                    offset += take;
                    if offset < content_len && delay_ms > 0 {
                        thread::sleep(std::time::Duration::from_millis(delay_ms));
                    }
                }
            } else if stream.read_exact(&mut body).is_err() {
                return None;
            }
        }
        body
    };
    Some(ParsedHttpRequest {
        method,
        target,
        headers,
        body,
    })
}

fn write_http_response<S: Write>(
    stream: &mut S,
    status: u16,
    reason: &str,
    extra_headers: &[(&str, String)],
    body: &[u8],
) {
    let mut resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        resp.push_str(&format!("{k}: {v}\r\n"));
    }
    resp.push_str("\r\n");
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn write_json_with_headers<S: Write>(
    stream: &mut S,
    status: u16,
    val: &serde_json::Value,
    extra_headers: &[(&str, String)],
) {
    let bytes = serde_json::to_vec(val).expect("encode json");
    let reason = match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        422 => "Unprocessable Entity",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let mut hdrs = Vec::with_capacity(extra_headers.len() + 1);
    hdrs.push(("Content-Type", "application/json".to_string()));
    hdrs.extend(extra_headers.iter().cloned());
    write_http_response(stream, status, reason, &hdrs, &bytes);
}

fn write_json<S: Write>(stream: &mut S, status: u16, val: &serde_json::Value) {
    write_json_with_headers(stream, status, val, &[]);
}

fn handle_tls_connection<S: Read + Write>(stream: &mut S, state: &Arc<Mutex<ServerState>>) {
    while let Some(req) = read_http_request(stream, state) {
        let client_wants_close = req
            .headers
            .get("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));
        let keep_open = handle_single_request(stream, state, req);
        if !keep_open || client_wants_close {
            break;
        }
    }
}

fn handle_single_request<S: Read + Write>(
    stream: &mut S,
    state: &Arc<Mutex<ServerState>>,
    req: ParsedHttpRequest,
) -> bool {
    let (path, query) = req
        .target
        .split_once('?')
        .map(|(p, q)| (p.to_string(), q.to_string()))
        .unwrap_or_else(|| (req.target.clone(), String::new()));

    // Apply optional fault delays outside the state lock.
    let (control_delay, put_stall_delay) = {
        let st = state.lock().expect("lock state");
        (
            st.faults.control_delay_ms,
            st.faults.put_stall_before_response_ms,
        )
    };
    if req.method == "PUT" && path == "/api/repository-storage/chunks" {
        if let Some(ms) = put_stall_delay
            && ms > 0
        {
            thread::sleep(std::time::Duration::from_millis(ms));
        }
    } else if let Some(ms) = control_delay
        && ms > 0
    {
        thread::sleep(std::time::Duration::from_millis(ms));
    }

    let token = req
        .headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string);

    let mut st = state.lock().expect("lock state");
    st.request_log
        .push(format!("{} {}", req.method, req.target));
    let version_hdr = req.headers.get("libra-storage-version").cloned();
    st.received_version_headers
        .push((format!("{} {}", req.method, path), version_hdr.clone()));

    // Match real backend `storageProtocolVersionRefusal`: reject wrong Libra-Storage-Version with 400.
    if let Some(ref ver) = version_hdr
        && ver != "libra-managed-repository-v1"
    {
        write_json(
            stream,
            400,
            &serde_json::json!({ "error": "PROTOCOL_UNSUPPORTED" }),
        );
        return true;
    }

    if st.faults.dialect_unsupported {
        write_json(
            stream,
            503,
            &serde_json::json!({ "error": "DIALECT_UNSUPPORTED", "message": "D1 required" }),
        );
        return true;
    }

    let Some(token) = token else {
        write_json(
            stream,
            401,
            &serde_json::json!({ "error": "UNAUTHORIZED", "message": "missing bearer token" }),
        );
        return true;
    };
    if st.revoked_tokens.contains(&token) {
        write_json(
            stream,
            401,
            &serde_json::json!({ "error": "SESSION_REVOKED", "message": "session revoked" }),
        );
        return true;
    }

    let params: BTreeMap<String, String> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();

    match (req.method.as_str(), path.as_str()) {
        ("GET", "/api/repository-storage/repositories") => {
            handle_get_repositories(stream, &mut st, &token, &params);
            true
        }
        ("POST", "/api/repository-storage/sessions") => {
            handle_post_sessions(stream, &mut st, &token, &req.body)
        }
        ("POST", "/api/repository-storage/chunks") => {
            handle_post_chunks(stream, &mut st, &token, &req.body);
            true
        }
        ("PUT", "/api/repository-storage/chunks") => {
            if let Some(drip_ms) = st.faults.slow_drip_error_on_put_ms.take() {
                drop(st);
                let _ = stream.write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.flush();
                let start = std::time::Instant::now();
                let target = std::time::Duration::from_millis(drip_ms);
                while start.elapsed() < target {
                    if stream.write_all(b"1\r\n \r\n").is_err() || stream.flush().is_err() {
                        break;
                    }
                    thread::sleep(std::time::Duration::from_millis(50));
                }
                return false;
            }
            handle_put_chunks(stream, &mut st, &token, &req.headers, &req.body)
        }
        ("POST", "/api/repository-storage/commit") => {
            handle_post_commit(stream, &mut st, &token, &req.body)
        }
        ("POST", "/api/repository-storage/restore") => {
            drop(st);
            handle_post_restore(stream, state, &token, &req.body)
        }
        ("GET", "/api/repository-storage/restore") => {
            drop(st);
            handle_get_restore(stream, state, &token, &params, &req.headers)
        }
        ("POST", "/api/repository-storage/delete") => {
            handle_post_delete(stream, &mut st, &token, &req.body)
        }
        _ => {
            write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
            true
        }
    }
}

fn capability_object(st: &ServerState) -> serde_json::Value {
    if st.faults.advertise_candidate_capability {
        return serde_json::json!({
            "protocol_version": "libra-managed-repository-v1",
            "candidate_doc_sha256": TEST_FROZEN_DOC_SHA256,
            "prototype": true
        });
    }
    let ver = st
        .faults
        .protocol_version_override
        .clone()
        .unwrap_or_else(|| "libra-managed-repository-v1".to_string());
    if st.faults.unfrozen_protocol {
        return serde_json::json!({
            "protocol_version": ver,
            "frozen_doc_sha256": null,
            "writable_profiles": [],
            "readable_profiles": [],
            "policy_revision": "unfrozen"
        });
    }
    serde_json::json!({
        "protocol_version": ver,
        "frozen_doc_sha256": TEST_FROZEN_DOC_SHA256,
        "writable_profiles": [
            { "profile_id": "repository-v1", "revision": "1" },
            { "profile_id": "committed-files-v1", "revision": "1" }
        ],
        "readable_profiles": [
            { "profile_id": "repository-v1", "revision": "1" },
            { "profile_id": "committed-files-v1", "revision": "1" }
        ],
        "policy_revision": "1"
    })
}

fn override_discovery_cursor(st: &mut ServerState, computed: Option<String>) -> Option<String> {
    if let Some(ref dup) = st.faults.force_duplicate_cursor {
        return Some(dup.clone());
    }
    if st.faults.infinite_unique_cursors {
        st.synthetic_cursor_seq += 1;
        return Some(format!("cur-page-{}", st.synthetic_cursor_seq));
    }
    computed
}

fn handle_get_repositories<S: Write>(
    stream: &mut S,
    st: &mut ServerState,
    token: &str,
    params: &BTreeMap<String, String>,
) {
    let page_limit = st
        .faults
        .page_size_cap
        .unwrap_or_else(|| {
            params
                .get("limit")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(32)
        })
        .max(1);
    let after = params.get("cursor").cloned();
    let cap = capability_object(st);

    let Some(subject_id) = params.get("subject_id") else {
        let mut all: Vec<serde_json::Value> = st
            .subjects
            .values()
            .filter_map(|s| {
                let role = s.members.get(token)?;
                if let Some(ref cur) = after
                    && &s.subject_id <= cur
                {
                    return None;
                }
                Some(serde_json::json!({
                    "subject_id": s.subject_id,
                    "display_name": s.display_name,
                    "role": role,
                }))
            })
            .collect();
        let next_cursor = override_discovery_cursor(
            st,
            if all.len() > page_limit {
                all.truncate(page_limit);
                all.last()
                    .and_then(|v| v["subject_id"].as_str())
                    .map(str::to_string)
            } else {
                None
            },
        );
        write_json(
            stream,
            200,
            &serde_json::json!({ "capability": cap, "items": all, "next_cursor": next_cursor }),
        );
        return;
    };

    let Some(subj) = st.subjects.get(subject_id) else {
        write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
        return;
    };
    let Some(role) = subj.members.get(token) else {
        write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
        return;
    };

    let deletable = params.get("view").map(String::as_str) == Some("deletable");
    if deletable && role != "owner" {
        write_json(
            stream,
            403,
            &serde_json::json!({ "error": "ROLE_REQUIRED", "message": "owner role required" }),
        );
        return;
    }

    let mut all: Vec<serde_json::Value> = st
        .repos
        .values()
        .filter(|r| r.subject_id == *subject_id && r.state == "active")
        .filter(|r| deletable || r.current_generation.is_some())
        .filter(|r| after.as_ref().is_none_or(|cur| &r.repository_id > cur))
        .map(|r| {
            if deletable {
                serde_json::json!({
                    "repository_id": r.repository_id,
                    "incarnation": r.incarnation.to_string(),
                    "display_name": r.display_name,
                    "current_generation": r.current_generation.map(|g| g.to_string()),
                    "state": r.state,
                    "fencing_epoch": r.fencing_epoch.to_string(),
                })
            } else {
                serde_json::json!({
                    "repository_id": r.repository_id,
                    "incarnation": r.incarnation.to_string(),
                    "display_name": r.display_name,
                    "current_generation": r.current_generation.unwrap_or(1).to_string(),
                })
            }
        })
        .collect();
    let next_cursor = override_discovery_cursor(
        st,
        if all.len() > page_limit {
            all.truncate(page_limit);
            all.last()
                .and_then(|v| v["repository_id"].as_str())
                .map(str::to_string)
        } else {
            None
        },
    );
    write_json(
        stream,
        200,
        &serde_json::json!({ "capability": cap, "items": all, "next_cursor": next_cursor }),
    );
}

fn check_write_gate_and_role(
    st: &ServerState,
    token: &str,
    subject_id: &str,
) -> Result<(), (u16, &'static str, &'static str)> {
    let Some(subj) = st.subjects.get(subject_id) else {
        return Err((404, "NOT_FOUND", "subject not found"));
    };
    let Some(role) = subj.members.get(token) else {
        return Err((403, "ROLE_REQUIRED", "membership required"));
    };
    if role != "owner" && role != "writer" {
        return Err((403, "ROLE_REQUIRED", "writer or owner role required"));
    }
    if st.faults.write_closed {
        return Err((503, "WRITE_CLOSED", "write gate is closed"));
    }
    if let Some(ref allowed) = st.faults.drill_allowed_subject
        && allowed != subject_id
    {
        return Err((
            403,
            "DRILL_SUBJECT_DENIED",
            "subject not in drill allowlist",
        ));
    }
    Ok(())
}

fn handle_post_sessions<S: Write>(
    stream: &mut S,
    st: &mut ServerState,
    token: &str,
    body: &[u8],
) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        write_json(
            stream,
            400,
            &serde_json::json!({ "error": "INVALID_REQUEST" }),
        );
        return true;
    };
    let op = val["op"].as_str().unwrap_or("");
    match op {
        "open" => {
            if st.faults.fail_open_503_once {
                st.faults.fail_open_503_once = false;
                write_json_with_headers(
                    stream,
                    503,
                    &serde_json::json!({ "error": "CAPACITY_BUSY", "scope": "retry" }),
                    &[("Retry-After", "0".to_string())],
                );
                return true;
            }
            if let Some((status, ref refusal)) = st.faults.open_refusal_override {
                write_json(stream, status, refusal);
                return true;
            }
            let subject_id = val["subject_id"].as_str().unwrap_or("").to_string();
            if let Err((code, err, msg)) = check_write_gate_and_role(st, token, &subject_id) {
                write_json(
                    stream,
                    code,
                    &serde_json::json!({ "error": err, "message": msg }),
                );
                return true;
            }
            if st.faults.unfrozen_protocol
                || val["expected_frozen_doc_sha256"].as_str() != Some(TEST_FROZEN_DOC_SHA256)
            {
                write_json(
                    stream,
                    503,
                    &serde_json::json!({ "error": "PROTOCOL_UNSUPPORTED", "message": "frozen_doc_sha256 mismatch" }),
                );
                return true;
            }
            let req_bytes: u64 = val["requested_bytes"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let subj = st.subjects.get(&subject_id).expect("subject checked");
            if subj.used_bytes.saturating_add(req_bytes) > subj.limit_bytes {
                if st.faults.quota_exceeded_with_metadata {
                    write_json(
                        stream,
                        422,
                        &serde_json::json!({
                            "error": "QUOTA_EXCEEDED",
                            "scope": "bytes",
                            "limit_bytes": subj.limit_bytes.to_string(),
                            "used_bytes": subj.used_bytes.to_string(),
                            "reserved_bytes": req_bytes.to_string(),
                        }),
                    );
                } else {
                    write_json(
                        stream,
                        422,
                        &serde_json::json!({ "error": "QUOTA_EXCEEDED", "message": "requested bytes exceed subject quota" }),
                    );
                }
                return true;
            }
            let idem_key = val["idempotency_key"].as_str().unwrap_or("").to_string();
            if let Some(existing_id) = st.open_idempotency.get(&idem_key).cloned()
                && let Some(sess) = st.sessions.get(&existing_id)
            {
                write_json(
                    stream,
                    200,
                    &serde_json::json!({
                        "upload_id": sess.upload_id,
                        "subject_id": sess.subject_id,
                        "repository_id": sess.repository_id,
                        "incarnation": sess.incarnation.to_string(),
                        "generation": sess.generation.to_string(),
                        "base_generation": sess.base_generation.map(|g| g.to_string()),
                        "result_handle": sess.result_handle,
                        "profile_id": sess.profile_id,
                        "profile_revision": sess.profile_revision,
                        "replayed": true,
                    }),
                );
                return true;
            }

            let req_base_gen = val["base_generation"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok());

            let (repo_id, inc, generation) = if let Some(rid) = val["repository_id"].as_str() {
                let Some(repo) = st.repos.get(rid) else {
                    write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
                    return true;
                };
                if repo.state != "active" {
                    write_json(
                        stream,
                        409,
                        &serde_json::json!({ "error": "RETIREMENT_PENDING" }),
                    );
                    return true;
                }
                if repo.current_generation != req_base_gen {
                    write_json(stream, 409, &serde_json::json!({ "error": "BASE_CHANGED" }));
                    return true;
                }
                let next_gen = repo.current_generation.unwrap_or(0) + 1;
                (rid.to_string(), repo.incarnation, next_gen)
            } else {
                st.next_repo_seq += 1;
                let rid = format!("r{}-testrepo", st.next_repo_seq);
                let display_name = val["display_name"]
                    .as_str()
                    .unwrap_or("unnamed")
                    .to_string();
                st.repos.insert(
                    rid.clone(),
                    RepoFixture {
                        subject_id: subject_id.clone(),
                        repository_id: rid.clone(),
                        display_name,
                        incarnation: 1,
                        fencing_epoch: 1,
                        state: "active".to_string(),
                        current_generation: None,
                        generations: BTreeMap::new(),
                        delete_receipt: None,
                    },
                );
                (rid, 1, 1)
            };

            let upload_id = format!("upload-{}", uuid::Uuid::new_v4().hyphenated());
            let profile_id = val["profile_id"]
                .as_str()
                .unwrap_or("repository-v1")
                .to_string();
            let profile_rev = val["profile_revision"].as_str().unwrap_or("1").to_string();
            st.sessions.insert(
                upload_id.clone(),
                UploadSessionState {
                    upload_id: upload_id.clone(),
                    subject_id: subject_id.clone(),
                    repository_id: repo_id.clone(),
                    incarnation: inc,
                    generation,
                    base_generation: req_base_gen,
                    profile_id: profile_id.clone(),
                    profile_revision: profile_rev.clone(),
                    token: token.to_string(),
                    state: "open".to_string(),
                    expired: false,
                    result_handle: upload_id.clone(),
                    pages: BTreeMap::new(),
                    chunks: BTreeMap::new(),
                    staged_chunk_occs: BTreeSet::new(),
                    pending_chunk_occs: BTreeSet::new(),
                    pending_page_nos: BTreeSet::new(),
                    put_claims: BTreeMap::new(),
                    stage_receipts: BTreeMap::new(),
                    staged_cursor: [0, 0],
                    stage_digest: hex::encode(
                        libra::command::cloud::managed_snapshot::stage_chain_start(),
                    ),
                    seal: None,
                    publish_result: None,
                },
            );
            st.open_idempotency.insert(idem_key, upload_id.clone());

            if st.faults.drop_first_open_after_commit {
                st.faults.drop_first_open_after_commit = false;
                return false;
            }

            let mut open_resp = serde_json::json!({
                "upload_id": upload_id,
                "subject_id": subject_id,
                "repository_id": repo_id,
                "incarnation": inc.to_string(),
                "generation": generation.to_string(),
                "base_generation": req_base_gen.map(|g| g.to_string()),
                "result_handle": upload_id,
                "profile_id": profile_id,
                "profile_revision": profile_rev,
                "replayed": false,
            });
            if let Some(patch) = st.faults.tamper_open_response.take()
                && let (Some(base_obj), Some(patch_obj)) =
                    (open_resp.as_object_mut(), patch.as_object())
            {
                for (k, v) in patch_obj {
                    base_obj.insert(k.clone(), v.clone());
                }
            }
            write_json(stream, 201, &open_resp);
            true
        }
        "inspect" => {
            let uid = val["upload_id"].as_str().unwrap_or("");
            let Some(sess) = st.sessions.get(uid) else {
                write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
                return true;
            };
            let confirmed_chunks = sess
                .chunks
                .keys()
                .filter(|occ| !sess.pending_chunk_occs.contains(occ))
                .count();
            let confirmed_pages = sess
                .pages
                .keys()
                .filter(|pno| !sess.pending_page_nos.contains(pno))
                .count();
            let mut confirmed = Vec::new();
            if confirmed_chunks > 0 {
                confirmed.push(serde_json::json!({
                    "type": "chunk",
                    "count": confirmed_chunks.to_string(),
                }));
            }
            if confirmed_pages > 0 {
                confirmed.push(serde_json::json!({
                    "type": "page",
                    "count": confirmed_pages.to_string(),
                }));
            }
            let inspect_seal = if matches!(sess.state.as_str(), "sealed" | "published")
                && let Some(ref seal) = sess.seal
                && let (
                    Some(seal_id),
                    Some(manifest_root),
                    Some(page_count),
                    Some(occurrence_count),
                    Some(logical_bytes),
                ) = (
                    seal["seal_id"].as_str(),
                    seal["manifest_root"].as_str(),
                    seal["page_count"].as_str(),
                    seal["occurrence_count"].as_str(),
                    seal["logical_bytes"].as_str(),
                ) {
                serde_json::json!({
                    "seal_id": seal_id,
                    "manifest_root": manifest_root,
                    "stage_digest": sess.stage_digest,
                    "page_count": page_count,
                    "occurrence_count": occurrence_count,
                    "logical_bytes": logical_bytes,
                })
            } else {
                serde_json::Value::Null
            };
            let mut inspect_resp = serde_json::json!({
                "upload_id": sess.upload_id,
                "subject_id": sess.subject_id,
                "repository_id": sess.repository_id,
                "incarnation": sess.incarnation.to_string(),
                "generation": sess.generation.to_string(),
                "base_generation": sess.base_generation.map(|g| g.to_string()),
                "state": sess.state,
                "expired": sess.expired,
                "result_handle": sess.result_handle,
                "profile_id": sess.profile_id,
                "profile_revision": sess.profile_revision,
                "progress": {
                    "confirmed": confirmed,
                    "confirmed_chunks": confirmed_chunks.to_string(),
                    "confirmed_pages": confirmed_pages.to_string(),
                    "staged_cursor": [sess.staged_cursor[0].to_string(), sess.staged_cursor[1].to_string()]
                },
                "seal": inspect_seal
            });
            if let Some(patch) = st.faults.tamper_inspect_response.take()
                && let (Some(base_obj), Some(patch_obj)) =
                    (inspect_resp.as_object_mut(), patch.as_object())
            {
                for (k, v) in patch_obj {
                    base_obj.insert(k.clone(), v.clone());
                }
            }
            write_json(stream, 200, &inspect_resp);
            true
        }
        "abort" => {
            let uid = val["upload_id"].as_str().unwrap_or("");
            if let Some(sess) = st.sessions.get_mut(uid) {
                sess.state = "aborted".to_string();
                write_json(
                    stream,
                    200,
                    &serde_json::json!({ "upload_id": uid, "state": "aborted" }),
                );
            } else {
                write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
            }
            true
        }
        _ => {
            write_json(
                stream,
                400,
                &serde_json::json!({ "error": "INVALID_REQUEST" }),
            );
            true
        }
    }
}

fn handle_post_chunks<S: Write>(stream: &mut S, st: &mut ServerState, token: &str, body: &[u8]) {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        write_json(
            stream,
            400,
            &serde_json::json!({ "error": "INVALID_REQUEST" }),
        );
        return;
    };
    let uid = val["upload_id"].as_str().unwrap_or("").to_string();
    let Some(sess_meta) = st.sessions.get(&uid).map(|s| {
        (
            s.subject_id.clone(),
            s.profile_id.clone(),
            s.profile_revision.clone(),
            s.state.clone(),
            s.expired,
        )
    }) else {
        write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
        return;
    };
    if let Err((code, err, msg)) = check_write_gate_and_role(st, token, &sess_meta.0) {
        write_json(
            stream,
            code,
            &serde_json::json!({ "error": err, "message": msg }),
        );
        return;
    }
    if sess_meta.3 != "open" || sess_meta.4 {
        write_json(
            stream,
            409,
            &serde_json::json!({ "error": "SESSION_CLOSED" }),
        );
        return;
    }

    let items = val["items"].as_array().cloned().unwrap_or_default();
    let mut out_items = Vec::new();
    for item in items {
        let ty = item["type"].as_str().unwrap_or("");
        let sha = item["sha256"].as_str().unwrap_or("").to_string();
        let len_str = item["length"].as_str().unwrap_or("0").to_string();
        if ty == "chunk" {
            let occ_str = item["occurrence"].as_str().unwrap_or("0").to_string();
            let occ: u64 = occ_str.parse().unwrap_or(0);
            let is_staged = st
                .sessions
                .get(&uid)
                .is_some_and(|s| s.staged_chunk_occs.contains(&occ));
            let is_pending = st
                .sessions
                .get(&uid)
                .is_some_and(|s| s.pending_chunk_occs.contains(&occ));
            let existing = st
                .content_store
                .get(&(sess_meta.0.clone(), sha.clone()))
                .cloned();
            let already_on_sess = st
                .sessions
                .get(&uid)
                .is_some_and(|s| s.chunks.contains_key(&occ));
            if is_staged {
                out_items.push(serde_json::json!({
                    "type": "chunk",
                    "occurrence": occ_str,
                    "status": "staged",
                }));
            } else if is_pending {
                out_items.push(serde_json::json!({
                    "type": "chunk",
                    "occurrence": occ_str,
                    "status": "pending",
                    "handle": format!("c.{occ_str}.{sha}.{len_str}"),
                }));
            } else if let Some((bytes, ver)) = existing {
                if let Some(sess) = st.sessions.get_mut(&uid) {
                    sess.chunks.insert(occ, (bytes, ver));
                }
                out_items.push(serde_json::json!({
                    "type": "chunk",
                    "occurrence": occ_str,
                    "status": "pinned",
                }));
            } else if already_on_sess {
                out_items.push(serde_json::json!({
                    "type": "chunk",
                    "occurrence": occ_str,
                    "status": "pinned",
                }));
            } else {
                out_items.push(serde_json::json!({
                    "type": "chunk",
                    "occurrence": occ_str,
                    "status": "upload",
                    "handle": format!("c.{occ_str}.{sha}.{len_str}"),
                }));
            }
        } else if ty == "page" {
            let pno_str = item["page_no"].as_str().unwrap_or("0").to_string();
            let pno: u64 = pno_str.parse().unwrap_or(0);
            let is_pending = st
                .sessions
                .get(&uid)
                .is_some_and(|s| s.pending_page_nos.contains(&pno));
            let already = st
                .sessions
                .get(&uid)
                .is_some_and(|s| s.pages.contains_key(&pno));
            if is_pending {
                out_items.push(serde_json::json!({
                    "type": "page",
                    "page_no": pno_str,
                    "status": "pending",
                    "handle": format!("p.{pno_str}.{sha}.{len_str}"),
                }));
            } else if already {
                out_items.push(serde_json::json!({
                    "type": "page",
                    "page_no": pno_str,
                    "status": "confirmed",
                }));
            } else {
                out_items.push(serde_json::json!({
                    "type": "page",
                    "page_no": pno_str,
                    "status": "upload",
                    "handle": format!("p.{pno_str}.{sha}.{len_str}"),
                }));
            }
        }
    }
    if st.faults.negotiate_truncate_items {
        let _ = out_items.pop();
    }
    write_json(
        stream,
        200,
        &serde_json::json!({
            "upload_id": uid,
            "profile_id": sess_meta.1,
            "profile_revision": sess_meta.2,
            "items": out_items,
        }),
    );
}

fn handle_put_chunks<S: Write>(
    stream: &mut S,
    st: &mut ServerState,
    token: &str,
    headers: &BTreeMap<String, String>,
    body: &[u8],
) -> bool {
    let uid = headers.get("libra-upload-id").cloned().unwrap_or_default();
    let handle = headers
        .get("libra-object-handle")
        .cloned()
        .unwrap_or_default();
    let idem_key = headers.get("idempotency-key").cloned().unwrap_or_default();
    st.put_request_keys.push((handle.clone(), idem_key.clone()));

    let Some((subj_id, sess_state, sess_expired)) = st
        .sessions
        .get(&uid)
        .map(|s| (s.subject_id.clone(), s.state.clone(), s.expired))
    else {
        write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
        return true;
    };
    if let Err((code, err, msg)) = check_write_gate_and_role(st, token, &subj_id) {
        write_json(
            stream,
            code,
            &serde_json::json!({ "error": err, "message": msg }),
        );
        return true;
    }
    if let Some(ref conflict_body) = st.faults.put_409_override {
        write_json(stream, 409, conflict_body);
        return true;
    }
    if sess_state != "open" || sess_expired {
        write_json(
            stream,
            409,
            &serde_json::json!({ "error": "SESSION_CLOSED" }),
        );
        return true;
    }
    if idem_key.is_empty() {
        write_json(
            stream,
            400,
            &serde_json::json!({ "error": "INVALID_REQUEST", "reason": "idempotency-key" }),
        );
        return true;
    }

    let parts: Vec<&str> = handle.split('.').collect();
    if parts.len() != 4 {
        write_json(
            stream,
            400,
            &serde_json::json!({ "error": "INVALID_REQUEST" }),
        );
        return true;
    }
    let kind = parts[0];
    let pos: u64 = parts[1].parse().unwrap_or(0);
    let expected_sha = parts[2];
    let expected_len: usize = parts[3].parse().unwrap_or(0);

    // Check idempotent repetition by the exact same `Idempotency-Key` (matches real `chunks.ts` `readBack`).
    let existing_claim = st
        .sessions
        .get(&uid)
        .and_then(|s| s.put_claims.get(&idem_key).cloned());
    if let Some((claimed_handle, _)) = existing_claim {
        if claimed_handle != handle {
            write_json(
                stream,
                409,
                &serde_json::json!({ "error": "IDEMPOTENCY_CONFLICT" }),
            );
            return true;
        }
        if st.faults.keep_put_pending_forever {
            let retry_after = st
                .faults
                .put_retry_after_header
                .clone()
                .unwrap_or_else(|| "0".to_string());
            write_json_with_headers(
                stream,
                202,
                &serde_json::json!({ "upload_id": uid, "status": "pending" }),
                &[("Retry-After", retry_after)],
            );
            return true;
        }
        // Settle pending claim into live storage on same-key PUT repetition!
        if kind == "c" {
            let chunk_entry = st.sessions.get_mut(&uid).and_then(|sess| {
                sess.pending_chunk_occs.remove(&pos);
                sess.chunks.get(&pos).cloned()
            });
            if let Some((bytes, ver)) = chunk_entry {
                st.content_store
                    .insert((subj_id, expected_sha.to_string()), (bytes, ver));
            }
        } else if kind == "p"
            && let Some(sess) = st.sessions.get_mut(&uid)
        {
            sess.pending_page_nos.remove(&pos);
        }
        write_json(
            stream,
            200,
            &serde_json::json!({
                "upload_id": uid,
                "status": "confirmed",
                "pinned": kind == "c",
            }),
        );
        return true;
    }

    // Refuse a brand-new key if this object is already in-flight!
    let already_pending = st.sessions.get(&uid).is_some_and(|s| {
        if kind == "c" {
            s.pending_chunk_occs.contains(&pos)
        } else {
            s.pending_page_nos.contains(&pos)
        }
    });
    if already_pending {
        write_json(
            stream,
            409,
            &serde_json::json!({ "error": "IDEMPOTENCY_CONFLICT", "reason": "in_flight" }),
        );
        return true;
    }

    if body.len() != expected_len || sha256_hex(body) != expected_sha {
        write_json(
            stream,
            422,
            &serde_json::json!({ "error": "INTEGRITY_MISMATCH", "message": "PUT digest mismatch" }),
        );
        return true;
    }

    st.next_phys_seq += 1;
    let phys_seq = st.next_phys_seq;
    let generation = st.sessions.get(&uid).map(|s| s.generation).unwrap_or(1);
    let ver = format!("{generation}.{phys_seq}");

    let stay_pending =
        st.faults.return_202_pending_once_on_put || st.faults.keep_put_pending_forever;
    if st.faults.return_202_pending_once_on_put && !st.faults.keep_put_pending_forever {
        st.faults.return_202_pending_once_on_put = false;
    }

    let is_chunk = kind == "c";
    let is_page = kind == "p";
    let expected_sha = expected_sha.to_string();

    if is_chunk {
        if let Some(sess) = st.sessions.get_mut(&uid) {
            sess.chunks.insert(pos, (body.to_vec(), ver.clone()));
            sess.put_claims.insert(idem_key, (handle, 0));
            if stay_pending {
                sess.pending_chunk_occs.insert(pos);
            } else {
                st.content_store
                    .insert((subj_id, expected_sha), (body.to_vec(), ver));
            }
        }
    } else if is_page && let Some(sess) = st.sessions.get_mut(&uid) {
        sess.pages.insert(pos, body.to_vec());
        sess.put_claims.insert(idem_key, (handle, 0));
        if stay_pending {
            sess.pending_page_nos.insert(pos);
        }
    }

    if stay_pending {
        let retry_after = st
            .faults
            .put_retry_after_header
            .clone()
            .unwrap_or_else(|| "0".to_string());
        write_json_with_headers(
            stream,
            202,
            &serde_json::json!({ "upload_id": uid, "status": "pending" }),
            &[("Retry-After", retry_after)],
        );
        return true;
    }
    if st.faults.drop_first_put_after_store {
        st.faults.drop_first_put_after_store = false;
        return false;
    }
    write_json(
        stream,
        200,
        &serde_json::json!({ "upload_id": uid, "status": "confirmed", "pinned": is_chunk }),
    );
    true
}

fn handle_post_commit<S: Write>(
    stream: &mut S,
    st: &mut ServerState,
    token: &str,
    body: &[u8],
) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        write_json(
            stream,
            400,
            &serde_json::json!({ "error": "INVALID_REQUEST" }),
        );
        return true;
    };
    let op = val["op"].as_str().unwrap_or("");
    if let Some(ref conflict_body) = st.faults.commit_409_override
        && matches!(op, "stage" | "seal" | "publish")
    {
        write_json(stream, 409, conflict_body);
        return true;
    }
    match op {
        "stage" => {
            if st.faults.fail_stage_503_once {
                st.faults.fail_stage_503_once = false;
                write_json_with_headers(
                    stream,
                    503,
                    &serde_json::json!({ "error": "CAPACITY_BUSY", "scope": "receipts" }),
                    &[("Retry-After", "0".to_string())],
                );
                return true;
            }
            let uid = val["upload_id"].as_str().unwrap_or("").to_string();
            let Some((subj_id, sess_state, sess_expired)) = st
                .sessions
                .get(&uid)
                .map(|s| (s.subject_id.clone(), s.state.clone(), s.expired))
            else {
                write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
                return true;
            };
            if let Err((code, err, msg)) = check_write_gate_and_role(st, token, &subj_id) {
                write_json(
                    stream,
                    code,
                    &serde_json::json!({ "error": err, "message": msg }),
                );
                return true;
            }
            if sess_state != "open" || sess_expired {
                write_json(
                    stream,
                    409,
                    &serde_json::json!({ "error": "SESSION_CLOSED" }),
                );
                return true;
            }
            let first_p: u64 = val["first_cursor"][0]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let first_r: u64 = val["first_cursor"][1]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let end_p: u64 = val["end_cursor"][0]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let end_r: u64 = val["end_cursor"][1]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let tamper_digest = st.faults.tamper_stage_digest_once;
            if tamper_digest {
                st.faults.tamper_stage_digest_once = false;
            }
            let drop_after = st.faults.drop_first_stage_after_commit;
            if drop_after {
                st.faults.drop_first_stage_after_commit = false;
            }

            let sess = st.sessions.get_mut(&uid).expect("sess");
            if let Some(&(rec_end, ref rec_digest)) = sess.stage_receipts.get(&[first_p, first_r]) {
                write_json(
                    stream,
                    200,
                    &serde_json::json!({
                        "upload_id": uid,
                        "profile_id": sess.profile_id,
                        "profile_revision": sess.profile_revision,
                        "next_cursor": [rec_end[0].to_string(), rec_end[1].to_string()],
                        "stage_digest": rec_digest,
                    }),
                );
                return true;
            }
            let mut prev_raw = [0u8; 32];
            let mut batch_raw = [0u8; 32];
            let _ = hex::decode_to_slice(&sess.stage_digest, &mut prev_raw);
            let _ =
                hex::decode_to_slice(val["batch_digest"].as_str().unwrap_or(""), &mut batch_raw);
            sess.stage_digest = hex::encode(
                libra::command::cloud::managed_snapshot::stage_chain_next(&prev_raw, &batch_raw),
            );
            sess.staged_cursor = [end_p, end_r];
            sess.stage_receipts.insert(
                [first_p, first_r],
                ([end_p, end_r], sess.stage_digest.clone()),
            );
            // Mark staged chunk occurrences from the staged page rows (matches real backend pin->staged transition).
            if let Some(page_bytes) = sess.pages.get(&first_p).cloned()
                && let Ok(parsed_page) = parse_canonical_manifest_page(&page_bytes, first_p)
            {
                let rows_end = if end_p == first_p + 1 && end_r == 0 {
                    parsed_page.rows.len()
                } else {
                    (end_r as usize).min(parsed_page.rows.len())
                };
                for row in parsed_page
                    .rows
                    .iter()
                    .take(rows_end)
                    .skip(first_r as usize)
                {
                    if let libra::command::cloud::managed_snapshot::ManifestRow::Block {
                        occurrence,
                        ..
                    } = row
                    {
                        sess.staged_chunk_occs.insert(*occurrence);
                    }
                }
            }
            if drop_after {
                return false;
            }
            let reported_digest = if tamper_digest {
                "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".to_string()
            } else {
                sess.stage_digest.clone()
            };
            write_json(
                stream,
                200,
                &serde_json::json!({
                    "upload_id": uid,
                    "profile_id": sess.profile_id,
                    "profile_revision": sess.profile_revision,
                    "next_cursor": [end_p.to_string(), end_r.to_string()],
                    "stage_digest": reported_digest,
                }),
            );
            true
        }
        "seal" => {
            if st.faults.fail_seal_503_once {
                st.faults.fail_seal_503_once = false;
                write_json_with_headers(
                    stream,
                    503,
                    &serde_json::json!({ "error": "STORAGE_UNAVAILABLE" }),
                    &[("Retry-After", "0".to_string())],
                );
                return true;
            }
            let uid = val["upload_id"].as_str().unwrap_or("").to_string();
            let Some(subj_id) = st.sessions.get(&uid).map(|s| s.subject_id.clone()) else {
                write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
                return true;
            };
            if let Err((code, err, msg)) = check_write_gate_and_role(st, token, &subj_id) {
                write_json(
                    stream,
                    code,
                    &serde_json::json!({ "error": err, "message": msg }),
                );
                return true;
            }
            let sess = st.sessions.get_mut(&uid).expect("sess");
            if matches!(sess.state.as_str(), "sealed" | "published")
                && let Some(ref existing_seal) = sess.seal
            {
                let decl_matches = existing_seal["manifest_root"].as_str()
                    == val["manifest_root"].as_str()
                    && sess.stage_digest.as_str() == val["stage_digest"].as_str().unwrap_or("")
                    && existing_seal["page_count"].as_str() == val["page_count"].as_str()
                    && existing_seal["occurrence_count"].as_str()
                        == val["occurrence_count"].as_str()
                    && existing_seal["logical_bytes"].as_str() == val["logical_bytes"].as_str();
                if !decl_matches {
                    write_json(
                        stream,
                        409,
                        &serde_json::json!({ "error": "IDEMPOTENCY_CONFLICT" }),
                    );
                    return true;
                }
                write_json(
                    stream,
                    200,
                    &serde_json::json!({
                        "upload_id": uid,
                        "profile_id": sess.profile_id,
                        "profile_revision": sess.profile_revision,
                        "seal": existing_seal,
                    }),
                );
                return true;
            }
            if sess.state != "open" || sess.expired {
                write_json(
                    stream,
                    409,
                    &serde_json::json!({ "error": "SESSION_CLOSED" }),
                );
                return true;
            }
            let mut map = object_map_start();
            for (&occ, (bytes, ver)) in &sess.chunks {
                let mut raw = [0u8; 32];
                let sha = sha256_hex(bytes);
                let _ = hex::decode_to_slice(&sha, &mut raw);
                map = object_map_next(&map, occ, &raw, bytes.len() as u64, ver);
            }
            let manifest_root = val["manifest_root"].as_str().unwrap_or("").to_string();
            let seal_id = format!(
                "seal-{}",
                sha256_hex(format!("{uid}:{manifest_root}").as_bytes())
            );
            let seal = serde_json::json!({
                "seal_id": seal_id,
                "protocol_version": "libra-managed-repository-v1",
                "frozen_doc_sha256": TEST_FROZEN_DOC_SHA256,
                "profile_id": sess.profile_id,
                "profile_revision": sess.profile_revision,
                "profile_digest": TEST_PROFILE_DIGEST,
                "subject_id": sess.subject_id,
                "repository_id": sess.repository_id,
                "incarnation": sess.incarnation.to_string(),
                "generation": sess.generation.to_string(),
                "capture_class": "managed",
                "manifest_root": manifest_root,
                "page_count": val["page_count"].as_str().unwrap_or("1"),
                "logical_bytes": val["logical_bytes"].as_str().unwrap_or("0"),
                "occurrence_count": val["occurrence_count"].as_str().unwrap_or("0"),
                "object_map_digest": hex::encode(map),
            });
            sess.state = "sealed".to_string();
            sess.seal = Some(seal.clone());
            write_json(
                stream,
                200,
                &serde_json::json!({
                    "upload_id": uid,
                    "profile_id": sess.profile_id,
                    "profile_revision": sess.profile_revision,
                    "seal": seal,
                }),
            );
            true
        }
        "publish" => {
            let uid = val["upload_id"].as_str().unwrap_or("").to_string();
            let Some(sess_clone) = st.sessions.get(&uid).cloned() else {
                write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
                return true;
            };
            if let Some(ref existing) = sess_clone.publish_result {
                write_json(stream, 200, existing);
                return true;
            }
            if let Err((code, err, msg)) =
                check_write_gate_and_role(st, token, &sess_clone.subject_id)
            {
                write_json(
                    stream,
                    code,
                    &serde_json::json!({ "error": err, "message": msg }),
                );
                return true;
            }
            if sess_clone.state != "sealed" || sess_clone.expired {
                write_json(
                    stream,
                    409,
                    &serde_json::json!({ "error": "SESSION_CLOSED" }),
                );
                return true;
            }
            let req_base_gen = val["base_generation"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok());
            let repo_current_gen = st
                .repos
                .get(&sess_clone.repository_id)
                .and_then(|r| r.current_generation);
            if req_base_gen != sess_clone.base_generation
                || repo_current_gen != sess_clone.base_generation
            {
                write_json(
                    stream,
                    409,
                    &serde_json::json!({ "error": "BASE_CHANGED", "message": "base_generation mismatch" }),
                );
                return true;
            }
            let seal = sess_clone.seal.clone().expect("sealed");
            let stored_gen = StoredGeneration {
                generation: sess_clone.generation,
                profile_id: sess_clone.profile_id.clone(),
                profile_revision: sess_clone.profile_revision.clone(),
                manifest_root: seal["manifest_root"].as_str().unwrap_or("").to_string(),
                object_map_digest: seal["object_map_digest"].as_str().unwrap_or("").to_string(),
                seal_id: seal["seal_id"].as_str().unwrap_or("").to_string(),
                logical_bytes: seal["logical_bytes"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0),
                page_count: seal["page_count"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(1),
                occurrence_count: seal["occurrence_count"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0),
                pages: sess_clone.pages.clone(),
                chunks: sess_clone.chunks.clone(),
            };
            let stored_bytes: u64 = stored_gen
                .chunks
                .values()
                .map(|(b, _)| b.len() as u64)
                .sum::<u64>()
                + stored_gen
                    .pages
                    .values()
                    .map(|b| b.len() as u64)
                    .sum::<u64>();
            if let Some(subj) = st.subjects.get_mut(&sess_clone.subject_id) {
                subj.used_bytes += stored_bytes;
            }
            if let Some(repo) = st.repos.get_mut(&sess_clone.repository_id) {
                repo.current_generation = Some(stored_gen.generation);
                repo.generations.insert(stored_gen.generation, stored_gen);
            }
            let result = serde_json::json!({
                "upload_id": uid,
                "subject_id": sess_clone.subject_id,
                "repository_id": sess_clone.repository_id,
                "incarnation": sess_clone.incarnation.to_string(),
                "generation": sess_clone.generation.to_string(),
                "base_generation": sess_clone.base_generation.map(|g| g.to_string()),
                "manifest_root": seal["manifest_root"],
                "profile_id": sess_clone.profile_id,
                "profile_revision": sess_clone.profile_revision,
                "seal_id": seal["seal_id"],
                "seal": seal,
                "completed_at": "2026-11-28T12:00:00Z",
            });
            if let Some(sess) = st.sessions.get_mut(&uid) {
                sess.state = "published".to_string();
                sess.publish_result = Some(result.clone());
            }
            if st.faults.drop_first_publish_after_commit {
                st.faults.drop_first_publish_after_commit = false;
                // Close connection without writing response to simulate lost commit response!
                return false;
            }
            if st.faults.return_202_on_publish {
                st.faults.return_202_on_publish = false;
                write_json(
                    stream,
                    202,
                    &serde_json::json!({
                        "status": "pending",
                        "upload_id": uid,
                    }),
                );
                return true;
            }
            let mut out_result = result;
            if let Some(patch) = st.faults.tamper_publish_result_override.take()
                && let (Some(base_obj), Some(patch_obj)) =
                    (out_result.as_object_mut(), patch.as_object())
            {
                for (k, v) in patch_obj {
                    if k == "seal"
                        && let (Some(base_seal), Some(patch_seal)) = (
                            base_obj.get_mut("seal").and_then(|s| s.as_object_mut()),
                            v.as_object(),
                        )
                    {
                        for (sk, sv) in patch_seal {
                            base_seal.insert(sk.clone(), sv.clone());
                        }
                    } else {
                        base_obj.insert(k.clone(), v.clone());
                    }
                }
            }
            write_json(stream, 200, &out_result);
            true
        }
        "result" => {
            let handle = val["result_handle"].as_str().unwrap_or("");
            if let Some(sess) = st
                .sessions
                .values()
                .find(|s| s.result_handle == handle || s.upload_id == handle)
                && let Some(ref res) = sess.publish_result
            {
                write_json(stream, 200, res);
            } else {
                write_json(
                    stream,
                    410,
                    &serde_json::json!({ "error": "RESULT_EXPIRED" }),
                );
            }
            true
        }
        _ => {
            write_json(
                stream,
                400,
                &serde_json::json!({ "error": "INVALID_REQUEST" }),
            );
            true
        }
    }
}

fn handle_post_restore<S: Write>(
    stream: &mut S,
    state: &Arc<Mutex<ServerState>>,
    token: &str,
    body: &[u8],
) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        write_json(
            stream,
            400,
            &serde_json::json!({ "error": "INVALID_REQUEST" }),
        );
        return true;
    };
    let op = val["op"].as_str().unwrap_or("");
    let mut st = state.lock().expect("lock state");
    match op {
        "acquire" => {
            let sid = val["subject_id"].as_str().unwrap_or("");
            let rid = val["repository_id"].as_str().unwrap_or("");
            let inc: u64 = val["incarnation"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let Some(subj) = st.subjects.get(sid) else {
                write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
                return true;
            };
            if !subj.members.contains_key(token) {
                write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
                return true;
            }
            let Some(repo) = st.repos.get(rid) else {
                write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
                return true;
            };
            if repo.subject_id != sid || repo.incarnation != inc || repo.state != "active" {
                write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
                return true;
            }
            let Some(gen_no) = repo.current_generation else {
                write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
                return true;
            };
            let stored_gen = repo.generations.get(&gen_no).expect("gen exists").clone();
            st.restore_acquire_count += 1;
            let is_reacquire = st.restore_acquire_count > 1;
            let effective_gen = if is_reacquire && st.faults.bump_generation_on_reacquire {
                gen_no + 1
            } else {
                gen_no
            };
            let now = chrono::Utc::now();
            let lease_ttl = st.faults.initial_lease_ttl_secs.unwrap_or(900);
            let abs_ttl = st
                .faults
                .lease_absolute_deadline_secs
                .unwrap_or(14400)
                .max(lease_ttl);
            let expires_at = (now + chrono::Duration::seconds(lease_ttl))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            let absolute_deadline = (now + chrono::Duration::seconds(abs_ttl))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

            let lease_id = format!("lease-{}", uuid::Uuid::new_v4().hyphenated());
            st.restore_ops_log
                .push(("acquire".to_string(), lease_id.clone()));
            st.leases.insert(
                lease_id.clone(),
                LeaseState {
                    lease_id: lease_id.clone(),
                    token: token.to_string(),
                    subject_id: sid.to_string(),
                    repository_id: rid.to_string(),
                    incarnation: inc,
                    generation: effective_gen,
                    released: false,
                    expired: false,
                    expires_at: expires_at.clone(),
                    absolute_deadline: absolute_deadline.clone(),
                    renew_count: 0,
                },
            );
            let manifest_root = if st.faults.tamper_seal_manifest_root {
                "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".to_string()
            } else {
                stored_gen.manifest_root.clone()
            };
            let mut seal_obj = serde_json::json!({
                "seal_id": stored_gen.seal_id,
                "protocol_version": "libra-managed-repository-v1",
                "frozen_doc_sha256": TEST_FROZEN_DOC_SHA256,
                "profile_id": stored_gen.profile_id,
                "profile_revision": stored_gen.profile_revision,
                "profile_digest": TEST_PROFILE_DIGEST,
                "subject_id": sid,
                "repository_id": rid,
                "incarnation": inc.to_string(),
                "generation": effective_gen.to_string(),
                "capture_class": "managed",
                "manifest_root": manifest_root,
                "page_count": stored_gen.page_count.to_string(),
                "logical_bytes": stored_gen.logical_bytes.to_string(),
                "occurrence_count": stored_gen.occurrence_count.to_string(),
                "object_map_digest": stored_gen.object_map_digest,
            });
            if !is_reacquire
                && let Some((ref field, ref bad_val)) = st.faults.tamper_acquire_seal_field
            {
                seal_obj[field] = serde_json::Value::String(bad_val.clone());
            }
            if is_reacquire
                && let Some((ref field, ref bad_val)) = st.faults.tamper_reacquire_seal_field
            {
                seal_obj[field] = serde_json::Value::String(bad_val.clone());
            }
            let resp_subject_id = if is_reacquire
                && let Some(ref fake_subj) = st.faults.tamper_reacquire_identity_subject
            {
                fake_subj.as_str()
            } else {
                sid
            };
            write_json(
                stream,
                200,
                &serde_json::json!({
                    "lease_id": lease_id,
                    "subject_id": resp_subject_id,
                    "repository_id": rid,
                    "incarnation": inc.to_string(),
                    "generation": effective_gen.to_string(),
                    "state": "active",
                    "expires_at": expires_at,
                    "absolute_deadline": absolute_deadline,
                    "renew_count": "0",
                    "seal": seal_obj,
                }),
            );
            true
        }
        "renew" => {
            let lid = val["lease_id"].as_str().unwrap_or("").to_string();
            st.restore_renew_count += 1;
            st.restore_ops_log.push(("renew".to_string(), lid.clone()));
            let max_renewals = st.faults.max_lease_renewals.unwrap_or(15);
            let fail_limit = st.faults.fail_renew_with_lease_limit;
            let fail_expired = st.faults.fail_renew_with_lease_expired;
            let renew_ttl = st.faults.renew_lease_ttl_secs.unwrap_or(900);
            let downgrade_exp = st.faults.downgrade_renew_expires_at;
            let tamper_seal = st.faults.tamper_renew_seal.clone();

            let Some(lease) = st.leases.get_mut(&lid) else {
                write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
                return true;
            };
            if lease.token != token || lease.released || lease.expired {
                write_json(
                    stream,
                    410,
                    &serde_json::json!({ "error": "LEASE_EXPIRED" }),
                );
                return true;
            }
            if fail_expired {
                lease.expired = true;
                write_json(
                    stream,
                    410,
                    &serde_json::json!({ "error": "LEASE_EXPIRED" }),
                );
                return true;
            }
            if fail_limit || lease.renew_count >= max_renewals {
                write_json(stream, 409, &serde_json::json!({ "error": "LEASE_LIMIT" }));
                return true;
            }
            let old_exp = chrono::DateTime::parse_from_rfc3339(&lease.expires_at)
                .map(|dt| dt.with_timezone(&chrono::Utc))
                .unwrap_or_else(|_| chrono::Utc::now());
            let abs_dt = chrono::DateTime::parse_from_rfc3339(&lease.absolute_deadline)
                .map(|dt| dt.with_timezone(&chrono::Utc))
                .unwrap_or_else(|_| chrono::Utc::now() + chrono::Duration::seconds(14400));
            let new_exp = if downgrade_exp {
                old_exp - chrono::Duration::seconds(60)
            } else {
                let candidate =
                    (chrono::Utc::now() + chrono::Duration::seconds(renew_ttl)).min(abs_dt);
                old_exp.max(candidate)
            };
            lease.expires_at = new_exp.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            lease.renew_count += 1;
            let mut resp = serde_json::json!({
                "lease_id": lease.lease_id,
                "subject_id": lease.subject_id,
                "repository_id": lease.repository_id,
                "incarnation": lease.incarnation.to_string(),
                "generation": lease.generation.to_string(),
                "state": "active",
                "expires_at": lease.expires_at,
                "absolute_deadline": lease.absolute_deadline,
                "renew_count": lease.renew_count.to_string(),
            });
            if let Some(seal_val) = tamper_seal {
                resp["seal"] = seal_val;
            }
            write_json(stream, 200, &resp);
            true
        }
        "release" => {
            let lid = val["lease_id"].as_str().unwrap_or("").to_string();
            st.restore_ops_log
                .push(("release".to_string(), lid.clone()));
            if let Some(delay_ms) = st.faults.drop_first_release_after_delay_ms.take() {
                st.restore_ops_log
                    .push(("release_delayed_drop".to_string(), lid));
                drop(st);
                thread::sleep(std::time::Duration::from_millis(delay_ms));
                return false;
            }
            if st.faults.fail_release_503_attempts > 0 {
                st.faults.fail_release_503_attempts -= 1;
                write_json(
                    stream,
                    503,
                    &serde_json::json!({ "error": "STORAGE_UNAVAILABLE" }),
                );
                return true;
            }
            if let Some(lease) = st.leases.get_mut(&lid) {
                lease.released = true;
                write_json(
                    stream,
                    200,
                    &serde_json::json!({
                        "lease_id": lease.lease_id,
                        "subject_id": lease.subject_id,
                        "repository_id": lease.repository_id,
                        "incarnation": lease.incarnation.to_string(),
                        "generation": lease.generation.to_string(),
                        "state": "released",
                        "expires_at": lease.expires_at,
                        "absolute_deadline": lease.absolute_deadline,
                        "renew_count": lease.renew_count.to_string(),
                    }),
                );
            } else {
                write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
            }
            true
        }
        _ => {
            write_json(
                stream,
                400,
                &serde_json::json!({ "error": "INVALID_REQUEST" }),
            );
            true
        }
    }
}

enum RestoreGetAction {
    JsonError(u16, serde_json::Value),
    Full200 {
        data: Vec<u8>,
        obj_ver: String,
    },
    HalfStreamDrop200 {
        data: Vec<u8>,
        trunc: usize,
        obj_ver: String,
    },
    Unsolicited206 {
        data: Vec<u8>,
        total: usize,
        obj_ver: String,
    },
    Range206 {
        slice: Vec<u8>,
        content_range: Option<String>,
        obj_ver: String,
    },
    RangeHalfStreamDrop206 {
        slice: Vec<u8>,
        trunc: usize,
        content_range: Option<String>,
        obj_ver: String,
    },
    OversizedChunkedStream {
        target_bytes: usize,
        obj_ver: String,
        track_page_written: bool,
    },
    OversizedContentLengthHeader {
        declared_len: usize,
        obj_ver: String,
    },
    Stalled200 {
        data: Vec<u8>,
        prefix_bytes: usize,
        delay_ms: u64,
        obj_ver: String,
    },
}

fn handle_get_restore<S: Write>(
    stream: &mut S,
    state: &Arc<Mutex<ServerState>>,
    token: &str,
    params: &BTreeMap<String, String>,
    headers: &BTreeMap<String, String>,
) -> bool {
    let action = {
        let mut st = state.lock().expect("lock state");
        let lid = params.get("lease_id").cloned().unwrap_or_default();
        let Some(lease) = st.leases.get(&lid).cloned() else {
            return {
                drop(st);
                write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
                true
            };
        };
        if lease.token != token || lease.released || lease.expired {
            RestoreGetAction::JsonError(410, serde_json::json!({ "error": "LEASE_EXPIRED" }))
        } else if st.faults.expire_first_lease_read_once {
            st.faults.expire_first_lease_read_once = false;
            if let Some(l) = st.leases.get_mut(&lid) {
                l.expired = true;
            }
            RestoreGetAction::JsonError(410, serde_json::json!({ "error": "LEASE_EXPIRED" }))
        } else {
            let lookup: Result<(Vec<u8>, String, bool), (u16, serde_json::Value)> =
                if let Some(repo) = st.repos.get(&lease.repository_id)
                    && let Some(stored_gen) = repo.generations.get(&lease.generation)
                {
                    if let Some(pno_s) = params.get("page") {
                        let pno: u64 = pno_s.parse().unwrap_or(u64::MAX);
                        if let Some(bytes) = stored_gen.pages.get(&pno) {
                            Ok((
                                bytes.clone(),
                                format!("{}.p{pno}", stored_gen.generation),
                                true,
                            ))
                        } else {
                            Err((404, serde_json::json!({ "error": "NOT_FOUND" })))
                        }
                    } else if let Some(occ_s) = params.get("occurrence") {
                        let occ: u64 = occ_s.parse().unwrap_or(u64::MAX);
                        if let Some((bytes, ver)) = stored_gen.chunks.get(&occ) {
                            let mut out = bytes.clone();
                            if st.faults.corrupt_chunk_occurrence == Some(occ) && !out.is_empty() {
                                out[0] ^= 0xff;
                            }
                            Ok((out, ver.clone(), false))
                        } else {
                            Err((404, serde_json::json!({ "error": "NOT_FOUND" })))
                        }
                    } else {
                        Err((400, serde_json::json!({ "error": "INVALID_REQUEST" })))
                    }
                } else {
                    Err((404, serde_json::json!({ "error": "NOT_FOUND" })))
                };

            match lookup {
                Err((status, val)) => RestoreGetAction::JsonError(status, val),
                Ok((data, obj_ver, is_page)) => {
                    let total = data.len();
                    if let Some(range_hdr) = headers.get("range") {
                        st.restore_range_headers.push(range_hdr.clone());
                        if st.faults.return_200_on_range_resume {
                            RestoreGetAction::Full200 { data, obj_ver }
                        } else if let Some(spec) = range_hdr.strip_prefix("bytes=")
                            && let Some((s, e)) = spec.split_once('-')
                            && let (Ok(start), Ok(end)) = (s.parse::<usize>(), e.parse::<usize>())
                        {
                            if start > end || end >= total {
                                RestoreGetAction::JsonError(
                                    416,
                                    serde_json::json!({ "error": "RANGE_INVALID" }),
                                )
                            } else {
                                let slice = data[start..=end].to_vec();
                                let eff_ver = st
                                    .faults
                                    .override_range_object_version
                                    .clone()
                                    .unwrap_or(obj_ver);
                                let cr = if st.faults.omit_range_content_range {
                                    None
                                } else {
                                    Some(
                                        st.faults
                                            .override_range_content_range
                                            .clone()
                                            .unwrap_or_else(|| {
                                                format!("bytes {start}-{end}/{total}")
                                            }),
                                    )
                                };
                                if let Some(trunc) = st.faults.truncate_first_range_get_bytes.take()
                                    && trunc < slice.len()
                                {
                                    RestoreGetAction::RangeHalfStreamDrop206 {
                                        slice,
                                        trunc,
                                        content_range: cr,
                                        obj_ver: eff_ver,
                                    }
                                } else {
                                    RestoreGetAction::Range206 {
                                        slice,
                                        content_range: cr,
                                        obj_ver: eff_ver,
                                    }
                                }
                            }
                        } else {
                            RestoreGetAction::JsonError(
                                416,
                                serde_json::json!({ "error": "RANGE_INVALID" }),
                            )
                        }
                    } else if is_page
                        && let Some(declared_len) =
                            st.faults.stream_oversized_page_with_content_length
                    {
                        RestoreGetAction::OversizedContentLengthHeader {
                            declared_len,
                            obj_ver,
                        }
                    } else if is_page
                        && let Some(target_bytes) = st.faults.stream_oversized_chunked_page_bytes
                    {
                        RestoreGetAction::OversizedChunkedStream {
                            target_bytes,
                            obj_ver,
                            track_page_written: true,
                        }
                    } else if !is_page
                        && let Some(extra) = st.faults.stream_oversized_chunked_occurrence_extra
                    {
                        RestoreGetAction::OversizedChunkedStream {
                            target_bytes: total + extra,
                            obj_ver,
                            track_page_written: false,
                        }
                    } else if !is_page && st.faults.unsolicited_206_on_full_get && total > 1 {
                        let trunc = (total / 2).max(1);
                        RestoreGetAction::Unsolicited206 {
                            data: data[..trunc].to_vec(),
                            total,
                            obj_ver,
                        }
                    } else if !is_page
                        && let Some((prefix_bytes, delay_ms)) =
                            st.faults.stall_chunk_get_after_bytes
                    {
                        RestoreGetAction::Stalled200 {
                            data,
                            prefix_bytes: prefix_bytes.min(total),
                            delay_ms,
                            obj_ver,
                        }
                    } else if !is_page
                        && let Some(trunc) = st.faults.truncate_first_chunk_get_bytes.take()
                        && trunc < total
                    {
                        RestoreGetAction::HalfStreamDrop200 {
                            data,
                            trunc,
                            obj_ver,
                        }
                    } else {
                        RestoreGetAction::Full200 { data, obj_ver }
                    }
                }
            }
        }
    };

    match action {
        RestoreGetAction::JsonError(status, val) => {
            write_json(stream, status, &val);
            true
        }
        RestoreGetAction::Full200 { data, obj_ver } => {
            write_http_response(
                stream,
                200,
                "OK",
                &[
                    ("Content-Type", "application/octet-stream".to_string()),
                    ("Libra-Object-Version", obj_ver),
                    ("Libra-Read-Id", format!("read-{}", uuid::Uuid::new_v4())),
                ],
                &data,
            );
            true
        }
        RestoreGetAction::HalfStreamDrop200 {
            data,
            trunc,
            obj_ver,
        } => {
            // Genuine HTTP 200 OK mid-stream disconnect: declare full Content-Length,
            // write and flush only the first `trunc` bytes, then close the TLS connection.
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Type: application/octet-stream\r\nLibra-Object-Version: {obj_ver}\r\nLibra-Read-Id: read-{}\r\n\r\n",
                data.len(),
                uuid::Uuid::new_v4()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&data[..trunc]);
            let _ = stream.flush();
            false
        }
        RestoreGetAction::Unsolicited206 {
            data,
            total,
            obj_ver,
        } => {
            write_http_response(
                stream,
                206,
                "Partial Content",
                &[
                    ("Content-Type", "application/octet-stream".to_string()),
                    ("Libra-Object-Version", obj_ver),
                    ("Libra-Read-Id", format!("read-{}", uuid::Uuid::new_v4())),
                    (
                        "Content-Range",
                        format!("bytes 0-{}/{total}", data.len().saturating_sub(1)),
                    ),
                ],
                &data,
            );
            true
        }
        RestoreGetAction::Range206 {
            slice,
            content_range,
            obj_ver,
        } => {
            let mut hdrs = vec![
                ("Content-Type", "application/octet-stream".to_string()),
                ("Libra-Object-Version", obj_ver),
                ("Libra-Read-Id", format!("read-{}", uuid::Uuid::new_v4())),
            ];
            if let Some(cr) = content_range {
                hdrs.push(("Content-Range", cr));
            }
            write_http_response(stream, 206, "Partial Content", &hdrs, &slice);
            true
        }
        RestoreGetAction::RangeHalfStreamDrop206 {
            slice,
            trunc,
            content_range,
            obj_ver,
        } => {
            let mut header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Type: application/octet-stream\r\nLibra-Object-Version: {obj_ver}\r\nLibra-Read-Id: read-{}\r\n",
                slice.len(),
                uuid::Uuid::new_v4()
            );
            if let Some(cr) = content_range {
                header.push_str(&format!("Content-Range: {cr}\r\n"));
            }
            header.push_str("\r\n");
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&slice[..trunc]);
            let _ = stream.flush();
            false
        }
        RestoreGetAction::OversizedContentLengthHeader {
            declared_len,
            obj_ver,
        } => {
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {declared_len}\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Type: application/octet-stream\r\nLibra-Object-Version: {obj_ver}\r\nLibra-Read-Id: read-{}\r\n\r\n",
                uuid::Uuid::new_v4()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.flush();
            false
        }
        RestoreGetAction::OversizedChunkedStream {
            target_bytes,
            obj_ver,
            track_page_written,
        } => {
            let header = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Type: application/octet-stream\r\nLibra-Object-Version: {obj_ver}\r\nLibra-Read-Id: read-{}\r\n\r\n",
                uuid::Uuid::new_v4()
            );
            let mut sent = 0usize;
            if stream.write_all(header.as_bytes()).is_ok() {
                let chunk_buf = vec![b'x'; 64 * 1024];
                while sent < target_bytes {
                    let take = (target_bytes - sent).min(chunk_buf.len());
                    let prefix = format!("{take:x}\r\n");
                    if stream.write_all(prefix.as_bytes()).is_err()
                        || stream.write_all(&chunk_buf[..take]).is_err()
                        || stream.write_all(b"\r\n").is_err()
                        || stream.flush().is_err()
                    {
                        break;
                    }
                    sent += take;
                }
                if sent >= target_bytes {
                    let _ = stream.write_all(b"0\r\n\r\n");
                    let _ = stream.flush();
                }
            }
            if track_page_written && let Ok(mut guard) = state.lock() {
                guard.oversized_page_bytes_written = sent;
            }
            false
        }
        RestoreGetAction::Stalled200 {
            data,
            prefix_bytes,
            delay_ms,
            obj_ver,
        } => {
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Type: application/octet-stream\r\nLibra-Object-Version: {obj_ver}\r\nLibra-Read-Id: read-{}\r\n\r\n",
                data.len(),
                uuid::Uuid::new_v4()
            );
            let write_ok = stream.write_all(header.as_bytes()).is_ok()
                && (prefix_bytes == 0 || stream.write_all(&data[..prefix_bytes]).is_ok())
                && stream.flush().is_ok();
            if write_ok && let Ok(mut guard) = state.lock() {
                guard.stalled_chunk_prefix_flushed += 1;
            }
            if write_ok && delay_ms > 0 {
                thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            if write_ok {
                let _ = stream.write_all(&data[prefix_bytes..]);
                let _ = stream.flush();
            }
            false
        }
    }
}

fn handle_post_delete<S: Write>(
    stream: &mut S,
    st: &mut ServerState,
    token: &str,
    body: &[u8],
) -> bool {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        write_json(
            stream,
            400,
            &serde_json::json!({ "error": "INVALID_REQUEST" }),
        );
        return true;
    };
    let sid = val["subject_id"].as_str().unwrap_or("");
    let rid = val["repository_id"].as_str().unwrap_or("");
    let inc: u64 = val["incarnation"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let exp_epoch: u64 = val["expected_fencing_epoch"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(u64::MAX);
    let exp_gen: Option<u64> = val["expected_generation"]
        .as_str()
        .and_then(|s| s.parse().ok());
    let idem_key = val["idempotency_key"].as_str().unwrap_or("").to_string();

    let Some(subj) = st.subjects.get(sid) else {
        write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
        return true;
    };
    let Some(role) = subj.members.get(token) else {
        write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
        return true;
    };
    if role != "owner" {
        write_json(
            stream,
            403,
            &serde_json::json!({ "error": "ROLE_REQUIRED", "message": "owner role required to delete" }),
        );
        return true;
    }

    let req_digest = sha256_hex(format!("{sid}|{rid}|{inc}|{exp_epoch}|{exp_gen:?}").as_bytes());

    // Check idempotency key reuse across all repositories first.
    for repo in st.repos.values() {
        if let Some((stored_key, stored_digest, receipt)) = &repo.delete_receipt
            && stored_key == &idem_key
        {
            if stored_digest == &req_digest {
                write_json(stream, 202, receipt);
            } else {
                write_json(
                    stream,
                    409,
                    &serde_json::json!({
                        "error": "IDEMPOTENCY_CONFLICT",
                        "message": "idempotency_key was already used with different delete parameters"
                    }),
                );
            }
            return true;
        }
    }

    if st.faults.write_closed {
        write_json(stream, 503, &serde_json::json!({ "error": "WRITE_CLOSED" }));
        return true;
    }
    let Some(repo) = st.repos.get_mut(rid) else {
        write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
        return true;
    };
    if repo.subject_id != sid {
        write_json(stream, 404, &serde_json::json!({ "error": "NOT_FOUND" }));
        return true;
    }
    if repo.incarnation != inc {
        write_json(
            stream,
            409,
            &serde_json::json!({ "error": "INCARNATION_CHANGED", "message": "incarnation changed" }),
        );
        return true;
    }
    if repo.state != "active" {
        write_json(
            stream,
            409,
            &serde_json::json!({ "error": "RETIREMENT_PENDING", "message": "repository already deleting" }),
        );
        return true;
    }
    if repo.fencing_epoch != exp_epoch {
        write_json(
            stream,
            409,
            &serde_json::json!({ "error": "STALE_EPOCH", "message": "fencing epoch changed" }),
        );
        return true;
    }
    if repo.current_generation != exp_gen {
        write_json(
            stream,
            409,
            &serde_json::json!({ "error": "BASE_CHANGED", "message": "published generation changed" }),
        );
        return true;
    }

    let deleted_gen = repo.current_generation.take().map(|g| g.to_string());
    repo.state = "deleting".to_string();
    repo.fencing_epoch += 1;
    let receipt = serde_json::json!({
        "subject_id": sid,
        "repository_id": rid,
        "incarnation": repo.incarnation.to_string(),
        "fencing_epoch": repo.fencing_epoch.to_string(),
        "state": "deleting",
        "deleted_generation": deleted_gen,
        "accepted_at": "2026-11-28T12:00:00Z",
        "readback_until": "2026-12-05T12:00:00Z",
    });
    repo.delete_receipt = Some((idem_key, req_digest, receipt.clone()));

    if st.faults.drop_first_delete_after_accept {
        st.faults.drop_first_delete_after_accept = false;
        // Simulate lost 202 response so CLI retries with the exact same idempotency_key!
        return false;
    }
    write_json(stream, 202, &receipt);
    true
}
