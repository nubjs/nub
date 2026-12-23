use crate::config::{FetchPolicy, NpmConfig};
use std::path::Path;

/// Add inline PEM strings and a PEM-bundle file to a reqwest client
/// builder as additional trust roots. Shared between the top-level
/// (unscoped) and per-registry cert paths so both go through the same
/// parse + warn pipeline.
fn apply_extra_root_certs(
    mut builder: reqwest::ClientBuilder,
    ca: &[String],
    cafile: Option<&Path>,
    scope: &str,
) -> reqwest::ClientBuilder {
    for pem in ca {
        match reqwest::Certificate::from_pem(pem.as_bytes()) {
            Ok(cert) => builder = builder.add_root_certificate(cert),
            Err(e) => tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_INVALID_CA,
                "ignoring invalid {scope} ca: {e}"
            ),
        }
    }
    if let Some(cafile) = cafile {
        match std::fs::read(cafile) {
            Ok(bytes) => match reqwest::Certificate::from_pem_bundle(&bytes) {
                Ok(certs) => {
                    for cert in certs {
                        builder = builder.add_root_certificate(cert);
                    }
                }
                Err(e) => tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_INVALID_CAFILE,
                    "ignoring invalid {scope} cafile {}: {e}",
                    cafile.display()
                ),
            },
            Err(e) => tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_UNREADABLE_CAFILE,
                "ignoring unreadable {scope} cafile {}: {e}",
                cafile.display()
            ),
        }
    }
    builder
}

pub(super) fn build_http_client(
    config: &NpmConfig,
    registry_config: Option<&crate::config::AuthConfig>,
    fetch_policy: &FetchPolicy,
    extra_ca_certs: &[reqwest::Certificate],
) -> reqwest::Client {
    build_http_client_inner(config, registry_config, fetch_policy, extra_ca_certs, false)
}

/// Load the PEM bundle named by `NODE_EXTRA_CA_CERTS` as extra trust
/// roots, to be added to every client built from one config.
///
/// `NODE_EXTRA_CA_CERTS` is the standard Node convention for appending
/// a CA to the default trust store; npm/pnpm inherit it transitively
/// because they run on Node, and aube reads it explicitly so native
/// installs stay compatible with corporate MITM proxies and self-signed
/// registries configured the Node way.
///
/// Loaded once per [`RegistryClient`] construction (see
/// `from_config_with_policy`) rather than inside each builder — one
/// `RegistryClient` builds the default client, the tarball client, and
/// one client per per-registry / scoped override, so reading and
/// parsing the bundle per builder would repeat the work N times. The
/// returned certs are additive and lowest-priority: applied before the
/// `.npmrc` `ca` / `cafile` roots, on top of the OS / webpki roots
/// (ordering is immaterial — `add_root_certificate` forms a union). A
/// missing, unreadable, or malformed file is warned and yields an empty
/// list, never fatal — matching the `.npmrc cafile` handling.
pub(super) fn load_node_extra_ca_certs() -> Vec<reqwest::Certificate> {
    let Some(path) = std::env::var_os("NODE_EXTRA_CA_CERTS").filter(|value| !value.is_empty())
    else {
        return Vec::new();
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_UNREADABLE_CAFILE,
                "ignoring unreadable NODE_EXTRA_CA_CERTS {}: {e}",
                Path::new(&path).display()
            );
            return Vec::new();
        }
    };
    match reqwest::Certificate::from_pem_bundle(&bytes) {
        Ok(certs) => certs,
        Err(e) => {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_INVALID_CAFILE,
                "ignoring invalid NODE_EXTRA_CA_CERTS {}: {e}",
                Path::new(&path).display()
            );
            Vec::new()
        }
    }
}

/// Trust roots for the auxiliary probe clients — live OSV
/// (`api.osv.dev`), the OSV bloom/mirror dumps, and the npmjs
/// downloads API (`api.npmjs.org`).
///
/// Those clients are built outside [`RegistryClient`], so they miss
/// the `NODE_EXTRA_CA_CERTS` roots every registry client gets from
/// `from_config_with_policy`. Behind a TLS-terminating proxy that is
/// the difference between a working probe and a handshake failure —
/// and under the default `advisoryCheck = on` a probe failure fails
/// *open*, so the `MAL-*` gate silently stops running on a host that
/// is configured correctly and online.
pub(crate) fn probe_client_builder() -> reqwest::ClientBuilder {
    let mut builder =
        aube_util::http::client_builder().dns_resolver(aube_util::http::dns::shared());
    for cert in load_node_extra_ca_certs() {
        builder = builder.add_root_certificate(cert);
    }
    builder
}

/// HTTP/1.1-only variant for tarball downloads. Tarballs are large
/// opaque blobs where h2 multiplexing buys nothing: there are no
/// compressible headers, and a single slow tarball stream causes
/// head-of-line blocking for every other in-flight tarball on the
/// same h2 connection. npm's CDN advertises
/// `SETTINGS_MAX_CONCURRENT_STREAMS` ≈ 100-128, so a 256-permit
/// tarball semaphore over a single h2 connection queues 128+
/// requests inside hyper waiting for streams. A diag-trace cold
/// install observed `tarball_stream_open` mean 565ms (n=1230,
/// 3242ms on critical path) — that's server-side h2 stream
/// queueing, not TLS or network.
///
/// Switching to h1 lets reqwest's connection pool open as many
/// parallel TCP connections to `registry.npmjs.org` as we have
/// in-flight tarball requests (capped by `pool_max_idle_per_host`),
/// matching what npm/pnpm/yarn already do for the same reason.
/// Packument requests stay on the h2 client because gzip+brotli
/// header compression and request multiplexing are real wins for
/// thousands of small JSON payloads.
pub(super) fn build_http_tarball_client(
    config: &NpmConfig,
    registry_config: Option<&crate::config::AuthConfig>,
    fetch_policy: &FetchPolicy,
    extra_ca_certs: &[reqwest::Certificate],
) -> reqwest::Client {
    build_http_client_inner(config, registry_config, fetch_policy, extra_ca_certs, true)
}

fn build_http_client_inner(
    config: &NpmConfig,
    registry_config: Option<&crate::config::AuthConfig>,
    fetch_policy: &FetchPolicy,
    extra_ca_certs: &[reqwest::Certificate],
    for_tarball: bool,
) -> reqwest::Client {
    // `maxsockets` (when set) overrides the default pool size. pnpm
    // documents this as "concurrent connections per origin"; reqwest
    // doesn't expose a hard cap, but `pool_max_idle_per_host` is the
    // closest knob and is what downstream users actually care about.
    let pool_max_idle = config.max_sockets.unwrap_or(64);
    // CDN edge cache hit rate keys partly off the User-Agent header.
    // Hardcoded `0.1.0` lands in cold buckets on Cloudflare/Fastly. Use
    // the real workspace version + an OS/arch tail in the same shape
    // pnpm and npm send so the registry recognises us.
    static UA: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let user_agent = UA.get_or_init(|| {
        format!(
            "{} ({} {})",
            aube_util::embedder().user_agent,
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    });
    // Pin rustls explicitly instead of relying on reqwest's default backend
    // selection: if an embedder's dependency graph also turns on reqwest's
    // native-tls feature, reqwest's default silently becomes native-tls,
    // which would mismatch the rustls `Identity` built below and the
    // session-ticket wiring in the aube binary.
    let mut builder = aube_util::http::client_builder()
        .use_rustls_tls()
        .user_agent(user_agent)
        // Wire-level decompression for packument JSON. Tarball
        // requests explicitly send `Accept-Encoding: identity`
        // (tarballs are already gzip on the payload), so this only
        // affects metadata calls. Popular packuments (`react`,
        // `webpack`, `next`) drop 3-5x on the wire when gzipped.
        .gzip(true)
        .brotli(true)
        .zstd(true)
        // `fetchTimeout` — applied to the whole response (headers +
        // body) via reqwest's single-knob timeout. pnpm / npm expose
        // this as `fetch-timeout` in `.npmrc`; the default matches
        // npm's 5 minutes. Without this override reqwest would use its
        // built-in 30s default, which is tighter than pnpm's.
        //
        // This is a WHOLE-REQUEST budget, which is why it cannot be the
        // only bound: a connection that is accepted and then goes silent
        // burns all 5 minutes before anything fails, and the resolver
        // blocks on it at 0% CPU the entire time. `fetchStallTimeout`
        // below is the idle bound that actually catches that case.
        .timeout(std::time::Duration::from_millis(fetch_policy.timeout_ms))
        // Bigger connection pool so concurrent fetches don't queue on a small set of conns.
        // HTTP/2 (when negotiated via ALPN, which npm registry supports) multiplexes many
        // requests over a single connection so this mostly matters for fallback HTTP/1.1.
        .pool_max_idle_per_host(pool_max_idle)
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .tcp_nodelay(true);
    // `fetchStallTimeout` — idle bound. reqwest restarts this clock on
    // every delivered frame, so a slow-but-progressing 12 MB packument
    // is never cut off; only a stream that goes quiet trips it. It also
    // gates the wait for the response head, so a socket that is accepted
    // and never answered fails here rather than at `fetchTimeout`.
    // `0` opts out and leaves `fetchTimeout` as the sole bound.
    if fetch_policy.stall_timeout_ms > 0 {
        builder = builder.read_timeout(std::time::Duration::from_millis(
            fetch_policy.stall_timeout_ms,
        ));
    }
    if !for_tarball {
        builder = builder
            .http2_keep_alive_interval(std::time::Duration::from_secs(30))
            .http2_keep_alive_timeout(std::time::Duration::from_secs(20))
            .http2_keep_alive_while_idle(true)
            // No `http2_adaptive_window`: it replaces both windows below with
            // 64 KB and sends a PING with every estimate. npm's CDN takes that
            // for a flood and closes the connection with ENHANCE_YOUR_CALM, and
            // each request it cut off waits out `fetchRetryMintimeout`.
            .http2_initial_stream_window_size(Some(16 * 1024 * 1024))
            .http2_initial_connection_window_size(Some(16 * 1024 * 1024))
            .http2_max_frame_size(Some(16 * 1024 * 1024 - 1));
    } else {
        builder = builder.http1_only();
    }
    // System resolver with a process-wide cache: getaddrinfo keeps VPN
    // interface scopes and split DNS, the cache keeps one query per host
    // (see `aube_util::http::dns`).
    builder = builder.dns_resolver(aube_util::http::dns::shared());
    builder = builder
        .tcp_keepalive(std::time::Duration::from_secs(60))
        // `strict-ssl=false` disables cert validation entirely. This
        // is a security hole on purpose: corporate registries should
        // prefer per-registry `ca` / `cafile` so validation stays on.
        .danger_accept_invalid_certs(!config.strict_ssl)
        // rustls already defaults to TLS 1.2+, but pinning the floor
        // here makes the policy explicit so a future default-loosening
        // upstream does not silently re-enable TLS 1.1 for aube.
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        // Block https to http downgrades on redirect. reqwest already
        // strips Authorization on cross-host redirects as of 0.12, so
        // this policy only adds the scheme guard. A 302 from a good
        // registry to `http://evil/` would otherwise leak whatever
        // header survived into cleartext.
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("too many redirects");
            }
            if let Some(prev) = attempt.previous().last()
                && prev.scheme() == "https"
                && attempt.url().scheme() != "https"
            {
                return attempt.stop();
            }
            attempt.follow()
        }))
        // Disable reqwest's built-in `system-proxy` auto-detection
        // before installing any explicit proxies. Without this, the
        // builder would silently read `HTTP(S)_PROXY` / `NO_PROXY`
        // from the environment *on top of* the values we already
        // pulled into `NpmConfig`, so a `.npmrc` that overrides an
        // env-var proxy would be ignored for one scheme and honored
        // for the other, and `noproxy` bypasses would only apply to
        // the manually-configured proxies. `NpmConfig::load` now
        // folds the env vars into the config itself, so this crate
        // is the single source of truth for proxy state.
        .no_proxy();

    if let Some(ip) = config.local_address {
        builder = builder.local_address(Some(ip));
    }

    let no_proxy = config
        .no_proxy
        .as_deref()
        .and_then(reqwest::NoProxy::from_string);

    if let Some(ref url) = config.https_proxy {
        match reqwest::Proxy::https(url) {
            Ok(mut p) => {
                if let Some(ref np) = no_proxy {
                    p = p.no_proxy(Some(np.clone()));
                }
                builder = builder.proxy(p);
            }
            Err(e) => tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_INVALID_HTTPS_PROXY,
                "ignoring https-proxy {:?}: {e}",
                aube_util::url::proxy_without_login(url)
            ),
        }
    }
    if let Some(ref url) = config.http_proxy {
        match reqwest::Proxy::http(url) {
            Ok(mut p) => {
                if let Some(ref np) = no_proxy {
                    p = p.no_proxy(Some(np.clone()));
                }
                builder = builder.proxy(p);
            }
            Err(e) => tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_INVALID_HTTP_PROXY,
                "ignoring http-proxy {:?}: {e}",
                aube_util::url::proxy_without_login(url)
            ),
        }
    }

    // `NODE_EXTRA_CA_CERTS` roots, loaded once per `RegistryClient`
    // construction (see `load_node_extra_ca_certs`) and shared across
    // every client this config builds. Additive and lowest-priority:
    // applied before the `.npmrc` `ca` / `cafile` roots; ordering is
    // immaterial since `add_root_certificate` forms a union.
    for cert in extra_ca_certs {
        builder = builder.add_root_certificate(cert.clone());
    }

    // Top-level `cafile` / `ca` (unscoped npmrc keys) apply to every
    // client built from this config, matching npm/pnpm semantics.
    builder = apply_extra_root_certs(builder, &config.ca, config.cafile.as_deref(), "top-level");

    if let Some(registry_config) = registry_config {
        builder = apply_extra_root_certs(
            builder,
            &registry_config.tls.ca,
            registry_config.tls.cafile.as_deref(),
            "per-registry",
        );
        if let (Some(cert), Some(key)) = (&registry_config.tls.cert, &registry_config.tls.key) {
            match client_identity(cert, key) {
                Ok(identity) => builder = builder.identity(identity),
                Err(e) => {
                    // reqwest's own message is only "builder error".
                    let reason = std::error::Error::source(&e).map(ToString::to_string);
                    tracing::warn!(
                        code = aube_codes::warnings::WARN_AUBE_INVALID_CLIENT_CERT,
                        "ignoring invalid per-registry client cert/key: {}",
                        reason.unwrap_or_else(|| e.to_string())
                    );
                }
            }
        }
    }

    builder.build().expect("failed to build HTTP client")
}

/// Build a client-cert identity from `.npmrc` `cert` / `key` values.
/// rustls' `Identity::from_pem` takes cert and key concatenated in a single
/// PEM buffer and accepts both PKCS#8 (`BEGIN PRIVATE KEY`) and PKCS#1
/// (`BEGIN RSA PRIVATE KEY`) keys.
///
/// It does not check that the two belong together. Building a client does, so a
/// throwaway one is built here: a pair caught half way through a rotation is
/// ignored with the rest, rather than failing the real client.
fn client_identity(cert: &str, key: &str) -> reqwest::Result<reqwest::Identity> {
    let mut pem = Vec::with_capacity(cert.len() + key.len() + 1);
    pem.extend_from_slice(cert.as_bytes());
    if !cert.ends_with('\n') {
        pem.push(b'\n');
    }
    pem.extend_from_slice(key.as_bytes());
    let identity = reqwest::Identity::from_pem(&pem)?;
    reqwest::Client::builder()
        .use_rustls_tls()
        .identity(identity.clone())
        .build()?;
    Ok(identity)
}

/// BATS-fixture escape hatch: ask the registry for the unabbreviated
/// packument instead of the corgi (`application/vnd.npm.install-v1+json`)
/// shape. Our Verdaccio-backed fixture strips `bundledDependencies`
/// when it projects stored packuments to corgi, so the
/// `test/bundled_dependencies.bats` suite sets this to exercise the
/// resolver's bundled-skip path end-to-end. Production registries
/// include `bundleDependencies` in corgi per the npm spec, so the
/// default path stays cheap.
///
/// The name is deliberately `AUBE_INTERNAL_*` so nothing outside the
/// test harness grows a habit of relying on it, and we require the
/// exact literal `"1"` (not just any non-empty value) so an inherited
/// or accidentally-set empty value won't silently balloon registry
/// traffic on end-user machines.
pub(super) fn force_full_packument() -> bool {
    aube_util::env::embedder_env("INTERNAL_FORCE_FULL_PACKUMENT")
        .as_deref()
        .is_some_and(|v| v == "1")
}

#[cfg(test)]
mod tests {
    use super::{build_http_client, client_identity, load_node_extra_ca_certs};
    use crate::config::{AuthConfig, FetchPolicy, NpmConfig, TlsConfig};
    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose,
        IsCa, KeyPair, KeyUsagePurpose,
    };
    use std::ffi::{OsStr, OsString};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::TlsAcceptor;
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

    /// A minimal self-signed certificate. Lives in
    /// `tests/fixtures/test-ca.pem` so the base64 body stays out of the
    /// spellchecker dictionary. Regenerate with:
    ///
    /// ```text
    /// openssl req -x509 -newkey rsa:2048 -nodes -days 36500 \
    ///     -subj '/CN=aube-test' -keyout /dev/null \
    ///     -out crates/aube-registry/tests/fixtures/test-ca.pem
    /// ```
    ///
    /// The private key is discarded — nothing pins a specific issuer or
    /// fingerprint, the fixture only needs to be a valid X.509 PEM.
    const TEST_CA_FIXTURE: &str =
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/test-ca.pem");

    /// RAII guard for `NODE_EXTRA_CA_CERTS`: serializes env-mutating
    /// tests on a process-wide lock and restores the variable's prior
    /// value (or absence) on drop — *including on panic*. The prior
    /// value is snapshotted once at acquisition, before any mutation,
    /// so a `.expect()` failure mid-test can never leak the test's
    /// value into a sibling test or re-capture a stale value on the
    /// next run (the failure mode of a manual restore-at-the-end).
    struct EnvVarGuard {
        prior: Option<OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvVarGuard {
        fn acquire() -> Self {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let lock = LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            EnvVarGuard {
                prior: std::env::var_os("NODE_EXTRA_CA_CERTS"),
                _lock: lock,
            }
        }

        fn set(&self, value: impl AsRef<OsStr>) {
            // SAFETY: the guard holds the process-wide lock, so no other
            // guard-using test mutates the environment concurrently.
            unsafe { std::env::set_var("NODE_EXTRA_CA_CERTS", value) };
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            // SAFETY: the lock is still held; restore the pre-test value
            // (or remove it if it was unset) even when the test panicked.
            unsafe {
                match &self.prior {
                    Some(value) => std::env::set_var("NODE_EXTRA_CA_CERTS", value),
                    None => std::env::remove_var("NODE_EXTRA_CA_CERTS"),
                }
            }
        }
    }

    /// `load_node_extra_ca_certs` parses a valid bundle into trust
    /// roots, and treats a missing / unreadable / malformed file as an
    /// empty list (warned, never fatal) so client construction always
    /// succeeds. `build_http_client` accepts whatever it returns.
    #[test]
    fn node_extra_ca_certs_is_loaded_and_failures_are_non_fatal() {
        let env = EnvVarGuard::acquire();

        // Empty value: nothing to add.
        env.set("");
        assert!(load_node_extra_ca_certs().is_empty());

        // A valid PEM bundle parses into one trust root, and a client
        // built with it succeeds (`build_http_client` ends in
        // `.expect(...)`, so a build failure would panic the test).
        env.set(TEST_CA_FIXTURE);
        let certs = load_node_extra_ca_certs();
        assert_eq!(certs.len(), 1);
        drop(build_http_client(
            &NpmConfig::default(),
            None,
            &FetchPolicy::default(),
            &certs,
        ));

        // A readable file that isn't valid PEM: warned, ignored → empty.
        let bad =
            std::env::temp_dir().join(format!("aube-node-extra-ca-{}.pem", std::process::id()));
        std::fs::write(&bad, b"not a certificate").expect("write temp ca bundle");
        env.set(&bad);
        assert!(load_node_extra_ca_certs().is_empty());
        let _ = std::fs::remove_file(&bad);

        // A nonexistent file: unreadable, warned, ignored → empty.
        env.set("/aube/does-not-exist.pem");
        assert!(load_node_extra_ca_certs().is_empty());
        // `env` restores NODE_EXTRA_CA_CERTS on drop, even on panic.
    }

    /// A certificate and key from different pairs parse, and only building a
    /// client finds out. The install goes on without the identity.
    #[test]
    fn a_client_certificate_that_does_not_match_its_key_is_ignored() {
        let pair = || {
            let key = KeyPair::generate().expect("key");
            let cert = CertificateParams::new(vec!["client".to_string()])
                .expect("params")
                .self_signed(&key)
                .expect("certificate");
            let key = PrivateKeyDer::Pkcs8(key.serialize_der().into());
            (
                pem_block("CERTIFICATE", cert.der()),
                pem_block("PRIVATE KEY", key.secret_der()),
            )
        };
        let (cert, key) = pair();
        let (_, other_key) = pair();

        assert!(client_identity(&cert, &key).is_ok());
        assert!(client_identity(&cert, &other_key).is_err());
        let registry = AuthConfig {
            tls: TlsConfig {
                cert: Some(cert),
                key: Some(other_key),
                ..Default::default()
            },
            ..Default::default()
        };
        drop(build_http_client(
            &NpmConfig::default(),
            Some(&registry),
            &FetchPolicy::default(),
            &[],
        ));
    }

    /// The window a stream starts with is the one set here. An adaptive window
    /// would announce 64 KB instead, and probe the connection with PINGs.
    #[tokio::test]
    async fn an_http2_connection_announces_the_fixed_stream_window() {
        const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
        const FRAME_HEADER: usize = 9;
        const SETTINGS_INITIAL_WINDOW_SIZE: u16 = 4;

        let (_, leaf_chain, leaf_key) = issue_private_chain();
        let mut config = server_config(leaf_chain, leaf_key);
        config.alpn_protocols = vec![b"h2".to_vec()];
        let acceptor = TlsAcceptor::from(std::sync::Arc::new(config));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind loopback listener");
        let address = listener.local_addr().expect("listener address");

        let npm_config = NpmConfig {
            strict_ssl: false,
            ..Default::default()
        };
        let client = build_http_client(&npm_config, None, &FetchPolicy::default(), &[]);
        let request = tokio::spawn(client.get(format!("https://{address}/")).send());

        let first_settings = async {
            let (tcp, _) = listener.accept().await.expect("connection");
            let mut tls = acceptor.accept(tcp).await.expect("handshake");
            let mut head = [0u8; PREFACE.len() + FRAME_HEADER];
            tls.read_exact(&mut head).await.expect("settings header");
            let (preface, header) = head.split_at(PREFACE.len());
            assert_eq!(preface, PREFACE);
            let length = u32::from_be_bytes([0, header[0], header[1], header[2]]);
            let mut settings = vec![0u8; length as usize];
            tls.read_exact(&mut settings).await.expect("settings");
            settings
        };
        let settings = tokio::time::timeout(std::time::Duration::from_secs(20), first_settings)
            .await
            .expect("no HTTP/2 connection from the client");
        request.abort();

        let (entries, _) = settings.as_chunks::<6>();
        let window = entries.iter().find_map(|&[id0, id1, value @ ..]| {
            (u16::from_be_bytes([id0, id1]) == SETTINGS_INITIAL_WINDOW_SIZE)
                .then(|| u32::from_be_bytes(value))
        });
        assert_eq!(window, Some(16 * 1024 * 1024));
    }

    fn server_config(
        chain: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> ServerConfig {
        let provider = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider();
        ServerConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .and_then(|builder| builder.with_no_client_auth().with_single_cert(chain, key))
            .expect("server tls config")
    }

    /// Smallest valid HTTP/1.1 reply. The trust test only cares that the
    /// handshake completed, so the response carries no body.
    const HTTP_OK: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

    /// A throwaway CA plus a loopback HTTPS listener whose leaf chains
    /// only to it. Neither the OS trust store nor the webpki bundle
    /// `aube_util::http::client_builder` merges in issued this chain, so a
    /// completed handshake against the listener is proof that the CA
    /// reached the client through `NODE_EXTRA_CA_CERTS`.
    struct PrivateCaServer {
        /// PEM bundle holding the CA certificate — the file the test
        /// points `NODE_EXTRA_CA_CERTS` at.
        ca_bundle: std::path::PathBuf,
        url: String,
        /// Owns `ca_bundle`'s parent; dropping it removes the bundle.
        _dir: tempfile::TempDir,
        /// The accept loop runs until the test's runtime is dropped.
        _accept_loop: tokio::task::JoinHandle<()>,
    }

    impl PrivateCaServer {
        async fn start() -> Self {
            let dir = tempfile::tempdir().expect("temp dir");
            let (ca_pem, leaf_chain, leaf_key) = issue_private_chain();

            let ca_bundle = dir.path().join("private-ca.pem");
            std::fs::write(&ca_bundle, ca_pem).expect("write ca bundle");

            let mut config = server_config(leaf_chain, leaf_key);
            // reqwest offers h2 first; pin h1 so `HTTP_OK` is a valid
            // reply on whatever ALPN negotiates.
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            let acceptor = TlsAcceptor::from(std::sync::Arc::new(config));

            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("bind loopback listener");
            let port = listener.local_addr().expect("listener address").port();

            let accept_loop = tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        // A refused handshake is the untrusted arm doing
                        // its job, not a harness failure.
                        let Ok(mut tls) = acceptor.accept(tcp).await else {
                            return;
                        };
                        let mut request = [0u8; 1024];
                        let _ = tls.read(&mut request).await;
                        let _ = tls.write_all(HTTP_OK).await;
                        let _ = tls.shutdown().await;
                    });
                }
            });

            PrivateCaServer {
                ca_bundle,
                // `localhost`, not the bare IP: every platform verifier
                // matches a dNSName SAN, IP SAN support is spottier.
                url: format!("https://localhost:{port}/"),
                _dir: dir,
                _accept_loop: accept_loop,
            }
        }
    }

    /// Mint a throwaway CA and a `localhost` leaf signed by it, in the
    /// shapes the two sides need: the CA as a PEM bundle for
    /// `NODE_EXTRA_CA_CERTS`, the leaf chain and key as DER for rustls.
    fn issue_private_chain() -> (String, Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).expect("ca params");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "aube probe-client test ca");
        let ca_key = KeyPair::generate().expect("ca key");
        let ca = CertifiedIssuer::self_signed(ca_params, ca_key).expect("self-signed ca");

        let mut leaf_params =
            CertificateParams::new(vec!["localhost".to_string()]).expect("leaf params");
        leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        leaf_params.use_authority_key_identifier_extension = true;
        leaf_params
            .distinguished_name
            .push(DnType::CommonName, "localhost");
        let leaf_key = KeyPair::generate().expect("leaf key");
        let leaf = leaf_params.signed_by(&leaf_key, &ca).expect("leaf cert");

        (
            pem_block("CERTIFICATE", ca.der()),
            vec![leaf.der().clone()],
            PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
        )
    }

    /// PEM-wrap a DER certificate or key. rcgen's `pem` feature does this, but
    /// it costs a dependency for six lines and `base64` is already one.
    fn pem_block(label: &str, der: &[u8]) -> String {
        use base64::Engine as _;

        let body = base64::engine::general_purpose::STANDARD.encode(der);
        let mut pem = format!("-----BEGIN {label}-----\n");
        for line in body.as_bytes().chunks(64) {
            pem.push_str(&String::from_utf8_lossy(line));
            pem.push('\n');
        }
        pem.push_str(&format!("-----END {label}-----\n"));
        pem
    }

    /// Every probe-client constructor in the crate, built fresh so each
    /// reads the `NODE_EXTRA_CA_CERTS` currently in the environment.
    /// Naming the three constructors instead of testing
    /// `probe_client_builder` once is the point: a constructor that
    /// stops routing through the shared builder is the regression this
    /// guards. Construction is also the non-fatal check — an unreadable
    /// bundle must still yield a client, matching `build_http_client`.
    fn probe_clients() -> Vec<(&'static str, reqwest::Client)> {
        vec![
            (
                "supply_chain::build_probe_client",
                crate::supply_chain::build_probe_client().expect("probe client"),
            ),
            (
                "OsvMirror::build_client",
                crate::osv_mirror::OsvMirror::build_client().expect("osv mirror client"),
            ),
            (
                "OsvBloomClient::build_client",
                crate::osv_bloom_client::OsvBloomClient::build_client().expect("osv bloom client"),
            ),
        ]
    }

    /// Flatten an error and its `source` chain into one string. reqwest
    /// hides the rustls reason (`invalid peer certificate: UnknownIssuer`)
    /// two layers down, so the top-level message alone can't tell a
    /// certificate rejection from a connection refusal.
    fn error_chain(error: &dyn std::error::Error) -> String {
        let mut chain = error.to_string();
        let mut source = error.source();
        while let Some(cause) = source {
            chain.push_str(": ");
            chain.push_str(&cause.to_string());
            source = cause.source();
        }
        chain
    }

    /// Each probe client reaches a host behind a private CA only when
    /// `NODE_EXTRA_CA_CERTS` names that CA — the trust propagation
    /// `probe_client_builder` exists to guarantee.
    ///
    /// Constructing the clients proves nothing here: that succeeds with
    /// or without the roots. So all three constructors make a real
    /// HTTPS request against a listener whose leaf chains only to a
    /// throwaway CA, and the request has to fail with a certificate
    /// error before the bundle is configured and succeed after. Revert
    /// any constructor to a bare `reqwest::Client::builder()` and the
    /// second arm fails.
    #[test]
    fn probe_clients_trust_the_ca_named_by_node_extra_ca_certs() {
        let env = EnvVarGuard::acquire();
        // `block_on` rather than `#[tokio::test]`: `EnvVarGuard` holds a
        // std mutex, which must not be held across an await point.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        rt.block_on(async {
            let server = PrivateCaServer::start().await;

            // Nothing in the default trust store issued this leaf, so
            // every probe client has to reject it.
            env.set("/aube/does-not-exist.pem");
            for (name, client) in probe_clients() {
                let error = client
                    .get(&server.url)
                    .send()
                    .await
                    .err()
                    .unwrap_or_else(|| panic!("{name} trusted a CA it was never given"));
                let reason = error_chain(&error);
                assert!(
                    reason.to_lowercase().contains("certificate"),
                    "{name} failed for the wrong reason: {reason}"
                );
            }

            // Same request, same listener, bundle configured: the
            // handshake now has to complete.
            env.set(&server.ca_bundle);
            for (name, client) in probe_clients() {
                let response = client.get(&server.url).send().await.unwrap_or_else(|e| {
                    panic!("{name} rejected the configured CA: {}", error_chain(&e))
                });
                assert_eq!(response.status(), reqwest::StatusCode::OK, "{name}");
            }
        });
    }
}
