use aube_util::path::normalize_lexical;
use std::borrow::Cow;
use std::path::{Path, PathBuf};

/// Non-registry source for a locked package.
///
/// When a package comes from a local path (via `file:` or `link:` in
/// `package.json`) it doesn't have a tarball URL or integrity hash, so we
/// record the source separately and let the linker materialize it
/// on-the-fly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalSource {
    /// `file:<dir>` — a directory on disk whose contents should be
    /// hardlink-copied into the virtual store like a normal package.
    /// Path is stored relative to the project root.
    Directory(PathBuf),
    /// `file:<tarball>` — a `.tgz` on disk, extracted into the virtual
    /// store the same way we extract registry tarballs.
    Tarball(PathBuf),
    /// `link:<dir>` — a plain symlink into `node_modules/<name>`, never
    /// materialized into the virtual store. Transitive deps are the
    /// target's responsibility.
    Link(PathBuf),
    /// `portal:<dir>` — a Yarn Berry package portal. The target is a
    /// package on disk, but unlike `link:` its dependencies are still
    /// modeled in the lockfile graph.
    Portal(PathBuf),
    /// `exec:<script>` — a Yarn Berry generator script. The script is
    /// executed at fetch time and writes the package files into a
    /// generated build directory.
    Exec(PathBuf),
    /// `git+https://`, `git+ssh://`, `github:user/repo`, etc. — a
    /// remote git repo. Cloned at fetch time and imported like a
    /// `file:` directory. `url` is the normalized clone URL (what
    /// gets passed to `git clone`). `committish` is the user-written
    /// ref after `#` (branch, tag, or commit; `None` means HEAD).
    /// `resolved` is the 40-char commit SHA that `git ls-remote`
    /// pinned the ref to — the lockfile records this so repeat
    /// installs reproduce bit-for-bit.
    Git(GitSource),
    /// `https://example.com/pkg.tgz` — a remote tarball URL. Fetched
    /// once at resolve time so the resolver can read the enclosed
    /// `package.json` for version + transitive deps and pin the
    /// sha512 integrity. `integrity` stays empty on freshly-parsed
    /// specifiers and is filled in by the resolver after download.
    RemoteTarball(RemoteTarballSource),
}

/// A remote tarball dependency spec. See [`LocalSource::RemoteTarball`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTarballSource {
    pub url: String,
    pub integrity: String,
    pub git_hosted: bool,
}

impl RemoteTarballSource {
    /// Reconstruct the [`GitSource`] a hosted-git tarball stands in for.
    ///
    /// Both the resolver (when it fetches a `github:`/`git+https://…`
    /// dependency through a codeload archive instead of a full clone) and
    /// pnpm v9+ record a hosted git dependency as a remote codeload tarball
    /// with `git_hosted = true` rather than a `{repo, commit}` pair. The
    /// bun and yarn lockfile writers must emit each PM's *git* form for
    /// such a dependency — bun's cold-cache frozen install rejects the
    /// registry-shaped collapse with `IntegrityCheckFailed`, and yarn keys
    /// a git dep by the declared git spec, not the tarball URL — so they
    /// call this to recover the git identity (host URL + resolved SHA +
    /// the codeload tarball's integrity) from the stand-in tarball.
    ///
    /// Returns `None` for an ordinary (non-git) remote tarball — i.e. one
    /// whose URL isn't a recognizable codeload archive form (a provider
    /// codeload host + `/tar.gz/<40-char-sha>` path). Detection is by URL,
    /// not the `git_hosted` flag: a codeload host serves *only* git
    /// archives, and pnpm v9 doesn't reliably set `gitHosted:` on the
    /// resolution it records for a git dep, so keying off the flag alone
    /// would miss the pnpm-conversion path. The committish (the user's
    /// original `#<ref>` tag/branch) is not encoded in the tarball URL, so
    /// it stays `None`; the writers recover the declared git spec from the
    /// manifest.
    pub fn as_hosted_git_source(&self) -> Option<GitSource> {
        let (hosted, sha) = parse_hosted_git_tarball(&self.url)?;
        Some(GitSource {
            url: hosted.https_url(),
            committish: None,
            resolved: sha,
            integrity: (!self.integrity.is_empty()).then(|| self.integrity.clone()),
            subpath: None,
        })
    }
}

/// A git dependency spec. See [`LocalSource::Git`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSource {
    pub url: String,
    pub committish: Option<String>,
    pub resolved: String,
    /// SHA-512 SRI of the hosted tarball bytes when the git source was
    /// fetched through a codeload-style archive. Plain git-clone sources
    /// leave this unset because git object IDs verify the checkout.
    pub integrity: Option<String>,
    /// pnpm `&path:/sub/dir` selector — when set, only this
    /// subdirectory of the cloned repo is treated as the package
    /// root. Stored without leading slash so dep_path hashes are
    /// stable regardless of whether the user wrote `path:/x` or
    /// `path:x`.
    pub subpath: Option<String>,
}

impl GitSource {
    /// Whether `resolved` has only the first digits of a commit. `bun.lock` keeps seven of
    /// a GitHub one, and so does a lockfile that was made from it.
    pub fn is_cut_short(&self) -> bool {
        self.resolved.len() < 40
    }

    /// Whether a hash beside this commit in `pnpm-lock.yaml` or `nub.lock` is of an archive
    /// that an install downloads. pnpm writes none there and ignores one. Nub keeps Bun's
    /// beside the first digits of a commit, and its own for a directory in a repository. Any
    /// other is of what npm packed itself: switches from `package-lock.json` copied it.
    pub fn is_hashed(&self) -> bool {
        self.subpath.is_some() || self.is_cut_short()
    }

    /// Whether both are at one commit of one repository, however its address is spelled.
    /// A fork has the commits of the repository it came from.
    pub fn same_commit(&self, other: &Self) -> bool {
        let identity = |git: &Self| {
            git_source_identity(&format!("{}#{}", pnpm_git_url(&git.url), other.resolved))
        };
        git_commits_match(&self.resolved, &other.resolved) && identity(self) == identity(other)
    }
}

pub fn git_commits_match(left: &str, right: &str) -> bool {
    if left.eq_ignore_ascii_case(right) {
        return true;
    }
    let left = left.trim();
    let right = right.trim();
    if left.len().min(right.len()) < 7
        || !left.bytes().all(|b| b.is_ascii_hexdigit())
        || !right.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return false;
    }
    let left = left.to_ascii_lowercase();
    let right = right.to_ascii_lowercase();
    (left.len() == 40 && right.len() < 40 && left.starts_with(&right))
        || (right.len() == 40 && left.len() < 40 && right.starts_with(&left))
}

impl LocalSource {
    /// The original path (relative to the project root) the user wrote
    /// in `package.json`. `None` for non-path sources like git.
    pub fn path(&self) -> Option<&Path> {
        match self {
            LocalSource::Directory(p)
            | LocalSource::Tarball(p)
            | LocalSource::Link(p)
            | LocalSource::Portal(p)
            | LocalSource::Exec(p) => Some(p),
            LocalSource::Git(_) | LocalSource::RemoteTarball(_) => None,
        }
    }

    /// The protocol kind (`"file"` / `"link"` / `"git"` / `"url"`).
    pub fn kind_str(&self) -> &'static str {
        match self {
            LocalSource::Directory(_) | LocalSource::Tarball(_) => "file",
            LocalSource::Link(_) => "link",
            LocalSource::Portal(_) => "portal",
            LocalSource::Exec(_) => "exec",
            LocalSource::Git(_) => "git",
            LocalSource::RemoteTarball(_) => "url",
        }
    }

    /// Whether this source is pinned to immutable, globally
    /// reproducible content and can therefore be shared across
    /// projects inside aube's global virtual store, exactly like a
    /// registry package.
    ///
    /// `Git` is pinned to a 40-char commit SHA and `RemoteTarball` to
    /// a fetched URL (and, once resolved, an integrity hash), so two
    /// projects that depend on the same one resolve to the same files.
    /// `file:` / `link:` / `portal:` / `exec:` all resolve against a
    /// path inside the depending project, so they stay per-project and
    /// are never promoted into the shared store.
    ///
    /// Load-bearing for global-virtual-store correctness: a registry
    /// package materialized into the shared store points its
    /// dependency siblings at the hashed global path
    /// (`virtual_store_subdir(dep_path)`). If one of those deps were a
    /// git/tarball source that only ever landed in the per-project
    /// `.aube/`, the sibling symlink would dangle and Node's module
    /// walk would silently fall back to some unrelated `<name>` found
    /// higher up the tree.
    pub fn is_globally_shareable(&self) -> bool {
        matches!(self, LocalSource::Git(_) | LocalSource::RemoteTarball(_))
    }

    /// The repository a package is checked out from and built by its own
    /// `prepare`: a git dependency, or a hosted one recorded as its codeload
    /// archive. Its key names a commit, which imports with or without the
    /// output of that `prepare`, so the key vouches for nothing on disk.
    /// Fetch, the install state and both linkers decide by this one answer.
    pub fn git_prepared_source(&self) -> Option<std::borrow::Cow<'_, GitSource>> {
        match self {
            LocalSource::Git(git) => Some(std::borrow::Cow::Borrowed(git)),
            LocalSource::RemoteTarball(tarball) => {
                tarball.as_hosted_git_source().map(std::borrow::Cow::Owned)
            }
            LocalSource::Directory(_)
            | LocalSource::Tarball(_)
            | LocalSource::Link(_)
            | LocalSource::Portal(_)
            | LocalSource::Exec(_) => None,
        }
    }

    pub fn is_git_prepared(&self) -> bool {
        self.git_prepared_source().is_some()
    }

    /// The path as a POSIX-style string with forward-slash separators.
    /// `Path::display()` and `to_string_lossy()` honor the host's
    /// separator (backslash on Windows), which would make `dep_path`
    /// hashes and lockfile `specifier:` strings non-portable: the
    /// same `file:./some/dir` would render as `some\dir` on Windows
    /// and `some/dir` on Unix, producing two different hashes for
    /// the same logical target. Always rendering with `/` keeps
    /// lockfiles cross-platform identical.
    pub fn path_posix(&self) -> String {
        self.path()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default()
    }

    /// The exact `allowBuilds` key that names this source for package `name`, as
    /// pnpm spells it: `dep@file:dep`, `dep@git+<url>#<commit>`. It holds no login.
    /// `BuildPolicy` compares what a key names, so a rule that spells it another
    /// way matches too.
    pub fn source_approval_key(&self, name: &str) -> String {
        let specifier = self.pnpm_specifier();
        format!("{name}@{}", aube_util::url::without_login(&specifier))
    }

    /// The commit-free `<name>@git+<repository>` key that approves every
    /// commit of one repository, which is [`Self::pnpm_specifier`] without the
    /// commit. A hosted-git archive keys as the repository it was cut from, so
    /// one rule covers the dependency whether it was cloned or downloaded, as
    /// pnpm's does.
    pub fn git_repository_approval_key(&self, name: &str) -> Option<String> {
        let url = match self {
            LocalSource::Git(g) => g.url.clone(),
            LocalSource::RemoteTarball(t) => t.as_hosted_git_source()?.url,
            _ => return None,
        };
        let url = pnpm_git_url(&url);
        Some(format!("{name}@{}", aube_util::url::without_login(&url)))
    }

    /// The source as one string: `file:./vendor/foo`, `link:../sibling`, a
    /// tarball's URL, or a git clone's `<url>#<commit>`, which pins the exact
    /// commit regardless of what the user wrote. Always emits POSIX
    /// separators so the resulting lockfile is portable. A pnpm lockfile
    /// spells some of these differently: see [`Self::pnpm_specifier`].
    pub fn specifier(&self) -> String {
        match self {
            LocalSource::Git(g) => match &g.subpath {
                Some(sub) => format!("{}#{}&{}", g.url, g.resolved, subpath_fragment(sub)),
                None => format!("{}#{}", g.url, g.resolved),
            },
            LocalSource::RemoteTarball(t) => t.url.clone(),
            _ => format!("{}:{}", self.kind_str(), self.path_posix()),
        }
    }

    /// A `file:` or `link:` path as pnpm records it: lexically normalized, so
    /// a manifest's `./llink` is `llink`. The graph keeps the manifest's
    /// spelling, which hashes to the same package key, and the reader takes
    /// either form. `portal:` and `exec:`, which pnpm lacks, stay as spelled.
    pub fn pnpm_path(&self) -> String {
        let (LocalSource::Directory(path) | LocalSource::Tarball(path) | LocalSource::Link(path)) =
            self
        else {
            return self.path_posix();
        };
        aube_util::path::normalize_dep_path(&path.to_string_lossy())
    }

    /// [`Self::specifier`] as pnpm spells it: a path as [`Self::pnpm_path`]
    /// gives it, and a git clone as `git+<url>#<commit>`, with an scp-style
    /// `user@host:path` turned into an `ssh://` URL (pnpm's
    /// `createGitHostedPkgId`). This is how a source is written to a lockfile
    /// and named to the user, so a fresh resolve and a read of its lockfile
    /// agree on its identity. `specifier` itself stays as spelled.
    pub fn pnpm_specifier(&self) -> String {
        match self {
            LocalSource::Directory(_) | LocalSource::Tarball(_) | LocalSource::Link(_) => {
                format!("{}:{}", self.kind_str(), self.pnpm_path())
            }
            LocalSource::Git(git) => {
                let specifier = self.specifier();
                format!("{}{}", pnpm_git_url(&git.url), &specifier[git.url.len()..])
            }
            _ => self.specifier(),
        }
    }

    /// This source with the path it has from `project_root`, where `declared_from` is the
    /// directory of the project that declares it. The graph and the lockfiles keep paths so,
    /// whichever project of a workspace declares one, and one `project_root.join` finds it.
    ///
    /// An absolute path becomes relative too, as in npm, pnpm and Bun. Only one on another
    /// Windows drive can't, and stays. The path is normalized, since every spelling of it has
    /// to hash to one [`Self::dep_path`], but the root project's own relative path keeps its
    /// spelling for the lockfile.
    pub fn rebase(&self, declared_from: &Path, project_root: &Path) -> Self {
        let Some(path) = self.path() else {
            return self.clone();
        };
        let is_exec = matches!(self, LocalSource::Exec(_));
        if declared_from == project_root && !path.has_root() && !is_exec {
            return self.clone();
        }
        let path = normalize_lexical(&declared_from.join(path));
        let path = pathdiff::diff_paths(&path, normalize_lexical(project_root)).unwrap_or(path);
        let path = normalize_lexical(&path);
        match self {
            LocalSource::Directory(_) => LocalSource::Directory(path),
            LocalSource::Tarball(_) => LocalSource::Tarball(path),
            LocalSource::Link(_) => LocalSource::Link(path),
            LocalSource::Portal(_) => LocalSource::Portal(path),
            LocalSource::Exec(_) => LocalSource::Exec(path),
            LocalSource::Git(_) | LocalSource::RemoteTarball(_) => self.clone(),
        }
    }

    /// The source that `spec` names in the folder `declared_from`, with the path that a
    /// lockfile of the project at `project_root` has for it. [`Self::parse`] keeps the path as
    /// it is spelled, and that one compares with nothing in a lockfile.
    pub fn declared(spec: &str, declared_from: &Path, project_root: &Path) -> Option<Self> {
        let source = Self::parse(spec, declared_from)?;
        Some(source.rebase(declared_from, project_root))
    }

    /// Whether this one, from a lockfile, has the path of `asked`, which is from
    /// [`Self::declared`]. Nub up to 0.11.8 recorded an absolute path as it was written.
    pub fn has_path_of(&self, asked: &Self, project_root: &Path) -> bool {
        let here = self.rebase(project_root, project_root);
        here.path().is_some() && asked.path().is_some() && here.pnpm_path() == asked.pnpm_path()
    }

    /// Internal FS-safe dep_path used as the key in
    /// `LockfileGraph.packages` and as the `.aube/` subdir name.
    ///
    /// Distinct normalized paths must map to distinct keys (otherwise the
    /// linker would silently mix files between two local packages),
    /// and the result must be a single filesystem component — no
    /// `/`, `\`, `:`, or `..`. Ad-hoc character substitution trips
    /// over cases like `../vendor` vs `__/vendor` or `a.b` vs `a_b`
    /// collapsing to the same string, so we hash the lexically normalized
    /// path bytes and suffix the first 16 hex chars (64 bits — more than
    /// enough to avoid collisions inside a single project). Normalization
    /// also makes equivalent spellings such as `./vendor` and `vendor`
    /// share one package identity without changing their serialized
    /// specifiers.
    ///
    /// The hash input is the POSIX-form path string so a checked-in
    /// lockfile resolves to the same key regardless of which
    /// platform ran `aube install`.
    pub fn dep_path(&self, name: &str) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        match self {
            LocalSource::Git(g) => {
                hasher.update(git_identity_url(&g.url).as_bytes());
                hasher.update(b"#");
                hasher.update(g.resolved.as_bytes());
                if let Some(sub) = &g.subpath {
                    hasher.update(b"&path:/");
                    hasher.update(sub.as_bytes());
                }
            }
            LocalSource::RemoteTarball(t) => {
                hasher.update(t.url.as_bytes());
            }
            LocalSource::Directory(path)
            | LocalSource::Tarball(path)
            | LocalSource::Link(path)
            | LocalSource::Portal(path)
            | LocalSource::Exec(path) => {
                let normalized = normalize_lexical(path);
                let posix = normalized.to_string_lossy().replace('\\', "/");
                hasher.update(posix.as_bytes());
            }
        }
        let digest = hasher.finalize();
        let short: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        format!("{name}@{}+{short}", self.kind_str())
    }

    /// Classify a user-written `file:` / `link:` specifier against the
    /// project root. A bare path counts as `file:`. Returns `None` if `spec` isn't a local specifier.
    /// Resolves the target path relative to `project_root`; a `file:`
    /// target that resolves to a `.tgz` / `.tar.gz` on disk is treated
    /// as a tarball, anything else as a directory.
    pub fn parse(spec: &str, project_root: &Path) -> Option<Self> {
        // Check git first so URLs like `https://host/user/repo.git`
        // aren't swallowed by the broader bare-http tarball check
        // below.
        if let Some((url, committish, subpath)) = parse_git_spec(spec) {
            // `resolved` is filled in by the resolver after running
            // `git ls-remote`. A lockfile round-trip that never
            // re-resolves will leave this empty, which is the sentinel
            // the resolver checks for before calling ls-remote.
            return Some(LocalSource::Git(GitSource {
                url,
                committish,
                resolved: String::new(),
                integrity: None,
                subpath,
            }));
        }
        // Any remaining bare `http(s)://` URL is a remote tarball.
        // npm semantics treat *all* non-git HTTP URLs in a dependency
        // value as tarball URLs, so services that serve tarballs from
        // URLs without a `.tgz` extension (pkg.pr.new, GitHub
        // codeload, etc.) classify correctly here.
        if Self::looks_like_remote_tarball_url(spec) {
            return Some(LocalSource::RemoteTarball(RemoteTarballSource {
                url: spec.to_string(),
                integrity: String::new(),
                git_hosted: false,
            }));
        }
        let (kind, rest) = if let Some(r) = spec.strip_prefix("file:") {
            ("file", r)
        } else if let Some(r) = spec.strip_prefix("link:") {
            ("link", r)
        } else if let Some(r) = spec.strip_prefix("portal:") {
            ("portal", r)
        } else if aube_util::pkg::is_path_spec(spec) {
            ("file", spec)
        } else {
            let r = spec.strip_prefix("exec:")?;
            return Some(LocalSource::Exec(PathBuf::from(r)));
        };
        let rel = aube_util::path::expand_home(rest)?;
        let abs = project_root.join(&rel);
        if kind == "link" {
            return Some(LocalSource::Link(rel));
        }
        if kind == "portal" {
            return Some(LocalSource::Portal(rel));
        }
        if abs.is_file() && Self::path_looks_like_tarball(&rel) {
            return Some(LocalSource::Tarball(rel));
        }
        Some(LocalSource::Directory(rel))
    }

    /// Whether a specifier looks like a direct HTTP(S) URL that should
    /// be fetched as a tarball. Per npm semantics, *any* `http://` or
    /// `https://` URL in a dependency value is a tarball URL — services
    /// like pkg.pr.new, GitHub codeload, and private registries with
    /// auth-token query strings serve tarballs from URLs that don't
    /// carry a `.tgz` extension. Git URLs must already have been
    /// ruled out by the caller (see [`parse_git_spec`]) so a
    /// `.git`-suffixed URL doesn't get misclassified here.
    pub fn looks_like_remote_tarball_url(spec: &str) -> bool {
        spec.starts_with("https://") || spec.starts_with("http://")
    }

    pub fn path_looks_like_tarball(path: &Path) -> bool {
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => return false,
        };
        let lower = name.to_ascii_lowercase();
        lower.ends_with(".tgz") || lower.ends_with(".tar.gz")
    }
}

/// Resolve a transitive dependency's recorded spec *value* to the same
/// `dep_path` key the lockfile parser assigns the target package, for
/// the two content-pinned source kinds that get shared globally (git
/// and remote tarball).
///
/// pnpm records a git / remote-tarball dependency inside a snapshot's
/// `dependencies:` map by its *resolved spec* — `<url>#<sha>` for git,
/// the tarball URL for remote tarballs (e.g. request-promise-core lists
/// `request: https://github.com/request/request.git#<sha>`). The parser,
/// however, keys the package itself under [`LocalSource::dep_path`] — the
/// short `name@git+<hash>` / `name@url+<hash>` form. A naive
/// `format!("{name}@{value}")` lookup therefore points at a key that was
/// never inserted into the graph, so:
///
/// * the linker's sibling symlink dangles (Node resolves the wrong
///   `<name>` or none — the request-promise-core crash), and
/// * the graph hasher skips the child entirely, so neither its content
///   fingerprint nor its build/engine taint cascades into the parent's
///   global-virtual-store hash.
///
/// Mirror `pnpm::read::push_direct`'s keying so the resolved value lands
/// on the exact `dep_path` the package was materialized under. Returns
/// `None` for every other value (plain semver, `file:`, `link:`, npm
/// aliases, …) so callers keep the verbatim `name@value` key those
/// already resolve correctly with.
pub fn shared_local_dep_path(dep_name: &str, dep_value: &str) -> Option<String> {
    // pnpm appends a `(peer@ver)` suffix to some spec values; the parser
    // strips it before classifying the source, so strip it here too.
    //
    // This MUST stay byte-for-byte identical to `pnpm::read::push_direct`'s
    // `classify_version` (`info.version.split('(').next()`), which is what
    // produced the `dep_path` keys in `graph.packages` we're matching
    // against. A "smarter" strip (e.g. only a trailing `(peer@…)` via
    // rfind) would *desync* the two: any value with a non-peer `(` would
    // hash differently here than the key the parser inserted, silently
    // re-skipping that child in the linker and graph hasher. If the
    // first-`(` truncation is ever wrong for a real spec, fix it in
    // `push_direct` and here together — never in isolation.
    let classify = dep_value.split('(').next().unwrap_or(dep_value);
    match LocalSource::parse(classify, Path::new("")) {
        Some(LocalSource::Git(mut git)) => {
            // Snapshot specs carry the pinned commit after `#`, which
            // `parse` records as `committish` rather than `resolved`. The
            // package was keyed with that commit promoted to `resolved`
            // (see `push_direct`), so promote it here too — otherwise the
            // `url#resolved` hash diverges from the package's dep_path.
            if git.resolved.is_empty() {
                git.resolved = git.committish.take()?;
            }
            Some(LocalSource::Git(git).dep_path(dep_name))
        }
        Some(tarball @ LocalSource::RemoteTarball(_)) => Some(tarball.dep_path(dep_name)),
        _ => None,
    }
}

/// Resolve a dependency edge `(name, tail)` to the graph key of the child
/// package node, honoring every reader's storage convention. Returns the
/// first candidate that satisfies `contains` (the caller's "is this a real
/// package key?" predicate), or `None` when the edge points outside the
/// graph (a pruned optional, an unresolved peer, a `link:` target, …).
///
/// Three conventions coexist because the readers disagree on what a
/// dependency *value* holds, and a graph walker that only knows one of
/// them silently drops the others:
///   1. `tail` verbatim — npm/yarn/bun store the full dep_path as the
///      value (`"foo@1.2.3"`).
///   2. `name@tail` — the pnpm reader stores only the tail (`"1.2.3"`),
///      so the key is the name re-joined to it.
///   3. [`shared_local_dep_path`] — git / remote-tarball deps store the
///      resolved URL as the tail, but the node is keyed under the short
///      `name@git+<hash>` / `name@url+<hash>` form. The linker's
///      `materialize` already bridges the edge this way; reachability /
///      marking walkers that skip it prune the entire git/tarball subtree
///      (a content-pinned git/tarball child and everything under it
///      vanishes from the walk once the node is keyed canonically).
pub fn resolve_dep_edge(name: &str, tail: &str, contains: impl Fn(&str) -> bool) -> Option<String> {
    if contains(tail) {
        return Some(tail.to_string());
    }
    let rejoined = format!("{name}@{tail}");
    if contains(&rejoined) {
        return Some(rejoined);
    }
    shared_local_dep_path(name, tail).filter(|key| contains(key))
}

/// Parse a git dependency specifier into `(clone_url, committish)`.
///
/// Recognized forms:
/// - `git+https://host/user/repo.git[#ref]`
/// - `git+ssh://git@host/user/repo.git[#ref]`
/// - `git://host/user/repo.git[#ref]`
/// - `https://host/user/repo.git[#ref]` (only when ending in `.git`)
/// - `https://github.com/user/repo[/tree/ref]`, `https://gitlab.com/group/repo`,
///   `https://bitbucket.org/user/repo` (a hosted repo's web address, see
///   [`hosted_web_git_url`]) → `https://host/…/repo.git`, or `ssh://` for one
///   given over SSH
/// - `user@host:path[.git][#ref]` (scp-form, only for github.com / gitlab.com /
///   bitbucket.org — matches pnpm 11 behavior, where unknown SCP hosts are
///   treated as local paths) → `ssh://user@host/path[.git]`
/// - `github:user/repo[.git][#ref]` → `https://github.com/user/repo.git`
/// - `gitlab:user/repo[.git][#ref]` → `https://gitlab.com/user/repo.git`
/// - `bitbucket:user/repo[.git][#ref]` → `https://bitbucket.org/user/repo.git`
/// - `user/repo[.git][#ref]` (bare GitHub shorthand, npm/pnpm compat)
///   → `https://github.com/user/repo.git`
///
/// Returns `None` for any specifier that doesn't look like a git URL,
/// so the caller can fall through to other protocol parsers.
pub fn parse_git_spec(spec: &str) -> Option<(String, Option<String>, Option<String>)> {
    let (body, mut committish, subpath) = match spec.find('#') {
        Some(idx) => {
            let fragment = parse_git_fragment(&spec[idx + 1..]);
            (&spec[..idx], fragment.committish, fragment.subpath)
        }
        None => (spec, None, None),
    };
    let is_bare_transport = body.starts_with("https://")
        || body.starts_with("http://")
        || body.starts_with("ssh://")
        || body.starts_with("file://");
    let url = if let Some(rest) = body.strip_prefix("git+") {
        // `git+` explicitly tags the URL as git, so the `.git`
        // suffix is optional (GitHub/GitLab accept both forms).
        rest.to_string()
    } else if body.starts_with("git://") {
        body.to_string()
    } else if let Some(scp) = parse_scp_url(body) {
        scp
    } else if let Some(path) = body.strip_prefix("github:") {
        format!("https://github.com/{}.git", strip_dot_git(path))
    } else if let Some(path) = body.strip_prefix("gitlab:") {
        format!("https://gitlab.com/{}.git", strip_dot_git(path))
    } else if let Some(path) = body.strip_prefix("bitbucket:") {
        format!("https://bitbucket.org/{}.git", strip_dot_git(path))
    } else if is_bare_transport && body.ends_with(".git") {
        body.to_string()
    } else if is_bare_transport
        && committish
            .as_deref()
            .is_some_and(|c| c.len() == 40 && c.chars().all(|ch| ch.is_ascii_hexdigit()))
    {
        // Lockfile round-trip form: `specifier()` writes the stored
        // URL verbatim plus `#<sha>`. URLs that dropped the `git+`
        // prefix (and happen to lack `.git`) are disambiguated from
        // plain tarball URLs by the 40-hex committish suffix. Ahead of
        // the hosted web-URL rewrite below: a lockfile edge must re-parse
        // to the URL its package was keyed under, so
        // `https://github.com/org/repo#<sha>` keeps its exact spelling.
        body.to_string()
    } else if let Some((url, tree_ref)) = hosted_web_git_url(body) {
        // As in hosted-git-info, a `/tree/<ref>` path names the ref and
        // the fragment is a page anchor (`/tree/main#readme`).
        if tree_ref.is_some() {
            committish = tree_ref;
        }
        url
    } else if is_bare_github_shorthand(body) {
        // npm/pnpm bare GitHub shorthand: `user/repo` expands to
        // `github:user/repo`. Placed last so all explicit URL/scheme
        // forms above shadow it.
        format!("https://github.com/{}.git", strip_dot_git(body))
    } else {
        return None;
    };
    Some((
        correct_scp_like_ssh_url(&url).into_owned(),
        committish,
        subpath,
    ))
}

/// `user@host:path` as the `ssh://user@host/path` it is short for, on any host.
pub(crate) fn scp_as_ssh_url(address: &str) -> Option<String> {
    let (login, path) = address.split_once(':')?;
    login.contains('@').then(|| format!("ssh://{login}/{path}"))
}

/// A clone URL as pnpm names the repository: behind `git+`, and an SSH address
/// as a URL.
fn pnpm_git_url(url: &str) -> String {
    let url = url.strip_prefix("git+").unwrap_or(url);
    match scp_as_ssh_url(url) {
        Some(url) => format!("git+{url}"),
        None => format!("git+{}", correct_scp_like_ssh_url(url)),
    }
}

/// `url` with its host in lower case: host names don't differ by case, and the
/// rest of a URL can. An absolute path on an SSH server gets one slash, since
/// `host:/srv/dep` as a URL is `host//srv/dep`.
fn normalized_address(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (login, host) = split_login(authority);
    let path = if scheme.ends_with("ssh") {
        Cow::Owned(path.replace("//", "/"))
    } else {
        Cow::Borrowed(path)
    };
    format!("{scheme}://{login}{}{path}", host.to_ascii_lowercase())
}

/// The git repository `source` names, with the ref and the folder it names there,
/// as `git+<repository>[#<ref>[&path:/<folder>]]`. `None` for a source that isn't
/// git.
///
/// One repository has one identity, whichever way it is spelled. A build rule is
/// compared with a package by this, because the two are spelled by different
/// hands: a person writes the rule, and each lockfile format has its own address
/// for what it cloned. A denial that missed a spelling would let the script run.
///
/// GitHub, GitLab and Bitbucket serve a repository over HTTPS and SSH and as an
/// archive of a commit, whatever the case of its name and with or without `.git`,
/// and an install picks among those, so none of it is part of the identity. On
/// another host all of it is: `dep` and `dep.git` can be two repositories there.
/// Only with a commit is `.git` left out, as one commit is the same in both.
pub fn git_source_identity(source: &str) -> Option<String> {
    let (address, pin) = source.split_at(source.find('#').unwrap_or(source.len()));
    let bare = address.strip_prefix("git+").unwrap_or(address);
    // SSH serves nothing but git, so these need no `git+` or `.git` to tell.
    let source = if bare.starts_with("ssh://") || scp_as_ssh_url(bare).is_some() {
        normalized_address(&pnpm_git_url(bare)) + pin
    } else {
        normalized_address(address) + pin
    };
    let (url, commit, folder) = match parse_hosted_git_tarball(&source) {
        Some((hosted, commit)) => (hosted.https_url(), Some(commit), None),
        None => parse_git_spec(&source)?,
    };
    let hosted = parse_hosted_git(&url).map(|hosted| hosted.https_url().to_ascii_lowercase());
    let either_name = hosted.is_some() || commit.is_some();
    let url = hosted.unwrap_or(url);
    let url = aube_util::url::without_login(&url);
    let repository = if either_name {
        strip_dot_git(&url)
    } else {
        &url
    };
    let pin: Vec<String> = commit
        .into_iter()
        .chain(folder.as_deref().map(subpath_fragment))
        .collect();
    Some(if pin.is_empty() {
        format!("git+{repository}")
    } else {
        format!("git+{repository}#{}", pin.join("&"))
    })
}

/// The clone URL a git package is keyed under: [`parse_git_spec`]'s spelling,
/// re-parsed until it settles. A lockfile edge names the package by a URL that
/// [`shared_local_dep_path`] parses before keying, and a stored URL can be one
/// the parser rewrites, sometimes over two passes
/// (`git+https://github.com/org/repo` → `https://github.com/org/repo` →
/// `….git`). Keying on the fixed point gives the stored URL and every URL
/// parsed from it one key; hashing it verbatim left pnpm's SSH
/// `git@github.com:org/repo.git` under an edge `git+ssh://…` naming no package.
fn git_identity_url(url: &str) -> Cow<'_, str> {
    let mut identity = Cow::Borrowed(url);
    for _ in 0..4 {
        match parse_git_spec(&identity) {
            Some((next, _, _)) if next != *identity => identity = Cow::Owned(next),
            _ => break,
        }
    }
    identity
}

/// A GitLab file route outside `/-/`, after a project path of at least two
/// segments: a project upload, `uploads/<secret>/<file>` with a 32-hex secret,
/// or the legacy raw file `raw/<ref>/<file>` (GitLab redirects it to
/// `/-/raw/`). Subgroups make a bare `raw` segment ambiguous, so the raw route
/// also has to name a tarball.
fn is_gitlab_file_route(path: &str) -> bool {
    let segs: Vec<&str> = path.split('/').collect();
    (2..segs.len()).any(|i| match segs[i] {
        "uploads" => segs
            .get(i + 1)
            .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())),
        "raw" => segs.len() >= i + 3 && LocalSource::path_looks_like_tarball(Path::new(path)),
        _ => false,
    })
}

/// The group, with its subgroups, and the repository that a path on gitlab.com
/// names. One without `.git` can be a file that GitLab serves.
fn gitlab_repository(path: &str) -> Option<(&str, &str)> {
    // Names that GitLab gives no project.
    let reserved = path.contains("/-/") || path.starts_with("api/");
    let like_a_file = path.contains("/archive.tar.gz") || is_gitlab_file_route(path);
    if reserved || like_a_file && !path.ends_with(".git") {
        return None;
    }
    path.rsplit_once('/')
}

fn strip_dot_git(path: &str) -> &str {
    path.strip_suffix(".git").unwrap_or(path)
}

/// A URL's `user:password@`, or an empty string, and its host.
fn split_login(authority: &str) -> (&str, &str) {
    authority.split_at(authority.rfind('@').map_or(0, |at| at + 1))
}

/// pnpm reads an `http(s)://` URL on GitHub, GitLab or Bitbucket through
/// hosted-git-info, so a repository's web address with no `.git` is a git
/// dependency, not a tarball. Each host's `extract` rule is mirrored:
/// GitHub takes `/<user>/<repo>[/tree/<ref>]` over https or http, GitLab
/// `/<group>[/<subgroup>…]/<repo>` without `/-/` or `/archive.tar.gz`, and
/// Bitbucket `/<user>/<repo>` without a `/get/` archive, both over https only.
/// `ssh://` names the same repositories, and a login in the URL
/// (`https://<user>:<token>@…`) stays in it.
/// Anything else (`/tarball/…`, `/archive/…`, codeload) stays a tarball.
/// Two deliberate divergences, where the GitLab and Bitbucket rules accept
/// any path under a repository:
/// - GitLab's `/api/…` routes (the documented
///   `/api/v4/projects/<id>/repository/archive?sha=<ref>` download) stay a
///   tarball. pnpm runs `git ls-remote` on `…/archive.git` and fails; `api` is
///   a reserved GitLab group name, so no repository lives there.
/// - A file a repository serves stays a tarball: Bitbucket's
///   `/<owner>/<repo>/{downloads,raw}/…`, where pnpm clones the repository
///   instead, and GitLab's project uploads and legacy raw files (see
///   [`is_gitlab_file_route`]), where it clones a repository named after the
///   file.
///
/// Returns the clone URL and, for GitHub's `/tree/<ref>`, that ref.
fn hosted_web_git_url(body: &str) -> Option<(String, Option<String>)> {
    let (scheme, rest) = body.split_once("://")?;
    let (authority, path) = rest.split_once('/')?;
    let (login, host) = split_login(authority);
    let host = host.to_ascii_lowercase();
    let host = HostedGitHost::from_domain(host.strip_prefix("www.").unwrap_or(&host))?;
    let scheme = match scheme {
        "https" | "ssh" => scheme,
        "http" if host == HostedGitHost::GitHub => "https",
        _ => return None,
    };
    let path = path.split_once('?').map_or(path, |(p, _)| p);
    let (owner, repo, tree_ref) = match host {
        HostedGitHost::GitHub => {
            let mut segs = path.split('/');
            let (owner, repo) = (segs.next()?, segs.next()?);
            let tree_ref = match segs.next() {
                None | Some("") => None,
                Some("tree") => segs.next().filter(|r| !r.is_empty()).map(str::to_string),
                Some(_) => return None,
            };
            (owner, repo, tree_ref)
        }
        HostedGitHost::GitLab => {
            let (owner, repo) = gitlab_repository(path)?;
            (owner, repo, None)
        }
        HostedGitHost::Bitbucket => {
            let mut segs = path.split('/');
            let (owner, repo) = (segs.next()?, segs.next()?);
            if matches!(segs.next(), Some("get" | "downloads" | "raw")) {
                return None;
            }
            (owner, repo, None)
        }
    };
    let repo = strip_dot_git(repo);
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    let domain = host.host_domain();
    let url = format!("{scheme}://{login}{domain}/{owner}/{repo}.git");
    Some((url, tree_ref))
}

/// pnpm's `correctUrl`: in `ssh://git@host:owner/repo.git` the colon starts an
/// SCP-style path, but git reads it as a port and dials host `git@host:owner`.
/// npm's own docs use this form (`git+ssh://git@github.com:npm/cli.git`). A
/// port git itself accepts, digits after an optional `+` or nothing at all,
/// is kept, where pnpm would move it into the path.
///
/// Applied where a URL is parsed ([`parse_git_spec`]) and again where one is
/// used ([`parse_hosted_git`], [`git_remote_urls`]): Yarn Berry's lockfile
/// records this spelling verbatim, and its reader builds a [`GitSource`]
/// without going through [`parse_git_spec`].
fn correct_scp_like_ssh_url(url: &str) -> Cow<'_, str> {
    let (git_plus, rest) = url
        .strip_prefix("git+")
        .map_or(("", url), |rest| ("git+", rest));
    let Some(rest) = rest.strip_prefix("ssh://") else {
        return Cow::Borrowed(url);
    };
    let authority = rest
        .split_once('/')
        .map_or(rest, |(authority, _)| authority);
    let Some(colon) = authority.rfind(':') else {
        return Cow::Borrowed(url);
    };
    let port = &authority[colon + 1..];
    let digits = port.strip_prefix('+').unwrap_or(port);
    let is_port =
        port.is_empty() || (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
    // A colon in the userinfo (`user:pass@host`) or inside an IPv6 literal
    // (`[::1]`) is not the host's.
    if is_port || port.contains(['@', ']']) {
        return Cow::Borrowed(url);
    }
    Cow::Owned(format!(
        "{git_plus}ssh://{}/{}",
        &authority[..colon],
        &rest[colon + 1..]
    ))
}

/// The URLs to hand `git` for a stored clone URL, in the order to try them.
/// A hosted repo goes over HTTPS first, so a host with no SSH key can install
/// a public one, and over SSH second, so a private one installs on a host
/// whose only credential is an SSH key; npm and pnpm do the same. Anything
/// else keeps its transport, with the `git+` tag dropped (git knows
/// `git+ssh://` but no `git+https://` or `git+file://`) and an SCP-style path
/// after `ssh://` corrected.
pub fn git_remote_urls(url: &str) -> Vec<String> {
    if let Some(hosted) = parse_hosted_git(url) {
        return vec![hosted.https_url(), hosted.ssh_url()];
    }
    let url = correct_scp_like_ssh_url(url);
    vec![url.strip_prefix("git+").unwrap_or(&url).to_string()]
}

/// `user/repo` — a single `/`, both segments non-empty, ASCII
/// alphanumeric + `_.-` only, owner doesn't start with `.` so
/// single-component relative paths (`./repo`, `../repo`) are rejected.
/// Excludes scoped npm names (`@scope/pkg`) and file paths. Other
/// URL/SCP forms are ruled out by placement order in `parse_git_spec`.
fn is_bare_github_shorthand(body: &str) -> bool {
    let Some((owner, repo)) = body.split_once('/') else {
        return false;
    };
    !owner.is_empty()
        && !owner.starts_with('.')
        && !repo.is_empty()
        && !repo.contains('/')
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// A git URL that maps to one of the three "hosted" providers npm /
/// pnpm both special-case (github / gitlab / bitbucket). For these
/// hosts a public read can be served as a flat HTTPS tarball over
/// `codeload.github.com` (or each host's equivalent), bypassing `git`
/// entirely. The lockfile's stored URL is canonical-identity only —
/// pnpm and npm both re-derive the fetch URL from `(host, owner,
/// repo)` on every install rather than dialing whatever scheme
/// happens to be in `resolved:`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedGit {
    pub host: HostedGitHost,
    /// What an HTTPS URL logs in with, up to its `@`, or empty.
    pub login: String,
    /// A user or an organization. On GitLab also a group with its subgroups,
    /// as in `group/subgroup`.
    pub owner: String,
    pub repo: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostedGitHost {
    GitHub,
    GitLab,
    Bitbucket,
}

impl HostedGit {
    /// `https://github.com/<owner>/<repo>.git` — the form `git fetch`
    /// can dial without an SSH key, with the stored URL's login if it has
    /// one. Used as the runtime fetch URL when the lockfile's stored URL is
    /// `git+ssh://git@…` (npm canonical identity) but the actual install
    /// host has no SSH configured.
    pub fn https_url(&self) -> String {
        let (login, host) = (&self.login, self.host.host_domain());
        format!("https://{login}{host}/{}/{}.git", self.owner, self.repo)
    }

    /// The URL npm records: its SSH one whatever protocol the spec used, or
    /// the HTTPS one if that carries a login, which SSH would lose.
    pub fn npm_url(&self) -> String {
        if self.login.is_empty() {
            self.ssh_url()
        } else {
            self.https_url()
        }
    }

    pub fn same_repository(&self, other: &Self) -> bool {
        (self.host, &self.owner, &self.repo) == (other.host, &other.owner, &other.repo)
    }

    /// `ssh://git@github.com/<owner>/<repo>.git` — the provider's
    /// sshurl identity, which npm records (behind a `git+` tag) as the
    /// `resolved` of every hosted git dep regardless of the protocol
    /// the spec used (hosted-git-info's default representation). The
    /// npm lockfile writer derives its canonical `resolved` from this
    /// so a follow-up `npm install` doesn't rewrite the line.
    pub fn ssh_url(&self) -> String {
        let host = self.host.host_domain();
        format!("ssh://git@{host}/{}/{}.git", self.owner, self.repo)
    }

    /// `git@github.com:<owner>/<repo>.git`, how pnpm records a repository on
    /// one of these hosts that it reached over SSH.
    pub fn scp_url(&self) -> String {
        let host = self.host.host_domain();
        format!("git@{host}:{}/{}.git", self.owner, self.repo)
    }

    /// `https://codeload.github.com/<owner>/<repo>/tar.gz/<sha>` (or
    /// each host's equivalent) — a flat HTTPS tarball at the given
    /// commit. Returns `None` unless `committish` is a 40-char hex
    /// SHA, since the codeload path can't be verified after extraction
    /// without `.git/` metadata. Branch / tag names round-trip through
    /// `git ls-remote` to get pinned to a SHA first. A repository in a GitLab
    /// subgroup is cloned, and lockfiles record it as a clone.
    pub fn tarball_url(&self, committish: &str) -> Option<String> {
        if committish.len() != 40
            || !committish.chars().all(|c| c.is_ascii_hexdigit())
            || self.owner.contains('/')
        {
            return None;
        }
        let sha = committish.to_ascii_lowercase();
        Some(match self.host {
            HostedGitHost::GitHub => format!(
                "https://codeload.github.com/{}/{}/tar.gz/{sha}",
                self.owner, self.repo
            ),
            HostedGitHost::GitLab => format!(
                "https://gitlab.com/{}/{}/-/archive/{sha}/{}-{sha}.tar.gz",
                self.owner, self.repo, self.repo
            ),
            HostedGitHost::Bitbucket => format!(
                "https://bitbucket.org/{}/{}/get/{sha}.tar.gz",
                self.owner, self.repo
            ),
        })
    }

    /// The archive that Bun installs a GitHub repository from, by the id `bun.lock` has:
    /// some digits of a commit, or of an annotated tag. Other bytes than
    /// [`Self::tarball_url`]'s for the same commit, whose root folder has another name.
    pub fn bun_archive_url(&self, id: &str) -> Option<String> {
        let is_id = id.len() >= 7 && id.chars().all(|c| c.is_ascii_hexdigit());
        (self.host == HostedGitHost::GitHub && is_id).then(|| {
            let (owner, repo) = (&self.owner, &self.repo);
            format!("https://codeload.github.com/{owner}/{repo}/legacy.tar.gz/{id}")
        })
    }
}

impl HostedGitHost {
    fn from_domain(domain: &str) -> Option<Self> {
        match domain {
            "github.com" => Some(HostedGitHost::GitHub),
            "gitlab.com" => Some(HostedGitHost::GitLab),
            "bitbucket.org" => Some(HostedGitHost::Bitbucket),
            _ => None,
        }
    }

    pub fn host_domain(self) -> &'static str {
        match self {
            HostedGitHost::GitHub => "github.com",
            HostedGitHost::GitLab => "gitlab.com",
            HostedGitHost::Bitbucket => "bitbucket.org",
        }
    }
}

/// Parse a clone URL — in any form `parse_git_spec` accepts as input
/// or produces as output — into its `(host, owner, repo)` components,
/// when the host is one of the three providers npm / pnpm route
/// through HTTPS tarballs. Returns `None` for any other host (including
/// self-hosted GitLab / Gitea / Bitbucket Data Center): those still
/// need a real `git clone` because no codeload-style HTTP archive is
/// available.
///
/// Accepts:
/// - `https://github.com/owner/repo[.git]`
/// - `git+https://github.com/owner/repo[.git]`
/// - `git://github.com/owner/repo[.git]`
/// - `ssh://git@github.com/owner/repo[.git]`
/// - `git+ssh://git@github.com/owner/repo[.git]` (npm canonical lockfile form)
/// - `git+ssh://git@github.com:owner/repo[.git]` (an SCP-style path after
///   `ssh://`, which Yarn Berry's lockfile keeps verbatim)
/// - `git@github.com:owner/repo[.git]` (scp shorthand, in case a caller
///   parses raw lockfile fields without going through `parse_git_spec`)
pub fn parse_hosted_git(url: &str) -> Option<HostedGit> {
    let url = correct_scp_like_ssh_url(url);
    let body = url.strip_prefix("git+").unwrap_or(&url);
    let after_scheme = if let Some(rest) = body.strip_prefix("https://") {
        rest
    } else if let Some(rest) = body.strip_prefix("http://") {
        rest
    } else if let Some(rest) = body.strip_prefix("ssh://") {
        rest
    } else if let Some(rest) = body.strip_prefix("git://") {
        rest
    } else {
        // scp shorthand `user@host:path` — not produced by parse_git_spec
        // but accepted defensively in case a raw lockfile string ever
        // bypasses it.
        let scp_path = parse_scp_url(body)?;
        return parse_hosted_git(&scp_path);
    };
    let (authority, path) = after_scheme.split_once('/')?;
    let (login, host) = split_login(authority);
    // SSH logs in as `git`, with a key.
    let login = if body.starts_with("http") { login } else { "" };
    let host = HostedGitHost::from_domain(host)?;
    // Only GitLab nests groups. A deeper path elsewhere names no repository.
    let (owner, repo) = match host {
        HostedGitHost::GitLab => gitlab_repository(path)?,
        HostedGitHost::GitHub | HostedGitHost::Bitbucket => path
            .split_once('/')
            .filter(|(_, repo)| !repo.contains('/'))?,
    };
    let repo = strip_dot_git(repo);
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(HostedGit {
        host,
        login: login.to_string(),
        owner: owner.to_string(),
        repo: repo.to_string(),
    })
}

/// Invert [`HostedGit::tarball_url`]: parse a codeload-style hosted-git
/// archive URL back into its `(HostedGit, sha)` parts. pnpm v9+ records a
/// git dependency as a flat HTTPS tarball
/// (`resolution: {tarball: https://codeload.github.com/<owner>/<repo>/tar.gz/<sha>}`)
/// rather than a `{repo, commit}` pair, which would otherwise classify as a
/// plain remote tarball and lose the dependency's git identity — collapsing
/// it into a registry-shaped entry that bun's cold-cache frozen install
/// rejects (`IntegrityCheckFailed`) and that yarn keys by the tarball URL.
/// Recovering `(owner, repo, sha)` here lets the reader rebuild a
/// [`GitSource`] so the bun/yarn writers emit each PM's accepted git form.
///
/// Returns `None` for any non-codeload URL (a genuine remote tarball stays a
/// remote tarball) or a SHA that isn't 40 hex chars.
pub fn parse_hosted_git_tarball(url: &str) -> Option<(HostedGit, String)> {
    parse_hosted_git_archive(url)
        .filter(|(_, sha)| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|(hosted, sha)| (hosted, sha.to_ascii_lowercase()))
}

/// [`parse_hosted_git_tarball`] for an archive of any ref, returned as written.
pub(crate) fn parse_hosted_git_archive(url: &str) -> Option<(HostedGit, &str)> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let before_query = rest.split_once('?').map_or(rest, |(b, _)| b);
    let (host, path) = before_query.split_once('/')?;
    let (host, owner, repo, sha) = match host.to_ascii_lowercase().as_str() {
        // `codeload.github.com/<owner>/<repo>/tar.gz/<sha>`
        "codeload.github.com" => {
            let mut segs = path.splitn(4, '/');
            let owner = segs.next()?;
            let repo = segs.next()?;
            if segs.next()? != "tar.gz" {
                return None;
            }
            (HostedGitHost::GitHub, owner, repo, segs.next()?)
        }
        // `gitlab.com/api/v4/projects/<owner>%2F<repo>/repository/archive.tar.gz?sha=<sha>`,
        // as pnpm wrote it up to 11.0. It takes `ref=` for the same, and 9.0
        // encodes the slash twice in a key.
        "gitlab.com" if path.starts_with("api/v4/projects/") => {
            let project = path
                .strip_prefix("api/v4/projects/")?
                .strip_suffix("/repository/archive.tar.gz")?;
            let (owner, repo) = project
                .rsplit_once("%2F")
                .or_else(|| project.rsplit_once("%252F"))?;
            let (_, query) = rest.split_once('?')?;
            let sha = query
                .strip_prefix("sha=")
                .or_else(|| query.strip_prefix("ref="))?;
            (HostedGitHost::GitLab, owner, repo, sha)
        }
        // `gitlab.com/<owner>/<repo>/-/archive/<sha>/<repo>-<sha>.tar.gz`
        "gitlab.com" => {
            let (head, _file) = path.rsplit_once('/')?;
            let (repo_path, sha) = head.rsplit_once('/')?;
            let owner_repo = repo_path.strip_suffix("/-/archive")?;
            let (owner, repo) = owner_repo.rsplit_once('/')?;
            (HostedGitHost::GitLab, owner, repo, sha)
        }
        // `bitbucket.org/<owner>/<repo>/get/<sha>.tar.gz`
        "bitbucket.org" => {
            let archive = path.strip_suffix(".tar.gz")?;
            let (head, sha) = archive.rsplit_once("/get/")?;
            let (owner, repo) = head.rsplit_once('/')?;
            (HostedGitHost::Bitbucket, owner, repo, sha)
        }
        _ => return None,
    };
    if owner.is_empty() || repo.is_empty() || sha.is_empty() {
        return None;
    }
    Some((
        HostedGit {
            host,
            login: String::new(),
            owner: owner.to_string(),
            repo: repo.to_string(),
        },
        sha,
    ))
}

fn parse_scp_url(body: &str) -> Option<String> {
    if body.contains("://") {
        return None;
    }
    let colon = body.find(':')?;
    let before = &body[..colon];
    let path = &body[colon + 1..];
    if before.is_empty() || path.is_empty() {
        return None;
    }
    if path.starts_with('/') {
        return None;
    }
    let at = before.find('@')?;
    let user = &before[..at];
    let host = &before[at + 1..];
    if user.is_empty() || host.is_empty() || host.contains('/') || host.contains('@') {
        return None;
    }
    // pnpm 11 only resolves SCP-form as hosted Git for the three known
    // providers; other hosts (e.g. `git@example.com:foo/bar.git`) are
    // treated as local paths, and `host:path` without a user errors.
    HostedGitHost::from_domain(host)?;
    Some(format!("ssh://{user}@{host}/{path}"))
}

/// `%XX`-decode `s`, or `None` when an escape is malformed or the result
/// is not UTF-8.
pub(crate) fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The inverse of [`percent_decode`], as JavaScript's `querystring.escape`.
pub(crate) fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' => out.push(byte.into()),
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => out.push(byte.into()),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Whether the archive of `name` at `version` is somewhere else than where every
/// registry has one by default, below its own address.
pub fn registry_tarball_url_is_not_derivable(name: &str, version: &str, url: &str) -> bool {
    let basename = name.rsplit('/').next().unwrap_or(name);
    let path = url.split(['?', '#']).next().unwrap_or(url);
    !path.ends_with(&format!("/-/{basename}-{version}.tgz"))
}

/// Whether an archive is in another registry than npm's, which Yarn 1 has under a name of its
/// own.
pub fn is_outside_npm_registry(url: &str) -> bool {
    aube_util::url::registry_host_key(url)
        .is_some_and(|host| !["registry.npmjs.org", "registry.yarnpkg.com"].contains(&&*host))
}

/// `source` narrowed to the directory `spec` declares inside the repository.
/// yarn.lock v1 has no field for that directory, and older Nub versions left it
/// out of bun.lock, so the entry alone names the repository root. Both files
/// keep the specifier that asked for the package beside it.
pub fn with_declared_subpath(source: LocalSource, spec: &str) -> LocalSource {
    let Some((url, _, Some(subpath))) = parse_git_spec(spec) else {
        return source;
    };
    let git = source
        .git_prepared_source()
        .filter(|git| git.subpath.is_none())
        .filter(|git| git_remote_urls(&git.url) == git_remote_urls(&url))
        .map(Cow::into_owned);
    match git {
        Some(git) => LocalSource::Git(GitSource {
            subpath: Some(subpath),
            ..git
        }),
        None => source,
    }
}

/// A git subpath as the fragment field `parse_git_fragment` reads back
/// unchanged. pnpm's `path:` form is decoded before the fragment is split at
/// `&`, so it cannot carry an `&`; a name holding `%`, `&` or `#` is written
/// as the query field `path=`, encoded. So is one holding a parenthesis, which
/// starts the peer suffix in a dep path. Any other name keeps pnpm's spelling,
/// so lockfiles written before this do not change.
pub(crate) fn subpath_fragment(sub: &str) -> String {
    if !sub.contains(['%', '&', '#', '(', ')']) {
        return format!("path:/{sub}");
    }
    let mut field = String::from("path=");
    for c in sub.chars() {
        match c {
            '%' => field.push_str("%25"),
            '&' => field.push_str("%26"),
            '#' => field.push_str("%23"),
            '(' => field.push_str("%28"),
            ')' => field.push_str("%29"),
            _ => field.push(c),
        }
    }
    field
}

/// What the fragment of a git URL asks for.
pub(crate) struct GitFragment {
    pub(crate) committish: Option<String>,
    /// Without a leading slash, so that joining it with a clone's directory
    /// doesn't trip the absolute-path branch of `Path::join`.
    pub(crate) subpath: Option<String>,
    /// The package's name in the repository's workspace, unless a `path:` says
    /// where that package is.
    workspace: Option<String>,
}

/// Parse a git URL fragment. Handles the pnpm/hosted-git-info form
/// `<ref>&path:/sub/dir` (the `path:` key uses a colon, not `=`, by historical
/// convention) as well as the `key=value` form npm/Yarn Berry write.
pub(crate) fn parse_git_fragment(fragment: &str) -> GitFragment {
    // Each field is decoded as the tool that defines it decodes it. A
    // `key=` selector (Yarn's, or `path=`) is a query field, decoded after
    // the split at `&`, so `tag=a%26b` names the tag `a&b` and `path=a%26b`
    // the directory `a&b`; in a `semver=` range `+` is a space
    // (`semver=%3E%3D1.2.0+%3C2`) while `%2B` stays a plus. Any other field
    // is pnpm's, which decodes before splitting, so `#semver:%3E%3D1.0.0` is
    // `#semver:>=1.0.0` and an encoded `&` still separates fields. Either way
    // the `path:` checks below see decoded text, so an encoded `..` is judged
    // as what it decodes to. Text that is not valid percent-encoding is read
    // as written.
    let decode = |s: &str| percent_decode(s).unwrap_or_else(|| s.to_string());
    let mut parts = Vec::new();
    for field in fragment.split('&') {
        match field.split_once('=') {
            Some(("semver", range)) => {
                parts.push(format!("semver={}", decode(&range.replace('+', " "))));
            }
            Some(("commit" | "head" | "tag" | "workspace" | "cwd" | "path", _)) => {
                parts.push(decode(field));
            }
            _ => parts.extend(decode(field).split('&').map(str::to_string)),
        }
    }

    // When a fragment names more than one ref, the kind of selector decides
    // rather than its position, as each tool reads it: Yarn takes commit,
    // then head, then tag, then semver, and pnpm takes a `semver:` range
    // over a bare ref. `branch=` is no Yarn selector, so it ranks as a bare
    // ref. Within one kind the first wins.
    const COMMIT: u8 = 0;
    const HEAD: u8 = 1;
    const TAG: u8 = 2;
    const SEMVER: u8 = 3;
    const REF: u8 = 4;
    const UNKNOWN: u8 = 5;
    fn offer<'a>(
        slot: &mut Option<(u8, std::borrow::Cow<'a, str>)>,
        rank: u8,
        value: std::borrow::Cow<'a, str>,
    ) {
        if slot.as_ref().is_none_or(|(held, _)| rank < *held) {
            *slot = Some((rank, value));
        }
    }
    let mut selected = None;
    let mut subpath: Option<String> = None;
    let mut workspace = None;
    let mut names_path = false;
    for part in parts.iter().map(String::as_str) {
        if part.is_empty() {
            continue;
        }
        // `semver:<range>` stays whole for the resolver, which picks the
        // highest tag in the range (`pick_semver_tag`). It is matched
        // before the `=` split, which would otherwise cut `>=1.2.0` in
        // two and drop the selector. pnpm and npm read an empty range as
        // no range at all.
        if let Some(range) = part.strip_prefix("semver:") {
            if !range.is_empty() {
                offer(&mut selected, SEMVER, part.into());
            }
            continue;
        }
        // A `key:value` selector we handle below is matched before the
        // `=` split, so `path:/a=b` keeps its whole value, as `semver:`
        // does above. Anything else splits at `=`; a tag name with a
        // colon (e.g. `release:2026-01`) is left alone.
        let split = part
            .split_once(':')
            .filter(|(k, _)| matches!(*k, "commit" | "tag" | "head" | "branch" | "path"))
            .or_else(|| part.split_once('='));
        let (key, value) = split.unwrap_or(("", part));
        // Yarn's spelling of the `semver:` selector. Yarn reads an empty
        // range as the one that admits every release, which is `*`.
        if key == "semver" {
            let range = if value.is_empty() { "*" } else { value };
            offer(&mut selected, SEMVER, format!("semver:{range}").into());
            continue;
        }
        if value.is_empty() {
            continue;
        }
        match key {
            "commit" => offer(&mut selected, COMMIT, value.into()),
            // Yarn looks `head=` up among branches and `tag=` among tags
            // only; the full ref name keeps the lookup there when a branch
            // and a tag share a name. `head=HEAD` is the default branch.
            "head" if value == "HEAD" => offer(&mut selected, HEAD, value.into()),
            "head" => offer(&mut selected, HEAD, format!("refs/heads/{value}").into()),
            "branch" => offer(&mut selected, REF, value.into()),
            "tag" => offer(&mut selected, TAG, format!("refs/tags/{value}").into()),
            // Yarn's `workspace=<name>` picks a package inside the
            // repository and names no ref, so the ref stays HEAD.
            "workspace" => {
                workspace.get_or_insert_with(|| value.to_string());
            }
            // `cwd=` is Yarn's name for the same directory. With a
            // `workspace=` it is the project that one is looked up in.
            "path" | "cwd" => {
                // Drop empty and `.` components (pnpm writes `path:/sub`,
                // and a trailing slash names the same directory) and
                // reject any `..`. Without this, a crafted spec like
                // `&path:/../../etc` would let the resolver and installer
                // escape the clone dir and import an arbitrary host
                // directory into the store.
                if subpath.is_some() {
                    // First wins, as within each kind of ref.
                    continue;
                }
                let components: Vec<&str> = value
                    .split('/')
                    .filter(|c| !c.is_empty() && *c != ".")
                    .collect();
                if components.is_empty() || components.contains(&"..") {
                    continue;
                }
                subpath = Some(components.join("/"));
                names_path = key == "path";
            }
            "" => offer(&mut selected, REF, value.into()),
            // Not a selector, so a ref whose name holds `=`: pnpm reads
            // anything but `semver:` and `path:` as the ref. Dropping it
            // would install HEAD in its place, so it is kept, below the
            // real selectors so it never overrides one.
            _ => offer(&mut selected, UNKNOWN, part.into()),
        }
    }
    GitFragment {
        committish: selected.map(|(_, committish)| committish.into_owned()),
        subpath,
        workspace: workspace.filter(|_| !names_path),
    }
}

/// The name in its repository's workspace by which the git specifier `spec`
/// asks for a package, as only Yarn 2+ can: `repo.git#workspace=ui`.
pub fn git_workspace_name(spec: &str) -> Option<String> {
    let (_, fragment) = spec.split_once('#')?;
    let workspace = parse_git_fragment(fragment).workspace?;
    parse_git_spec(spec).map(|_| workspace)
}

/// Whether the `lockfile` text holds a git specifier that names a package
/// inside its repository, by its directory or by its name.
pub fn names_git_subpath(lockfile: &str) -> bool {
    lockfile.match_indices('#').any(|(at, _)| {
        let fragment = lockfile[at + 1..]
            .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\''))
            .next()
            .unwrap_or_default();
        let fragment = parse_git_fragment(fragment);
        fragment.subpath.is_some() || fragment.workspace.is_some()
    })
}

/// Whether the `lockfile` text holds a package at an absolute path.
pub fn names_absolute_path(lockfile: &str) -> bool {
    ["file:", "link:"].iter().any(|protocol| {
        lockfile
            .match_indices(protocol)
            .any(|(at, _)| Path::new(&lockfile[at + protocol.len()..]).has_root())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_https_tgz() {
        assert!(LocalSource::looks_like_remote_tarball_url(
            "https://example.com/pkg-1.0.0.tgz"
        ));
    }

    #[test]
    fn matches_http_tar_gz() {
        assert!(LocalSource::looks_like_remote_tarball_url(
            "http://example.com/pkg-1.0.0.tar.gz"
        ));
    }

    #[test]
    fn strips_fragment_before_suffix_check() {
        assert!(LocalSource::looks_like_remote_tarball_url(
            "https://example.com/pkg-1.0.0.tgz#sha512-abc"
        ));
    }

    #[test]
    fn strips_query_string_before_suffix_check() {
        // Auth-token URLs from private registries (JFrog, Nexus,
        // CodeArtifact, …) routinely trail `?token=…` after the
        // filename. Must still classify as a tarball URL.
        assert!(LocalSource::looks_like_remote_tarball_url(
            "https://registry.example.com/pkg/-/pkg-1.0.0.tgz?token=abc"
        ));
        assert!(LocalSource::looks_like_remote_tarball_url(
            "https://example.com/pkg-1.0.0.tar.gz?v=2&signed=1"
        ));
    }

    #[test]
    fn matches_bare_http_url_without_tarball_suffix() {
        // pkg.pr.new serves tarballs from URLs without a `.tgz`
        // extension; npm treats all non-git http(s) URLs as tarball
        // URLs, so these must classify as remote tarballs.
        assert!(LocalSource::looks_like_remote_tarball_url(
            "https://pkg.pr.new/lunariajs/lunaria/@lunariajs/core@904b935"
        ));
        assert!(LocalSource::looks_like_remote_tarball_url(
            "https://codeload.github.com/user/repo/tar.gz/main"
        ));
    }

    #[test]
    fn git_commits_match_only_allows_full_sha_prefix_pairs() {
        let full = "abcdef0123456789abcdef0123456789abcdef01";
        assert!(git_commits_match(full, "abcdef0"));
        assert!(git_commits_match("abcdef0", full));
        assert!(git_commits_match(full, full));
        assert!(!git_commits_match("abcdef0", "abcdef012"));
        assert!(!git_commits_match(full, "abcdef1"));
        assert!(!git_commits_match("main", full));
    }

    #[test]
    fn rejects_non_http_schemes() {
        assert!(!LocalSource::looks_like_remote_tarball_url(
            "ftp://example.com/pkg.tgz"
        ));
        assert!(!LocalSource::looks_like_remote_tarball_url(
            "git://example.com/repo.git"
        ));
    }

    #[test]
    fn parse_classifies_bare_http_url_as_remote_tarball() {
        use std::path::Path;
        let parsed = LocalSource::parse(
            "https://pkg.pr.new/lunariajs/lunaria/@lunariajs/core@904b935",
            Path::new(""),
        );
        assert!(matches!(parsed, Some(LocalSource::RemoteTarball(_))));
    }

    #[test]
    fn parse_prefers_git_over_tarball_for_dot_git_url() {
        use std::path::Path;
        let parsed = LocalSource::parse("https://github.com/user/repo.git", Path::new(""));
        assert!(matches!(parsed, Some(LocalSource::Git(_))));
    }

    #[test]
    fn a_path_starts_at_the_project_that_has_the_lockfile() {
        let project = "/work/app";
        for (path, declared_from, want) in [
            ("./lib", project, "./lib"),
            ("../lib", "/work/app/packages/a", "packages/lib"),
            ("../../../lib", "/work/app/packages/a", "../lib"),
            ("/work/lib", project, "../lib"),
            ("/work/lib", "/work/app/packages/a", "../lib"),
            ("/work/other/../app/lib", project, "lib"),
        ] {
            let directory = LocalSource::Directory(path.into());
            let rebased = directory.rebase(Path::new(declared_from), Path::new(project));
            let want = LocalSource::Directory(want.into());
            assert_eq!(rebased, want, "{path} in {declared_from}");
        }
        let script = |path: &str, declared_from: &str| {
            let exec = LocalSource::Exec(path.into());
            let rebased = exec.rebase(Path::new(declared_from), Path::new(project));
            rebased.dep_path("generated")
        };
        assert_eq!(
            script("./generate.js", project),
            script("../../generate.js", "/work/app/packages/a")
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_path_on_another_drive_stays_absolute() {
        let project = Path::new(r"C:\work\app");
        for (path, want) in [("D:/lib", "file:D:/lib"), (r"C:\work\lib", "file:../lib")] {
            let rebased = LocalSource::Directory(path.into()).rebase(project, project);
            assert_eq!(rebased.pnpm_specifier(), want, "{path}");
        }
    }

    #[test]
    fn parse_classifies_exec_as_local_source() {
        let parsed = LocalSource::parse("exec:./scripts/generate.js", Path::new(""));
        assert_eq!(
            parsed,
            Some(LocalSource::Exec(PathBuf::from("./scripts/generate.js")))
        );
    }

    #[test]
    fn git_plus_https_without_dot_git_roundtrips_via_lockfile_form() {
        // Initial parse: `git+https://…/repo` (no `.git`).
        let (url, committish, subpath) = parse_git_spec("git+https://host/user/repo").unwrap();
        assert_eq!(url, "https://host/user/repo");
        assert_eq!(committish, None);
        assert_eq!(subpath, None);

        // After resolving, the serializer writes `<url>#<sha>` into
        // the lockfile's importer `version:` field.
        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        let source = LocalSource::Git(GitSource {
            url: url.clone(),
            committish: None,
            resolved: sha.to_string(),
            integrity: None,
            subpath: None,
        });
        let lockfile_version = source.specifier();
        assert_eq!(lockfile_version, format!("https://host/user/repo#{sha}"));

        // Re-parse must recognize the bare URL because the 40-hex
        // committish suffix unambiguously tags it as git.
        let (round_url, round_committish, round_subpath) =
            parse_git_spec(&lockfile_version).unwrap();
        assert_eq!(round_url, "https://host/user/repo");
        assert_eq!(round_committish.as_deref(), Some(sha));
        assert_eq!(round_subpath, None);

        // Whatever URL a git package is stored under, a lockfile edge names
        // it by `specifier()`, and that must hash back to the package's own
        // key or the edge dangles. A hosted repo cloned over HTTPS (private,
        // or with a subpath) keeps a URL without `.git`; pnpm stores a repo
        // it reached over SSH in SCP form.
        for url in [
            "https://github.com/org/private",
            "http://github.com/org/private",
            "https://github.com/org/private.git",
            "https://me:token@github.com/org/private",
            "ssh://git@github.com/org/private",
            "ssh://git@github.com/org/private.git",
            "git@github.com:org/private.git",
            "git+ssh://git@github.com/org/private.git",
            "git+https://github.com/org/private.git",
            "git+https://github.com/org/private",
            "https://gitlab.com/group/sub/repo.git",
            "git+ssh://git@example.com/org/repo.git",
            "git+https://example.com/org/repo",
        ] {
            for subpath in [None, Some("packages/a".to_string())] {
                let source = LocalSource::Git(GitSource {
                    url: url.to_string(),
                    committish: None,
                    resolved: sha.to_string(),
                    integrity: None,
                    subpath,
                });
                assert_eq!(
                    shared_local_dep_path("dep", &source.specifier()),
                    Some(source.dep_path("dep")),
                    "{}",
                    source.specifier()
                );
            }
        }
    }

    #[test]
    fn bare_https_without_dot_git_and_no_committish_is_not_git() {
        // A plain `https://…` URL with no `.git` and no SHA could be
        // anything (including a tarball); don't claim it.
        assert!(parse_git_spec("https://example.com/pkg").is_none());
    }

    #[test]
    fn github_shorthand_expands_and_roundtrips() {
        let (url, _, _) = parse_git_spec("github:user/repo").unwrap();
        assert_eq!(url, "https://github.com/user/repo.git");
    }

    #[test]
    fn bare_user_repo_expands_to_github() {
        let (url, committish, subpath) = parse_git_spec("kevva/is-negative").unwrap();
        assert_eq!(url, "https://github.com/kevva/is-negative.git");
        assert!(committish.is_none());
        assert!(subpath.is_none());
    }

    #[test]
    fn bare_user_repo_with_committish_preserved() {
        let (url, committish, _) = parse_git_spec("kevva/is-negative#v1.0.0").unwrap();
        assert_eq!(url, "https://github.com/kevva/is-negative.git");
        assert_eq!(committish.as_deref(), Some("v1.0.0"));
    }

    #[test]
    fn bare_scope_pkg_is_not_git_shorthand() {
        // npm-style `@scope/pkg` is a registry name, not a GitHub shorthand.
        assert!(parse_git_spec("@types/node").is_none());
    }

    #[test]
    fn bare_relative_path_is_not_git_shorthand() {
        // Single-component relative paths split as owner=".", owner="..",
        // so owner-starts-with-`.` is the load-bearing guard here.
        assert!(parse_git_spec("./repo").is_none());
        assert!(parse_git_spec("../repo").is_none());
        // Multi-component relative paths additionally fail the
        // single-`/`-only guard.
        assert!(parse_git_spec("./local/path").is_none());
        assert!(parse_git_spec("../local/path").is_none());
    }

    #[test]
    fn bare_path_with_extra_slashes_is_not_git_shorthand() {
        // Real GitHub shorthand is exactly `user/repo` — anything with a
        // second `/` is a path, not a shorthand.
        assert!(parse_git_spec("path/with/slashes/extra").is_none());
    }

    #[test]
    fn bare_scp_form_unknown_host_is_not_github_shorthand() {
        // `user@host:repo.git` is scp form (handled or rejected above);
        // the bare-shorthand branch must not pick it up.
        assert!(parse_git_spec("user@host:repo.git").is_none());
    }

    #[test]
    fn ssh_url_with_scp_style_path_uses_a_slash() {
        let (url, committish, _) =
            parse_git_spec("git+ssh://git@github.com:npm/cli.git#v1.0.27").unwrap();
        assert_eq!(url, "ssh://git@github.com/npm/cli.git");
        assert_eq!(committish.as_deref(), Some("v1.0.27"));
        assert!(parse_hosted_git(&url).is_some());

        let (url, _, _) =
            parse_git_spec("git+ssh://git@git.example.com:group/sub/repo.git").unwrap();
        assert_eq!(url, "ssh://git@git.example.com/group/sub/repo.git");
        let (url, _, _) = parse_git_spec("ssh://git@git.example.com:group/repo.git").unwrap();
        assert_eq!(url, "ssh://git@git.example.com/group/repo.git");

        let (url, _, _) =
            parse_git_spec("git+ssh://git@git.example.com:2222/group/repo.git").unwrap();
        assert_eq!(url, "ssh://git@git.example.com:2222/group/repo.git");
        let (url, _, _) = parse_git_spec("git+ssh://git@[::1]/group/repo.git").unwrap();
        assert_eq!(url, "ssh://git@[::1]/group/repo.git");
        let (url, _, _) = parse_git_spec("git+ssh://git@[::1]:group/repo.git").unwrap();
        assert_eq!(url, "ssh://git@[::1]/group/repo.git");
        let (url, _, _) = parse_git_spec("git+ssh://me:secret@git.example.com/repo.git").unwrap();
        assert_eq!(url, "ssh://me:secret@git.example.com/repo.git");
    }

    #[test]
    fn git_remote_urls_are_urls_git_can_dial() {
        for stored in [
            "git+ssh://git@github.com/npm/cli.git",
            "git+ssh://git@github.com:npm/cli.git",
            "ssh://git@github.com:npm/cli",
            "git+https://github.com/npm/cli.git",
        ] {
            assert_eq!(
                git_remote_urls(stored),
                [
                    "https://github.com/npm/cli.git",
                    "ssh://git@github.com/npm/cli.git"
                ],
                "{stored}"
            );
        }
        for login in ["me", "me:token"] {
            let https = format!("https://{login}@github.com/npm/cli.git");
            let ssh = "ssh://git@github.com/npm/cli.git";
            assert_eq!(git_remote_urls(&format!("git+{https}")), [&https, ssh]);
        }
        for (stored, remote) in [
            (
                "git+ssh://git@git.example.com:group/repo.git",
                "ssh://git@git.example.com/group/repo.git",
            ),
            (
                "git+https://git.example.com/group/repo.git",
                "https://git.example.com/group/repo.git",
            ),
            (
                "ssh://git@git.example.com:2222/group/repo.git",
                "ssh://git@git.example.com:2222/group/repo.git",
            ),
            (
                "ssh://git@git.example.com:+22/group/repo.git",
                "ssh://git@git.example.com:+22/group/repo.git",
            ),
            (
                "ssh://git@git.example.com:/~git/repo.git",
                "ssh://git@git.example.com:/~git/repo.git",
            ),
        ] {
            assert_eq!(git_remote_urls(stored), [remote], "{stored}");
        }
    }

    #[test]
    fn a_repository_in_a_gitlab_subgroup_is_tried_over_https_and_ssh() {
        for stored in [
            "https://gitlab.com/group/sub/repo.git",
            "git+ssh://git@gitlab.com/group/sub/repo.git",
            "git@gitlab.com:group/sub/repo.git",
        ] {
            assert_eq!(
                git_remote_urls(stored),
                [
                    "https://gitlab.com/group/sub/repo.git",
                    "ssh://git@gitlab.com/group/sub/repo.git"
                ],
                "{stored}"
            );
            let hosted = parse_hosted_git(stored).unwrap();
            assert_eq!(hosted.tarball_url(&"a".repeat(40)), None, "{stored}");
        }
    }

    proptest::proptest! {
        // GitLab's own rule for a path, which allows names that look like a file.
        #[test]
        fn a_gitlab_clone_url_names_its_repository_and_a_file_url_none(
            group in "[a-z0-9_]([a-z0-9._-]{0,9}[a-z0-9])?(/[a-z0-9_]([a-z0-9._-]{0,9}[a-z0-9])?){0,2}",
            repo in "(raw|uploads|archive\\.tar\\.gz)?[a-z0-9_]([a-z0-9._-]{0,9}[a-z0-9_])?",
        ) {
            proptest::prop_assume!(!repo.ends_with(".git") && group.split('/').next() != Some("api"));
            for url in [
                format!("https://gitlab.com/{group}/{repo}.git"),
                format!("git+ssh://git@gitlab.com/{group}/{repo}.git"),
            ] {
                let hosted = parse_hosted_git(&url).unwrap();
                proptest::prop_assert_eq!((&hosted.owner, &hosted.repo), (&group, &repo));
            }
            for file in [
                format!("https://gitlab.com/{group}/{repo}/-/raw/main/{repo}.git?inline=false"),
                format!("https://gitlab.com/{group}/{repo}/-/archive/v1/{repo}-v1.tar.gz"),
                format!("https://gitlab.com/api/v4/projects/1/repository/files/{repo}.git?ref=main"),
            ] {
                proptest::prop_assert!(parse_git_spec(&file).is_none(), "{}", file);
            }
        }
    }

    #[test]
    fn hosted_web_urls_are_git_specs() {
        let git = |spec: &str| {
            let (url, committish, _) = parse_git_spec(spec).unwrap();
            (url, committish)
        };
        let repo = "https://github.com/kevva/is-negative.git".to_string();
        assert_eq!(
            git("https://github.com/kevva/is-negative"),
            (repo.clone(), None)
        );
        assert_eq!(
            git("http://www.github.com/kevva/is-negative"),
            (repo.clone(), None)
        );
        assert_eq!(
            git("https://github.com/kevva/is-negative#2.1.0"),
            (repo.clone(), Some("2.1.0".into()))
        );
        assert_eq!(
            git("https://github.com/kevva/is-negative/tree/main"),
            (repo.clone(), Some("main".into()))
        );
        assert_eq!(
            git("https://github.com/kevva/is-negative/tree/main#readme"),
            (repo.clone(), Some("main".into()))
        );
        assert_eq!(git("kevva/is-negative.git"), (repo.clone(), None));
        assert_eq!(git("github:kevva/is-negative.git"), (repo, None));
        assert_eq!(
            git("https://gitlab.com/group/sub/repo").0,
            "https://gitlab.com/group/sub/repo.git"
        );
        assert_eq!(
            git("https://bitbucket.org/user/repo").0,
            "https://bitbucket.org/user/repo.git"
        );
        assert_eq!(
            git("https://me:token@gitlab.com/group/repo#main"),
            (
                "https://me:token@gitlab.com/group/repo.git".into(),
                Some("main".into())
            )
        );
        assert_eq!(
            git("ssh://git@github.com/user/repo#main"),
            (
                "ssh://git@github.com/user/repo.git".into(),
                Some("main".into())
            )
        );
        // A repository slug may end in a tarball suffix.
        assert_eq!(
            git("https://gitlab.com/team/pkg.tgz").0,
            "https://gitlab.com/team/pkg.tgz.git"
        );
        assert_eq!(
            git("https://bitbucket.org/team/pkg.tgz").0,
            "https://bitbucket.org/team/pkg.tgz.git"
        );
        // A subgroup may be named `raw` or `uploads`.
        assert_eq!(
            git("https://gitlab.com/org/sub/raw/pkg").0,
            "https://gitlab.com/org/sub/raw/pkg.git"
        );
        assert_eq!(
            git("https://gitlab.com/org/sub/uploads/pkg").0,
            "https://gitlab.com/org/sub/uploads/pkg.git"
        );

        for tarball in [
            "https://github.com/user/repo/tarball/main",
            "https://github.com/user/repo/archive/refs/tags/v1.0.0.tar.gz",
            "https://gitlab.com/group/repo/-/archive/v1/repo-v1.tar.gz",
            "https://gitlab.com/api/v4/projects/123/repository/archive?sha=v1",
            "https://bitbucket.org/user/repo/get/v1.tar.gz",
            "https://bitbucket.org/user/repo/downloads/repo-1.0.0.tgz",
            "https://gitlab.com/group/repo/uploads/0123456789abcdef0123456789abcdef/pkg-1.0.0.tgz",
            "https://bitbucket.org/workspace/repo/raw/main/package.tgz",
            "https://gitlab.com/group/repo/raw/main/package.tgz",
            "http://gitlab.com/group/repo",
            "https://github.com/user",
        ] {
            assert!(parse_git_spec(tarball).is_none(), "{tarball}");
        }
    }

    proptest::proptest! {
        #[test]
        fn an_scp_style_path_after_ssh_names_the_same_repo_as_a_slash(
            owner in "[a-z][a-z0-9-]{0,12}",
            repo in "[a-z0-9][a-z0-9._-]{0,12}",
            host in "(github\\.com|gitlab\\.com|bitbucket\\.org|git\\.example\\.com)",
            port in 1u16..,
        ) {
            proptest::prop_assert_eq!(
                git_remote_urls(&format!("git+ssh://git@{host}:{owner}/{repo}.git")),
                git_remote_urls(&format!("git+ssh://git@{host}/{owner}/{repo}.git"))
            );
            let with_port = format!("ssh://git@{host}:{port}/{owner}/{repo}.git");
            proptest::prop_assert_eq!(correct_scp_like_ssh_url(&with_port), with_port.as_str());
        }
    }

    #[test]
    fn scp_form_recognized() {
        let (url, committish, _) =
            parse_git_spec("git@github.com:EthanHenrickson/math-mcp.git").unwrap();
        assert_eq!(url, "ssh://git@github.com/EthanHenrickson/math-mcp.git");
        assert!(committish.is_none());
    }

    #[test]
    fn scp_form_with_ref_recognized() {
        let (url, committish, _) =
            parse_git_spec("git@github.com:EthanHenrickson/math-mcp.git#0.1.5").unwrap();
        assert_eq!(url, "ssh://git@github.com/EthanHenrickson/math-mcp.git");
        assert_eq!(committish.as_deref(), Some("0.1.5"));
    }

    #[test]
    fn scp_form_bitbucket_recognized() {
        let (url, _, _) = parse_git_spec("git@bitbucket.org:pnpmjs/git-resolver.git").unwrap();
        assert_eq!(url, "ssh://git@bitbucket.org/pnpmjs/git-resolver.git");
    }

    #[test]
    fn scp_form_unknown_host_rejected() {
        // pnpm 11 treats `user@unknown-host:path` as a local path, not Git.
        assert!(parse_git_spec("git@example.com:org/repo.git").is_none());
        assert!(parse_git_spec("alice@host.example.com:org/repo.git").is_none());
    }

    #[test]
    fn scp_form_without_user_rejected() {
        // pnpm 11 errors on bare `host:path` as unsupported.
        assert!(parse_git_spec("github.com:user/repo.git").is_none());
    }

    #[test]
    fn commit_selector_fragment_normalizes_to_sha() {
        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        let (url, committish, _) =
            parse_git_spec(&format!("https://host/user/repo.git#commit={sha}")).unwrap();
        assert_eq!(url, "https://host/user/repo.git");
        assert_eq!(committish.as_deref(), Some(sha));
    }

    #[test]
    fn named_selector_fragment_normalizes_to_ref() {
        let (url, committish, _) = parse_git_spec("git+https://host/user/repo#tag=v1.2.3").unwrap();
        assert_eq!(url, "https://host/user/repo");
        assert_eq!(committish.as_deref(), Some("refs/tags/v1.2.3"));
        // Each selector keeps its namespace, so a branch and a tag sharing
        // a name stay apart; `head=HEAD` is the default branch.
        for (fragment, want) in [
            ("tag:v1.2.3", "refs/tags/v1.2.3"),
            ("head=main", "refs/heads/main"),
            ("head=HEAD", "HEAD"),
        ] {
            let (_, committish, _) = parse_git_spec(&format!("github:org/dep#{fragment}")).unwrap();
            assert_eq!(committish.as_deref(), Some(want), "{fragment}");
        }
    }

    #[test]
    fn semver_selector_keeps_its_whole_range() {
        for range in ["^4", ">=1.3.0 <2", "<=2.0.0", "=1.3.8"] {
            let (_, committish, subpath) =
                parse_git_spec(&format!("github:npm/ini#semver:{range}&path:/pkg")).unwrap();
            assert_eq!(committish, Some(format!("semver:{range}")));
            assert_eq!(subpath.as_deref(), Some("pkg"));
        }
        // pnpm and npm read an empty range as none, so HEAD resolves.
        let (_, committish, _) = parse_git_spec("github:npm/ini#semver:").unwrap();
        assert_eq!(committish, None);
    }

    #[test]
    fn fragment_is_percent_decoded_before_it_is_read() {
        let (_, committish, _) =
            parse_git_spec("github:npm/ini#semver:%3E%3D4.0.0%20%3C5.0.0").unwrap();
        assert_eq!(committish.as_deref(), Some("semver:>=4.0.0 <5.0.0"));
        // An encoded `..` is still a traversal.
        let (_, committish, subpath) =
            parse_git_spec("github:org/dep#v1.0.0&path:/a%2F..%2F..%2Fetc").unwrap();
        assert_eq!(committish.as_deref(), Some("v1.0.0"));
        assert_eq!(subpath, None);
        // pnpm decodes before splitting, so an encoded `&` separates fields;
        // Yarn's query form splits first, so it stays inside the value.
        let (_, committish, subpath) = parse_git_spec("github:org/dep#v1.0.0%26path:/pkg").unwrap();
        assert_eq!(committish.as_deref(), Some("v1.0.0"));
        assert_eq!(subpath.as_deref(), Some("pkg"));
        let (_, committish, subpath) =
            parse_git_spec("github:org/dep#tag=release%26qa&path=packages%2Fui%26examples")
                .unwrap();
        assert_eq!(committish.as_deref(), Some("refs/tags/release&qa"));
        assert_eq!(subpath.as_deref(), Some("packages/ui&examples"));
        // The rule is per field, so the first field does not decide for the
        // rest: a ref holding `=` is pnpm's, and `semver=` after `path:` is
        // still Yarn's.
        for (fragment, want) in [
            ("release=notes%26path:/pkg", "release=notes"),
            ("path:/pkg&semver=%3E%3D1.2.0+%3C2", "semver:>=1.2.0 <2"),
        ] {
            let (_, committish, subpath) =
                parse_git_spec(&format!("github:org/dep#{fragment}")).unwrap();
            assert_eq!(committish.as_deref(), Some(want), "{fragment}");
            assert_eq!(subpath.as_deref(), Some("pkg"), "{fragment}");
        }
    }

    #[test]
    fn unknown_selector_is_kept_as_the_ref_below_real_selectors() {
        // A ref named `release=notes` (or its encoded form) must not
        // silently become HEAD.
        for spec in [
            "github:org/dep#release=notes",
            "github:org/dep#release%3Dnotes",
        ] {
            let (_, committish, _) = parse_git_spec(spec).unwrap();
            assert_eq!(committish.as_deref(), Some("release=notes"), "{spec}");
        }
        let (_, committish, _) = parse_git_spec("github:org/dep#release=notes&tag=v1.0.0").unwrap();
        assert_eq!(committish.as_deref(), Some("refs/tags/v1.0.0"));
    }

    #[test]
    fn yarn_selectors_are_read_as_yarn_reads_them() {
        // `workspace=` names a package in the repository, not a ref, so
        // a spec with no pin still resolves HEAD.
        let (_, committish, subpath) =
            parse_git_spec("github:org/dep#workspace=pkg&path:/packages/pkg").unwrap();
        assert_eq!(committish, None);
        assert_eq!(subpath.as_deref(), Some("packages/pkg"));
        let (_, committish, _) = parse_git_spec("github:org/dep#workspace=pkg&tag=v1.0.0").unwrap();
        assert_eq!(committish.as_deref(), Some("refs/tags/v1.0.0"));
        // A `path:` says where that package is. Yarn's `cwd=` says in which
        // project to look its name up.
        for (spec, want) in [
            ("github:org/dep#workspace=pkg", Some("pkg")),
            (
                "https://git.example.com/dep.git#cwd=a&workspace=pkg",
                Some("pkg"),
            ),
            ("github:org/dep#workspace=pkg&path:/packages/pkg", None),
            ("github:org/dep#workspace=pkg&path=packages/pkg", None),
            ("github:org/dep#workspace=", None),
            ("https://example.com/dep.tgz#workspace=pkg", None),
        ] {
            assert_eq!(git_workspace_name(spec).as_deref(), want, "{spec}");
        }
        // `semver=` is Yarn's spelling of `semver:`, read as a query-string
        // value: `+` is a space, `%2B` a plus, and an empty range is `*`.
        for (fragment, want) in [
            ("semver=>=1.2.0 <2", "semver:>=1.2.0 <2"),
            ("semver=%3E%3D1.2.0+%3C2", "semver:>=1.2.0 <2"),
            ("semver=1.0.0%2Bbuild", "semver:1.0.0+build"),
            ("semver=", "semver:*"),
        ] {
            let (_, committish, _) = parse_git_spec(&format!("github:org/dep#{fragment}")).unwrap();
            assert_eq!(committish.as_deref(), Some(want), "{fragment}");
        }
    }

    #[test]
    fn several_selectors_resolve_by_kind_not_position() {
        for (fragment, want) in [
            ("semver=&tag=v1.0.0", "refs/tags/v1.0.0"),
            ("tag=v1.0.0&head=main", "refs/heads/main"),
            ("tag=v1.0.0&branch=main", "refs/tags/v1.0.0"),
            ("semver=^1&branch=main", "semver:^1"),
            ("head=main&commit=abc1234", "abc1234"),
            ("v1.0.0&semver:^1", "semver:^1"),
        ] {
            let (_, committish, _) = parse_git_spec(&format!("github:org/dep#{fragment}")).unwrap();
            assert_eq!(committish.as_deref(), Some(want), "{fragment}");
        }
    }

    #[test]
    fn pnpm_path_subpath_extracted_from_fragment() {
        // pnpm syntax: `<url>#<ref>&path:/<subdir>` selects a
        // subdirectory of the cloned repo as the package root.
        let (url, committish, subpath) =
            parse_git_spec("github:org/dep#v0.1.4&path:/packages/special").unwrap();
        assert_eq!(url, "https://github.com/org/dep.git");
        assert_eq!(committish.as_deref(), Some("v0.1.4"));
        assert_eq!(subpath.as_deref(), Some("packages/special"));
        // The `path:` prefix is read before any `=` in the value.
        let (_, committish, subpath) = parse_git_spec("github:org/dep#v0.1.4&path:/a=b").unwrap();
        assert_eq!(committish.as_deref(), Some("v0.1.4"));
        assert_eq!(subpath.as_deref(), Some("a=b"));
        // pnpm joins the path onto the clone, so these all name one directory.
        for path in ["packages/ui/", "/./packages/ui", "/packages//ui"] {
            let (_, _, subpath) = parse_git_spec(&format!("github:org/dep#path:{path}")).unwrap();
            assert_eq!(subpath.as_deref(), Some("packages/ui"), "path:{path}");
        }
        // Yarn names the directory `cwd=`, in its query-string form.
        let (_, committish, subpath) =
            parse_git_spec("github:org/dep#cwd=packages%2Fui%26examples&commit=abc1234").unwrap();
        assert_eq!(committish.as_deref(), Some("abc1234"));
        assert_eq!(subpath.as_deref(), Some("packages/ui&examples"));
    }

    #[test]
    fn path_subpath_roundtrips_via_specifier() {
        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        let source = LocalSource::Git(GitSource {
            url: "https://github.com/org/dep.git".to_string(),
            committish: None,
            resolved: sha.to_string(),
            integrity: None,
            subpath: Some("packages/special".to_string()),
        });
        let spec = source.specifier();
        assert_eq!(
            spec,
            format!("https://github.com/org/dep.git#{sha}&path:/packages/special")
        );
        let (url, committish, subpath) = parse_git_spec(&spec).unwrap();
        assert_eq!(url, "https://github.com/org/dep.git");
        assert_eq!(committish.as_deref(), Some(sha));
        assert_eq!(subpath.as_deref(), Some("packages/special"));
    }

    #[test]
    fn parse_hosted_git_recognizes_canonical_forms() {
        // All these point at the same (github.com, owner, repo) tuple
        // and must map to the same HostedGit so the runtime fetch URL
        // doesn't depend on which scheme the lockfile happens to record.
        let canonical = HostedGit {
            host: HostedGitHost::GitHub,
            login: String::new(),
            owner: "owner".to_string(),
            repo: "repo".to_string(),
        };
        for spec in [
            "https://github.com/owner/repo.git",
            "https://github.com/owner/repo",
            "http://github.com/owner/repo.git",
            "git+https://github.com/owner/repo.git",
            "git+https://github.com/owner/repo",
            "git://github.com/owner/repo.git",
            "ssh://git@github.com/owner/repo.git",
            "git+ssh://git@github.com/owner/repo.git",
            "git@github.com:owner/repo.git",
        ] {
            assert_eq!(
                parse_hosted_git(spec).as_ref(),
                Some(&canonical),
                "spec {spec} should map to canonical HostedGit",
            );
        }
    }

    #[test]
    fn parse_hosted_git_returns_none_for_non_hosted() {
        // Self-hosted GitLab / Gitea / arbitrary hosts: no codeload
        // template, so the codeload fast path doesn't apply.
        for spec in [
            "https://example.com/owner/repo.git",
            "ssh://git@gitea.internal/owner/repo.git",
            "git+ssh://git@gitlab.example.com/group/sub/repo.git",
            "https://github.com/owner/repo/sub",
            "https://github.com/owner",
            "https://gitlab.com/group/sub/repo/-/archive/v1/repo-v1.tar.gz",
        ] {
            assert!(
                parse_hosted_git(spec).is_none(),
                "spec {spec} must not match a hosted provider",
            );
        }
    }

    // `parse_hosted_git_tarball` must invert `HostedGit::tarball_url` for
    // each provider, recovering `(owner, repo, sha)` from a codeload-style
    // archive URL. pnpm v9+ (and aube's own resolver) record a hosted git
    // dependency as such a tarball; the inverse is what lets the bun/yarn
    // writers re-derive the dependency's git identity instead of collapsing
    // it into a registry/tarball entry the real PM rejects.
    #[test]
    fn parse_hosted_git_tarball_inverts_tarball_url() {
        let sha = "1c6264b795492e8fdecbc82cb8802fcfbfc08d26";
        for host in [
            HostedGitHost::GitHub,
            HostedGitHost::GitLab,
            HostedGitHost::Bitbucket,
        ] {
            let hosted = HostedGit {
                host,
                login: String::new(),
                owner: "vercel".to_string(),
                repo: "ms".to_string(),
            };
            let url = hosted.tarball_url(sha).expect("40-char sha → tarball URL");
            let (parsed, parsed_sha) = parse_hosted_git_tarball(&url)
                .unwrap_or_else(|| panic!("{url} must parse back to its hosted git parts"));
            assert_eq!(parsed, hosted, "round-trip host/owner/repo for {host:?}");
            assert_eq!(parsed_sha, sha, "round-trip sha for {host:?}");
        }
    }

    /// pnpm has named GitLab's archive of a commit in all of these ways.
    #[test]
    fn every_spelling_of_a_gitlab_archive_names_its_repository() {
        let sha = "1c6264b795492e8fdecbc82cb8802fcfbfc08d26";
        let api = "https://gitlab.com/api/v4/projects";
        for url in [
            format!("https://gitlab.com/org/mono/-/archive/{sha}/mono-{sha}.tar.gz"),
            format!("{api}/org%2Fmono/repository/archive.tar.gz?sha={sha}"),
            format!("{api}/org%2Fmono/repository/archive.tar.gz?ref={sha}"),
            format!("{api}/org%252Fmono/repository/archive.tar.gz?sha={sha}"),
        ] {
            let (hosted, commit) =
                parse_hosted_git_tarball(&url).unwrap_or_else(|| panic!("{url} is an archive"));
            assert_eq!(
                hosted.https_url(),
                "https://gitlab.com/org/mono.git",
                "{url}"
            );
            assert_eq!(commit, sha, "{url}");
        }
    }

    #[test]
    fn parse_hosted_git_tarball_rejects_non_codeload() {
        for url in [
            // A genuine registry / arbitrary remote tarball stays a tarball.
            "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz",
            "https://example.com/owner/repo/tar.gz/1c6264b795492e8fdecbc82cb8802fcfbfc08d26",
            // codeload host but a non-40-char ref (a tag, not a pinned sha).
            "https://codeload.github.com/vercel/ms/tar.gz/v2.1.3",
            // codeload host, wrong archive segment.
            "https://codeload.github.com/vercel/ms/zip/1c6264b795492e8fdecbc82cb8802fcfbfc08d26",
        ] {
            assert!(
                parse_hosted_git_tarball(url).is_none(),
                "{url} must not be treated as a hosted git tarball",
            );
        }
    }

    #[test]
    fn a_hosted_git_archive_is_git_prepared_and_a_plain_tarball_is_not() {
        let tarball = |url: &str| {
            LocalSource::RemoteTarball(RemoteTarballSource {
                url: url.to_string(),
                integrity: String::new(),
                git_hosted: false,
            })
        };
        let sha = "1c6264b795492e8fdecbc82cb8802fcfbfc08d26";
        let archive = tarball(&format!("https://codeload.github.com/o/r/tar.gz/{sha}"));
        assert_eq!(
            archive
                .git_prepared_source()
                .map(|git| git.resolved.clone()),
            Some(sha.to_string())
        );
        assert!(!tarball("https://example.com/r.tgz").is_git_prepared());
        assert!(!LocalSource::Directory("r".into()).is_git_prepared());
    }

    #[test]
    fn hosted_tarball_url_only_for_full_sha() {
        let g = HostedGit {
            host: HostedGitHost::GitHub,
            login: String::new(),
            owner: "o".to_string(),
            repo: "r".to_string(),
        };
        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        assert_eq!(
            g.tarball_url(sha).as_deref(),
            Some("https://codeload.github.com/o/r/tar.gz/abcdef0123456789abcdef0123456789abcdef01"),
        );
        // Branch / tag / abbreviated SHA don't take the fast path —
        // codeload accepts them but the wrapper-dir name varies and
        // we can't verify a non-SHA committish post-extraction.
        assert!(g.tarball_url("main").is_none());
        assert!(g.tarball_url("v1.2.3").is_none());
        assert!(g.tarball_url("abcdef0").is_none());
    }

    #[test]
    fn hosted_tarball_url_per_provider() {
        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        let gitlab = HostedGit {
            host: HostedGitHost::GitLab,
            login: String::new(),
            owner: "g".to_string(),
            repo: "r".to_string(),
        }
        .tarball_url(sha)
        .unwrap();
        assert!(gitlab.starts_with("https://gitlab.com/g/r/-/archive/"));
        assert!(gitlab.ends_with("/r-abcdef0123456789abcdef0123456789abcdef01.tar.gz"));
        let bitbucket = HostedGit {
            host: HostedGitHost::Bitbucket,
            login: String::new(),
            owner: "g".to_string(),
            repo: "r".to_string(),
        }
        .tarball_url(sha)
        .unwrap();
        assert_eq!(
            bitbucket,
            "https://bitbucket.org/g/r/get/abcdef0123456789abcdef0123456789abcdef01.tar.gz",
        );
    }

    #[test]
    fn hosted_https_url_normalizes() {
        let g = parse_hosted_git("git+ssh://git@github.com/owner/repo.git").unwrap();
        assert_eq!(g.https_url(), "https://github.com/owner/repo.git");
    }

    #[test]
    fn path_traversal_components_in_subpath_are_rejected() {
        // A `..` component would let a crafted spec escape the clone dir
        // at install time. The parser drops such a path so the
        // resolver/installer never see a traversal-laden subpath.
        let cases = [
            "github:org/dep#main&path:/../../etc",
            "github:org/dep#main&path:/packages/../../../etc",
        ];
        for spec in cases {
            let (_, _, subpath) = parse_git_spec(spec).unwrap();
            assert_eq!(subpath, None, "spec should drop subpath: {spec}");
        }
    }

    #[test]
    fn dep_path_distinguishes_subpaths_under_same_commit() {
        // Two packages from the same repo+commit but different
        // subdirs must hash to distinct dep_paths so the linker
        // doesn't collapse them.
        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        let a = LocalSource::Git(GitSource {
            url: "https://example.com/r.git".to_string(),
            committish: None,
            resolved: sha.to_string(),
            integrity: None,
            subpath: Some("packages/a".to_string()),
        });
        let b = LocalSource::Git(GitSource {
            url: "https://example.com/r.git".to_string(),
            committish: None,
            resolved: sha.to_string(),
            integrity: None,
            subpath: Some("packages/b".to_string()),
        });
        assert_ne!(a.dep_path("dep"), b.dep_path("dep"));
    }

    #[test]
    fn dep_path_normalizes_equivalent_local_paths() {
        let root = LocalSource::Directory(PathBuf::from("./injected/lib-b"));
        let transitive = LocalSource::Directory(PathBuf::from("injected/lib-a/../lib-b"));

        assert_eq!(root.dep_path("lib-b"), transitive.dep_path("lib-b"));
        assert_eq!(root.specifier(), "file:./injected/lib-b");
    }

    const SHARED_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    /// The dep_path the lockfile parser keys a git package under, given
    /// its normalized clone URL and pinned commit.
    fn git_key(url: &str, resolved: &str) -> String {
        LocalSource::Git(GitSource {
            url: url.to_string(),
            committish: None,
            resolved: resolved.to_string(),
            integrity: None,
            subpath: None,
        })
        .dep_path("request")
    }

    /// The dep_path the lockfile parser keys a remote-tarball package
    /// under, given its fetch URL.
    fn tarball_key(url: &str) -> String {
        LocalSource::RemoteTarball(RemoteTarballSource {
            url: url.to_string(),
            integrity: String::new(),
            git_hosted: false,
        })
        .dep_path("request")
    }

    #[test]
    fn shared_github_shorthand_maps_to_git_dep_path() {
        // A dependent records its git `request` via the `github:` spec,
        // but the package is keyed under the hashed `git+` dep_path. The
        // sibling symlink / hasher lookup must use that same key or it
        // dangles / silently skips the child.
        let got = shared_local_dep_path("request", &format!("github:request/request#{SHARED_SHA}"))
            .expect("github: spec is a shareable local source");
        assert_eq!(
            got,
            git_key("https://github.com/request/request.git", SHARED_SHA)
        );
        assert!(got.starts_with("request@git+"), "unexpected key: {got}");
    }

    #[test]
    fn shared_git_url_and_shorthand_converge() {
        // Whether the dependent recorded the shorthand or the resolved
        // `<url>.git#<sha>` form, both must canonicalize to one key.
        let from_shorthand =
            shared_local_dep_path("request", &format!("github:request/request#{SHARED_SHA}"))
                .unwrap();
        let from_url = shared_local_dep_path(
            "request",
            &format!("https://github.com/request/request.git#{SHARED_SHA}"),
        )
        .unwrap();
        assert_eq!(from_shorthand, from_url);
    }

    #[test]
    fn shared_missing_resolved_is_promoted_from_committish() {
        // A lockfile round-trip that never re-resolved leaves `resolved`
        // empty and only carries `#<committish>`; the helper must promote
        // it so the hash matches the package's `<url>#<sha>` key.
        let got = shared_local_dep_path(
            "request",
            &format!("https://github.com/request/request.git#{SHARED_SHA}"),
        )
        .unwrap();
        assert_eq!(
            got,
            git_key("https://github.com/request/request.git", SHARED_SHA)
        );
    }

    #[test]
    fn shared_codeload_tarball_maps_to_url_dep_path() {
        // The exact form pnpm records for a `github:` dep that resolves to
        // a codeload archive. This is the case that crashed
        // request-promise-core under the global virtual store.
        let url = format!("https://codeload.github.com/request/request/tar.gz/{SHARED_SHA}");
        let got = shared_local_dep_path("request", &url).unwrap();
        assert_eq!(got, tarball_key(&url));
        assert!(got.starts_with("request@url+"), "unexpected key: {got}");
    }

    #[test]
    fn shared_strips_peer_suffix_before_classifying() {
        let url = format!("https://codeload.github.com/request/request/tar.gz/{SHARED_SHA}");
        let with_peer = format!("{url}(typescript@5.8.3)");
        assert_eq!(
            shared_local_dep_path("request", &with_peer),
            shared_local_dep_path("request", &url),
        );
    }

    #[test]
    fn shared_returns_none_for_non_shareable_specs() {
        for value in [
            "4.18.1",
            "^1.2.3",
            "link:../sibling",
            "file:./vendor/x",
            "npm:lodash@4.18.1",
        ] {
            assert!(
                shared_local_dep_path("dep", value).is_none(),
                "{value:?} must not be treated as a shareable local source",
            );
        }
    }
}

#[cfg(test)]
mod git_fragment_proptests {
    use super::{GitSource, LocalSource, git_workspace_name, parse_git_spec};
    use proptest::prelude::*;

    fn comparator() -> impl Strategy<Value = String> {
        (
            prop::sample::select(vec!["", "^", "~", "=", ">", ">=", "<", "<="]),
            0u32..30,
            0u32..30,
            0u32..30,
        )
            .prop_map(|(op, a, b, c)| format!("{op}{a}.{b}.{c}"))
    }

    fn encode(s: &str) -> String {
        s.bytes()
            .map(|b| match b {
                b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'.' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect()
    }

    proptest! {
        #[test]
        fn semver_range_survives_every_spelling(
            comparators in prop::collection::vec(comparator(), 1..3),
        ) {
            let range = comparators.join(" ");
            let want = Some(format!("semver:{range}"));
            // pnpm's `semver:` raw and percent-encoded, and Yarn's `semver=`
            // raw, percent-encoded and form-encoded (`+` for a space).
            let form = encode(&range).replace("%20", "+");
            for fragment in [
                format!("semver:{range}"),
                format!("semver:{}", encode(&range)),
                format!("semver={range}"),
                format!("semver={}", encode(&range)),
                format!("semver={form}"),
            ] {
                for spec in [format!("{fragment}&path:/pkg"), format!("path:/pkg&{fragment}")] {
                    let (_, committish, subpath) =
                        parse_git_spec(&format!("github:org/dep#{spec}")).unwrap();
                    prop_assert_eq!(&committish, &want, "fragment {}", spec);
                    prop_assert_eq!(subpath.as_deref(), Some("pkg"), "fragment {}", spec);
                }
            }
        }

        #[test]
        fn subpath_roundtrips_through_specifier(
            segments in prop::collection::vec("[a-zA-Z0-9 _.&%#=+:-]{1,6}", 1..4)
                .prop_filter("not a traversal", |v| v.iter().all(|s| s != "." && s != ".."))
        ) {
            let sub = segments.join("/");
            let source = LocalSource::Git(GitSource {
                url: "https://github.com/org/dep.git".to_string(),
                committish: None,
                resolved: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
                integrity: None,
                subpath: Some(sub.clone()),
            });
            let spec = source.specifier();
            let (_, _, subpath) = parse_git_spec(&spec).unwrap();
            prop_assert_eq!(subpath.as_deref(), Some(sub.as_str()), "{}", spec);
        }

        #[test]
        fn yarn_tag_survives_percent_encoding(name in "[a-z0-9.&+=/_-]{1,12}") {
            let tag = format!("tag={}", encode(&name));
            for spec in [format!("{tag}&path:/pkg"), format!("path:/pkg&{tag}")] {
                let (_, committish, subpath) =
                    parse_git_spec(&format!("github:org/dep#{spec}")).unwrap();
                prop_assert_eq!(committish, Some(format!("refs/tags/{name}")), "{}", spec);
                prop_assert_eq!(subpath.as_deref(), Some("pkg"), "{}", spec);
            }
        }

        #[test]
        fn yarn_workspace_name_is_read_beside_any_ref(
            name in "(@[a-z0-9._&=-]{1,8}/)?[a-z0-9._&=-]{1,12}",
            pin in prop::sample::select(vec!["main", "head=main", "semver:^1.0.0"]),
        ) {
            let field = format!("workspace={}", encode(&name));
            for fragment in [field.clone(), format!("{field}&{pin}"), format!("{pin}&{field}")] {
                let spec = format!("github:org/dep#{fragment}");
                prop_assert_eq!(git_workspace_name(&spec), Some(name.clone()), "{}", spec);
                let spec = format!("{spec}&path:/pkg");
                prop_assert_eq!(git_workspace_name(&spec), None, "{}", spec);
            }
        }
    }
}
