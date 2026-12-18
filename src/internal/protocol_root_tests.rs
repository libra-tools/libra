//! Root-crate command-level tests extracted from `crates/libra-protocol` (`MEM16-04`).
//!
//! These tests exercise `crate::command::{clone, fetch, ls_remote, pull, push}`
//! end-to-end against local TCP / fake-SSH / `ext::` protocol servers and
//! therefore remain in the root `libra` crate while the protocol library lives
//! in `crates/libra-protocol`.

pub(crate) mod git_client {
    use std::{io::Error as IoError, time::Duration};

    use bytes::Bytes;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
    use url::Url;

    use crate::{
        git_protocol::{PktLineError, pkt_frame_payload_len},
        internal::protocol::{ProtocolClient, git_client::GitClient},
    };

    struct Pkt13TcpFixture {
        listener: std::sync::Arc<tokio::net::TcpListener>,
        task: tokio::task::JoinHandle<Vec<u8>>,
        url: String,
    }
    impl Drop for Pkt13TcpFixture {
        fn drop(&mut self) {
            self.task.abort();
        }
    }
    impl Pkt13TcpFixture {
        async fn new(wire: Option<&[u8]>) -> Self {
            let listener =
                std::sync::Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
            let url = format!("git://{}/repo", listener.local_addr().unwrap());
            let acceptor = listener.clone();
            let wire = wire.map(<[u8]>::to_vec);
            let task = tokio::spawn(async move {
                tokio::time::timeout(Duration::from_secs(10), async move {
                    let (mut socket, _) = acceptor.accept().await.unwrap();
                    let mut header = [0; 4];
                    socket.read_exact(&mut header).await.unwrap();
                    let length = crate::git_protocol::decode_pkt_line_header(&header).unwrap();
                    assert!((4..=1024).contains(&length), "bounded service request");
                    let mut request = vec![0; pkt_frame_payload_len(length).unwrap()];
                    socket.read_exact(&mut request).await.unwrap();
                    if let Some(wire) = wire {
                        let allow_rejected_peer_close = |result: std::io::Result<()>| match result {
                            Ok(()) => {}
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    std::io::ErrorKind::ConnectionReset
                                        | std::io::ErrorKind::BrokenPipe
                                        | std::io::ErrorKind::NotConnected
                                ) => {}
                            Err(error) => panic!("fixture write failed: {error}"),
                        };
                        allow_rejected_peer_close(socket.write_all(&wire).await);
                        allow_rejected_peer_close(socket.shutdown().await);
                    }
                    request
                })
                .await
                .unwrap()
            });
            Self {
                listener,
                task,
                url,
            }
        }
        async fn verify(mut self, expected_service: &str) {
            let request = tokio::time::timeout(Duration::from_secs(12), &mut self.task)
                .await
                .expect("peer request")
                .unwrap();
            let expected = format!("{expected_service} /repo\0host=");
            assert!(
                String::from_utf8_lossy(&request).starts_with(&expected),
                "unexpected request: {:?}",
                String::from_utf8_lossy(&request)
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(20), self.listener.accept())
                    .await
                    .is_err(),
                "expected no second connection"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_header_git_frame_errors_end_to_end_net_002() {
        use clap::Parser;

        use crate::{
            command::{clone, fetch, ls_remote, pull, push},
            git_protocol::PktFrameError,
            internal::{branch::Branch, config::ConfigKv},
            utils::{
                error::StableErrorCode,
                output::OutputConfig,
                test::{ChangeDirGuard, ScopedEnvVar, setup_with_new_libra_in},
            },
        };
        let _storage = ScopedEnvVar::set("LIBRA_STORAGE_TYPE", "local");
        let cases = [
            (
                b"0001".as_slice(),
                PktLineError::InvalidFrameLength(PktFrameError::LengthBelowHeader),
            ),
            (
                b"0002",
                PktLineError::InvalidFrameLength(PktFrameError::LengthBelowHeader),
            ),
            (
                b"0003",
                PktLineError::InvalidFrameLength(PktFrameError::LengthBelowHeader),
            ),
            (b"", PktLineError::TruncatedHeader),
            (b"0", PktLineError::TruncatedHeader),
            (b"00", PktLineError::TruncatedHeader),
            (b"000", PktLineError::TruncatedHeader),
            (b"0005", PktLineError::TruncatedPayload),
            (
                b"0040PKT13_REMOTE_SECRET_8af32",
                PktLineError::TruncatedPayload,
            ),
            (b"ffffabc", PktLineError::TruncatedPayload),
            (
                b"SECRPKT13_REMOTE_SECRET_8af32",
                PktLineError::InvalidHexHeader,
            ),
            (b"+004", PktLineError::InvalidHexHeader),
            (b" 004", PktLineError::InvalidHexHeader),
            (b"\xff000", PktLineError::InvalidHeaderEncoding),
        ];
        let mut checked = 0;
        for (wire, reason) in cases {
            for command in ["ls-remote", "fetch", "clone", "pull", "push"] {
                let repo = tempfile::tempdir().unwrap();
                setup_with_new_libra_in(repo.path()).await;
                let _cwd = ChangeDirGuard::new(repo.path());
                let fixture = Pkt13TcpFixture::new(Some(wire)).await;
                ConfigKv::set("remote.origin.url", &fixture.url, false)
                    .await
                    .unwrap();
                let tracking = "refs/remotes/origin/main";
                let oid = "1111111111111111111111111111111111111111";
                if command == "push" {
                    Branch::update_branch(tracking, oid, Some("origin"))
                        .await
                        .unwrap();
                }
                let target = repo.path().join("clone-target");
                let output = OutputConfig::default();
                let error = tokio::time::timeout(Duration::from_secs(30), async {
                    match command {
                        "ls-remote" => ls_remote::execute_safe(
                            ls_remote::LsRemoteArgs::try_parse_from(["ls-remote", "origin"])
                                .unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        "fetch" => fetch::execute_safe(
                            fetch::FetchArgs::try_parse_from(["fetch", "origin"]).unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        "clone" => clone::execute_safe(
                            clone::CloneArgs::try_parse_from([
                                "clone",
                                fixture.url.as_str(),
                                target.to_str().unwrap(),
                            ])
                            .unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        "pull" => pull::execute_safe(
                            pull::PullArgs::try_parse_from(["pull", "--ff-only", "origin", "main"])
                                .unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        "push" => push::execute_safe(
                            push::PushArgs::try_parse_from(["push", "origin", ":refs/heads/main"])
                                .unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        _ => unreachable!(),
                    }
                })
                .await
                .expect("malformed TCP command must terminate");
                assert_eq!(
                    error.stable_code(),
                    StableErrorCode::NetworkProtocol,
                    "{command}: {error:?}"
                );
                assert_eq!(error.stable_code().as_str(), "LBR-NET-002");
                assert_eq!(error.stable_code().exit_code().as_i32(), 128);
                assert!(
                    error.message().contains(&reason.to_string()),
                    "{command}: {error:?}"
                );
                let hint = if command == "push" {
                    "check the remote Git service or proxy response and retry"
                } else {
                    "check that the remote serves Git data and that a proxy has not altered the response"
                };
                assert_eq!(
                    error
                        .hints()
                        .iter()
                        .map(|item| item.as_str())
                        .collect::<Vec<_>>(),
                    [hint],
                    "{command}: {error:?}"
                );
                for rendered in [
                    error.render(),
                    error.render_report(),
                    error.render_json().to_string(),
                ] {
                    for forbidden in ["PKT13_REMOTE_SECRET", "SECR", "+004", "�"] {
                        assert!(!rendered.contains(forbidden), "{command}: {rendered}");
                    }
                }
                fixture
                    .verify(if command == "push" {
                        "git-receive-pack"
                    } else {
                        "git-upload-pack"
                    })
                    .await;
                let actual = Branch::find_branch_result(tracking, Some("origin"))
                    .await
                    .unwrap();
                if command == "push" {
                    assert_eq!(actual.unwrap().commit.to_string(), oid);
                } else {
                    assert!(
                        actual.is_none(),
                        "failed discovery must not create a tracking ref"
                    );
                }
                checked += 1;
            }
        }
        assert_eq!(checked, 70);
    }

    pub(crate) async fn read_test_stream<R: AsyncRead + Unpin>(
        stream: &mut R,
        idle: Duration,
    ) -> Result<Bytes, IoError> {
        let client = GitClient::from_url(&Url::parse("git://fixture.invalid/repo").unwrap())
            .with_network_timeouts(Duration::from_secs(1), idle);
        libra_protocol::test_support::read_git_advertisement(&client, stream).await
    }

    pub(crate) async fn read_frame_fixture(mut input: &[u8]) -> Result<Bytes, IoError> {
        read_test_stream(&mut input, Duration::from_secs(1)).await
    }

    async fn assert_tcp_fetch_advertisement_error(input: &[u8], expected: PktLineError) {
        use crate::{
            command::{clone::CloneError, fetch::FetchError, pull::PullError},
            utils::error::{CliError, StableErrorCode},
        };

        // The object-fetch advertisement uses a second TCP connection and
        // returns the real reader error without discovery's string wrapper.
        // Exercise that public transport method before the command conversions.
        for command in ["fetch", "clone", "pull"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let input = input.to_vec();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut header = [0; 4];
                socket.read_exact(&mut header).await.unwrap();
                let len = usize::from_str_radix(std::str::from_utf8(&header).unwrap(), 16).unwrap();
                assert!((4..=1024).contains(&len));
                let mut request = vec![0; pkt_frame_payload_len(len as u32).unwrap()];
                socket.read_exact(&mut request).await.unwrap();
                socket.write_all(&input).await.unwrap();
                socket.shutdown().await.unwrap();
                request
            });
            struct AbortServer(tokio::task::JoinHandle<Vec<u8>>);
            impl Drop for AbortServer {
                fn drop(&mut self) {
                    self.0.abort();
                }
            }
            let mut server = AbortServer(server);
            let client =
                GitClient::from_url(&Url::parse(&format!("git://{address}/repo")).unwrap())
                    .with_network_timeouts(Duration::from_secs(1), Duration::from_secs(1));
            let source = tokio::time::timeout(
                Duration::from_secs(5),
                client.fetch_objects(&[], &[], &[], None),
            )
            .await
            .expect("TCP fetch advertisement bounded")
            .err()
            .expect("bad advertisement must fail before upload-pack request");
            let request = tokio::time::timeout(Duration::from_secs(5), &mut server.0)
                .await
                .expect("TCP fixture bounded")
                .expect("TCP fixture succeeded");
            assert_eq!(
                request.as_slice(),
                b"git-upload-pack /repo\0host=127.0.0.1\0"
            );
            assert_eq!(source.kind(), std::io::ErrorKind::InvalidData);
            assert_eq!(
                source
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<PktLineError>()),
                Some(&expected)
            );
            let source = FetchError::FetchObjects {
                remote: "fixture".to_string(),
                source,
            };
            let cli: CliError = match command {
                "fetch" => source.into(),
                "clone" => CloneError::FetchFailed { source }.into(),
                "pull" => PullError::Fetch(source).into(),
                _ => unreachable!(),
            };
            assert_eq!(cli.stable_code(), StableErrorCode::NetworkProtocol);
            assert_eq!(cli.stable_code().as_str(), "LBR-NET-002");
            assert_eq!(cli.stable_code().exit_code().as_i32(), 128);
            assert!(cli.message().contains(&expected.to_string()));
            assert_eq!(
                cli.hints().iter().map(|h| h.as_str()).collect::<Vec<_>>(),
                [
                    "check that the remote serves Git data and that a proxy has not altered the response"
                ]
            );
        }
    }

    #[tokio::test]
    async fn pkt_line_client_git_rejects_len_below_four() {
        for input in [b"0001", b"0002", b"0003"] {
            assert_typed_frame_error(
                read_frame_fixture(input).await.unwrap_err(),
                PktLineError::InvalidFrameLength(
                    crate::git_protocol::PktFrameError::LengthBelowHeader,
                ),
            );
            assert_tcp_fetch_advertisement_error(
                input,
                PktLineError::InvalidFrameLength(
                    crate::git_protocol::PktFrameError::LengthBelowHeader,
                ),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn pkt_line_client_git_flush_regression() {
        assert_eq!(
            read_frame_fixture(b"0000zzzz").await.unwrap(),
            b"0000".as_slice()
        );
    }

    #[tokio::test]
    async fn pkt_line_client_git_len4_regression() {
        let input = b"00040005x0000";
        assert_eq!(read_frame_fixture(input).await.unwrap(), input.as_slice());
    }

    #[tokio::test]
    async fn pkt_line_client_git_upper_bound_regression() {
        for header in [b"ffff", b"FFFF"] {
            let mut input = header.to_vec();
            input.extend_from_slice(&vec![0xff; 0xffff - 4]);
            input.extend_from_slice(b"0000");
            assert_eq!(read_frame_fixture(&input).await.unwrap(), input.as_slice());
        }
    }

    pub(crate) fn assert_typed_frame_error(error: IoError, expected: PktLineError) {
        use crate::{
            command::fetch::FetchError,
            utils::error::{CliError, StableErrorCode},
        };
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(
            error
                .get_ref()
                .and_then(|source| source.downcast_ref::<PktLineError>()),
            Some(&expected)
        );
        assert_eq!(error.to_string(), expected.to_string());
        assert!(
            error
                .to_string()
                .starts_with(crate::git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX)
        );
        let cli = CliError::from(FetchError::PacketRead { source: error });
        assert_eq!(cli.stable_code(), StableErrorCode::NetworkProtocol);
        assert_eq!(cli.stable_code().as_str(), "LBR-NET-002");
        assert_eq!(cli.stable_code().exit_code().as_i32(), 128);
        assert!(cli.hints().is_empty());
    }

    struct ResetReader;
    impl AsyncRead for ResetReader {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(IoError::new(
                std::io::ErrorKind::ConnectionReset,
                "connection reset fixture",
            )))
        }
    }

    fn assert_transport_error(error: IoError, reason: &str) {
        use crate::{
            command::fetch::FetchError,
            utils::error::{CliError, StableErrorCode},
        };
        assert!(
            !error
                .to_string()
                .starts_with(crate::git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX)
        );
        assert!(error.to_string().contains(reason));
        let cli = CliError::from(FetchError::PacketRead { source: error });
        assert_eq!(cli.stable_code(), StableErrorCode::NetworkUnavailable);
        assert_eq!(cli.stable_code().as_str(), "LBR-NET-001");
        assert_eq!(
            cli.hints().iter().map(|h| h.as_str()).collect::<Vec<_>>(),
            ["check network connectivity and retry"]
        );
    }

    #[tokio::test]
    async fn pkt_line_client_truncated_payload_eof_net_002() {
        use libra_protocol::test_support as ssh;
        for input in [b"0005".as_slice(), b"0008abc", b"ffffabc"] {
            assert_typed_frame_error(
                read_frame_fixture(input).await.unwrap_err(),
                PktLineError::TruncatedPayload,
            );
            assert_typed_frame_error(
                ssh::read_ssh_frame_fixture(input).await.unwrap_err(),
                PktLineError::TruncatedPayload,
            );
            assert_tcp_fetch_advertisement_error(input, PktLineError::TruncatedPayload).await;
        }
        // Ordinary IO retains its reason and existing per-client context/kind.
        let mut reset = ResetReader;
        let error = read_test_stream(&mut reset, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
        assert_transport_error(error, "connection reset fixture");
        let error = ssh::read_ssh_test_stream(&mut reset, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert_transport_error(error, "SSH read failed: connection reset fixture");
    }

    #[tokio::test]
    async fn pkt_line_client_partial_header_eof_net_002() {
        use libra_protocol::test_support as ssh;
        for input in [
            b"".as_slice(),
            b"0",
            b"00",
            b"000",
            b"0005x",
            b"0005x0",
            b"0005x00",
            b"0005x000",
        ] {
            assert_typed_frame_error(
                read_frame_fixture(input).await.unwrap_err(),
                PktLineError::TruncatedHeader,
            );
            assert_typed_frame_error(
                ssh::read_ssh_frame_fixture(input).await.unwrap_err(),
                PktLineError::TruncatedHeader,
            );
            assert_tcp_fetch_advertisement_error(input, PktLineError::TruncatedHeader).await;
        }
        // Keep the duplex peer open to exercise actual timeout, not EOF.
        let (_writer, mut reader) = tokio::io::duplex(1);
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            read_test_stream(&mut reader, Duration::from_millis(10)),
        )
        .await
        .expect("bounded git reader")
        .unwrap_err();
        assert_transport_error(error, "idle");
        let (_writer, mut reader) = tokio::io::duplex(1);
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            ssh::read_ssh_test_stream(&mut reader, Duration::from_millis(10)),
        )
        .await
        .expect("bounded ssh reader")
        .unwrap_err();
        assert_transport_error(error, "timed out");
    }
}

pub(crate) mod ssh_client {
    #[cfg(unix)]
    use std::io::{Error as IoError, ErrorKind};
    #[cfg(unix)]
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    #[cfg(unix)]
    use bytes::{Bytes, BytesMut};
    #[cfg(unix)]
    use futures_util::StreamExt;
    #[cfg(unix)]
    use git_internal::errors::GitError;
    pub(crate) use libra_protocol::test_support::read_ssh_frame_fixture as read_frame_fixture;
    #[cfg(unix)]
    use libra_protocol::{
        ssh_client::SshHostKeyUnconfirmed,
        test_support::{
            SSH_PROTOCOL_OUTPUT_LIMIT, SSH_STDERR_LIMIT, SshCaptureTask, SshCapturedBytes,
            SshProcess, SshProcessOutput, SshProtocolReadExit, describe_process_output,
            finish_ssh_discovery_read_result, finish_ssh_read_result, finish_stderr_capture,
            ssh_connection_failure_line_for_tests, ssh_discovery_read_error_for_tests,
            ssh_host_key_unconfirmed, wrap_ssh_read_error,
        },
    };
    #[cfg(unix)]
    use sha2::Digest as _;
    #[cfg(unix)]
    use tokio::io::AsyncWriteExt as _;
    #[cfg(unix)]
    use tracing::instrument::WithSubscriber as _;

    #[cfg(unix)]
    use crate::{
        git_protocol::{PktLineError, ServiceType, is_pkt_line_io_error},
        internal::protocol::{
            parse_discovered_references,
            ssh_client::{
                SSH_HOST_KEY_CHANGED_GUIDANCE, SSH_HOST_KEY_CHANGED_SIGNAL, SSH_HOST_KEY_GUIDANCE,
                SSH_HOST_KEY_UNCONFIRMED_SIGNAL, SSH_PUBLIC_KEY_AUTHENTICATION_HINT,
                SSH_PUBLIC_KEY_AUTHENTICATION_MESSAGE, SshClient,
            },
        },
    };

    #[cfg(unix)]
    fn pkt12_output_with_code(code: i32) -> SshProcessOutput {
        use std::os::unix::process::ExitStatusExt;
        SshProcessOutput {
            stdout_observed: false,
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: SshCapturedBytes::from_fixture(b"", SSH_PROTOCOL_OUTPUT_LIMIT),
            stderr: Some(SshCapturedBytes::from_fixture(b"", SSH_STDERR_LIMIT)),
        }
    }

    #[cfg(unix)]
    fn pkt12_typed_error() -> IoError {
        IoError::new(ErrorKind::InvalidData, PktLineError::TruncatedHeader)
    }

    #[cfg(unix)]
    const PKT11_SENTINEL: &str = "PKT11_REMOTE_SECRET_8dcbf3\x1b[31m\rspoof";
    #[cfg(unix)]
    const PKT12_SENTINEL: &str = "PKT12_SSH_SECRET_4c89b1";
    #[cfg(unix)]
    const PKT11_FIXTURE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
    #[cfg(unix)]
    const PKT11_FIXTURE_OUTER_TIMEOUT: Duration = Duration::from_secs(45);

    #[cfg(unix)]
    fn shell_single_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }

    #[cfg(unix)]
    #[derive(Clone, Default)]
    struct Pkt11Trace(Arc<Mutex<Vec<u8>>>);
    #[cfg(unix)]
    struct Pkt11TraceWriter(Arc<Mutex<Vec<u8>>>);
    #[cfg(unix)]
    impl std::io::Write for Pkt11TraceWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    #[cfg(unix)]
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Pkt11Trace {
        type Writer = Pkt11TraceWriter;
        fn make_writer(&'a self) -> Self::Writer {
            Pkt11TraceWriter(self.0.clone())
        }
    }
    #[cfg(unix)]
    impl Pkt11Trace {
        fn subscriber(&self) -> impl tracing::Subscriber {
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_ansi(false)
                .with_writer(self.clone())
                .finish()
        }
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    #[cfg(unix)]
    fn pkt12_assert_reaped(pid: u32) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
            if !alive {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "SSH child pid {pid} was not reaped within 5s"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    struct Pkt11Fixture {
        _root: tempfile::TempDir,
        script: std::path::PathBuf,
        arguments: std::path::PathBuf,
        pid: std::path::PathBuf,
    }
    #[cfg(unix)]
    impl Pkt11Fixture {
        fn new(
            advertisement: &[u8],
            complete: bool,
            stderr: &[u8],
            stdout: &[u8],
            code: i32,
        ) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let root = tempfile::tempdir().unwrap();
            let script = root.path().join("ssh");
            let arguments = root.path().join("arguments");
            let pid = root.path().join("pid");
            let ad = root.path().join("advertisement");
            let err = root.path().join("stderr");
            let out = root.path().join("stdout");
            std::fs::write(&ad, advertisement).unwrap();
            std::fs::write(&err, stderr).unwrap();
            std::fs::write(&out, stdout).unwrap();
            let q = |p: &std::path::Path| shell_single_quote(p.to_str().unwrap());
            let completion = if complete {
                format!("cat >/dev/null\ncat {}\nexit {code}", q(&out))
            } else {
                format!("exit {code}")
            };
            let text = format!(
                "#!/bin/sh\nset -eu\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"-G\" ]; then\n    exit 255\n  fi\ndone\nprintf '%s\\n' \"$@\" > {}\nprintf '%s\\n' \"$$\" > {}\ncat {} >&2\ncat {}\n{completion}\n",
                q(&arguments),
                q(&pid),
                q(&err),
                q(&ad)
            );
            std::fs::write(&script, text).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self {
                _root: root,
                script,
                arguments,
                pid,
            }
        }
        fn assert_reaped(&self) {
            let pid = std::fs::read_to_string(&self.pid)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            pkt12_assert_reaped(pid);
        }
    }

    #[cfg(unix)]
    async fn pkt11_run_client(phase: &str, fixture: &Pkt11Fixture) -> (String, String) {
        use libra_core::utils::test::ScopedEnvVar;
        let _ssh = ScopedEnvVar::set("LIBRA_SSH_COMMAND", &fixture.script);
        let client = SshClient::from_ssh_spec("git@fixture.invalid:repo")
            .unwrap()
            .with_idle_timeout(PKT11_FIXTURE_IDLE_TIMEOUT);
        let trace = Pkt11Trace::default();
        let error = tokio::time::timeout(
            PKT11_FIXTURE_OUTER_TIMEOUT,
            async {
                match phase {
                    "discovery" => client
                        .discovery_reference(ServiceType::UploadPack)
                        .await
                        .unwrap_err()
                        .to_string(),
                    "fetch" => match client
                        .fetch_objects(
                            &[],
                            &["1111111111111111111111111111111111111111".to_string()],
                            &[],
                            None,
                        )
                        .await
                    {
                        Err(error) => error.to_string(),
                        Ok(mut stream) => {
                            let mut errors = Vec::new();
                            while let Some(item) = stream.next().await {
                                if let Err(error) = item {
                                    errors.push(error.to_string());
                                }
                            }
                            assert_eq!(errors.len(), 1, "fetch status must fail exactly once");
                            errors.remove(0)
                        }
                    },
                    "push" => client
                        .send_pack(Bytes::from_static(b"0000"))
                        .await
                        .unwrap_err()
                        .to_string(),
                    _ => unreachable!(),
                }
            }
            .with_subscriber(trace.subscriber()),
        )
        .await
        .expect("SSH fixture must terminate within its local budget");
        fixture.assert_reaped();
        assert!(!error.contains("PKT11_REMOTE_SECRET"), "{phase}: {error}");
        assert!(!error.contains('\x1b'), "{phase}: {error}");
        let logs = trace.text();
        assert!(!logs.contains("PKT11_REMOTE_SECRET"), "{phase}: {logs}");
        assert!(!logs.contains('\x1b'), "{phase}: {logs}");
        (error, logs)
    }

    #[cfg(unix)]
    struct Pkt12SshFixture {
        script: std::path::PathBuf,
        transcript: std::path::PathBuf,
        expected_calls: usize,
    }

    #[cfg(unix)]
    impl Pkt12SshFixture {
        fn write(
            root: &std::path::Path,
            command: &str,
            malformed: &[u8],
            native_stderr: Option<&str>,
        ) -> Self {
            use std::os::unix::fs::PermissionsExt;

            use crate::git_protocol::add_pkt_line_string;

            let successful_advertisements = if native_stderr.is_some() {
                0
            } else {
                match command {
                    "ls-remote" => 0,
                    "clone" => 2,
                    _ => 1,
                }
            };
            let mut valid = BytesMut::new();
            let oid = "1111111111111111111111111111111111111111";
            if command == "push" {
                add_pkt_line_string(
                    &mut valid,
                    format!(
                        "{oid} refs/heads/main\0report-status delete-refs object-format=sha1\n"
                    ),
                );
            } else {
                add_pkt_line_string(
                    &mut valid,
                    format!(
                        "{oid} HEAD\0multi_ack_detailed side-band-64k ofs-delta symref=HEAD:refs/heads/main object-format=sha1\n"
                    ),
                );
                add_pkt_line_string(&mut valid, format!("{oid} refs/heads/main\n"));
            }
            valid.extend_from_slice(b"0000");
            let encode = |wire: &[u8]| {
                wire.iter()
                    .map(|b| format!("\\{b:03o}"))
                    .collect::<String>()
            };
            let counter = root.join("ssh-count");
            let transcript = root.join("ssh-calls");
            let script = root.join("fake-ssh");
            std::fs::write(&counter, "0\n").unwrap();
            let counter_arg = shell_single_quote(counter.to_str().unwrap());
            let log_arg = shell_single_quote(transcript.to_str().unwrap());
            let stderr = native_stderr
                .map(|message| format!("{message} {PKT12_SENTINEL}"))
                .unwrap_or_else(|| PKT12_SENTINEL.to_string());
            let termination = if native_stderr.is_some() {
                "exit 255"
            } else {
                "exec sleep 30"
            };
            let script_text = format!(
                "#!/bin/sh\nset -eu\nread -r count < {counter_arg}\ncount=$((count + 1))\nprintf '%s\\n' \"$count\" > {counter_arg}\nremote_command=''\nfor arg; do remote_command=$arg; done\nprintf '%s %s\\n' \"$$\" \"$remote_command\" >> {log_arg}\nif [ \"$count\" -le {successful_advertisements} ]; then\n  printf '{}'\n  exit 0\nfi\nprintf '%s' '{stderr}' >&2\nprintf '{}'\nexec 1>&-\n{termination}\n",
                encode(&valid),
                encode(malformed),
            );
            std::fs::write(&script, script_text).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self {
                script,
                transcript,
                expected_calls: successful_advertisements + 1,
            }
        }

        fn assert_calls_and_last_reaped(&self, command: &str) {
            let log = std::fs::read_to_string(&self.transcript).unwrap();
            let lines = log.lines().collect::<Vec<_>>();
            assert_eq!(lines.len(), self.expected_calls, "{command}: {log}");
            let expected_service = if command == "push" {
                "git-receive-pack"
            } else {
                "git-upload-pack"
            };
            for line in &lines {
                let (_, service) = line.split_once(' ').unwrap();
                assert_eq!(service, format!("{expected_service} 'repo'"));
            }
            let (pid, _) = lines.last().unwrap().split_once(' ').unwrap();
            pkt12_assert_reaped(pid.parse().unwrap());
        }
    }

    #[cfg(unix)]
    fn escape_ext_template_arg(path: &std::path::Path) -> String {
        path.to_str()
            .expect("utf-8 test path")
            .replace('%', "%%")
            .replace(' ', "% ")
    }

    #[cfg(unix)]
    fn write_ext_test_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write ext test script");
        let mut perms = std::fs::metadata(&path)
            .expect("stat ext test script")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod ext test script");
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_client_host_key_fail_closed_guidance() {
        use clap::Parser;

        use crate::{
            command::clone,
            utils::{
                error::StableErrorCode,
                output::OutputConfig,
                test::{ChangeDirGuard, ScopedEnvVar, setup_with_new_libra_in},
            },
        };
        for (wire, kind, message, guidance, signal) in [
            (
                "Host key verification failed",
                SshHostKeyUnconfirmed::Untrusted,
                "SSH host key could not be verified",
                SSH_HOST_KEY_GUIDANCE,
                SSH_HOST_KEY_UNCONFIRMED_SIGNAL,
            ),
            (
                "REMOTE HOST IDENTIFICATION HAS CHANGED; Host key verification failed",
                SshHostKeyUnconfirmed::Changed,
                "SSH host identity has changed",
                SSH_HOST_KEY_CHANGED_GUIDANCE,
                SSH_HOST_KEY_CHANGED_SIGNAL,
            ),
        ] {
            let mut output = pkt12_output_with_code(255);
            output.stderr = Some(SshCapturedBytes::from_fixture(
                format!("{wire} {PKT11_SENTINEL}").as_bytes(),
                SSH_STDERR_LIMIT,
            ));
            assert_eq!(
                ssh_host_key_unconfirmed(&output.status, output.stderr.as_ref()),
                Some(kind)
            );
            assert_eq!(kind.to_string(), format!("{message}; {guidance}"));
            assert_eq!(
                describe_process_output(&output),
                "exit status 255; SSH diagnostics withheld; check connectivity and repository access, and load or unlock the key in ssh-agent before retrying"
            );
            let error = finish_ssh_discovery_read_result(
                pkt12_typed_error(),
                "SSH read failed",
                Ok(output),
                Some(IoError::other("fixture cleanup warning")),
            );
            assert_eq!(
                error
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<SshHostKeyUnconfirmed>()),
                Some(&kind)
            );
            let GitError::NetworkError(detail) = ssh_discovery_read_error_for_tests(error) else {
                panic!("expected network carrier")
            };
            assert_eq!(detail, format!("{signal}{message}; {guidance}"));
            assert!(!detail.contains("PKT11_REMOTE_SECRET") && !detail.contains("cleanup warning"));
        }
        for pattern in [
            "Host key verification failed",
            "REMOTE HOST IDENTIFICATION HAS CHANGED",
        ] {
            let malicious = format!("{pattern}; {PKT11_SENTINEL}");
            let mut output = pkt12_output_with_code(255);
            output.stdout_observed = true;
            output.stderr = Some(SshCapturedBytes::from_fixture(
                malicious.as_bytes(),
                SSH_STDERR_LIMIT,
            ));
            let error =
                wrap_ssh_read_error(pkt12_typed_error(), "SSH read failed", Some(Ok(output)));
            assert!(is_pkt_line_io_error(&error));
            assert!(
                error
                    .get_ref()
                    .is_some_and(|inner| inner.is::<SshProtocolReadExit>())
            );
            assert!(!error.to_string().contains("known_hosts"));

            for stdout_before_eof in [b"0".as_slice(), b"0004"] {
                let fixture =
                    Pkt11Fixture::new(stdout_before_eof, false, malicious.as_bytes(), b"", 255);
                let (error, _) = pkt11_run_client("discovery", &fixture).await;
                assert!(
                    error.contains(crate::git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX),
                    "{error}"
                );
                assert!(!error.contains("known_hosts"));
                assert!(!error.contains(SSH_HOST_KEY_UNCONFIRMED_SIGNAL));
                assert!(!error.contains(SSH_HOST_KEY_CHANGED_SIGNAL));
            }
            for phase in ["discovery", "fetch", "push"] {
                let fixture = Pkt11Fixture::new(
                    b"0000",
                    phase != "discovery",
                    malicious.as_bytes(),
                    b"PACK-fixture",
                    255,
                );
                let (error, _) = pkt11_run_client(phase, &fixture).await;
                assert!(
                    error.contains("SSH diagnostics withheld"),
                    "{phase}: {error}"
                );
                assert!(!error.contains("known_hosts"));
                assert!(!error.contains(SSH_HOST_KEY_UNCONFIRMED_SIGNAL));
                assert!(!error.contains(SSH_HOST_KEY_CHANGED_SIGNAL));
            }
        }
        let stderr = format!("Host key verification failed. {PKT11_SENTINEL}");
        for code in [23, 255] {
            let mut output = pkt12_output_with_code(code);
            output.stderr = Some(SshCapturedBytes::from_fixture(
                stderr.as_bytes(),
                SSH_STDERR_LIMIT,
            ));
            assert_eq!(
                ssh_host_key_unconfirmed(&output.status, output.stderr.as_ref()).is_some(),
                code == 255
            );
            let carrier = ssh_discovery_read_error_for_tests(wrap_ssh_read_error(
                pkt12_typed_error(),
                "SSH read failed",
                Some(Ok(output)),
            ));
            let GitError::NetworkError(detail) = carrier else {
                panic!("expected network carrier")
            };
            assert_eq!(
                detail.starts_with(SSH_HOST_KEY_UNCONFIRMED_SIGNAL),
                code == 255
            );
            assert!(!detail.contains("PKT11_REMOTE_SECRET"));
        }
        for code in [23, 255] {
            let mut output = pkt12_output_with_code(code);
            output.stderr = Some(SshCapturedBytes::from_fixture(
                stderr.as_bytes(),
                SSH_STDERR_LIMIT,
            ));
            let error = finish_ssh_read_result(
                pkt12_typed_error(),
                "SSH read failed",
                Ok(output),
                Some(IoError::other("fixture cleanup warning")),
            );
            assert_eq!(
                error
                    .get_ref()
                    .is_some_and(|inner| inner.is::<SshHostKeyUnconfirmed>()),
                code == 255
            );
            let GitError::NetworkError(detail) = ssh_discovery_read_error_for_tests(error) else {
                panic!("expected network carrier")
            };
            assert_eq!(
                detail.starts_with(SSH_HOST_KEY_UNCONFIRMED_SIGNAL),
                code == 255
            );
            assert!(!detail.contains("PKT11_REMOTE_SECRET"));
            assert!(!detail.contains("fixture cleanup warning"));
        }
        let repo = tempfile::tempdir().unwrap();
        setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        // Keep the current-thread runtime and call transport setup directly
        // after DB writes: a blocking nested-runtime lookup strands pool returns.
        {
            use crate::{command::fetch::RemoteClient, internal::config::ConfigKv};

            // Exercise required vault-entry and unseal reads on that same runtime.
            // Invalid ciphertext reaches decode only after the unseal lookup.
            tokio::time::timeout(Duration::from_secs(5), async {
                let key = "vault.ssh.pkt11-vault.privkey";
                ConfigKv::set(key, "not-hex", false).await.unwrap();
                let error = RemoteClient::from_spec_with_remote_and_confirmation(
                    "git@fixture.invalid:repo",
                    Some("pkt11-vault"),
                    None,
                )
                .await
                .err()
                .expect("unencrypted vault entry must be rejected");
                assert_eq!(
                    error.to_string(),
                    format!("vault SSH private key '{key}' must be encrypted")
                );
                ConfigKv::set("vault.unsealkey", &"11".repeat(32), false)
                    .await
                    .unwrap();
                ConfigKv::set(key, "not-hex", true).await.unwrap();
                let error = RemoteClient::from_spec_with_remote_and_confirmation(
                    "git@fixture.invalid:repo",
                    Some("pkt11-vault"),
                    None,
                )
                .await
                .err()
                .expect("invalid ciphertext must be rejected");
                let error = error.to_string();
                assert!(
                    error.starts_with(&format!("failed to decode vault SSH private key '{key}':")),
                    "{error}"
                );
            })
            .await
            .expect("vault configuration must not block the runtime worker");
        }
        for (wire, message, guidance) in [
            (
                stderr,
                "SSH host key could not be verified",
                SSH_HOST_KEY_GUIDANCE,
            ),
            (
                format!(
                    "REMOTE HOST IDENTIFICATION HAS CHANGED; Host key verification failed {PKT11_SENTINEL}"
                ),
                "SSH host identity has changed",
                SSH_HOST_KEY_CHANGED_GUIDANCE,
            ),
        ] {
            let fixture = Pkt11Fixture::new(b"", false, wire.as_bytes(), b"", 255);
            let _ssh = ScopedEnvVar::set("LIBRA_SSH_COMMAND", &fixture.script);
            let target = repo.path().join("clone-target");
            let args = clone::CloneArgs::try_parse_from([
                "clone",
                "git@fixture.invalid:repo",
                target.to_str().unwrap(),
            ])
            .unwrap();
            let error = tokio::time::timeout(
                Duration::from_secs(15),
                clone::execute_safe(args, &OutputConfig::default()),
            )
            .await
            .unwrap()
            .unwrap_err();
            assert_eq!(error.stable_code(), StableErrorCode::NetworkUnavailable);
            assert_eq!(error.exit_code(), 128);
            assert_eq!(error.message(), message);
            assert_eq!(error.hints().len(), 1);
            assert_eq!(error.hints()[0].as_str(), guidance);
            for output in [
                error.render(),
                error.render_report(),
                error.render_json().to_string(),
            ] {
                assert!(!output.contains("PKT11_REMOTE_SECRET"));
                assert!(!output.contains(SSH_HOST_KEY_UNCONFIRMED_SIGNAL));
                assert!(!output.contains(SSH_HOST_KEY_CHANGED_SIGNAL));
                assert!(!output.contains("ssh-keyscan"));
            }
            fixture.assert_reaped();
            let args = std::fs::read_to_string(&fixture.arguments).unwrap();
            assert_eq!(args.lines().last(), Some("git-upload-pack 'repo'"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_client_stderr_flood_capped() {
        use clap::Parser;

        use crate::{
            command::{clone, push},
            internal::{branch::Branch, config::ConfigKv},
            utils::{
                error::StableErrorCode,
                output::OutputConfig,
                test::{ChangeDirGuard, ScopedEnvVar, setup_with_new_libra_in},
            },
        };
        let flood = PKT11_SENTINEL.as_bytes().repeat(40_000);
        assert!(flood.len() > 1024 * 1024);
        let expected_digest = hex::encode(sha2::Sha256::digest(&flood));
        for phase in ["discovery", "fetch", "push"] {
            for malformed in [true, false] {
                let ad = if malformed { b"0001" } else { b"0000" };
                let complete = !malformed && phase != "discovery";
                let fixture = Pkt11Fixture::new(ad, complete, &flood, b"PACK-fixture", 23);
                let (error, logs) = pkt11_run_client(phase, &fixture).await;
                assert!(
                    if malformed {
                        error.contains(crate::git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX)
                    } else {
                        error.contains("SSH diagnostics withheld")
                    },
                    "{phase}: {error}"
                );
                assert!(
                    logs.contains(&format!("stderr_bytes={}", flood.len())),
                    "{phase}: {logs}"
                );
                assert!(
                    logs.contains(&format!("stderr_retained_bytes={SSH_STDERR_LIMIT}")),
                    "{phase}: {logs}"
                );
                assert!(logs.contains(&expected_digest), "{phase}: {logs}");
            }
        }
        // Check bounded retention and full-stream digest independently of stderr
        // lifecycle, including zero-retention discarded stdout.
        for limit in [0, SSH_STDERR_LIMIT, SSH_PROTOCOL_OUTPUT_LIMIT] {
            let input = vec![b'x'; limit + 17];
            let (mut writer, reader) = tokio::io::duplex(1024);
            let task = SshCaptureTask::start(reader, limit);
            let expected = input.clone();
            let write = tokio::spawn(async move {
                writer.write_all(&input).await.unwrap();
                writer.shutdown().await.unwrap();
            });
            let captured = task
                .finish(tokio::time::Instant::now() + Duration::from_secs(5))
                .await
                .unwrap();
            write.await.unwrap();
            assert_eq!(captured.bytes.len(), limit);
            assert_eq!(captured.total, expected.len() as u64);
            assert_eq!(
                captured.digest,
                <[u8; 32]>::from(sha2::Sha256::digest(&expected))
            );
        }
        let (mut writer, reader) = tokio::io::duplex(8);
        let task = SshCaptureTask::start(reader, SSH_STDERR_LIMIT);
        let abort = task.task.abort_handle();
        let error = task
            .finish(tokio::time::Instant::now() + Duration::from_millis(10))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !abort.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            writer.write_all(b"x").await.is_err(),
            "timed-out collector must close its pipe"
        );
        // Model a descendant-held stderr descriptor with a test-owned open
        // pipe. The native child really exits; keeping the writer in this test
        // avoids spawning an orphan solely to delay EOF.
        for code in [0, 23] {
            let child = tokio::process::Command::new("sh")
                .args(["-c", &format!("printf '0000'; exit {code}")])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let pid = child.id().unwrap();
            let mut process = SshProcess::new(child).unwrap();
            tokio::time::timeout(Duration::from_secs(5), process.child.wait())
                .await
                .unwrap()
                .unwrap();
            let (writer, reader) = tokio::io::duplex(8);
            process.stderr_capture = SshCaptureTask::start(reader, SSH_STDERR_LIMIT);
            let output = process
                .collect_output(
                    tokio::time::Instant::now() + Duration::from_millis(50),
                    SSH_PROTOCOL_OUTPUT_LIMIT,
                )
                .await
                .unwrap();
            assert_eq!(output.status.code(), Some(code));
            assert_eq!(output.stdout.bytes, b"0000");
            assert!(output.stderr.is_none());
            assert_eq!(
                describe_process_output(&output),
                format!("exit status {code}; SSH diagnostics withheld")
            );
            parse_discovered_references(Bytes::from(output.stdout.bytes), ServiceType::UploadPack)
                .unwrap();
            drop(writer);
            pkt12_assert_reaped(pid);
        }
        let (writer, reader) = tokio::io::duplex(8);
        let capture = SshCaptureTask::start(reader, SSH_STDERR_LIMIT);
        let abort = capture.task.abort_handle();
        assert!(
            finish_stderr_capture(
                capture,
                tokio::time::Instant::now() + Duration::from_millis(10)
            )
            .await
            .is_none()
        );
        drop(writer);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !abort.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let oversized = vec![b'x'; SSH_PROTOCOL_OUTPUT_LIMIT + 1];
        let fixture = Pkt11Fixture::new(b"0000", true, b"", &oversized, 0);
        let (error, _) = pkt11_run_client("push", &fixture).await;
        assert!(error.contains("response exceeded the 16 MiB limit"));
        let mut ad = Vec::new();
        while ad.len() <= SSH_PROTOCOL_OUTPUT_LIMIT {
            ad.extend_from_slice(b"ffff");
            ad.extend(std::iter::repeat_n(b'x', 65531));
        }
        let fixture = Pkt11Fixture::new(&ad, false, b"", b"", 0);
        let (error, _) = pkt11_run_client("discovery", &fixture).await;
        assert!(error.contains("SSH advertisement exceeded the 16 MiB limit; use the repository's HTTPS URL if available, or ask its maintainer to reduce refs"));

        // Exercise the real command mappings with the actual over-limit bytes.
        // The delete-only push avoids object/cloud access and must preserve the
        // local tracking ref when the remote response cannot be accepted.
        let _storage = ScopedEnvVar::set("LIBRA_STORAGE_TYPE", "local");
        let repo = tempfile::tempdir().unwrap();
        setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());
        let target = repo.path().join("oversized-clone");
        let clone_error = {
            let _ssh = ScopedEnvVar::set("LIBRA_SSH_COMMAND", &fixture.script);
            tokio::time::timeout(
                Duration::from_secs(15),
                clone::execute_safe(
                    clone::CloneArgs::try_parse_from([
                        "clone",
                        "git@fixture.invalid:repo",
                        target.to_str().unwrap(),
                    ])
                    .unwrap(),
                    &OutputConfig::default(),
                ),
            )
            .await
            .unwrap()
            .unwrap_err()
        };
        fixture.assert_reaped();
        assert!(
            clone_error
                .message()
                .contains("SSH advertisement exceeded the 16 MiB limit; use the repository's HTTPS URL if available, or ask its maintainer to reduce refs")
        );
        let oid = "1111111111111111111111111111111111111111";
        let tracking = "refs/remotes/origin/main";
        ConfigKv::set("remote.origin.url", "git@fixture.invalid:repo", false)
            .await
            .unwrap();
        Branch::update_branch(tracking, oid, Some("origin"))
            .await
            .unwrap();
        let reference = format!("{oid} refs/heads/main\0report-status delete-refs\n");
        let advertisement = format!("{:04x}{reference}0000", reference.len() + 4);
        let fixture = Pkt11Fixture::new(advertisement.as_bytes(), true, b"", &oversized, 0);
        let push_error = {
            let _ssh = ScopedEnvVar::set("LIBRA_SSH_COMMAND", &fixture.script);
            tokio::time::timeout(
                Duration::from_secs(15),
                push::execute_safe(
                    push::PushArgs::try_parse_from(["push", "origin", ":refs/heads/main"]).unwrap(),
                    &OutputConfig::default(),
                ),
            )
            .await
            .unwrap()
            .unwrap_err()
        };
        fixture.assert_reaped();
        assert!(
            push_error
                .message()
                .contains("response exceeded the 16 MiB limit"),
            "{push_error:?}"
        );
        assert_eq!(
            Branch::find_branch_result(tracking, Some("origin"))
                .await
                .unwrap()
                .unwrap()
                .commit
                .to_string(),
            oid
        );
        for (error, hint) in [
            (
                clone_error,
                "check the remote host, DNS, VPN/proxy, and network connectivity",
            ),
            (push_error, "check network connectivity and retry"),
        ] {
            assert_eq!(error.stable_code(), StableErrorCode::NetworkUnavailable);
            assert_eq!(error.exit_code(), 128);
            assert_eq!(
                error.hints().iter().map(|h| h.as_str()).collect::<Vec<_>>(),
                [hint]
            );
            for rendered in [error.render(), error.render_report(), error.render_json()] {
                assert!(!rendered.contains(PKT11_SENTINEL));
                assert!(!rendered.contains("xxxxxxxxxxxxxxxx"));
            }
            let report: serde_json::Value = serde_json::from_str(&error.render_json()).unwrap();
            assert_eq!(report["error_code"], "LBR-NET-001");
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(cwd, env)]
    async fn pkt_line_client_ssh_frame_errors_end_to_end_net_002() {
        use clap::Parser;

        use crate::{
            command::{clone, fetch, ls_remote, pull, push},
            git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX,
            internal::{branch::Branch, config::ConfigKv},
            utils::{
                error::StableErrorCode,
                output::OutputConfig,
                test::{ChangeDirGuard, ScopedEnvVar, setup_with_new_libra_in},
            },
        };

        // Fetch, pull, and clone reject `LIBRA_STORAGE_TYPE=local`. Leave the
        // type unset and point the global config at a missing file so object
        // storage stays local and the transport error is the one under test.
        let _storage = ScopedEnvVar::unset("LIBRA_STORAGE_TYPE");
        let isolated = tempfile::tempdir().unwrap();
        let _global = ScopedEnvVar::set(
            "LIBRA_CONFIG_GLOBAL_DB",
            isolated.path().join("missing-global.db"),
        );
        let mut checked = 0;
        for (malformed, native_stderr) in [
            b"0001".as_slice(),
            b"0002",
            b"0003",
            b"",
            b"0",
            b"00",
            b"000",
            b"0005",
            b"0008abc",
            b"ffffabc",
        ]
        .into_iter()
        .map(|wire| (wire, None))
        .chain([
            (b"".as_slice(), Some("Permission denied (publickey).")),
            (
                b"".as_slice(),
                Some("ssh: connect to host fixture.invalid port 22: Connection timed out"),
            ),
            (
                b"".as_slice(),
                Some("kex_exchange_identification: Connection closed by remote host"),
            ),
            (
                b"".as_slice(),
                Some("SSH fixture failed without authentication diagnostic."),
            ),
        ]) {
            let public_key_rejection = native_stderr
                .is_some_and(|message| message.contains("Permission denied (publickey)"));
            let expected_connection_failure = native_stderr.and_then(|message| {
                ssh_connection_failure_line_for_tests(message.as_bytes())
                    .map(libra_protocol::root_internal::ssh_connection_failed_new)
            });
            let expected_reason = if matches!(malformed, b"0001" | b"0002" | b"0003") {
                PktLineError::InvalidFrameLength(
                    crate::git_protocol::PktFrameError::LengthBelowHeader,
                )
            } else if malformed.len() < 4 {
                PktLineError::TruncatedHeader
            } else {
                PktLineError::TruncatedPayload
            };
            for command in ["ls-remote", "fetch", "clone", "pull", "push"] {
                let repo = tempfile::tempdir().unwrap();
                setup_with_new_libra_in(repo.path()).await;
                let _cwd = ChangeDirGuard::new(repo.path());
                let fixture =
                    Pkt12SshFixture::write(repo.path(), command, malformed, native_stderr);
                let _ssh = ScopedEnvVar::set("LIBRA_SSH_COMMAND", &fixture.script);
                ConfigKv::set("remote.origin.url", "git@fixture.invalid:repo", false)
                    .await
                    .unwrap();
                let tracking = "refs/remotes/origin/main";
                let oid = "1111111111111111111111111111111111111111";
                if command == "push" {
                    Branch::update_branch(tracking, oid, Some("origin"))
                        .await
                        .unwrap();
                }
                let target = repo.path().join("clone-target");
                let output = OutputConfig::default();
                let error = tokio::time::timeout(Duration::from_secs(45), async {
                    match command {
                        "ls-remote" => ls_remote::execute_safe(
                            ls_remote::LsRemoteArgs::try_parse_from(["ls-remote", "origin"])
                                .unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        "fetch" => fetch::execute_safe(
                            fetch::FetchArgs::try_parse_from(["fetch", "origin"]).unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        "clone" => clone::execute_safe(
                            clone::CloneArgs::try_parse_from([
                                "clone",
                                "git@fixture.invalid:repo",
                                target.to_str().unwrap(),
                            ])
                            .unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        "pull" => pull::execute_safe(
                            pull::PullArgs::try_parse_from(["pull", "--ff-only", "origin", "main"])
                                .unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        "push" => push::execute_safe(
                            push::PushArgs::try_parse_from(["push", "origin", ":refs/heads/main"])
                                .unwrap(),
                            &output,
                        )
                        .await
                        .unwrap_err(),
                        _ => unreachable!(),
                    }
                })
                .await
                .expect("malformed SSH command must terminate");
                let expected_code = if public_key_rejection {
                    StableErrorCode::AuthPermissionDenied
                } else if expected_connection_failure.is_some() {
                    StableErrorCode::NetworkUnavailable
                } else {
                    StableErrorCode::NetworkProtocol
                };
                assert_eq!(error.stable_code(), expected_code, "{command}: {error:?}");
                assert_eq!(error.stable_code().exit_code().as_i32(), 128);
                if public_key_rejection {
                    assert_eq!(error.stable_code().as_str(), "LBR-AUTH-002");
                    assert_eq!(error.message(), SSH_PUBLIC_KEY_AUTHENTICATION_MESSAGE);
                } else if let Some(connection_failure) = expected_connection_failure {
                    assert_eq!(error.stable_code().as_str(), "LBR-NET-001");
                    assert_eq!(
                        error.message(),
                        libra_protocol::root_internal::ssh_connection_failed_message(
                            connection_failure
                        )
                    );
                    assert!(
                        !error.message().contains(PKT_LINE_PROTOCOL_ERROR_PREFIX),
                        "{command}: {error:?}"
                    );
                } else {
                    assert_eq!(error.stable_code().as_str(), "LBR-NET-002");
                    assert!(
                        error.message().contains(PKT_LINE_PROTOCOL_ERROR_PREFIX),
                        "{command}: {error:?}"
                    );
                    assert!(
                        error.message().contains(&expected_reason.to_string()),
                        "{command}: {error:?}"
                    );
                    if native_stderr.is_some() {
                        assert!(
                            error.message().contains("SSH exited with status 255"),
                            "{command}: {error:?}"
                        );
                    }
                }
                let hint = if public_key_rejection {
                    SSH_PUBLIC_KEY_AUTHENTICATION_HINT
                } else if let Some(connection_failure) = expected_connection_failure {
                    libra_protocol::root_internal::ssh_connection_failed_hint(connection_failure)
                } else if command == "push" {
                    "check the remote Git service or proxy response and retry"
                } else {
                    "check that the remote serves Git data and that a proxy has not altered the response"
                };
                assert_eq!(
                    error.hints().iter().map(|h| h.as_str()).collect::<Vec<_>>(),
                    [hint]
                );
                for rendered in [
                    error.render(),
                    error.render_report(),
                    error.render_json().to_string(),
                ] {
                    assert!(!rendered.contains(PKT12_SENTINEL), "{command}: {rendered}");
                }
                fixture.assert_calls_and_last_reaped(command);
                if command == "push" {
                    assert_eq!(
                        Branch::find_branch_result(tracking, Some("origin"))
                            .await
                            .unwrap()
                            .unwrap()
                            .commit
                            .to_string(),
                        oid
                    );
                }
                checked += 1;
            }
        }
        assert_eq!(checked, 70);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ext_nonzero_child_exit_is_128() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let script = write_ext_test_script(tmp.path(), "fail_one.sh", "exit 1");
        let spec = format!("ext::{} %s", escape_ext_template_arg(&script));
        let client = SshClient::from_ext_spec(&spec).expect("valid ext spec");
        let source = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .expect_err("child exiting 1 must fail discovery");
        let cli_error = libra_core::utils::error::CliError::from(
            crate::command::fetch::FetchError::Discovery {
                remote: "origin".to_string(),
                source,
            },
        );
        assert_eq!(cli_error.exit_code(), 128);
    }
}
