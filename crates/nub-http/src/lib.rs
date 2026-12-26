//! What every HTTP client of Nub starts from. A client built from `reqwest`'s own builder
//! trusts the system's certificates alone, and a slim Linux image has none: there it can't
//! even be built, while a client that starts here goes on with Mozilla's list.
//!
//! None sends a `Referer`: after a redirect it would name the address before, which can
//! hold a token.

use reqwest::Certificate;

/// The start of an async client.
pub fn client_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder().referer(false);
    match trusted() {
        Trusted::BesideSystem(certs) => builder.tls_certs_merge(certs),
        Trusted::Alone(certs) => builder.tls_certs_only(certs),
    }
}

/// [`client_builder`] for a blocking client.
pub fn blocking_client_builder() -> reqwest::blocking::ClientBuilder {
    let builder = reqwest::blocking::Client::builder().referer(false);
    match trusted() {
        Trusted::BesideSystem(certs) => builder.tls_certs_merge(certs),
        Trusted::Alone(certs) => builder.tls_certs_only(certs),
    }
}

enum Trusted {
    /// On top of what the system trusts, such as a company's own certificate.
    BesideSystem(Vec<Certificate>),
    /// In place of it, where asking the system fails.
    Alone(Vec<Certificate>),
}

fn trusted() -> Trusted {
    let mut certs: Vec<_> = webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .map(|cert| Certificate::from_der(cert).expect("webpki-root-certs holds valid DER"))
        .collect();
    certs.extend(node_extra_ca_certs());
    // On Android the system's list is behind JNI, and asking for it aborts a program without
    // a JVM, such as one in Termux (`ndk-context: android context was not initialized`).
    //
    // Claude Code's macOS sandbox (`srt`, which sets `SANDBOX_RUNTIME`) seals off the trust
    // daemon, so every handshake would end in `invalid peer certificate: OSStatus -26276`,
    // also for a host its proxy allows (measured with srt 0.0.75). Codex's profile doesn't.
    // Where srt reads the traffic itself, `NODE_EXTRA_CA_CERTS` names its certificate.
    let sealed_off = cfg!(target_os = "macos")
        && std::env::var_os("SANDBOX_RUNTIME").is_some_and(|value| !value.is_empty());
    if cfg!(target_os = "android") || sealed_off {
        Trusted::Alone(certs)
    } else {
        Trusted::BesideSystem(certs)
    }
}

/// The certificates in the file that `NODE_EXTRA_CA_CERTS` names. npm and pnpm trust them
/// because they run on Node. As in Node, a file that can't be used is a warning.
fn node_extra_ca_certs() -> Vec<Certificate> {
    let Some(path) = std::env::var_os("NODE_EXTRA_CA_CERTS").filter(|value| !value.is_empty())
    else {
        return Vec::new();
    };
    let certs = std::fs::read(&path)
        .map_err(|error| ("WARN_NUB_UNREADABLE_CAFILE", error.to_string()))
        .and_then(|pem| {
            Certificate::from_pem_bundle(&pem)
                .map_err(|error| ("WARN_NUB_INVALID_CAFILE", error.to_string()))
        });
    certs.unwrap_or_else(|(code, error)| {
        // Once, though an install builds a client per registry.
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                code,
                "ignoring NODE_EXTRA_CA_CERTS {}: {error}",
                path.display()
            );
        });
        Vec::new()
    })
}

#[cfg(test)]
mod tests {
    /// Both clients are built whatever the variables say. One test, because they belong to
    /// the whole process.
    #[test]
    fn a_client_is_built_without_usable_certificates_from_outside() {
        // SAFETY: this program has no other test.
        let set = |name, value: &std::path::Path| unsafe { std::env::set_var(name, value) };
        let build = |case: &str| {
            let built = super::client_builder().build();
            built.unwrap_or_else(|error| panic!("async, {case}: {error:?}"));
            let built = super::blocking_client_builder().build();
            built.unwrap_or_else(|error| panic!("blocking, {case}: {error:?}"));
        };
        let manifest = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"));
        for file in ["".as_ref(), "/nub/does-not-exist.pem".as_ref(), manifest] {
            set("NODE_EXTRA_CA_CERTS", file);
            build(&format!("NODE_EXTRA_CA_CERTS={}", file.display()));
        }

        // As in `node:26-slim`, which has no `ca-certificates`. Cargo sets both variables for
        // the programs it starts.
        if cfg!(target_os = "linux") {
            set("SSL_CERT_FILE", "/dev/null".as_ref());
            set("SSL_CERT_DIR", "/nub/does-not-exist".as_ref());
            let own = reqwest::Client::builder().build();
            assert!(own.is_err(), "the system still has certificates");
            build("no certificates in the system");
        }
    }
}
