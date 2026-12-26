use crate::{
    CappedReader, Error, MAX_TARBALL_DECOMPRESSED_BYTES, MAX_TARBALL_ENTRIES,
    MAX_TARBALL_ENTRY_BYTES,
};
use aube_util::NetworkMode;
use aube_util::url::redact_url;
use nub_given_files::output;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Construct a Git subprocess that disables Git's own terminal credential
/// prompts. Credential helpers and configured tokens still work. SSH
/// transports may still prompt independently through the user's SSH client.
pub(crate) fn git_command() -> Command {
    let mut command = Command::new("git");
    command.env("GIT_TERMINAL_PROMPT", "0");
    // Unit tests run git with no user, system or inherited command-scoped
    // config, so a global hook, signing rule, `insteadOf` or
    // `protocol.*.allow` cannot decide a fixture. The global config, HOME
    // and XDG_CONFIG_HOME all point at `/dev/null`, which git (Git for
    // Windows included) reads as an empty file and cannot hold files under,
    // so there is nothing to clean up and nothing to plant.
    #[cfg(test)]
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", "/dev/null")
        .env("XDG_CONFIG_HOME", "/dev/null")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT");
    command
}

/// [`git_command`] for one that may connect. The URL is checked before git sees it, but a
/// `url.<base>.insteadOf` of the user can lead a local one elsewhere, so an offline
/// command's git gets the transport of a local repository alone.
fn git_transport(network: NetworkMode) -> Command {
    let mut command = git_command();
    if network == NetworkMode::Offline {
        command.env("GIT_ALLOW_PROTOCOL", "file");
    }
    command
}

/// Entry-name prefixes for the two git caches, brand-scoped to the active
/// embedder. These directories live under the embedder's own cache root, so a
/// hardcoded `aube` leaf would put the engine's brand inside a host's tree.
/// Writes and the `strip_prefix` read-back both route through these, so the
/// two spellings cannot drift. `prog()` is `"aube"` under the default profile,
/// leaving standalone aube's on-disk layout byte-identical.
fn git_entry_prefix() -> String {
    format!("{}-git-", aube_util::prog())
}

fn codeload_entry_prefix() -> String {
    format!("{}-codeload-", aube_util::prog())
}

fn git_cache_dir() -> PathBuf {
    crate::dirs::cache_dir()
        .map(|d| d.join("git"))
        .unwrap_or_else(std::env::temp_dir)
}

/// The files the cache holds of a commit.
pub struct CachedCheckout {
    pub dir: PathBuf,
    /// The commit's full id.
    pub commit: String,
    /// The hash of the archive the files come from, where that is the one its host has
    /// for the full commit. A clone has none, and neither has Bun's archive.
    pub integrity: Option<String>,
    /// Whether the files come from an archive.
    pub archived: bool,
    /// The own id of the annotated tag at `commit` that it was asked for by.
    pub tag: Option<String>,
}

/// What an earlier install left of `commit`, in full or abbreviated, from the
/// repository at `url`: the archive with the hash `integrity`, or whatever was
/// fetched for a lockfile that records no hash.
pub fn cached_checkout(url: &str, commit: &str, integrity: Option<&str>) -> Option<CachedCheckout> {
    cached_checkout_at(&git_cache_dir(), url, commit, integrity)
}

pub(crate) fn cached_checkout_at(
    git_root: &Path,
    url: &str,
    commit: &str,
    integrity: Option<&str>,
) -> Option<CachedCheckout> {
    let (dir, commit, tag) = if integrity.is_some() {
        let (dir, commit) = codeload_cache_paths(git_root, url, commit, integrity)?;
        (dir, commit, None)
    } else {
        noted_checkout(git_root, url, commit).or_else(|| {
            let (dir, commit) = unnoted_checkout(git_root, url, commit)?;
            Some((dir, commit, None))
        })?
    };
    is_whole(&dir).then(|| CachedCheckout {
        tag,
        ..checkout_at(dir, commit)
    })
}

/// Whether the checkout at `dir` is there with what its files hold. A power cut soon after
/// it was made leaves them empty, which no `package.json` ever is.
fn is_whole(dir: &Path) -> bool {
    let manifest = dir.join("package.json").metadata();
    dir.is_dir() && !manifest.is_ok_and(|manifest| manifest.len() == 0)
}

/// Remove what [`cached_checkout`] finds, with the hash and without it, for a caller that
/// wants the commit fetched again.
pub fn forget_checkout(url: &str, commit: &str, integrity: Option<&str>) {
    forget_checkout_at(&git_cache_dir(), url, commit, integrity);
}

pub(crate) fn forget_checkout_at(
    git_root: &Path,
    url: &str,
    commit: &str,
    integrity: Option<&str>,
) {
    for integrity in [integrity, None] {
        while let Some(cached) = cached_checkout_at(git_root, url, commit, integrity)
            && crate::copies::remove(&cached.dir)
        {}
    }
}

/// The checkout, its commit, and the annotated tag's id that it was asked for by.
fn noted_checkout(
    git_root: &Path,
    url: &str,
    commit: &str,
) -> Option<(PathBuf, String, Option<String>)> {
    let note = std::fs::read_to_string(checkout_note_path(git_root, url, commit)).ok()?;
    let mut fields = note.split(' ');
    let (commit, entry) = (fields.next()?.to_string(), fields.next()?);
    let dir = git_root.join(Path::new(entry).file_name()?);
    Some((dir, commit, fields.next().map(str::to_string)))
}

/// What a Nub that wrote no notes (0.11.7 and earlier) left of `commit`. An entry's name
/// is a hash of what it was made from and the commit's first digits, so it can be told
/// once the rest is known: the clone has its commit, and beside an archive lies its hash.
fn unnoted_checkout(git_root: &Path, url: &str, commit: &str) -> Option<(PathBuf, String)> {
    let commit = commit.to_ascii_lowercase();
    let digits = commit.get(..commit.len().min(12))?;
    let mut entries: Vec<PathBuf> = std::fs::read_dir(git_root)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| {
            let name = dir.file_name().and_then(|name| name.to_str());
            name.and_then(|name| name.rsplit_once('-'))
                .is_some_and(|(_, held)| held.len() == 12 && held.starts_with(digits))
        })
        .collect();
    // An archive comes before a clone, for the hash it has.
    entries.sort();
    let (dir, commit) = entries.into_iter().find_map(|dir| {
        let integrity = read_codeload_integrity(&dir);
        let archive = [None, integrity.as_deref()]
            .into_iter()
            .filter_map(|integrity| codeload_cache_paths(git_root, url, &commit, integrity))
            .find(|(own, _)| *own == dir);
        archive.or_else(|| {
            let head = std::fs::read_to_string(dir.join(".git/HEAD")).ok()?;
            let head = head.trim().to_string();
            let own = clone_cache_path(git_root, url, &head);
            (head.starts_with(&commit) && own == dir).then_some((own, head))
        })
    })?;
    note_checkout(git_root, url, &commit, &commit, &dir);
    Some((dir, commit))
}

fn checkout_at(dir: PathBuf, commit: String) -> CachedCheckout {
    let entry = dir.file_name().unwrap_or_default().to_string_lossy();
    CachedCheckout {
        integrity: read_codeload_integrity(&dir),
        archived: entry.starts_with(&codeload_entry_prefix()),
        dir,
        commit,
        tag: None,
    }
}

fn checkout_note_path(git_root: &Path, url: &str, commit: &str) -> PathBuf {
    let commit = commit.to_ascii_lowercase();
    let key = entry_key(&[url, &commit]);
    git_root.join(format!("{}-commit-{key}", aube_util::prog()))
}

/// Notes that `dir` holds `commit`, asked for as `asked`.
fn note_checkout(git_root: &Path, url: &str, asked: &str, commit: &str, dir: &Path) {
    note_id(git_root, url, commit, commit, dir);
    note_id(git_root, url, asked, commit, dir);
}

/// Notes that `dir` is what `id` names, and holds `commit`. An entry's own name
/// takes the full id, and an archive's its hash too, while npm's lockfile
/// records the commit alone and Bun's seven digits of it. Bun and Yarn Berry
/// pin an annotated tag by the tag's own id, which the note has as well.
fn note_id(git_root: &Path, url: &str, id: &str, commit: &str, dir: &Path) {
    let Some(entry) = dir.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let mut note = format!("{commit} {entry}");
    if id.len() >= 40 && !id.eq_ignore_ascii_case(commit) {
        note = format!("{note} {id}");
    }
    for name in [id, id.get(..7).unwrap_or(id)] {
        let path = checkout_note_path(git_root, url, name);
        if std::fs::read(&path).is_ok_and(|held| held == note.as_bytes()) {
            continue;
        }
        if let Err(e) = aube_util::fs_atomic::atomic_write(&path, note.as_bytes()) {
            debug!("failed to note a git checkout at {}: {e}", path.display());
        }
    }
}

/// Where a clone of `commit`, in full or abbreviated, is kept.
fn clone_cache_path(git_root: &Path, url: &str, commit: &str) -> PathBuf {
    let short = commit.get(..commit.len().min(12)).unwrap_or(commit);
    let key = entry_key(&[url, commit]);
    git_root.join(format!("{}{key}-{short}", git_entry_prefix()))
}

fn entry_key(parts: &[&str]) -> String {
    let digest = blake3::hash(parts.join("\0").as_bytes());
    let head = digest.as_bytes().iter().take(8);
    head.map(|b| format!("{b:02x}")).collect()
}

/// Whether this machine has a git to clone with.
pub fn git_is_installed() -> bool {
    static INSTALLED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        let version = output(git_command().arg("--version"));
        version.is_ok_and(|out| out.status.success())
    });
    *INSTALLED
}

/// Render a git argv tail for error messages with any embedded
/// userinfo stripped. A raw `{args:?}` would otherwise dump the
/// full `git+https://<token>@host/repo.git` URL right back into
/// the error string that ships to CI logs.
fn redact_args(args: &[&str]) -> String {
    let mut s = String::from("[");
    for (i, a) in args.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        s.push('"');
        s.push_str(&redact_url(a));
        s.push('"');
    }
    s.push(']');
    s
}

/// Reject values that would be interpreted by git as an option when
/// handed to a subcommand as a positional argument. Defense against
/// the CVE-2017-1000117 class of argv injection.
///
/// Modern git releases refuse dash-prefixed URLs at the CLI layer,
/// but this check still matters:
///
/// - self-hosted runners still ship older git binaries,
/// - the same helper is reused for committish values fed to
///   `git checkout`, where a `--` terminator can't be used because it
///   would turn the committish into a pathspec.
///
/// A NUL byte is also rejected. It never appears in a legitimate url,
/// ref, or commit, and is a recurring split point for tool pipelines
/// downstream.
pub(crate) fn validate_git_positional(value: &str, kind: &str) -> Result<(), Error> {
    if value.starts_with('-') {
        return Err(Error::Git(format!(
            "refusing to pass {kind} starting with `-` to git: {value:?}"
        )));
    }
    if value.contains('\0') {
        return Err(Error::Git(format!(
            "refusing to pass {kind} containing NUL byte to git"
        )));
    }
    Ok(())
}

/// Whether `url` is a repository on this machine, which needs no network and brings
/// no code the machine doesn't have.
fn is_local_repository(url: &str) -> bool {
    url.starts_with("file://") || Path::new(url).is_absolute()
}

/// Stops an offline command before git connects to `url` for `wanted`.
fn check_network(network: NetworkMode, url: &str, wanted: &str) -> Result<(), Error> {
    if network == NetworkMode::Offline && !is_local_repository(url) {
        return Err(Error::Offline(format!("{wanted} of {}", redact_url(url))));
    }
    Ok(())
}

/// Every ref `url` advertises, as `git ls-remote` prints them: one
/// `<sha>\t<ref>` line each, annotated tags followed by their peeled
/// `<tag>^{}` line. No cache holds them, so an offline command gets
/// [`Error::Offline`].
pub fn git_ls_remote(url: &str, network: NetworkMode) -> Result<String, Error> {
    validate_git_positional(url, "git url")?;
    check_network(network, url, "the list of branches and tags")?;
    // `--` terminates git's own option parsing so an attacker-supplied
    // url that slips a leading `-` past `validate_git_positional` (we
    // don't expect this, but defense in depth) can't land as an option.
    let out = output(git_transport(network).args(["ls-remote", "--", url]))
        .map_err(|e| Error::Git(format!("spawn git ls-remote {}: {e}", redact_url(url))))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(Error::Git(format!(
            "git ls-remote {} failed: {}",
            redact_url(url),
            redact_url(stderr.trim())
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Runs `op` against each of `remotes`, the URLs one repository answers
/// at, in order, and returns the first success. A git failure moves on to
/// the next remote and every one is reported if all fail, except that a
/// repository reached without the commit decides; anything else stops at
/// once.
fn first_remote<'a, T>(
    remotes: &'a [String],
    mut op: impl FnMut(&'a str) -> Result<T, Error>,
) -> Result<T, Error> {
    let mut failures = Vec::new();
    let mut missing = None;
    for remote in remotes {
        match op(remote) {
            Ok(value) => return Ok(value),
            Err(Error::Git(message)) => failures.push(message),
            Err(e @ Error::GitCommitMissing { .. }) => missing = Some(e),
            Err(e) => return Err(e),
        }
    }
    if let Some(missing) = missing {
        return Err(missing);
    }
    Err(Error::Git(if failures.is_empty() {
        "no git remote to fetch from".to_string()
    } else {
        failures.join("; then ")
    }))
}

/// [`git_ls_remote`] on the first of `remotes` that answers, with the URL
/// that did.
pub fn git_ls_first_remote(
    remotes: &[String],
    network: NetworkMode,
) -> Result<(&str, String), Error> {
    first_remote(remotes, |url| Ok((url, git_ls_remote(url, network)?)))
}

/// The full SHA of the abbreviated `commit`, where a branch or a tag of the
/// repository is at it: a host serves no archive for a prefix, and looking one up
/// in the history takes a clone. Otherwise `commit` as it is.
pub fn git_expand_commit(remotes: &[String], commit: &str, network: NetworkMode) -> String {
    let refs = git_ls_first_remote(remotes, network).map(|(_, refs)| refs);
    let full = refs.ok().and_then(|refs| advertised_id(&refs, commit));
    full.unwrap_or_else(|| commit.to_string())
}

/// The id in `git ls-remote` output that starts with `digits`.
fn advertised_id(refs: &str, digits: &str) -> Option<String> {
    let mut ids = refs.lines().filter_map(|line| line.split('\t').next());
    ids.find(|id| id.starts_with(digits)).map(str::to_string)
}

/// Resolve a git ref (branch name, tag, or partial commit) to a full
/// 40-char commit SHA by shelling out to `git ls-remote`. `committish`
/// of `None` means resolve `HEAD`. An input that already looks like a
/// full 40-char hex SHA is returned as-is without touching the network.
///
/// Matches the pnpm flow: try exact ref, then `refs/tags/<ref>`,
/// `refs/heads/<ref>`, falling back to the HEAD of the repo when the
/// caller passes `None`.
///
/// `remotes` are the URLs the repository answers at, tried in order. Only
/// a remote that cannot be listed at all moves on to the next; one that
/// lists no matching ref is the answer, so a mistyped tag does not go on
/// to dial SSH.
pub fn git_resolve_ref(
    remotes: &[String],
    committish: Option<&str>,
    tag_id: TagId,
    network: NetworkMode,
) -> Result<String, Error> {
    for url in remotes {
        validate_git_positional(url, "git url")?;
    }
    // Already a full commit SHA? No network round-trip needed.
    if let Some(c) = committish
        && c.len() == 40
        && c.chars().all(|ch| ch.is_ascii_hexdigit())
    {
        return Ok(c.to_ascii_lowercase());
    }
    // Always list all refs in one shot — filtering server-side with
    // `git ls-remote <url> HEAD` only works when the remote's HEAD
    // symbolic ref resolves, and some hosts (and our bare-repo test
    // fixtures) leave HEAD dangling. Listing everything also lets us
    // fall back to `main` / `master` without a second network call.
    let (url, stdout) = git_ls_first_remote(remotes, network)?;
    let mut head: Option<String> = None;
    let mut main_branch: Option<String> = None;
    let mut master_branch: Option<String> = None;
    let mut first: Option<String> = None;
    for line in stdout.lines() {
        let mut parts = line.split('\t');
        let sha = parts.next().unwrap_or("").trim();
        let name = parts.next().unwrap_or("").trim();
        if sha.is_empty() || name.is_empty() {
            continue;
        }
        if first.is_none() {
            first = Some(sha.to_string());
        }
        match name {
            "HEAD" => head = Some(sha.to_string()),
            "refs/heads/main" => main_branch = Some(sha.to_string()),
            "refs/heads/master" => master_branch = Some(sha.to_string()),
            _ => {}
        }
    }
    if let Some(want) = committish {
        if let Some(sha) = find_ref(&stdout, want, tag_id) {
            return Ok(sha);
        }
        // ls-remote only advertises branches and tags, so an
        // abbreviated commit SHA never matches a ref name. Pass it
        // through unchanged — `git_shallow_clone` resolves the prefix
        // by fetching and running `git checkout`, and the resolver
        // promotes the rev-parsed full SHA back into `GitSource`
        // before writing the lockfile (see `resolve_git_source`).
        //
        // Lower bound is 7 to stay in lockstep with `git_commit_matches`:
        // a shorter prefix would clear this gate but then trip the
        // post-checkout verification with a confusing mismatch error.
        // 7 is also git's own default `core.abbrev`, so anything users
        // copy out of a git UI lands at or above the cutoff.
        let looks_hex =
            want.len() >= 7 && want.len() < 40 && want.chars().all(|c| c.is_ascii_hexdigit());
        if looks_hex {
            let want = want.to_ascii_lowercase();
            // A clone would lead from a tag's own id to its commit.
            let full = (tag_id == TagId::Own).then(|| advertised_id(&stdout, &want));
            return Ok(full.flatten().unwrap_or(want));
        }
        Err(Error::Git(format!(
            "git ls-remote {}: no ref matched {want}",
            redact_url(url)
        )))
    } else {
        head.or(main_branch)
            .or(master_branch)
            .or(first)
            .ok_or_else(|| {
                Error::Git(format!(
                    "git ls-remote {}: no refs advertised",
                    redact_url(url)
                ))
            })
    }
}

/// Which id an annotated tag has: the commit it points at, which a checkout lands
/// on, or its own, by which GitHub names the archive of a tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagId {
    Commit,
    Own,
}

/// The commit `want` names in `git ls-remote` output, looked up in
/// pnpm's order: the ref exactly as advertised (`HEAD`,
/// `refs/heads/main`), then under `refs/` (`pull/1/head`), then a tag,
/// then a branch.
pub(crate) fn find_ref(refs: &str, want: &str, tag_id: TagId) -> Option<String> {
    let advertised = |name: &str| {
        refs.lines().find_map(|line| {
            let (sha, advertised) = line.split_once('\t')?;
            (advertised.trim() == name).then(|| sha.trim().to_string())
        })
    };
    // An annotated tag is advertised as the tag object, then as `<ref>^{}`
    // the commit it points at.
    let peeled =
        |name: &str| (tag_id == TagId::Commit).then(|| advertised(&format!("{name}^{{}}")));
    let lookup = |name: &str| peeled(name).flatten().or_else(|| advertised(name));
    lookup(want)
        .or_else(|| lookup(&format!("refs/{want}")))
        .or_else(|| lookup(&format!("refs/tags/{want}")))
        .or_else(|| lookup(&format!("refs/heads/{want}")))
}

/// Shallow-clone `url` at `commit` into a fresh temp directory and
/// return the temp path. The caller is responsible for removing the
/// returned directory once it's imported into the store.
///
/// Uses the `git init` / `git fetch --depth 1` / `git checkout` dance
/// rather than `git clone --depth 1 --branch` so we can fetch a raw
/// commit hash that isn't advertised as a branch tip — pnpm does the
/// same for exactly this reason.
/// Return true if `url`'s hostname matches any entry in `hosts`
/// using the same exact-match semantics pnpm uses for
/// `git-shallow-hosts`. No wildcards, no subdomain folding —
/// `github.com` does *not* match `api.github.com`.
///
/// Handles the three URL shapes aube actually hands to git:
///   - `https://host/path`, `git://host/path`, `git+https://host/path`
///   - `git+ssh://git@host/path`
///   - `ssh://git@host/path`
///
/// Anything we can't parse (malformed, bare paths) returns `false`,
/// which means "not in the shallow list" — a full clone is the safe
/// default for weird inputs.
pub fn git_host_in_list(url: &str, hosts: &[String]) -> bool {
    let Some(host) = git_url_host(url) else {
        return false;
    };
    hosts.iter().any(|h| h == host)
}

/// Extract the hostname from a git remote URL string. Public for
/// testability; not expected to be useful to external callers.
pub fn git_url_host(url: &str) -> Option<&str> {
    // Strip the scheme if present. `git+` prefixes (`git+https://`,
    // `git+ssh://`) wrap a regular URL — drop them before parsing.
    let rest = url.strip_prefix("git+").unwrap_or(url);
    let after_scheme = match rest.split_once("://") {
        Some((_, r)) => r,
        // No scheme: could be scp-style `git@host:owner/repo.git`,
        // which has no `://`. Handle that below. Anything else (a
        // bare path, a malformed string) has no host.
        None => {
            // scp-style: `user@host:path`
            let (userhost, _) = rest.split_once(':')?;
            let host = userhost
                .rsplit_once('@')
                .map(|(_, h)| h)
                .unwrap_or(userhost);
            if host.is_empty() || host.contains('/') {
                return None;
            }
            return Some(host);
        }
    };
    // Drop optional `user@` prefix.
    let authority = after_scheme
        .split_once('/')
        .map(|(a, _)| a)
        .unwrap_or(after_scheme);
    let host_with_port = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    // Drop optional `:port`. IPv6 literals are wrapped in brackets
    // (`[::1]` / `[::1]:22`) and their address itself contains `:`s,
    // so blindly splitting on the last `:` would slice off part of
    // the address. Detect the bracket form first and pull out what's
    // between `[` and `]`; only plain hostname:port strings fall
    // through to the generic split.
    let host = if let Some(inner) = host_with_port.strip_prefix('[') {
        inner.split_once(']').map(|(h, _)| h).unwrap_or(inner)
    } else {
        host_with_port
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(host_with_port)
    };
    if host.is_empty() { None } else { Some(host) }
}

/// Clone a git repo into a deterministic per-(url, commit) cache dir
/// and check out `commit`. When `shallow` is true, aube uses
/// `fetch --depth 1 origin <sha>` and falls back to a full fetch if
/// the server rejects by-SHA shallow fetches; when false, aube skips
/// straight to the full-fetch path. Callers decide shallow vs. full
/// by consulting the `gitShallowHosts` setting via
/// [`git_host_in_list`].
///
/// Returns `(clone_dir, head_sha)` where `head_sha` is the 40-char
/// `git rev-parse HEAD` of the checked-out tree. Callers can pass
/// `commit` as either a full SHA or an abbreviated hex prefix; the
/// returned SHA is always the canonical full-length form so the
/// resolver can pin the lockfile to it.
///
/// `remotes` are the URLs the repository answers at: the fetch tries each
/// in order, and the first keys the cache, so the checkout is shared
/// whichever remote served it. An offline command gets the cached checkout
/// or [`Error::Offline`].
pub fn git_shallow_clone(
    remotes: &[String],
    commit: &str,
    shallow: bool,
    network: NetworkMode,
) -> Result<(PathBuf, String), Error> {
    git_shallow_clone_at(&git_cache_dir(), remotes, commit, shallow, network)
}

/// Inner form of [`git_shallow_clone`] that takes the cache root
/// explicitly, as [`extract_codeload_tarball_at`] does, so a test can
/// clone into a temp dir without mutating `XDG_CACHE_HOME` under
/// cargo's parallel test threads.
pub(crate) fn git_shallow_clone_at(
    git_root: &Path,
    remotes: &[String],
    commit: &str,
    shallow: bool,
    network: NetworkMode,
) -> Result<(PathBuf, String), Error> {
    for url in remotes {
        validate_git_positional(url, "git url")?;
    }
    let url = remotes
        .first()
        .map(String::as_str)
        .ok_or_else(|| Error::Git("no git remote to fetch from".to_string()))?;
    validate_git_positional(commit, "git commit")?;
    let (dir, head_sha) = clone_into_cache(git_root, remotes, url, commit, shallow, network)?;
    note_checkout(git_root, url, commit, &head_sha, &dir);
    Ok((dir, head_sha))
}

fn clone_into_cache(
    git_root: &Path,
    remotes: &[String],
    url: &str,
    commit: &str,
    shallow: bool,
    network: NetworkMode,
) -> Result<(PathBuf, String), Error> {
    // Deterministic path keyed by url+commit so two callers in the
    // same process (resolver → installer) reuse the same checkout
    // instead of re-cloning. Two different repos that happen to
    // share a commit hash can't collide because the url is in the
    // hash. PID is intentionally NOT in the path — that's what made
    // the old version leak a fresh dir on every call.
    //
    // `shallow` is deliberately *not* part of the cache key: the
    // checkout a full clone leaves behind is a strict superset of
    // the one a shallow clone leaves behind (both have the requested
    // commit at HEAD; only the `.git/shallow` marker and object
    // count differ). Two installs that hit the same (url, commit)
    // under different shallow settings can reuse each other's work,
    // and `import_directory` ignores `.git/` so the store sees
    // identical output either way.
    // Keep git scratch out of world-writable /tmp. Predictable names
    // under $TMPDIR are the classic symlink pre-plant vector. Attacker
    // creates /tmp/<tool>-git-<k>-<c> as a symlink into $HOME/.ssh, then
    // the remove_dir_all below walks right through it and nukes the
    // victim's keys. 0700 on the cache root blocks the same race on a
    // shared user dir.
    std::fs::create_dir_all(git_root).map_err(|e| Error::Io(git_root.to_path_buf(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(git_root, std::fs::Permissions::from_mode(0o700)) {
            warn!(
                "failed to chmod 0700 {}: {e}. Git scratch dir may be world-accessible, check filesystem permissions",
                git_root.display()
            );
        }
    }
    // Cache key derives from `(url, commit_input)`. When the caller
    // passes an abbreviated SHA, the initial target lands under that
    // key; after the clone, we re-key to the canonical full SHA so
    // a follow-up call (typically the installer reading the
    // lockfile-pinned full SHA) hits the same checkout instead of
    // re-cloning.
    let target = clone_cache_path(git_root, url, commit);

    // Fast path: a previous call already finished this (url, commit)
    // pair and left a complete checkout at `target`. Verify cheaply
    // with `git rev-parse HEAD`; if it matches, reuse. A mismatch
    // means we're looking at an abandoned partial-failure stub from
    // an older aube version — it'll get replaced by the atomic
    // rename below. An abbreviated `commit` finds the re-keyed
    // checkout through its note.
    let noted = cached_checkout_at(git_root, url, commit, None).map(|cached| cached.dir);
    for dir in noted.into_iter().chain([target.clone()]) {
        if dir.join(".git").is_dir()
            && is_whole(&dir)
            && let Ok(out) = output(git_command().args(["rev-parse", "HEAD"]).current_dir(&dir))
            && out.status.success()
        {
            let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if named_id(&dir, commit, &head).is_some() {
                return Ok((dir, head));
            }
        }
    }
    check_network(network, url, &format!("commit {commit}"))?;
    // A clone is third-party code arriving; a local repository (a test's bare
    // fixture) is not, so only a remote URL meets the host guard.
    if !is_local_repository(url) {
        aube_util::host_guard::check_code_fetch("a git dependency", url)
            .map_err(|refusal| Error::Git(refusal.to_string()))?;
    }

    // Clone into a scratch dir first and atomically rename into
    // place. This solves two problems simultaneously:
    //   1. Partial-failure cleanup — if any git command fails, we
    //      drop the scratch dir and `target` is untouched, so a
    //      retry starts from a clean slate.
    //   2. Concurrent `aube install` races — two processes won't
    //      collide on `target` because each clones into its own
    //      PID-scoped scratch, and only one `rename` wins. The
    //      loser discovers `target` already has the right HEAD
    //      and reuses it.
    // Random suffix from tempfile::Builder. The old <pid> suffix was
    // guessable, so a local attacker could pre-plant a symlink at the
    // exact scratch path before git init ever ran. CSPRNG bytes make
    // that race unwinnable.
    let entry = target.file_name().unwrap_or_default().to_string_lossy();
    let scratch = tempfile::Builder::new()
        .prefix(&format!("{entry}."))
        .tempdir_in(git_root)
        .map_err(|e| Error::Io(git_root.to_path_buf(), e))?
        .keep();

    let run_in = |dir: &Path, args: &[&str]| -> Result<(), Error> {
        let out = output(git_transport(network).args(args).current_dir(dir))
            .map_err(|e| Error::Git(format!("spawn git {}: {e}", redact_args(args))))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(Error::Git(format!(
                "git {} failed: {}",
                redact_args(args),
                redact_url(stderr.trim())
            )));
        }
        Ok(())
    };

    let do_clone = || -> Result<String, Error> {
        run_in(&scratch, &["init", "-q"])?;
        run_in(&scratch, &["remote", "add", "--", "origin", url])?;
        first_remote(remotes, |remote| {
            run_in(&scratch, &["remote", "set-url", "--", "origin", remote])?;
            // Shallow fetch by raw SHA only works when the remote allows
            // uploads of any reachable object (GitHub/GitLab/Bitbucket
            // do; many self-hosted servers don't). Fall back to a full
            // fetch on any failure. When `shallow` is false — caller
            // said the host isn't on the shallow list — skip the depth=1
            // attempt entirely to avoid a guaranteed-wasted round trip.
            let shallow_ok = shallow
                && run_in(
                    &scratch,
                    &["fetch", "--depth", "1", "-q", "--", "origin", commit],
                )
                .is_ok();
            if !shallow_ok {
                run_in(&scratch, &["fetch", "-q", "--", "origin"])?;
                // A tag on a commit no branch reaches, where release tags
                // often sit, arrives only with `--tags`, which also brings
                // every other tag's history, so it is fetched only when the
                // branches lacked `commit`. Forced, because an earlier remote
                // may have left its own tag of the same name.
                let wanted = format!("{commit}^{{commit}}");
                let has_commit = || run_in(&scratch, &["cat-file", "-e", &wanted]).is_ok();
                if !has_commit() {
                    run_in(
                        &scratch,
                        &["fetch", "-q", "--tags", "--force", "--", "origin"],
                    )?;
                    if !has_commit() {
                        return Err(Error::GitCommitMissing {
                            url: redact_url(remote),
                            commit: commit.to_string(),
                        });
                    }
                }
            }
            // Checked out per remote: a full fetch can succeed from a
            // remote that lacks `commit` (a mirror an `insteadOf` rule
            // points at), and the next remote may have it.
            //
            // `git checkout -- <commit>` treats <commit> as a pathspec, so
            // we cannot use the argv separator here. `validate_git_positional`
            // at function entry already rejected a leading `-` on `commit`.
            run_in(&scratch, &["checkout", "-q", commit])
        })?;
        // Confirm the checkout landed exactly on the expected commit
        // before the scratch clone is renamed into place. Git's own
        // SHA-1 object addressing protects against a server returning
        // a different blob for a given SHA, but a local git
        // misconfiguration (default branch mismatch, rewritten ref,
        // stale reflog) could still leave HEAD on something else —
        // mirrors the defensive check the reuse path at line 1260
        // already performs.
        let out = output(
            git_command()
                .args(["rev-parse", "HEAD"])
                .current_dir(&scratch),
        )
        .map_err(|e| Error::Git(format!("spawn git rev-parse: {e}")))?;
        if !out.status.success() {
            return Err(Error::Git(format!(
                "git rev-parse HEAD failed: {}",
                redact_url(String::from_utf8_lossy(&out.stderr).trim())
            )));
        }
        let actual = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if named_id(&scratch, commit, &actual).is_none() {
            return Err(Error::Git(format!(
                "git clone HEAD {actual} does not match requested commit {commit}"
            )));
        }
        Ok(actual)
    };
    let head_sha = match do_clone() {
        Ok(sha) => sha,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&scratch);
            return Err(e);
        }
    };

    // `rename` is atomic on the same filesystem. Two outcomes:
    //  - Target doesn't exist → we win and it's ours.
    //  - Target already exists (another process raced us, or there
    //    was a stale partial-failure stub above) → rename fails
    //    with ENOTEMPTY/EEXIST. Verify the existing target has our
    //    commit and reuse it; otherwise remove it and retry once.
    match aube_util::fs_atomic::rename_with_retry(&scratch, &target) {
        Ok(()) => Ok((
            canonicalize_clone_dir(&target, commit, &head_sha, git_root, url),
            head_sha,
        )),
        Err(_) => {
            if target.join(".git").is_dir()
                && is_whole(&target)
                && let Ok(out) = output(
                    git_command()
                        .args(["rev-parse", "HEAD"])
                        .current_dir(&target),
                )
                && out.status.success()
            {
                let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if named_id(&target, commit, &head).is_some() {
                    let _ = std::fs::remove_dir_all(&scratch);
                    return Ok((
                        canonicalize_clone_dir(&target, commit, &head, git_root, url),
                        head,
                    ));
                }
            }
            // Stale target — clear and retry the rename. Any
            // remaining race here would be between two installs
            // both trying to replace a stale target, which is still
            // safe because each scratch is PID-scoped.
            let _ = std::fs::remove_dir_all(&target);
            aube_util::fs_atomic::rename_with_retry(&scratch, &target).map_err(|e| {
                let _ = std::fs::remove_dir_all(&scratch);
                Error::Git(format!("rename clone into place: {e}"))
            })?;
            Ok((
                canonicalize_clone_dir(&target, commit, &head_sha, git_root, url),
                head_sha,
            ))
        }
    }
}

/// The full id of the abbreviated `commit` that `checkout` was made from: an annotated
/// tag's own where that is what `commit` names. A clone has the tag. An archive doesn't,
/// and then the repository at `remotes` is asked, unless the tag is known. The checkout is
/// found by the id from now on.
pub fn git_full_id(
    remotes: &[String],
    commit: &str,
    checkout: &CachedCheckout,
    network: NetworkMode,
) -> Option<String> {
    git_full_id_at(&git_cache_dir(), remotes, commit, checkout, network)
}

pub(crate) fn git_full_id_at(
    git_root: &Path,
    remotes: &[String],
    commit: &str,
    checkout: &CachedCheckout,
    network: NetworkMode,
) -> Option<String> {
    let (url, head) = (&remotes[0], &checkout.commit);
    if let Some(tag) = &checkout.tag
        && tag.starts_with(commit)
    {
        return Some(tag.clone());
    }
    let id = if checkout.archived && !git_commit_matches(head, commit) {
        let (_, refs) = git_ls_first_remote(remotes, network).ok()?;
        tag_at(&refs, commit, head)?.to_string()
    } else {
        named_id(&checkout.dir, commit, head)?
    };
    note_checkout(git_root, url, &id, head, &checkout.dir);
    Some(id)
}

/// The id of the annotated tag at `commit` among `refs` that starts with `short`.
pub(crate) fn tag_at<'a>(refs: &'a str, short: &str, commit: &str) -> Option<&'a str> {
    let refs = || refs.lines().filter_map(|line| line.split_once('\t'));
    let leads_to_commit =
        |tag: &str| refs().any(|(id, name)| id == commit && name.strip_suffix("^{}") == Some(tag));
    let mut tags = refs().filter(|(id, name)| id.starts_with(short) && leads_to_commit(name));
    tags.next().map(|(id, _)| id)
}

/// The remote that served a checkout [`git_shallow_clone`] returned, which
/// leaves `origin` on the one that had the commit.
pub fn git_clone_remote(clone_dir: &Path) -> Option<String> {
    let config = ["config", "--local", "--get", "remote.origin.url"];
    let out = output(git_command().args(config).current_dir(clone_dir)).ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Re-key an abbreviated-SHA cache directory to its canonical
/// full-SHA path so a follow-up `git_shallow_clone` call (e.g. the
/// installer reading the lockfile-pinned full SHA) reuses the
/// existing checkout instead of cloning again. No-op when `commit`
/// already matches `head_sha`. Best-effort: if the rename fails
/// (cross-FS, race, perms), leaves the original path intact and
/// the caller pays one extra clone next time.
fn canonicalize_clone_dir(
    target: &Path,
    commit: &str,
    head_sha: &str,
    git_root: &Path,
    url: &str,
) -> PathBuf {
    // Only an abbreviation re-keys. A full id that differs from HEAD names an
    // annotated tag, and keeps its own key so the next lookup by it hits.
    if commit.len() >= head_sha.len() || !git_commit_matches(head_sha, commit) {
        return target.to_path_buf();
    }
    let canonical = clone_cache_path(git_root, url, head_sha);
    if canonical.join(".git").is_dir() {
        if is_whole(&canonical) {
            // Race: another caller already wrote the canonical entry.
            // Drop our duplicate so disk doesn't bloat with two copies.
            let _ = std::fs::remove_dir_all(target);
            return canonical;
        }
        crate::copies::remove(&canonical);
    }
    match aube_util::fs_atomic::rename_with_retry(target, &canonical) {
        Ok(()) => canonical,
        Err(_) => target.to_path_buf(),
    }
}

/// Extract a codeload-style HTTPS tarball (e.g. the bytes of a GET to
/// `https://codeload.github.com/<owner>/<repo>/tar.gz/<sha>`) into a
/// deterministic per-(url, commit) cache directory and return a path
/// shaped like `git_shallow_clone`'s output: the extracted tree at
/// the top level, with the `<owner>-<repo>-<sha>/` wrapper component
/// codeload adds stripped off so callers can join `subpath` and read
/// `package.json` exactly the same way they do for a clone.
///
/// `commit` must be a 40-char SHA — codeload tarballs do not embed
/// `.git/`, so there is no post-extraction `rev-parse HEAD` to verify
/// the extracted tree is the requested commit. The lockfile resolver
/// (or an upstream `git ls-remote`) is responsible for pinning a SHA
/// before this is called. The returned `head_sha` is `commit`
/// lowercased.
///
/// Cache layout uses a separate `<tool>-codeload-` prefix from the
/// `<tool>-git-` prefix `git_shallow_clone` writes (both brand-scoped
/// via `codeload_entry_prefix` / `git_entry_prefix`), so a per-dep
/// fallback from one path to the other doesn't trip on the other
/// caller's marker files.
pub fn extract_codeload_tarball(
    bytes: &[u8],
    url: &str,
    commit: &str,
    integrity: Option<&str>,
) -> Result<(PathBuf, String), Error> {
    extract_codeload_tarball_at(&git_cache_dir(), bytes, url, commit, integrity)
}

/// Compute the deterministic `(target, head_sha)` pair for a
/// `(url, commit)` cache lookup, without touching the FS. Returns
/// `None` for any input shape that `extract_codeload_tarball` would
/// reject with `Err`, so the lookup and write paths agree on which
/// inputs even *can* have a cache entry.
pub(crate) fn codeload_integrity_path(target: &Path) -> PathBuf {
    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| format!("{s}.integrity"))
        .unwrap_or_else(|| format!("{}-codeload.integrity", aube_util::prog()));
    target.with_file_name(file_name)
}

fn codeload_integrity(bytes: &[u8]) -> String {
    crate::sha512_integrity(bytes)
}

pub(crate) fn read_codeload_integrity(target: &Path) -> Option<String> {
    std::fs::read_to_string(codeload_integrity_path(target))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(crate) fn codeload_cache_paths(
    cache_root: &Path,
    url: &str,
    commit: &str,
    integrity: Option<&str>,
) -> Option<(PathBuf, String)> {
    if validate_git_positional(url, "git url").is_err()
        || validate_git_positional(commit, "git commit").is_err()
    {
        return None;
    }
    if commit.len() != 40 || !commit.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let head_sha = commit.to_ascii_lowercase();
    let key = match integrity {
        Some(integrity) => entry_key(&[url, &head_sha, integrity]),
        None => entry_key(&[url, &head_sha]),
    };
    let short = head_sha[..12].to_string();
    Some((
        cache_root.join(format!("{}{key}-{short}", codeload_entry_prefix())),
        head_sha,
    ))
}

/// Inner form of [`extract_codeload_tarball`] that takes the cache
/// root explicitly. Public callers go through the wrapper above so
/// the cache root resolution is uniform; tests pass an in-test
/// `tempfile::tempdir()` directly to avoid mutating `XDG_CACHE_HOME`,
/// which `cargo test`'s default parallel scheduling would race
/// across multiple tests in the same binary.
pub fn extract_codeload_tarball_at(
    git_root: &Path,
    bytes: &[u8],
    url: &str,
    commit: &str,
    integrity: Option<&str>,
) -> Result<(PathBuf, String), Error> {
    let (dir, head_sha) = extract_into_cache(git_root, bytes, url, commit, integrity)?;
    if read_codeload_integrity(&dir).is_none() {
        let _ = std::fs::write(codeload_integrity_path(&dir), codeload_integrity(bytes));
    }
    // The archive for an annotated tag's id says which commit the tag leads to. The one
    // for that commit has another hash.
    let held = archive_commit(bytes).ok().flatten();
    note_id(
        git_root,
        url,
        commit,
        held.as_ref().unwrap_or(&head_sha),
        &dir,
    );
    Ok((dir, head_sha))
}

/// Unpack the archive that Bun installs a GitHub package from, whose hash is `integrity`
/// and which `bun.lock` knows by `id`. It says itself which commit it holds.
///
/// Its hash stays out of the entry, or a resolve would record it for the archive that
/// GitHub has for the full commit.
pub fn extract_bun_archive(
    bytes: &[u8],
    url: &str,
    id: &str,
    integrity: &str,
) -> Result<CachedCheckout, Error> {
    extract_bun_archive_at(&git_cache_dir(), bytes, url, id, integrity)
}

pub fn extract_bun_archive_at(
    git_root: &Path,
    bytes: &[u8],
    url: &str,
    id: &str,
    integrity: &str,
) -> Result<CachedCheckout, Error> {
    let commit = archive_commit(bytes)?
        .ok_or_else(|| Error::Tar(format!("the archive of {id} names no commit")))?;
    let (dir, commit) = extract_into_cache(git_root, bytes, url, &commit, Some(integrity))?;
    note_checkout(git_root, url, id, &commit, &dir);
    Ok(checkout_at(dir, commit))
}

/// The commit an archive was made from: `git archive` opens it with a pax header for the
/// whole archive, whose `comment` is the full id.
fn archive_commit(bytes: &[u8]) -> Result<Option<String>, Error> {
    use std::io::Read;
    let header = flate2::read::GzDecoder::new(bytes).take(64 * 1024);
    let mut archive = tar::Archive::new(header);
    let tar = |e: std::io::Error| Error::Tar(e.to_string());
    let Some(first) = archive.entries().map_err(tar)?.next() else {
        return Ok(None);
    };
    let mut first = first.map_err(tar)?;
    let Some(records) = first.pax_extensions().map_err(tar)? else {
        return Ok(None);
    };
    for record in records {
        let record = record.map_err(tar)?;
        if let (Ok("comment"), Ok(commit)) = (record.key(), record.value())
            && commit.len() == 40
            && commit.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Ok(Some(commit.to_ascii_lowercase()));
        }
    }
    Ok(None)
}

fn extract_into_cache(
    git_root: &Path,
    bytes: &[u8],
    url: &str,
    commit: &str,
    integrity: Option<&str>,
) -> Result<(PathBuf, String), Error> {
    use std::io::Read;
    let (target, head_sha) =
        codeload_cache_paths(git_root, url, commit, integrity).ok_or_else(|| {
        Error::Git(format!(
            "extract_codeload_tarball: invalid (url, commit) — commit must be a full 40-char SHA, got {commit}"
        ))
    })?;
    let key_short = target
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix(codeload_entry_prefix().as_str()))
        .unwrap_or("");

    std::fs::create_dir_all(git_root).map_err(|e| Error::Io(git_root.to_path_buf(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(git_root, std::fs::Permissions::from_mode(0o700)) {
            warn!(
                "failed to chmod 0700 {}: {e}. Git scratch dir may be world-accessible, check filesystem permissions",
                git_root.display()
            );
        }
    }

    // Reuse a prior successful extraction for this exact (url, commit).
    // The atomic-rename pattern below makes a populated `target` always
    // a complete tree — no half-extracted state to worry about.
    if is_whole(&target) {
        return Ok((target, head_sha));
    }

    // Extract into a scratch dir and atomic-rename into place. Same
    // failure-recovery and concurrent-install reasoning as
    // `git_shallow_clone`'s scratch dance.
    let scratch = tempfile::Builder::new()
        .prefix(&format!("{}{key_short}.", codeload_entry_prefix()))
        .tempdir_in(git_root)
        .map_err(|e| Error::Io(git_root.to_path_buf(), e))?
        .keep();

    let extract_into = |target: &Path| -> Result<(), Error> {
        let target = &*aube_util::path::with_literal_names(target);
        let gz = flate2::read::GzDecoder::new(bytes);
        let capped = CappedReader::new(gz, MAX_TARBALL_DECOMPRESSED_BYTES);
        let buffered = std::io::BufReader::with_capacity(256 * 1024, capped);
        let mut archive = tar::Archive::new(buffered);
        let mut entries_seen: usize = 0;
        let mut links: Vec<(PathBuf, PathBuf)> = Vec::new();
        for entry in archive.entries().map_err(|e| Error::Tar(e.to_string()))? {
            entries_seen += 1;
            if entries_seen > MAX_TARBALL_ENTRIES {
                return Err(Error::Tar(format!(
                    "tarball exceeds entry cap of {MAX_TARBALL_ENTRIES}"
                )));
            }
            let mut entry = entry.map_err(|e| Error::Tar(e.to_string()))?;
            // A checkout is a build's input, not yet a package: beside the
            // files it keeps directories, empty ones included, and links.
            let entry_type = entry.header().entry_type();
            if !entry_type.is_dir() && !entry_type.is_symlink() && !crate::is_package_file(&entry) {
                continue;
            }
            let raw_path = entry
                .path()
                .map_err(|e| Error::Tar(e.to_string()))?
                .to_path_buf();
            // Strip the leading `<owner>-<repo>-<sha>/` wrapper
            // codeload prepends. If an entry is at depth 0 (the
            // wrapper directory itself) just create the target dir;
            // if at depth >= 1 lop off the first component.
            let mut comps = raw_path.components();
            let _wrapper = comps.next();
            // Reject any path that would escape the target (`..`,
            // absolute) — `tar::Entry::unpack` does this internally
            // but we're materializing manually so it's our job.
            let mut rel = PathBuf::new();
            for c in comps {
                let std::path::Component::Normal(name) = c else {
                    return Err(Error::Tar(format!(
                        "tarball entry has unsafe path component: {}",
                        raw_path.display()
                    )));
                };
                match name.to_str() {
                    // Before it joins a path, where Windows takes `a:b.js` for a drive.
                    Some(name) if cfg!(windows) => {
                        rel.push(&*aube_util::path::windows_file_name(name));
                    }
                    _ => rel.push(name),
                }
            }
            if rel.as_os_str().is_empty() {
                continue;
            }
            let dest = target.join(&rel);
            if entry_type.is_dir() {
                std::fs::create_dir_all(&dest).map_err(|e| Error::Io(dest.clone(), e))?;
                continue;
            }
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).map_err(|e| Error::Io(parent.to_path_buf(), e))?;
            }
            if entry_type.is_symlink() {
                // Creating one on Windows takes a privilege most accounts
                // lack.
                if cfg!(unix)
                    && let Some(link) = entry.link_name().map_err(|e| Error::Tar(e.to_string()))?
                    && link_stays_inside(&rel, &link)
                {
                    links.push((dest, link.into_owned()));
                } else {
                    debug!("skipping link {} in a checkout", raw_path.display());
                }
                continue;
            }
            let declared = entry
                .header()
                .size()
                .map_err(|e| Error::Tar(e.to_string()))?;
            if declared > MAX_TARBALL_ENTRY_BYTES {
                return Err(Error::Tar(format!(
                    "tarball entry exceeds per-entry cap: {declared} bytes > {MAX_TARBALL_ENTRY_BYTES}"
                )));
            }
            let mut out = std::fs::File::create(&dest).map_err(|e| Error::Io(dest.clone(), e))?;
            let mut limited = entry.by_ref().take(MAX_TARBALL_ENTRY_BYTES);
            std::io::copy(&mut limited, &mut out).map_err(|e| Error::Io(dest.clone(), e))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(mode) = entry.header().mode() {
                    // Mask to 0o755 / 0o644 — codeload archives
                    // sometimes carry executable bits; preserve
                    // them so build scripts work, but never
                    // honor setuid/setgid/sticky.
                    let safe = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
                    let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(safe));
                }
            }
        }
        // Last, so that no entry is written through a link.
        #[cfg(unix)]
        for (dest, link) in links {
            std::os::unix::fs::symlink(link, &dest).map_err(|e| Error::Io(dest, e))?;
        }
        Ok(())
    };

    if let Err(e) = extract_into(&scratch) {
        let _ = std::fs::remove_dir_all(&scratch);
        return Err(e);
    }

    match aube_util::fs_atomic::rename_with_retry(&scratch, &target) {
        Ok(()) => Ok((target, head_sha)),
        Err(_) => {
            // Two concurrent extracts of the same (url, commit) — the
            // loser sees `target` already populated. Drop the loser's
            // scratch and reuse the winner's directory.
            if is_whole(&target) {
                let _ = std::fs::remove_dir_all(&scratch);
                return Ok((target, head_sha));
            }
            let _ = std::fs::remove_dir_all(&target);
            aube_util::fs_atomic::rename_with_retry(&scratch, &target).map_err(|e| {
                let _ = std::fs::remove_dir_all(&scratch);
                Error::Git(format!("rename codeload extract into place: {e}"))
            })?;
            Ok((target, head_sha))
        }
    }
}

/// Whether a link at `rel` in a checkout leads to a place inside it. `..` may
/// only open the target: past a name, which can be a link itself, the path does
/// not say what it climbs out of.
fn link_stays_inside(rel: &Path, target: &Path) -> bool {
    use std::path::Component;
    let mut above = rel.components().count().saturating_sub(1);
    let mut named = false;
    target.components().all(|part| match part {
        Component::CurDir => true,
        Component::Normal(_) => {
            named = true;
            true
        }
        Component::ParentDir if !named && above > 0 => {
            above -= 1;
            true
        }
        _ => false,
    })
}

/// The full id that `requested` names, in full or abbreviated, if `head`, checked
/// out at `dir`, is its commit: that of the commit itself or of an annotated tag
/// object pointing at it. A git dependency on an annotated tag is pinned by the tag
/// object's id in Yarn Berry's lockfile, and by seven digits of it in Bun's.
/// Checking that id out lands on the tagged commit. The id is expanded with
/// `--disambiguate`, which looks at objects alone: `rev-parse` reads a short
/// hex string as a ref name first.
pub(crate) fn named_id(dir: &Path, requested: &str, head: &str) -> Option<String> {
    let rev_parse = |args: &[&str]| {
        output(git_command().arg("rev-parse").args(args).current_dir(dir))
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    if git_commit_matches(head, requested) {
        return Some(head.to_string());
    }
    let objects = (requested.len() >= 7)
        .then(|| rev_parse(&[&format!("--disambiguate={requested}")]))
        .flatten()?;
    let mut tags = objects.lines().filter(|id| {
        let commit = format!("{id}^{{commit}}");
        rev_parse(&["--verify", "--quiet", &commit]).as_deref() == Some(head)
    });
    tags.next().map(str::to_string)
}

pub(crate) fn git_commit_matches(actual: &str, requested: &str) -> bool {
    actual == requested
        || (requested.len() >= 7
            && requested.len() < 40
            && requested.chars().all(|c| c.is_ascii_hexdigit())
            && actual.starts_with(requested))
}
