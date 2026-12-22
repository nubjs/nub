//! HTTP download + SHA-256 checksum verification for Node provisioning.
//!
//! Trust model (ratified 2026-05-30 — see
//! `internal/research/node-provisioning-implementation.md` and the spec's Decisions
//! log): HTTPS authenticates that `SHASUMS256.txt` came from nodejs.org; the
//! SHA-256 inside it authenticates the tarball. No GPG gate in v0.1. Verification
//! is mandatory and fail-closed — a missing entry or a mismatch is an error, and
//! callers must verify BEFORE extracting (executables landing on disk).
//!
//! PM provisioning reuses this transport for the npm registry, which (unlike
//! nodejs.org) may be a private mirror requiring an `Authorization` header — the
//! `_auth`-bearing [`fetch_text_auth`] / [`download_to_file_auth`] variants carry
//! it (the credential-free `fetch_text` / `download_to_file` delegate with no
//! auth, so the Node path is untouched). Attempt failures retry a bounded
//! number of times ([`MAX_ATTEMPTS`]); refusals and integrity failures fail fast.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

/// An HTTP `Authorization` credential for a private registry. `Bearer` carries a
/// token (`.npmrc` `_authToken` / `COREPACK_NPM_TOKEN`); `Basic` carries the
/// already-base64-encoded `user:pass` (or the verbatim `.npmrc` `_auth`, which is
/// itself that base64). The value is rendered straight into the header, so the
/// caller owns the encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Auth {
    Bearer(String),
    Basic(String),
}

impl Auth {
    /// The full `Authorization` header value (`Bearer <tok>` / `Basic <b64>`).
    fn header_value(&self) -> String {
        match self {
            Auth::Bearer(tok) => format!("Bearer {tok}"),
            Auth::Basic(b64) => format!("Basic {b64}"),
        }
    }
}

/// Bounded retry for transient transport failures (connection reset mid-stream,
/// DNS, 5xx, timeout). Refusals and integrity mismatches are NOT transient and fail
/// on the first attempt. Three attempts, 1s then 2s apart — the schedule install.sh
/// and install.ps1 use — so a hard failure still surfaces in seconds. A 400ms base
/// gave up after 1.2s, which a macOS CI runner's DNS miss for nodejs.org outlasted.
const MAX_ATTEMPTS: u32 = 3;
const RETRY_BACKOFF: Duration = Duration::from_secs(1);

/// How long a connection may send nothing before it counts as dead and the
/// attempt fails. The limit is on silence, never on total time: a slow download
/// that keeps moving runs to the end. It is the package manager's
/// `fetchStallTimeout` default, and install.sh and install.ps1 use the same one.
const STALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Run a `curl` download with the limits and retries of [`client`]'s. Left alone,
/// curl waits on a silent connection forever. `curl` already names the URL and an
/// `--output`, which each attempt starts over.
///
/// curl's own `--retry` would wait as long as a busy server's `Retry-After` says
/// to. `--retry-max-time` refuses that wait, but curl 8.14 to 8.23 then exit 0
/// with nothing downloaded.
pub fn run_curl(curl: &mut Command) -> std::io::Result<ExitStatus> {
    // A `file://` source is a local copy (the release-asset test seam), and `--head`
    // brings back no body, so only a network URL without it meets the host guard.
    let args = || curl.get_args().filter_map(|arg| arg.to_str());
    if !args().any(|arg| arg == "--head")
        && let Some(url) =
            args().find(|arg| arg.starts_with("https://") || arg.starts_with("http://"))
    {
        nub_host_guard::check_code_fetch("a release asset", url).map_err(std::io::Error::other)?;
    }
    curl.args(["--connect-timeout", "30"])
        .args(["--speed-limit", "1", "--speed-time", "60"])
        .args(["--write-out", "%{http_code}"])
        .stderr(Stdio::inherit());
    let mut attempt = 1;
    loop {
        let out = curl.output()?;
        let refused = String::from_utf8_lossy(&out.stdout)
            .parse::<reqwest::StatusCode>()
            .is_ok_and(|status| status.is_client_error() && !status_is_transient(status));
        if out.status.success() || refused || attempt == MAX_ATTEMPTS {
            return Ok(out.status);
        }
        std::thread::sleep(RETRY_BACKOFF * attempt);
        attempt += 1;
    }
}

/// [`STALL_TIMEOUT`] and [`MAX_ATTEMPTS`] for `wget`, in the short spellings GNU
/// wget and BusyBox share. BusyBox accepts `-t` and still makes one attempt. GNU
/// wget's own defaults are 15 minutes of silence and 20 attempts.
pub const WGET_STALL_ARGS: [&str; 4] = ["-T", "60", "-t", "3"];

/// Blocking HTTP client: rustls (no OpenSSL), native roots so corporate MITM CAs
/// keep working, and `HTTP(S)_PROXY` / `NO_PROXY` honored for free by reqwest.
///
/// The redirect policy blocks an https→http DOWNGRADE on redirect (N1; mirrors
/// the engine's `aube-registry` client). reqwest already strips `Authorization`
/// on a cross-HOST redirect as of 0.12, but an https→http hop to the SAME
/// host+port is not "cross-host" by that check — so a `302` from a good registry
/// to `http://<same-host>/` would otherwise carry the `_authToken` (which
/// `fetch_text_auth` / `download_to_file_auth` attach) into cleartext. The hop
/// cap matches reqwest's own default (≤10) so the only behavior change is the
/// scheme guard. `attempt.stop()` hands the 3xx back as the response, which
/// `error_for_status` passes, so every request through this client also goes
/// through [`refuse_downgrade`].
///
/// The blocking client's `timeout` bounds the wait for the response head and then
/// each read of the body, so it is the stall limit. `text()` and `bytes()` are
/// one read under it, which would cap the whole body: read the body instead.
fn client() -> Result<reqwest::blocking::Client> {
    client_with_stall_timeout(STALL_TIMEOUT)
}

fn client_with_stall_timeout(stall: Duration) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(concat!("nub/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .timeout(stall)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("too many redirects");
            }
            if let Some(prev) = attempt.previous().last() {
                if prev.scheme() == "https" && attempt.url().scheme() != "https" {
                    return attempt.stop();
                }
            }
            attempt.follow()
        }))
        .build()
        .context("building HTTP client")
}

/// Attach the optional `Authorization` header to a request builder.
fn with_auth(
    req: reqwest::blocking::RequestBuilder,
    auth: Option<&Auth>,
) -> reqwest::blocking::RequestBuilder {
    match auth {
        Some(a) => req.header(reqwest::header::AUTHORIZATION, a.header_value()),
        None => req,
    }
}

/// Whether a transport error is worth retrying: a timeout or a
/// connection-level fault (reset / refused / DNS blip) is transient, and so is a
/// failed TLS handshake, which reqwest reports through the same connect error; a
/// redirect-policy error is not. `error_for_status` produces a `status()`-bearing
/// error for non-2xx — those are classified by [`status_is_transient`], not here.
fn err_is_transient(err: &reqwest::Error) -> bool {
    if err.is_timeout() || err.is_connect() {
        return true;
    }
    // A body-read fault mid-stream (peer closed the connection) surfaces as a
    // generic request error with no status — treat it as transient so a dropped
    // tarball stream retries rather than aborting the install.
    err.status().is_none() && !err.is_builder() && !err.is_redirect()
}

/// Retry server errors, request timeouts and rate limits, not refusals such as
/// a missing release or an auth error. Matches both installers.
fn status_is_transient(status: reqwest::StatusCode) -> bool {
    use reqwest::StatusCode;
    status.is_server_error()
        || matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        )
}

/// Fail a response that is the 3xx [`client`]'s redirect policy stopped on. Not
/// transient, and it keeps its status: `attempt.error` would surface as a
/// status-less transport error, which tells a caller with a sibling endpoint
/// (`resolve_version_authed`) not to try it.
fn refuse_downgrade(
    resp: reqwest::blocking::Response,
) -> std::result::Result<reqwest::blocking::Response, Attempt> {
    let location = resp
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok());
    match downgrade_refusal(resp.status(), resp.url(), location) {
        Some(error) => Err(Attempt {
            error,
            transient: false,
            status: Some(resp.status().as_u16()),
        }),
        None => Ok(resp),
    }
}

/// The error for a redirect from an https `from` to any other scheme, or
/// `None` when the response is not one. Only the statuses reqwest follows count,
/// since only those reach the redirect policy.
fn downgrade_refusal(
    status: reqwest::StatusCode,
    from: &reqwest::Url,
    location: Option<&str>,
) -> Option<anyhow::Error> {
    use reqwest::StatusCode;
    let followed = [
        StatusCode::MOVED_PERMANENTLY,
        StatusCode::FOUND,
        StatusCode::SEE_OTHER,
        StatusCode::TEMPORARY_REDIRECT,
        StatusCode::PERMANENT_REDIRECT,
    ];
    if !followed.contains(&status) || from.scheme() != "https" {
        return None;
    }
    let to = from.join(location?).ok()?;
    (to.scheme() != "https").then(|| {
        anyhow::anyhow!(
            "refused a {status} redirect to {to}: a redirect from https must stay on https"
        )
    })
}

/// Brief linear backoff between attempts (no jitter — this is a single-process
/// one-shot provision, not a thundering-herd client).
fn backoff(attempt: u32) {
    std::thread::sleep(RETRY_BACKOFF * attempt);
}

/// GET a small text resource (e.g. `SHASUMS256.txt`), fail-closed on non-2xx.
pub(crate) fn fetch_text(url: &str) -> Result<String> {
    fetch_text_auth(url, None)
}

/// [`fetch_text`] with an optional private-registry `Authorization` header and the
/// bounded transient-failure retry.
pub fn fetch_text_auth(url: &str, auth: Option<&Auth>) -> Result<String> {
    fetch_text_accept_auth(url, None, auth).map_err(|e| e.error)
}

/// A failed text fetch, split by WHERE it failed: `status` carries the HTTP
/// status when the server ANSWERED with a non-2xx (after retries) — the signal a
/// caller can use to fall back to a different endpoint on the same host — and is
/// `None` for a transport-level failure (unreachable host, TLS, timeout), where
/// any sibling-endpoint fallback would only re-run the same doomed connect.
pub struct FetchTextError {
    pub status: Option<u16>,
    pub error: anyhow::Error,
}

/// [`fetch_text_auth`] with an optional `Accept` header (the npm registry varies
/// its packument representation on it) and a status-carrying error so callers can
/// distinguish "endpoint said no" from "host unreachable".
pub fn fetch_text_accept_auth(
    url: &str,
    accept: Option<&str>,
    auth: Option<&Auth>,
) -> std::result::Result<String, FetchTextError> {
    let client = match client() {
        Ok(c) => c,
        Err(e) => {
            return Err(FetchTextError {
                status: None,
                error: e,
            });
        }
    };
    let mut attempt = 0;
    loop {
        attempt += 1;
        let last = attempt >= MAX_ATTEMPTS;
        match try_fetch_text(&client, url, accept, auth) {
            Ok(body) => return Ok(body),
            Err(e) if !last && e.transient => {
                backoff(attempt);
                continue;
            }
            Err(e) => {
                return Err(FetchTextError {
                    status: e.status,
                    error: e.error.context(format!("GET {url}")),
                });
            }
        }
    }
}

/// One `fetch_text` attempt; the [`Attempt`] wrapper tells the retry loop
/// whether the failure is worth another try.
fn try_fetch_text(
    client: &reqwest::blocking::Client,
    url: &str,
    accept: Option<&str>,
    auth: Option<&Auth>,
) -> std::result::Result<String, Attempt> {
    let mut req = with_auth(client.get(url), auth);
    if let Some(media_type) = accept {
        req = req.header(reqwest::header::ACCEPT, media_type);
    }
    let resp = req.send().map_err(Attempt::from_send)?;
    let resp = resp.error_for_status().map_err(Attempt::from_status)?;
    let mut resp = refuse_downgrade(resp)?;
    let mut body = Vec::new();
    resp.read_to_end(&mut body)
        .map_err(|e| Attempt::transient(anyhow::Error::new(e).context("reading response body")))?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// A failed attempt plus whether the retry loop should try again. `status` is
/// the HTTP status when the server answered non-2xx (`None` for transport
/// failures) — surfaced through [`FetchTextError`] for endpoint fallback.
struct Attempt {
    error: anyhow::Error,
    transient: bool,
    status: Option<u16>,
}

impl Attempt {
    fn transient(error: anyhow::Error) -> Self {
        Self {
            error,
            transient: true,
            status: None,
        }
    }
    fn fatal(error: anyhow::Error) -> Self {
        Self {
            error,
            transient: false,
            status: None,
        }
    }
    /// A send/connect/timeout failure (no HTTP status yet).
    fn from_send(err: reqwest::Error) -> Self {
        let transient = err_is_transient(&err);
        Self {
            error: anyhow::Error::new(err),
            transient,
            status: None,
        }
    }
    /// A non-2xx status from `error_for_status`: see [`status_is_transient`].
    fn from_status(err: reqwest::Error) -> Self {
        let transient = err.status().map(status_is_transient).unwrap_or(false);
        let status = err.status().map(|s| s.as_u16());
        Self {
            error: anyhow::Error::new(err),
            transient,
            status,
        }
    }
}

/// The `Installing…` line an installer prints when its download starts. On a
/// terminal the line is left open so the closing line overwrites it, and a
/// finished install shows two lines; elsewhere (CI logs, pipes) each is its own
/// line. Dropping it while open ends the line, so an error the caller prints
/// starts on its own.
pub(crate) struct InstallLine {
    label: &'static str,
    tty: bool,
    announced: bool,
    open: bool,
}

impl InstallLine {
    pub(crate) fn new(label: &'static str) -> Self {
        Self {
            label,
            tty: std::io::IsTerminal::is_terminal(&std::io::stderr()),
            announced: false,
            open: false,
        }
    }

    /// A download progress report. The first one announces the install, with
    /// the size when the server gave one; a retried download reports again and
    /// prints nothing.
    pub(crate) fn progress(&mut self, total: Option<u64>) {
        if self.announced {
            return;
        }
        self.announced = true;
        let size = match total {
            Some(t) => format!(" ({} MB)", t / 1_000_000),
            None => String::new(),
        };
        if self.tty {
            eprint!("{}{size}", self.label);
            self.open = true;
        } else {
            eprintln!("{}{size}", self.label);
        }
    }

    /// Print the closing line. `\r` and clear-to-end-of-line put it over the
    /// open line on a terminal.
    pub(crate) fn finish(mut self, line: std::fmt::Arguments<'_>) {
        let rewrite = if self.tty { "\r\x1b[K" } else { "" };
        self.open = false;
        eprintln!("{rewrite}{line}");
    }
}

impl Drop for InstallLine {
    fn drop(&mut self) {
        if self.open {
            eprintln!();
        }
    }
}

/// Stream `url` into `dest` (not buffered in memory — tarballs are tens of MB),
/// returning the SHA-256 (lowercase hex) of the bytes written. `progress` is
/// called as chunks arrive with `(bytes_so_far, total_len_if_known)` so callers
/// can render a stderr progress line.
pub(crate) fn download_to_file(
    url: &str,
    dest: &Path,
    progress: impl FnMut(u64, Option<u64>),
) -> Result<String> {
    download_to_file_auth(url, dest, None, progress)
}

/// [`download_to_file`] with an optional private-registry `Authorization` header
/// and bounded transient-failure retry. A mid-stream connection drop, a 5xx, or a
/// timeout retries from scratch (the dest file is truncated on each attempt, so a
/// partial body never corrupts the result); a refusal fails fast. The `progress`
/// callback may fire on a doomed attempt — [`InstallLine`] announces on the first
/// report only, so a retried download announces at most once.
pub fn download_to_file_auth(
    url: &str,
    dest: &Path,
    auth: Option<&Auth>,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<String> {
    nub_host_guard::check_code_fetch("a package or runtime archive", url)?;
    let client = client()?;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let last = attempt >= MAX_ATTEMPTS;
        match try_download(&client, url, dest, auth, &mut progress) {
            Ok(sha) => return Ok(sha),
            Err(e) if !last && e.transient => {
                backoff(attempt);
                continue;
            }
            Err(e) => return Err(e.error).with_context(|| format!("downloading {url}")),
        }
    }
}

/// One streamed-download attempt. A non-2xx status or a connect failure before
/// the first byte classifies via [`Attempt`]; a fault *during* the body stream
/// is treated as transient (peer reset mid-tarball is the canonical retryable
/// case). The dest file is (re)created at the top, so a retry starts clean.
fn try_download(
    client: &reqwest::blocking::Client,
    url: &str,
    dest: &Path,
    auth: Option<&Auth>,
    progress: &mut impl FnMut(u64, Option<u64>),
) -> std::result::Result<String, Attempt> {
    // Integrity is verified over the on-disk bytes, so the wire body must BE the
    // published artifact. The client's `gzip` feature (wanted for packument
    // fetches) would otherwise advertise `Accept-Encoding: gzip` here and
    // transparently decompress a `Content-Encoding`d response — inviting a proxy
    // to re-encode an already-compressed tarball and fail the checksum. Ask for
    // identity: artifacts gain nothing from transfer compression.
    let resp = with_auth(client.get(url), auth)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()
        .map_err(Attempt::from_send)?;
    let resp = resp.error_for_status().map_err(Attempt::from_status)?;
    let mut resp = refuse_downgrade(resp)?;
    let total = resp.content_length();

    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let mut file = std::fs::File::create(dest)
        .with_context(|| format!("create {}", dest.display()))
        .map_err(Attempt::fatal)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut written = 0u64;
    loop {
        // A read fault here is a mid-stream transport drop → retry.
        let n = resp.read(&mut buf).map_err(|e| {
            Attempt::transient(anyhow::Error::new(e).context("reading response body"))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        // A local write failure is NOT transient (disk full / read-only) — fail fast.
        file.write_all(&buf[..n])
            .with_context(|| format!("writing {}", dest.display()))
            .map_err(Attempt::fatal)?;
        written += n as u64;
        progress(written, total);
    }
    file.flush().ok();
    Ok(hex_lower(&hasher.finalize()))
}

/// Download a `.tar.xz` and extract it WHILE it streams in (#496): the response
/// bytes are hashed and fed through a bounded channel to an extractor thread, so
/// the wall clock is max(download, decode+extract) instead of their sum. The
/// extraction lands under `stage_parent` (the provisioner's quarantine `.tmp-`
/// work dir) — the caller MUST verify the returned SHA-256 against
/// `SHASUMS256.txt` before committing the tree anywhere, and must discard the
/// work dir on mismatch (`provision_node`'s `WorkGuard` covers every exit path).
/// Returns `(sha256_hex, extracted_top_dir)`.
///
/// Retry mirrors [`download_to_file_auth`]: a mid-stream transport fault or a
/// short body (known `Content-Length`, connection closed early) retries from
/// scratch with a fresh stage dir; an extraction failure (corrupt xz, bomb-cap
/// trip, disk error) is fatal — TLS already guarantees stream integrity, so
/// corrupt bytes won't improve on a retry.
pub fn download_and_extract_tar_xz(
    url: &str,
    stage_parent: &Path,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<(String, PathBuf)> {
    nub_host_guard::check_code_fetch("a runtime archive", url)?;
    let client = client()?;
    let source_name = url.rsplit('/').next().unwrap_or(url).to_string();
    let mut attempt = 0;
    loop {
        attempt += 1;
        let last = attempt >= MAX_ATTEMPTS;
        match try_download_extract(&client, url, &source_name, stage_parent, &mut progress) {
            Ok(ok) => return Ok(ok),
            Err(e) if !last && e.transient => {
                backoff(attempt);
                continue;
            }
            Err(e) => return Err(e.error).with_context(|| format!("downloading {url}")),
        }
    }
}

/// One streamed download+extract attempt. The stage dir is wiped at the top so a
/// retry never extracts on top of a partial tree.
fn try_download_extract(
    client: &reqwest::blocking::Client,
    url: &str,
    source_name: &str,
    stage_parent: &Path,
    progress: &mut impl FnMut(u64, Option<u64>),
) -> std::result::Result<(String, PathBuf), Attempt> {
    // Identity for the same reason as `try_download`: the hash must cover the
    // published bytes, not a transfer re-encoding of them.
    let resp = with_auth(client.get(url), None)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()
        .map_err(Attempt::from_send)?;
    let resp = resp.error_for_status().map_err(Attempt::from_status)?;
    let mut resp = refuse_downgrade(resp)?;
    let total = resp.content_length();

    let stage = stage_parent.join("stream-extract");
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage)
        .with_context(|| format!("create {}", stage.display()))
        .map_err(Attempt::fatal)?;

    // Bounded channel = backpressure: at most 16 × 64 KiB in flight, so a slow
    // disk can't balloon memory and a fast disk never starves the socket.
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(16);
    let extractor = {
        let stage = stage.clone();
        let name = source_name.to_string();
        std::thread::spawn(move || {
            crate::version_management::extract::extract_tar_xz_stream(
                ChannelReader {
                    rx,
                    buf: Vec::new(),
                    pos: 0,
                },
                &name,
                &stage,
            )
        })
    };

    let join_extractor = |h: std::thread::JoinHandle<Result<PathBuf>>| -> Result<PathBuf> {
        h.join()
            .unwrap_or_else(|_| bail!("extractor thread panicked unpacking {source_name}"))
    };

    let mut extractor = Some(extractor);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut written = 0u64;
    let mut transport: std::result::Result<(), Attempt> = Ok(());
    // Set when the extractor exits before the body ends (a send fails). A tar
    // reader legitimately stops at the end-of-archive marker, before trailing
    // padding — then we keep DRAINING the body so the hash covers every byte;
    // an extraction FAILURE stops the download (its error is the story, and the
    // rest of the body is wasted bandwidth).
    let mut early: Option<Result<PathBuf>> = None;
    loop {
        let n = match resp.read(&mut buf) {
            Ok(n) => n,
            Err(e) => {
                // Mid-stream transport drop → retry (after collecting the thread).
                transport = Err(Attempt::transient(
                    anyhow::Error::new(e).context("reading response body"),
                ));
                break;
            }
        };
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        written += n as u64;
        progress(written, total);
        if early.is_none() && tx.send(buf[..n].to_vec()).is_err() {
            // A failed send means the receiver is gone, i.e. the extractor
            // thread already returned — join is immediate.
            let result = join_extractor(extractor.take().expect("joined once"));
            let failed = result.is_err();
            early = Some(result);
            if failed {
                break;
            }
        }
    }
    drop(tx); // signals EOF to the extractor
    let extracted = match early {
        Some(r) => r,
        None => join_extractor(extractor.take().expect("joined once")),
    };

    // Precedence: a transport fault outranks the extractor's (symptomatic,
    // truncated-stream) error; a genuine extraction failure outranks the
    // short-body check (the body IS short because we stopped downloading — a
    // transient retry would just re-download and re-fail, masking the cause);
    // a short-but-cleanly-closed body retries.
    transport?;
    if let Some(t) = total {
        if written != t && extracted.is_ok() {
            return Err(Attempt::transient(anyhow::anyhow!(
                "short response body: got {written} of {t} bytes"
            )));
        }
    }
    match extracted {
        Ok(top) => Ok((hex_lower(&hasher.finalize()), top)),
        Err(e) => Err(Attempt::fatal(e)),
    }
}

/// `Read` over the download→extractor channel: each `recv` hands the next chunk,
/// a disconnected sender is EOF. (The download side never sends an empty chunk.)
struct ChannelReader {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        // `while` (not `if`): an empty chunk must never read as EOF — the
        // download side doesn't send them, but a clean EOF here is load-bearing
        // enough not to rest on that invariant alone.
        while self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// SHA-256 (lowercase hex) of a file already on disk. The production path hashes
/// the stream during download; tests use this to independently verify the result.
#[cfg(test)]
fn sha256_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// Find the expected SHA-256 for `filename` in a `SHASUMS256.txt` body. Each line
/// is `<64-hex>  <filename>` (sha256sum format — two spaces). Returns the
/// lowercase hex, or `None` when the file isn't listed.
fn checksum_for(shasums: &str, filename: &str) -> Option<String> {
    shasums.lines().find_map(|line| {
        let (hash, rest) = line.split_once(char::is_whitespace)?;
        let name = rest.trim_start(); // collapse the leading space(s) before the name
        let valid = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit());
        (valid && name == filename).then(|| hash.to_ascii_lowercase())
    })
}

/// Verify a downloaded artifact's SHA-256 against `SHASUMS256.txt`. Fail-closed:
/// errors when `filename` isn't listed or the hashes differ.
pub(crate) fn verify_checksum(
    actual_sha256_hex: &str,
    shasums: &str,
    filename: &str,
) -> Result<()> {
    let expected = checksum_for(shasums, filename)
        .with_context(|| format!("{filename} is not listed in SHASUMS256.txt — refusing"))?;
    if actual_sha256_hex.eq_ignore_ascii_case(&expected) {
        Ok(())
    } else {
        bail!("checksum mismatch for {filename}: expected {expected}, got {actual_sha256_hex}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_renders_the_authorization_header_value() {
        assert_eq!(
            Auth::Bearer("abc123".into()).header_value(),
            "Bearer abc123"
        );
        // Basic carries the already-encoded credential verbatim.
        assert_eq!(
            Auth::Basic("dXNlcjpwYXNz".into()).header_value(),
            "Basic dXNlcjpwYXNz"
        );
    }

    #[test]
    fn only_server_errors_timeouts_and_rate_limits_retry() {
        use reqwest::StatusCode;
        assert!(status_is_transient(StatusCode::REQUEST_TIMEOUT));
        assert!(status_is_transient(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(status_is_transient(StatusCode::BAD_GATEWAY));
        assert!(status_is_transient(StatusCode::SERVICE_UNAVAILABLE));
        assert!(status_is_transient(StatusCode::TOO_MANY_REQUESTS));
        // Auth/not-found/client errors must fail fast — retrying a 401 just
        // wastes three round-trips against an auth-required mirror.
        assert!(!status_is_transient(StatusCode::UNAUTHORIZED));
        assert!(!status_is_transient(StatusCode::FORBIDDEN));
        assert!(!status_is_transient(StatusCode::NOT_FOUND));
        assert!(!status_is_transient(StatusCode::OK));
    }

    #[test]
    fn a_stopped_https_to_http_redirect_is_an_error_naming_the_redirect() {
        use reqwest::{StatusCode, Url};
        let from = Url::parse("https://registry.example/pkg").unwrap();
        let err = downgrade_refusal(
            StatusCode::FOUND,
            &from,
            Some("http://registry.example/pkg"),
        )
        .expect("a downgrade is refused");
        let msg = err.to_string();
        assert!(msg.contains("302 Found"), "{msg}");
        assert!(msg.contains("http://registry.example/pkg"), "{msg}");
        assert!(msg.contains("must stay on https"), "{msg}");
        // A relative or https target is one the policy followed.
        assert!(downgrade_refusal(StatusCode::FOUND, &from, Some("/other")).is_none());
        assert!(
            downgrade_refusal(
                StatusCode::MOVED_PERMANENTLY,
                &from,
                Some("https://cdn.example/x")
            )
            .is_none()
        );
        // A 3xx reqwest never follows reaches the caller as before.
        assert!(
            downgrade_refusal(
                StatusCode::NOT_MODIFIED,
                &from,
                Some("http://registry.example/")
            )
            .is_none()
        );
        // So does any redirect from a plain-http origin.
        let http = Url::parse("http://registry.example/pkg").unwrap();
        assert!(
            downgrade_refusal(StatusCode::FOUND, &http, Some("http://registry.example/")).is_none()
        );
    }

    // A realistic SHASUMS256.txt slice (two-space separator, real format).
    const SHASUMS: &str = "\
0000000000000000000000000000000000000000000000000000000000000001  node-v22.13.0-linux-x64.tar.xz
abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789  node-v22.13.0-darwin-arm64.tar.xz
not-a-valid-hash  node-v22.13.0-win-x64.zip
";

    #[test]
    fn checksum_for_finds_the_exact_filename() {
        assert_eq!(
            checksum_for(SHASUMS, "node-v22.13.0-darwin-arm64.tar.xz").as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789")
        );
        // Not listed → None.
        assert!(checksum_for(SHASUMS, "node-v22.13.0-linux-arm64.tar.xz").is_none());
        // A malformed hash line is ignored, not accepted.
        assert!(checksum_for(SHASUMS, "node-v22.13.0-win-x64.zip").is_none());
        // No partial/prefix matches.
        assert!(checksum_for(SHASUMS, "node-v22.13.0-darwin-arm64").is_none());
    }

    #[test]
    fn verify_checksum_is_fail_closed() {
        // Match (case-insensitive) → ok.
        assert!(
            verify_checksum(
                "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789",
                SHASUMS,
                "node-v22.13.0-darwin-arm64.tar.xz"
            )
            .is_ok()
        );
        // Mismatch → error.
        assert!(verify_checksum("dead", SHASUMS, "node-v22.13.0-darwin-arm64.tar.xz").is_err());
        // Not listed → error (never silently pass).
        assert!(verify_checksum("whatever", SHASUMS, "node-v22.13.0-linux-arm64.tar.xz").is_err());
    }

    #[test]
    fn sha256_file_matches_known_vector() {
        // SHA-256("abc") — the canonical NIST vector.
        let dir = std::env::temp_dir().join(format!("nub-dl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("abc.txt");
        std::fs::write(&f, "abc").unwrap();
        assert_eq!(
            sha256_file(&f).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Serve one connection: read the request, then write `chunks` with `gap`
    /// before each, and hold the socket open without sending anything else.
    fn serve(chunks: Vec<String>, gap: Duration) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let _ = socket.read(&mut [0u8; 4096]);
            for chunk in chunks {
                std::thread::sleep(gap);
                if socket.write_all(chunk.as_bytes()).is_err() {
                    return;
                }
            }
            // Bound the fixture too, in case the client stops timing out.
            socket
                .set_read_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            let _ = socket.read(&mut [0u8; 1]);
        });
        url
    }

    #[test]
    fn a_silent_connection_fails_as_transient_and_a_slow_one_finishes() {
        let stall = Duration::from_secs(1);
        let client = client_with_stall_timeout(stall).unwrap();
        let dir = std::env::temp_dir().join(format!("nub-dl-stall-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("file");
        let head = "HTTP/1.1 200 OK\r\ncontent-length: 8\r\n\r\n".to_string();
        let at_once = Duration::ZERO;

        for (case, chunks) in [
            ("never answers", vec![]),
            ("stops partway", vec![format!("{head}half")]),
        ] {
            let started = std::time::Instant::now();
            let text = try_fetch_text(&client, &serve(chunks.clone(), at_once), None, None)
                .expect_err(case);
            assert!(text.transient, "{case}: text fetch must retry");
            let file = try_download(
                &client,
                &serve(chunks, at_once),
                &dest,
                None,
                &mut |_, _| {},
            )
            .expect_err(case);
            assert!(file.transient, "{case}: download must retry");
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{case}: took {:?}",
                started.elapsed()
            );
        }

        // Longer than the limit in total, never silent for that long.
        let mut slow = vec![head];
        slow.extend("complete".chars().map(String::from));
        let gap = stall / 5;
        let text = try_fetch_text(&client, &serve(slow.clone(), gap), None, None);
        assert_eq!(text.map_err(|e| e.error).unwrap(), "complete");
        let file = try_download(&client, &serve(slow, gap), &dest, None, &mut |_, _| {});
        file.map_err(|e| e.error).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"complete");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_outage_shorter_than_the_backoff_is_ridden_out() {
        // 503 until 1.5s after the first request, which outlasts a 400ms base's
        // three attempts. A DNS miss takes the same retries and backoff. Timing
        // from the first request, not from bind, means a late client start
        // cannot skip the outage.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut first = None;
            let mut answers = Vec::new();
            for _ in 0..MAX_ATTEMPTS {
                let (mut socket, _) = listener.accept().unwrap();
                let _ = socket.read(&mut [0u8; 4096]);
                let since = first.get_or_insert_with(std::time::Instant::now).elapsed();
                let up = since >= Duration::from_millis(1500);
                let head = if up { "200 OK" } else { "503 Busy" };
                let _ = write!(
                    socket,
                    "HTTP/1.1 {head}\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok"
                );
                answers.push(head);
                if up {
                    break;
                }
            }
            answers
        });
        assert_eq!(fetch_text(&url).unwrap(), "ok");
        let answers = server.join().unwrap();
        assert!(answers.len() > 1, "never retried: {answers:?}");
    }

    /// Answer one connection with each of `responses`, then stop listening.
    fn respond(responses: [&'static str; 2]) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for head in responses {
                let (mut socket, _) = listener.accept().unwrap();
                let _ = socket.read(&mut [0u8; 4096]);
                let _ = write!(
                    socket,
                    "HTTP/1.1 {head}\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok"
                );
            }
        });
        url
    }

    #[test]
    fn curl_retries_a_busy_server_without_its_retry_after_and_never_a_refusal() {
        let dir = std::env::temp_dir().join(format!("nub-dl-curl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let run = |url: &str| {
            let mut curl = Command::new("curl");
            curl.args(["--fail", "--silent", "--noproxy", "*", "--output"])
                .arg(dir.join("file"))
                .arg(url);
            run_curl(&mut curl).unwrap()
        };

        let started = std::time::Instant::now();
        let busy = run(&respond(["503 Busy\r\nretry-after: 30", "200 OK"]));
        assert!(busy.success(), "a 503 is retried: {busy}");
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "waited out the server's Retry-After: {:?}",
            started.elapsed()
        );
        assert!(run(&respond(["408 Request Timeout", "200 OK"])).success());
        let missing = respond(["404 Not Found", "200 OK"]);
        assert!(!run(&missing).success(), "a 404 is final");
        assert!(
            run(&missing).success(),
            "the second response was not consumed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Real-network end-to-end: fetch the actual SHASUMS256.txt for a known
    /// version and confirm `checksum_for` extracts a valid 64-hex for this host's
    /// darwin-arm64 tarball. `#[ignore]` — network, run manually / in the matrix:
    ///   cargo test -p nub-core --lib version_management::download -- --ignored
    #[test]
    #[ignore = "network: fetches real nodejs.org SHASUMS256.txt"]
    fn fetch_real_shasums_and_parse() {
        let body = fetch_text("https://nodejs.org/dist/v22.13.0/SHASUMS256.txt").unwrap();
        let sum = checksum_for(&body, "node-v22.13.0-darwin-arm64.tar.xz")
            .expect("darwin-arm64 listed in real SHASUMS256.txt");
        assert_eq!(sum.len(), 64);
        assert!(sum.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    /// Full real-network flow against THIS host's actual dist tarball: build the
    /// artifact URLs (dogfooding the arch/URL module), stream-download, and
    /// confirm `download_to_file`'s SHA-256 verifies against the real
    /// SHASUMS256.txt — the verify-before-extract gate, end-to-end. ~25 MB,
    /// `#[ignore]`, run manually.
    #[test]
    #[ignore = "network: downloads a real Node tarball (~25MB)"]
    fn download_real_tarball_and_verify() {
        use crate::version_management::{HostTarget, node_artifact, resolve_mirror_base};
        let host = HostTarget::detect().expect("a published host");
        let ver: crate::node::version::NodeVersion = "22.13.0".parse().unwrap();
        let art = node_artifact(&ver, &host, &resolve_mirror_base(&host));
        let shasums = fetch_text(&art.shasums_url).unwrap();
        let dir = std::env::temp_dir().join(format!("nub-dl-real-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join(&art.tarball_filename);
        let sha = download_to_file(&art.tarball_url, &dest, |_, _| {}).unwrap();
        verify_checksum(&sha, &shasums, &art.tarball_filename)
            .expect("real tarball must verify against real SHASUMS256.txt");
        // The streamed hash must equal a fresh hash of the written file.
        assert_eq!(sha256_file(&dest).unwrap(), sha);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
