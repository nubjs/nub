use super::raw::RawBunWorkspace;
use crate::{Error, GitSource, LocalSource, RemoteTarballSource};
use aube_util::url::without_credentials;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Extract the alias name bun uses as the hoist key. bun's `packages`
/// key is `<alias_name>` hoisted or `<parent>/<alias_name>` nested,
/// where `alias_name` matches `package.json`'s dep key verbatim.
pub(super) fn bun_key_to_alias_name(key: &str) -> String {
    if let Some(last_slash) = key.rfind('/') {
        // Scoped names like `@scope/name` are a single unit — if the
        // slice before the last slash is itself `@scope`, keep the
        // whole suffix.
        let tail_start = key[..last_slash].rfind('/').map(|i| i + 1).unwrap_or(0);
        if key[tail_start..last_slash].starts_with('@') {
            key[tail_start..].to_string()
        } else {
            key[last_slash + 1..].to_string()
        }
    } else {
        key.to_string()
    }
}

/// Classify a bun ident's version tail as a registry pin, an npm alias
/// target, or a non-registry source (git, file, link, workspace, http
/// tarball). Returns `(name, version, local_source, alias_of)`.
///
/// - `alias_name` is the hoist key (bun's left-hand side).
/// - `raw_name` / `raw_version` come from `split_ident()` on the ident
///   (the right-hand side of the tuple's position 0).
///
/// The alias name wins as `LockedPackage.name` whenever it differs
/// from the ident's name (npm-alias case). `alias_of` records the
/// registry-side name only then.
///
/// `workspace_dirs` is the lockfile's own `workspaces` map keyed by
/// member directory — the authoritative answer to "is this
/// `workspace:` tail a directory?", which no lexical test can give.
pub(super) fn classify_bun_ident(
    alias_name: &str,
    raw_name: &str,
    raw_version: &str,
    integrity: Option<&str>,
    workspace_dirs: &BTreeSet<&str>,
) -> Result<(String, String, Option<LocalSource>, Option<String>), Error> {
    // npm-alias tail: bun writes the registry identity into the ident,
    // so the raw name is the real registry name and the alias key is
    // the hoist name.
    let alias_of = if alias_name != raw_name {
        Some(raw_name.to_string())
    } else {
        None
    };
    let name = alias_name.to_string();

    // Non-registry tails.
    if raw_version == super::projects::ROOT {
        let root = Some(LocalSource::Link(".".into()));
        return Ok((name, raw_version.to_string(), root, alias_of));
    }
    if raw_version.starts_with("workspace:") {
        let rel = raw_version.strip_prefix("workspace:").unwrap_or("");
        // `workspace:*` / `workspace:^` / `workspace:~` are version-
        // range selectors, not directory paths — a `PathBuf::from("*")`
        // would silently become `{project_root}/*` under any caller
        // that does `project_root.join(link.path())`. A selector falls
        // back to `.` so it points at the workspace root and the caller
        // resolves the actual location from the graph's workspace map;
        // a directory tail is kept verbatim.
        //
        // Ask the lockfile's own `workspaces` map first — a member at a
        // TOP-LEVEL directory has no separator in its tail
        // (`workspace:plugin`), so the lexical shape alone reads it as a
        // selector and links the member to the workspace ROOT, an
        // install that exits 0 having resolved the wrong package.
        let is_path = workspace_dirs.contains(rel)
            || rel.starts_with('.')
            || rel.starts_with('/')
            || rel.contains('/');
        let path_buf = std::path::PathBuf::from(if rel.is_empty() || !is_path { "." } else { rel });
        return Ok((
            name,
            raw_version.to_string(),
            Some(LocalSource::Link(path_buf)),
            alias_of,
        ));
    }
    // bun writes no `gitlab:` or `bitbucket:` ident. Nub used to.
    let is_git = ["github:", "git+", "git://", "git@", "gitlab:", "bitbucket:"]
        .iter()
        .any(|prefix| raw_version.starts_with(prefix));
    // bun up to 1.3 only puts `git+ssh://` before such a shorthand.
    let spec = raw_version
        .strip_prefix("git+ssh://")
        .filter(|rest| rest.starts_with("gitlab:") || rest.starts_with("bitbucket:"))
        .unwrap_or(raw_version);
    if is_git && let Some((url, committish, subpath)) = crate::parse_git_spec(spec) {
        return Ok((
            name,
            without_credentials(raw_version),
            Some(LocalSource::Git(GitSource {
                url,
                committish: committish.clone(),
                resolved: committish.unwrap_or_default(),
                integrity: None,
                subpath,
            })),
            alias_of,
        ));
    }
    if raw_version.starts_with("http://") || raw_version.starts_with("https://") {
        // Mirror the sibling `LockedPackage.integrity` hash onto the
        // `RemoteTarballSource` so consumers of
        // `local_source.specifier()` or integrity-verification paths
        // see the same value — leaving it empty would make the two
        // fields drift apart for the same entry.
        return Ok((
            name,
            without_credentials(raw_version),
            Some(LocalSource::RemoteTarball(RemoteTarballSource {
                url: raw_version.to_string(),
                integrity: integrity.map(str::to_string).unwrap_or_default(),
                git_hosted: false,
            })),
            alias_of,
        ));
    }
    if let Some(rest) = raw_version.strip_prefix("file:") {
        let rel = std::path::PathBuf::from(rest);
        let kind = if LocalSource::path_looks_like_tarball(&rel) {
            LocalSource::Tarball(rel)
        } else {
            LocalSource::Directory(rel)
        };
        return Ok((name, raw_version.to_string(), Some(kind), alias_of));
    }
    let raw_path = std::path::PathBuf::from(raw_version);
    if LocalSource::path_looks_like_tarball(&raw_path) {
        return Ok((
            name,
            raw_version.to_string(),
            Some(LocalSource::Tarball(raw_path)),
            alias_of,
        ));
    }
    if let Some(rest) = raw_version.strip_prefix("link:") {
        return Ok((
            name,
            raw_version.to_string(),
            Some(LocalSource::Link(std::path::PathBuf::from(rest))),
            alias_of,
        ));
    }
    // Plain registry pin.
    Ok((name, raw_version.to_string(), None, alias_of))
}

/// Rebase a tarball onto the project root, where the graph keeps local paths.
/// bun spells one as the project that declares it does, absolute or as a member
/// (`../../vendor/x.tgz`), under that member's scope or, once hoisted, under
/// the bare name. One no member spells so comes from an override, which is a
/// path from the root. A `file:` directory needs nothing: bun writes those from
/// the workspace root (`file:../shared`, `file:apps/sibling`) whichever member
/// declares them. Measured on bun 1.2, 1.3 and 1.4.
pub(super) fn rebase_tarball(
    key: &str,
    local: LocalSource,
    workspaces: &BTreeMap<String, RawBunWorkspace>,
    workspace_scopes: &BTreeMap<String, &str>,
    project_dir: &Path,
) -> LocalSource {
    let LocalSource::Tarball(path) = &local else {
        return local;
    };
    if path.has_root() {
        return local.rebase(project_dir, project_dir);
    }
    let scoped = workspace_scopes
        .iter()
        .filter_map(|(scope, ws_path)| {
            let name = key.strip_prefix(scope.as_str())?.strip_prefix('/')?;
            Some((scope.len(), name, *ws_path))
        })
        .max_by_key(|(len, ..)| *len);
    let member = match scoped {
        Some((_, name, ws_path)) => workspaces
            .get(ws_path)
            .is_some_and(|ws| requires_tarball(ws, name, path) || peers_tarball(ws, name, path))
            .then_some(ws_path),
        None => hoisted_tarball_member(key, path, workspaces),
    };
    let name = scoped.map_or(key, |(_, name, _)| name);
    match member.or_else(|| unnamed_tarball_member(name, path, workspaces, project_dir)) {
        Some(ws_path) => local.rebase(Path::new(ws_path), Path::new("")),
        None => local,
    }
}

/// The member a hoisted tarball's path is relative to. Several manifests can
/// spell the same path for different archives, and bun then installs one of
/// them for all: a concrete dependency over a peer and, within each, the
/// root's, else the member whose package name sorts first (measured on bun
/// 1.2, 1.3 and 1.4; workspace path and declaration order do not matter). The
/// root's spelling is already project-relative.
fn hoisted_tarball_member<'a>(
    name: &str,
    path: &Path,
    workspaces: &'a BTreeMap<String, RawBunWorkspace>,
) -> Option<&'a str> {
    let pick = |declares: &dyn Fn(&RawBunWorkspace) -> bool| {
        workspaces
            .iter()
            .filter(|(_, ws)| declares(ws))
            .min_by_key(|(ws_path, ws)| {
                let ws_name = ws.extra.get("name").and_then(serde_json::Value::as_str);
                (!ws_path.is_empty(), ws_name)
            })
            .map(|(ws_path, _)| ws_path.as_str())
    };
    pick(&|ws| requires_tarball(ws, name, path))
        .or_else(|| pick(&|ws| peers_tarball(ws, name, path)))
        .filter(|ws_path| !ws_path.is_empty())
}

/// The member whose optional peer keeps an archive that no manifest names any more. Bun
/// 1.3 reads the path from that member and Bun 1.5 from the root, so the archive decides.
fn unnamed_tarball_member<'a>(
    name: &str,
    path: &Path,
    workspaces: &'a BTreeMap<String, RawBunWorkspace>,
    project_dir: &Path,
) -> Option<&'a str> {
    if project_dir.join(path).exists() {
        return None;
    }
    let has_it = |ws_path: &str, ws: &RawBunWorkspace| {
        let mut peers = ws.peers();
        peers.any(|(peer, _, is_optional)| is_optional && peer == name)
            && project_dir.join(ws_path).join(path).exists()
    };
    let mut members = workspaces.iter();
    let member = members.find(|(ws_path, ws)| has_it(ws_path, ws));
    member.map(|(ws_path, _)| ws_path.as_str())
}

fn requires_tarball(ws: &RawBunWorkspace, name: &str, path: &Path) -> bool {
    [
        &ws.dependencies,
        &ws.dev_dependencies,
        &ws.optional_dependencies,
    ]
    .iter()
    .filter_map(|deps| deps.get(name))
    .any(|spec| names_tarball(spec, path))
}

fn peers_tarball(ws: &RawBunWorkspace, name: &str, path: &Path) -> bool {
    ws.extra
        .get("peerDependencies")
        .and_then(|peers| peers.get(name)?.as_str())
        .is_some_and(|spec| names_tarball(spec, path))
}

fn names_tarball(spec: &str, path: &Path) -> bool {
    Path::new(spec.strip_prefix("file:").unwrap_or(spec)) == path
}

/// Normalize bun's `bin` meta (either a single-string form or a
/// `{name: path}` object) into the typed BTreeMap LockedPackage uses.
/// String form defaults the bin name to `default_name` (the package
/// name), matching npm's own fallback when `package.json` writes
/// `"bin": "./foo.js"` shorthand.
pub(super) fn bin_value_to_map(
    default_name: &str,
    value: &serde_json::Value,
) -> BTreeMap<String, String> {
    match value {
        serde_json::Value::String(s) => {
            let mut map = BTreeMap::new();
            map.insert(default_name.to_string(), s.clone());
            map
        }
        serde_json::Value::Object(obj) => obj
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
            .collect(),
        _ => BTreeMap::new(),
    }
}

/// Resolve a transitive dep from the perspective of a bun.lock entry at
/// key `pkg_key`. bun.lock uses slash-delimited keys for nested overrides:
/// an entry at "parent/foo" means "foo" is nested inside "parent" because
/// the hoisted version didn't satisfy parent's range.
///
/// We walk up the key's ancestors, first checking the package's own nested
/// scope then each ancestor's, finally falling back to the hoisted entry
/// at just the bare `dep_name`.
///
/// `contains` abstracts the key set being walked: the reader passes the
/// parsed `key_info` for normal resolution, and (under
/// `strict_unsupported_source`) re-walks with the unsupported-entry set
/// so an edge whose target was withheld as unsupported is distinguished
/// from a genuinely absent one.
pub(super) fn resolve_nested_bun(
    pkg_key: &str,
    dep_name: &str,
    contains: impl Fn(&str) -> bool,
) -> Option<String> {
    let mut base = pkg_key.to_string();
    loop {
        let candidate = if base.is_empty() {
            dep_name.to_string()
        } else {
            format!("{base}/{dep_name}")
        };
        if contains(&candidate) {
            return Some(candidate);
        }
        if base.is_empty() {
            return None;
        }
        // Strip the trailing package segment. For scoped packages we need
        // to strip "@scope/name" as a single unit.
        if let Some(idx) = base.rfind('/') {
            // If the base ends with "@scope/name", we need to check if the
            // segment before the "/" starts with '@' — if so, strip that full
            // "@scope/name" tail. Otherwise strip just the trailing segment.
            let tail_start = base[..idx].rfind('/').map(|i| i + 1).unwrap_or(0);
            if base[tail_start..idx].starts_with('@') {
                base.truncate(tail_start.saturating_sub(1));
            } else {
                base.truncate(idx);
            }
        } else {
            base.clear();
        }
    }
}

/// The entry a project's own dependency resolves to: the one under the
/// project's scope, else the hoisted one.
pub(super) fn resolve_project_dep(
    scope: Option<&str>,
    dep_name: &str,
    contains: impl Fn(&str) -> bool,
) -> Option<String> {
    let nested = scope.map(|scope| format!("{scope}/{dep_name}"));
    nested
        .into_iter()
        .chain([dep_name.to_string()])
        .find(|key| contains(key))
}

/// `ident` with a name. bun 1.3 leaves it out where the manifest of a folder or an archive has
/// none (`@file:vendor/x`), so it is the one the package is a dependency under.
pub(super) fn with_name(key: &str, ident: &str) -> String {
    let scope = ident.strip_prefix('@').and_then(|it| it.split('/').next());
    let is_source = |it: &str| it.contains(':') || it.starts_with('.');
    if scope.is_some_and(|it| is_source(it) || split_ident(ident).is_none()) {
        return bun_key_to_alias_name(key) + ident;
    }
    ident.to_string()
}

/// Split a bun ident like `foo@1.2.3` or `@scope/pkg@1.2.3` into `(name, version)`.
pub(super) fn split_ident(ident: &str) -> Option<(String, String)> {
    if let Some(rest) = ident.strip_prefix('@') {
        let slash = rest.find('/')?;
        let after_slash = &rest[slash + 1..];
        let at = after_slash.find('@')?;
        let name = format!("@{}", &rest[..slash + 1 + at]);
        let version = after_slash[at + 1..].to_string();
        Some((name, version))
    } else {
        let at = ident.find('@')?;
        Some((ident[..at].to_string(), ident[at + 1..].to_string()))
    }
}

/// The names of the packages on the path `key`, a scope's slash being part of one.
pub(super) fn names_in(key: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for part in key.split('/') {
        match names.last_mut() {
            Some(scope) if scope.starts_with('@') && !scope.contains('/') => {
                scope.push('/');
                scope.push_str(part);
            }
            _ => names.push(part.to_string()),
        }
    }
    names
}
