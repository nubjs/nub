//! HTTP client helpers reused across aube crates.
//!
//! The npm registry path is dominated by cold TCP+TLS handshakes,
//! per-origin DNS lookups, and per-request priority noise. Each helper
//! here addresses one of those costs without owning a `reqwest::Client`
//! itself — call sites keep their builders and pass them in.
//!
//! Killswitch convention follows aube-util: every optimization that
//! defaults ON ships an `AUBE_DISABLE_*` env var. Each killswitch is
//! named in the doc comment of the function reading it so cargo doc
//! enumerates them.

pub mod dns;
pub mod prewarm;
pub mod priority;
pub mod race;
pub mod resolve;
pub mod ticket_cache;

/// What every HTTP client of the engine is built from: the trust roots, and no `Referer`
/// after a redirect. It would name the address before, which can hold a token.
pub fn client_builder() -> reqwest::ClientBuilder {
    with_webpki_root_fallback(reqwest::Client::builder().referer(false))
}

/// Add Mozilla's baked-in root bundle as extra trust roots while keeping
/// reqwest's rustls-platform-verifier OS trust store active.
///
/// reqwest 0.13 can merge extra roots with the platform verifier on Unix
/// (except Android) and Windows. On Android the platform verifier resolves
/// the OS trust store through JNI and aborts without a JVM (`ndk-context:
/// android context was not initialized`) — the Termux/CLI case, where no
/// app context exists — so there the webpki roots become the ONLY trust
/// roots (`tls_certs_only`), bypassing the verifier entirely. On other
/// targets, leave the builder alone so client construction does not fail at
/// runtime.
///
/// Compiled to a no-op when the `rustls` feature is not enabled — reqwest's
/// `Certificate`/`tls_certs_merge` APIs only exist with a TLS backend, and
/// this crate leaves that choice to the final binary (the aube binary selects
/// rustls via aube-registry's defaults).
fn with_webpki_root_fallback(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    #[cfg(all(feature = "rustls", any(unix, target_os = "windows")))]
    let certs = webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .map(|cert| {
            reqwest::Certificate::from_der(cert.as_ref())
                // webpki-root-certs is generated as valid DER; failure means the dependency is corrupt.
                .expect("webpki root certificate must be valid DER")
        })
        .collect::<Vec<_>>();

    #[cfg(all(
        feature = "rustls",
        any(all(unix, not(target_os = "android")), target_os = "windows")
    ))]
    {
        // Claude Code's macOS sandbox (`srt`) seals off the trust daemon the
        // platform verifier evaluates against, so every handshake fails with
        // `invalid peer certificate: OSStatus -26276` even though the
        // sandbox's proxy has allowlisted the host (measured with srt
        // 0.0.75; Codex's Seatbelt profile does not block it). There the
        // bundled roots are the only usable trust store. Roots a caller adds
        // afterwards — `NODE_EXTRA_CA_CERTS`, `ca`, `cafile` — still merge
        // in, which is how srt hands over its interception CA when it
        // terminates TLS.
        if cfg!(target_os = "macos")
            && crate::agent_sandbox::detect()
                == Some(crate::agent_sandbox::AgentSandbox::ClaudeCode)
        {
            return builder.tls_certs_only(certs);
        }
        builder.tls_certs_merge(certs)
    }

    #[cfg(all(feature = "rustls", target_os = "android"))]
    {
        builder.tls_certs_only(certs)
    }

    #[cfg(not(all(feature = "rustls", any(unix, target_os = "windows"))))]
    {
        builder
    }
}
