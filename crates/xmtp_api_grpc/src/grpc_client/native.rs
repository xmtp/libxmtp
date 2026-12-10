use crate::error::GrpcBuilderError;
use http::Request;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
#[cfg(not(target_os = "android"))]
use std::sync::Arc;
use std::time::Duration;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tonic::{body::Body, client::GrpcService};
use tower::Service;
use url::Url;

use std::task::{Context, Poll};

/// HTTP/2 / TCP keep-alive parameters for the gRPC channel.
///
/// The previous 16s/10s defaults optimized for fast dead-path detection (~26s worst
/// case) but tore down otherwise-healthy long-lived connections whenever one PING ack
/// straggled past the tight deadline — reconnect churn observed from server (herald-lite
/// #70) and mobile clients alike, where every teardown forces a full stream re-subscribe
/// against the backend (2026-08 production incident). The defaults now trade detection
/// speed for stability: ~65s worst case (interval + timeout), with the 45s cadence
/// chosen to stay inside common 60s middlebox idle timers. Where the XIP-83 Subscribe
/// ping/pong or the stream watchdog is enabled, the application layer detects a dead
/// stream on its own; for default consumers this transport keep-alive remains the only
/// dead-path detector, just a slower and less trigger-happy one. A deployment can tune
/// any of these via environment variables, without affecting other consumers:
///
/// | env var                             | field                        | default |
/// |-------------------------------------|------------------------------|---------|
/// | `XMTP_GRPC_KEEPALIVE_INTERVAL_SECS` | `http2_keep_alive_interval`  | 45      |
/// | `XMTP_GRPC_KEEPALIVE_TIMEOUT_SECS`  | `keep_alive_timeout`         | 20      |
/// | `XMTP_GRPC_TCP_KEEPALIVE_SECS`      | `tcp_keepalive` (0 disables) | 45      |
/// | `XMTP_GRPC_KEEPALIVE_WHILE_IDLE`    | `keep_alive_while_idle`      | true    |
///
/// Read once per process (servers set these before start), so it is not part of the TLS
/// endpoint cache key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KeepaliveConfig {
    interval: Duration,
    timeout: Duration,
    tcp_keepalive: Option<Duration>,
    while_idle: bool,
}

impl KeepaliveConfig {
    const DEFAULT_INTERVAL: Duration = Duration::from_secs(45);
    const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);
    const DEFAULT_TCP_KEEPALIVE: Duration = Duration::from_secs(45);

    fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Build from a generic lookup so the parsing is unit-testable without touching the
    /// process environment.
    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let secs = |key: &str| {
            get(key)
                .and_then(|raw| raw.trim().parse::<u64>().ok())
                .map(Duration::from_secs)
        };
        Self {
            interval: secs("XMTP_GRPC_KEEPALIVE_INTERVAL_SECS").unwrap_or(Self::DEFAULT_INTERVAL),
            timeout: secs("XMTP_GRPC_KEEPALIVE_TIMEOUT_SECS").unwrap_or(Self::DEFAULT_TIMEOUT),
            // An explicit `0` disables TCP keep-alive; unset falls back to the default.
            tcp_keepalive: match secs("XMTP_GRPC_TCP_KEEPALIVE_SECS") {
                Some(d) if d.is_zero() => None,
                Some(d) => Some(d),
                None => Some(Self::DEFAULT_TCP_KEEPALIVE),
            },
            while_idle: get("XMTP_GRPC_KEEPALIVE_WHILE_IDLE")
                .and_then(|raw| parse_bool(raw.trim()))
                .unwrap_or(true),
        }
    }
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Resolved once per process; servers set the env before start.
static KEEPALIVE: LazyLock<KeepaliveConfig> = LazyLock::new(KeepaliveConfig::from_env);

#[derive(Clone, Debug)]
pub struct NativeGrpcService {
    inner: Channel,
}

fn is_url_secure(url: &Url) -> bool {
    matches!(url.scheme(), "https" | "grpcs")
}

impl NativeGrpcService {
    pub fn new(host: url::Url, limit: Option<u64>) -> Result<Self, GrpcBuilderError> {
        let channel = match is_url_secure(&host) {
            true => create_tls_channel(host.into(), limit.unwrap_or(5000))?,
            false => apply_channel_options(
                Channel::from_shared(String::from(host))?,
                limit.unwrap_or(5000),
            )
            .connect_lazy(),
        };

        Ok(Self { inner: channel })
    }
}

impl Service<Request<Body>> for NativeGrpcService {
    type Response = <Channel as Service<Request<Body>>>::Response;
    type Error = <Channel as GrpcService<Body>>::Error;
    type Future = <Channel as GrpcService<Body>>::Future;

    fn poll_ready(&mut self, ctx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        <Channel as Service<Request<Body>>>::poll_ready(&mut self.inner, ctx)
    }

    fn call(&mut self, request: Request<Body>) -> Self::Future {
        <Channel as Service<Request<Body>>>::call(&mut self.inner, request)
    }
}

pub(crate) fn apply_channel_options(endpoint: Endpoint, limit: u64) -> Endpoint {
    let keepalive = *KEEPALIVE;
    endpoint
        // Purpose: This setting controls the size of the initial connection-level flow control window for HTTP/2, which is the underlying protocol for gRPC.
        // Functionality: Flow control in HTTP/2 manages how much data can be in flight on the network. Setting the initial connection window size to (1 << 31) - 1 (the maximum possible value for a 32-bit integer, which is 2,147,483,647 bytes) essentially allows the client to receive a very large amount of data from the server before needing to acknowledge receipt and permit more data to be sent. This can be particularly useful in high-latency networks or when transferring large amounts of data.
        // Impact: Increasing the window size can improve throughput by allowing more data to be in transit at a time, but it may also increase memory usage and can potentially lead to inefficient use of bandwidth if the network is unreliable.
        .initial_connection_window_size(Some((1 << 31) - 1))
        // Purpose: Configures whether the client should send keep-alive pings to the server when the connection is idle.
        // Functionality: When set to true, this option ensures that periodic pings are sent on an idle connection to keep it alive and detect if the server is still responsive.
        // Impact: This helps maintain active connections, particularly through NATs, load balancers, and other middleboxes that might drop idle connections. It helps ensure that the connection is promptly usable when new requests need to be sent.
        .keep_alive_while_idle(keepalive.while_idle)
        // Purpose: Sets the maximum amount of time the client will wait for a connection to be established.
        // Functionality: If a connection cannot be established within the specified duration, the attempt is aborted and an error is returned.
        // Impact: This setting prevents the client from waiting indefinitely for a connection to be established, which is crucial in scenarios where rapid failure detection is necessary to maintain responsiveness or to quickly fallback to alternative services or retry logic.
        .connect_timeout(Duration::from_secs(10))
        // Purpose: Configures the TCP keep-alive interval for the socket connection.
        // Functionality: This setting tells the operating system to send TCP keep-alive probes periodically when no data has been transferred over the connection within the specified interval.
        // Impact: Similar to the gRPC-level keep-alive, this helps keep the connection alive at the TCP layer and detect broken connections. It's particularly useful for detecting half-open connections and ensuring that resources are not wasted on unresponsive peers.
        .tcp_keepalive(keepalive.tcp_keepalive)
        // Purpose: Sets a maximum duration for the client to wait for a response to a request.
        // Functionality: If a response is not received within the specified timeout, the request is canceled and an error is returned.
        // Impact: This is critical for bounding the wait time for operations, which can enhance the predictability and reliability of client interactions by avoiding indefinitely hanging requests.
        .timeout(Duration::from_secs(120))
        // Purpose: Specifies how long the client will wait for a response to a keep-alive ping before considering the connection dead.
        // Functionality: If a ping response is not received within this duration, the connection is presumed to be lost and is closed.
        // Impact: This setting is crucial for quickly detecting unresponsive connections and freeing up resources associated with them. It ensures that the client has up-to-date information on the status of connections and can react accordingly.
        //
        // Values are sourced from `KeepaliveConfig` (env-overridable). See the config's
        // doc comment for why the defaults are unaggressive: a missed PING ack here kills
        // the whole connection — and with it every bidi stream, whose reconnects replay
        // server-side catch-up waves — so this layer must tolerate transient stalls that
        // the app-level heartbeat is already equipped to judge.
        .keep_alive_timeout(keepalive.timeout)
        .http2_keep_alive_interval(keepalive.interval)
        .rate_limit(limit, Duration::from_secs(60))
}

/// Cache of fully-built TLS endpoints, keyed by `(host, rate_limit)`.
///
/// Building the endpoint creates the platform certificate verifier. On Linux,
/// that loads and parses the OS trust store; on Apple and Windows it prepares
/// the native trust API. Callers that create many clients (e.g. loading 100
/// identities, each building an api + sync channel) should pay that cost once
/// per cache key rather than once per channel.
///
/// The built `Endpoint` owns an `Arc<ClientConfig>` with the parsed roots, so
/// caching it and calling `connect_lazy()` on a clone pays that cost once per
/// host while still handing every client its own connection (`connect_lazy`
/// builds a fresh `Channel`). The cache key includes `limit` because it feeds
/// the endpoint's rate-limit option.
static TLS_ENDPOINTS: LazyLock<Mutex<HashMap<(String, u64), Endpoint>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(not(target_os = "android"))]
fn platform_tls_verifier() -> Result<rustls_platform_verifier::Verifier, rustls::Error> {
    // Match rustls/tonic's provider selection while preserving a provider the
    // host process installed (for example AWS-LC/FIPS). If none is installed,
    // install Ring just as tonic's `tls-ring` feature would do when building
    // the surrounding ClientConfig. This keeps certificate-signature checks
    // and the TLS connection on the same process-default provider.
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    let provider = rustls::crypto::CryptoProvider::get_default()
        .expect("a rustls crypto provider was installed above")
        .clone();

    rustls_platform_verifier::Verifier::new_with_extra_roots(
        webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned(),
        provider,
    )
}

fn build_tls_endpoint(address: String, limit: u64) -> Result<Endpoint, GrpcBuilderError> {
    let endpoint = apply_channel_options(Channel::from_shared(address)?, limit);

    #[cfg(target_os = "android")]
    {
        Ok(endpoint.tls_config(ClientTlsConfig::new().with_webpki_roots())?)
    }

    #[cfg(not(target_os = "android"))]
    {
        match platform_tls_verifier() {
            Ok(verifier) => Ok(endpoint.tls_config_with_verifier(
                ClientTlsConfig::new(),
                Arc::new(verifier),
            )?),
            Err(error) => {
                tracing::warn!(
                    ?error,
                    "platform TLS verifier unavailable; using bundled webpki roots"
                );
                Ok(endpoint.tls_config(ClientTlsConfig::new().with_webpki_roots())?)
            }
        }
    }
}

#[tracing::instrument(level = "trace", skip_all)]
pub fn create_tls_channel(address: String, limit: u64) -> Result<Channel, GrpcBuilderError> {
    // Hold the lock across the (one-time, per-key) build so concurrent callers
    // for the same host load native certs exactly once instead of racing.
    let mut endpoints = TLS_ENDPOINTS.lock().unwrap_or_else(|e| e.into_inner());
    let endpoint = match endpoints.get(&(address.clone(), limit)) {
        Some(endpoint) => endpoint.clone(),
        None => {
            let endpoint = build_tls_endpoint(address.clone(), limit)?;
            endpoints.insert((address, limit), endpoint.clone());
            endpoint
        }
    };
    Ok(endpoint.connect_lazy())
}

#[cfg(test)]
mod keepalive_tests {
    use super::*;
    use std::collections::HashMap;

    #[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
    fn wait_for_child(
        mut child: std::process::Child,
        timeout: Duration,
    ) -> std::io::Result<std::process::ExitStatus> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "TLS test child timed out",
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    #[cfg(not(target_os = "android"))]
    #[xmtp_common::test(unwrap_try = true)]
    fn platform_tls_endpoint_builds() {
        let _endpoint = build_tls_endpoint("https://example.com".to_owned(), 1)?;
    }

    #[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
    #[xmtp_common::test(unwrap_try = true)]
    fn platform_tls_verifier_uses_bundled_roots_without_platform_store() {
        const CHILD_ENV: &str = "XMTP_BUNDLED_TLS_ROOTS_TEST_CHILD";

        if std::env::var_os(CHILD_ENV).is_some() {
            let _verifier = platform_tls_verifier()?;
        } else {
            let directory = tempfile::tempdir()?;
            let empty_file = directory.path().join("empty-ca.pem");
            let empty_directory = directory.path().join("empty-ca-directory");
            std::fs::write(&empty_file, [])?;
            std::fs::create_dir(&empty_directory)?;

            let test_name = "grpc_client::native::keepalive_tests::platform_tls_verifier_uses_bundled_roots_without_platform_store";
            let mut command = std::process::Command::new(std::env::current_exe()?);
            let child = command
                .arg(test_name)
                .arg("--exact")
                .arg("--nocapture")
                .env(CHILD_ENV, "1")
                .env("SSL_CERT_FILE", empty_file)
                .env("SSL_CERT_DIR", empty_directory)
                .spawn()?;

            assert!(wait_for_child(child, Duration::from_secs(10))?.success());
        }
    }

    #[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
    #[xmtp_common::test(unwrap_try = true)]
    async fn platform_tls_endpoint_trusts_platform_ca() {
        const CHILD_ENV: &str = "XMTP_PLATFORM_TLS_TEST_CHILD";
        const ADDRESS_ENV: &str = "XMTP_PLATFORM_TLS_TEST_ADDRESS";

        if std::env::var_os(CHILD_ENV).is_some() {
            let address = std::env::var(ADDRESS_ENV)?;
            let endpoint = build_tls_endpoint(format!("https://localhost:{address}"), 1)?;
            let _ = endpoint.connect().await;
        } else {
            xmtp_cryptography::install_crypto_provider();
            let ca_key = rcgen::KeyPair::generate()?;
            let mut ca_params = rcgen::CertificateParams::new(vec!["gRPC test CA".into()])?;
            ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            ca_params.key_usages = vec![
                rcgen::KeyUsagePurpose::DigitalSignature,
                rcgen::KeyUsagePurpose::KeyCertSign,
            ];
            let ca = rcgen::CertifiedIssuer::self_signed(ca_params, ca_key)?;

            let leaf_key = rcgen::KeyPair::generate()?;
            let mut leaf_params = rcgen::CertificateParams::new(vec!["localhost".into()])?;
            leaf_params.is_ca = rcgen::IsCa::ExplicitNoCa;
            leaf_params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
            leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
            let leaf = leaf_params.signed_by(&leaf_key, &ca)?;

            let mut server_config = rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![leaf.der().clone(), ca.der().clone()],
                    rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
                )?;
            server_config.alpn_protocols = vec![b"h2".to_vec()];
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await?;
                acceptor.accept(socket).await
            });

            let directory = tempfile::tempdir()?;
            let ca_file = directory.path().join("platform-ca.pem");
            std::fs::write(&ca_file, ca.pem())?;
            let test_name =
                "grpc_client::native::keepalive_tests::platform_tls_endpoint_trusts_platform_ca";
            let child = tokio::task::spawn_blocking(move || {
                let mut command = std::process::Command::new(std::env::current_exe()?);
                let child = command
                    .arg(test_name)
                    .arg("--exact")
                    .arg("--nocapture")
                    .env(CHILD_ENV, "1")
                    .env(ADDRESS_ENV, address.port().to_string())
                    .env("SSL_CERT_FILE", ca_file)
                    .env_remove("SSL_CERT_DIR")
                    .spawn()?;
                wait_for_child(child, Duration::from_secs(10))
            });

            let tls = xmtp_common::time::timeout(Duration::from_secs(10), server).await???;
            assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
            drop(tls);
            assert!(child.await??.success());
        }
    }

    #[test]
    fn keepalive_lookup_states() {
        let cfg = KeepaliveConfig::from_lookup(|_| None);
        assert_eq!(cfg.interval, Duration::from_secs(45));
        assert_eq!(cfg.timeout, Duration::from_secs(20));
        assert_eq!(cfg.tcp_keepalive, Some(Duration::from_secs(45)));
        assert!(cfg.while_idle);

        let cfg = KeepaliveConfig::from_lookup(lookup(&[
            ("XMTP_GRPC_KEEPALIVE_INTERVAL_SECS", "30"),
            ("XMTP_GRPC_KEEPALIVE_TIMEOUT_SECS", "45"),
            ("XMTP_GRPC_TCP_KEEPALIVE_SECS", "30"),
            ("XMTP_GRPC_KEEPALIVE_WHILE_IDLE", "false"),
        ]));
        assert_eq!(cfg.interval, Duration::from_secs(30));
        assert_eq!(cfg.timeout, Duration::from_secs(45));
        assert_eq!(cfg.tcp_keepalive, Some(Duration::from_secs(30)));
        assert!(!cfg.while_idle);

        let cfg = KeepaliveConfig::from_lookup(lookup(&[("XMTP_GRPC_TCP_KEEPALIVE_SECS", "0")]));
        assert_eq!(cfg.tcp_keepalive, None);

        let cfg = KeepaliveConfig::from_lookup(lookup(&[
            ("XMTP_GRPC_KEEPALIVE_INTERVAL_SECS", "not-a-number"),
            ("XMTP_GRPC_KEEPALIVE_WHILE_IDLE", "maybe"),
        ]));
        assert_eq!(cfg.interval, Duration::from_secs(45));
        assert!(cfg.while_idle);
    }
}
