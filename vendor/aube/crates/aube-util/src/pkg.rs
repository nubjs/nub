pub fn is_workspace_spec(spec: &str) -> bool {
    spec.starts_with("workspace:")
}

pub fn is_catalog_spec(spec: &str) -> bool {
    spec.starts_with("catalog:")
}

/// The catalog a `catalog:<name>` spec refers to. Without a name it is `default`.
pub fn catalog_name(spec: &str) -> Option<&str> {
    let name = spec.strip_prefix("catalog:")?;
    Some(if name.is_empty() { "default" } else { name })
}

/// The trailing `@<version>` of an `npm:<name>@<version>` or
/// `jsr:<name>@<version>` alias spec; any other spec unchanged.
pub fn strip_alias_prefix(range: &str) -> &str {
    for prefix in ["npm:", "jsr:"] {
        if let Some(rest) = range.strip_prefix(prefix) {
            return match rest.rfind('@') {
                Some(at) if at > 0 => &rest[at + 1..],
                _ => rest,
            };
        }
    }
    range
}

pub fn is_npm_spec(spec: &str) -> bool {
    spec.starts_with("npm:")
}

pub fn is_jsr_spec(spec: &str) -> bool {
    spec.starts_with("jsr:")
}

pub fn is_file_spec(spec: &str) -> bool {
    spec.starts_with("file:")
}

pub fn is_link_spec(spec: &str) -> bool {
    spec.starts_with("link:")
}

/// Whether `spec` is a path without `file:` or `link:` in front: `./dir`,
/// `../lib.tgz`, `/dir`, `C:\dir`, `lib.tgz`, `vendor/deep/lib`. It names the folder
/// or the tarball to install. `acme/lib.tgz` is also a repository on GitHub, which
/// wins, so ask about git first.
pub fn is_path_spec(spec: &str) -> bool {
    let rooted = |spec: &str| spec.starts_with(['/', '\\']);
    if rooted(spec) || matches!(spec, "." | "..") {
        return true;
    }
    if [".", "..", "~"]
        .iter()
        .any(|start| spec.strip_prefix(start).is_some_and(rooted))
    {
        return true;
    }
    match spec.split_once(':') {
        // `a:1.0.0` is an alias.
        Some((drive, rest)) => {
            drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic() && rooted(rest)
        }
        // A repository has one slash. A locked package's key can have more, in the
        // peers it names: `1.0.0(@acme/a@1.0.0(@acme/b@1.0.0))`.
        None => {
            let nested = spec.matches('/').count() > 1 && !spec.contains('(');
            !spec.contains('#') && (nested || is_tarball_name(spec))
        }
    }
}

/// Whether `spec`, which is no version and no range, can name a dist-tag. npm and
/// pnpm take one that `encodeURIComponent` leaves as it is, so nothing with a
/// protocol, a slash or a range's `^` in it.
pub fn is_tag_name(spec: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.!~*'()".contains(c);
    !spec.is_empty() && !spec.starts_with('.') && spec.chars().all(plain)
}

/// The protocol a bare path stands for. A tarball is always `file:`. A directory
/// is `link:` to pnpm, which `links_directories` says, and `file:` to npm, Yarn
/// and Bun.
pub fn path_protocol(path: &str, links_directories: bool) -> &'static str {
    if links_directories && !is_tarball_name(path) {
        "link:"
    } else {
        "file:"
    }
}

pub fn is_tarball_name(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    [".tgz", ".tar.gz", ".tar"]
        .iter()
        .any(|suffix| path.ends_with(suffix))
}

/// A `workspace:` specifier, classified by which member it names and
/// how. See [`parse_workspace_spec`].
#[derive(Debug, PartialEq, Eq)]
pub enum WorkspaceSpec<'a> {
    /// `workspace:<name>@<range>` — binds to the member `name`, which is
    /// independent of the dependency key. This is the alias form.
    Alias { name: &'a str, range: &'a str },
    /// `workspace:.<path>` / `workspace:..<path>` — binds to whatever
    /// package sits at that importer-relative directory.
    Path(&'a str),
    /// `workspace:<range>` — binds to the member the dependency key
    /// names. The plain, overwhelmingly common form.
    Range(&'a str),
}

/// Classify a `workspace:` specifier. `None` when `spec` does not carry
/// the protocol at all.
///
/// The tail after `workspace:` is one of three things, and telling them
/// apart is the whole job. pnpm settles it with a single regex plus one
/// escape hatch, and we mirror both so a manifest that installs there
/// installs here:
///
/// ```text
/// /^workspace:(?:(?<alias>[^._/][^@]*)@)?(?<version>.*)$/   spec-parser/src/index.ts
/// if (bareSpecifier.startsWith('workspace:.')) return null   npm-resolver/src/index.ts
/// ```
///
/// Three consequences worth stating, because each is a case that looks
/// like another:
///
/// * The `@` is REQUIRED to name a member. `workspace:pkg2` is a
///   *version* (the `pkg2` dist-tag), not an alias for member `pkg2` —
///   real pnpm rejects it with `no package named "<key>" is present in
///   the workspace` when the KEY is not a member.
/// * A leading `.` is the entire path test. `workspace:packages/pkg2` is
///   NOT a path; pnpm calls it `Invalid workspace: spec`. Bun and Yarn
///   v1 do read a bare directory as a locator, so the resolver keeps
///   accepting that shape when the dependency key already names the
///   member — this parser just does not classify it as a path.
/// * A scoped target survives because `@` is not in the excluded set:
///   `workspace:@acme/x@*` splits at the SECOND `@`.
pub fn parse_workspace_spec(spec: &str) -> Option<WorkspaceSpec<'_>> {
    let tail = spec.strip_prefix("workspace:")?;
    if tail.starts_with('.') {
        return Some(WorkspaceSpec::Path(tail));
    }
    // The alias part is `[^._/][^@]*` followed by `@`, so the split point
    // is the first `@` at index >= 1 — never index 0, which is what keeps
    // a scoped `@acme/x@*` splitting at its second `@`.
    if let Some(first) = tail.chars().next()
        && !matches!(first, '.' | '_' | '/')
        && let Some(rel) = tail[first.len_utf8()..].find('@')
    {
        let at = first.len_utf8() + rel;
        return Some(WorkspaceSpec::Alias {
            name: &tail[..at],
            range: &tail[at + 1..],
        });
    }
    Some(WorkspaceSpec::Range(tail))
}

/// Which project of its workspace a plain range (`^1.0.0`, not `workspace:`) links
/// when the project's version meets it: `linkWorkspacePackages`, and without it
/// [`EngineContext::plain_ranges`](crate::EngineContext::plain_ranges).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlainRanges {
    /// None. The range asks for the registry's package (`false`).
    Registry,
    /// Every one but the root, as in npm, Yarn 1 and Bun.
    #[default]
    Members,
    /// Every one (`true`). npm and Yarn 1 do that where `workspaces` lists the root.
    Projects,
    /// Every one, for the dependencies of installed packages too (`deep`).
    ProjectsDeep,
}

impl PlainRanges {
    /// Whether a project gets the link. `root` says it is the workspace's root.
    pub fn link(self, root: bool) -> bool {
        match self {
            Self::Registry => false,
            Self::Members => !root,
            Self::Projects | Self::ProjectsDeep => true,
        }
    }
}

/// Whose rule weighs a member that [`PlainRanges`] links against the registry:
/// which of the two a dependency gets when both meet its range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MemberPick {
    /// The member, as in npm, Yarn 1 and Bun.
    #[default]
    Member,
    /// pnpm 10 and earlier: the newer of the two, and the member on a tie. A
    /// registry version that the lockfile holds for the project stays. A
    /// `workspace:` range takes the member whatever its version.
    Pnpm10,
    /// pnpm 11: weighs the version in the lockfile again as well.
    Pnpm11,
    /// pnpm 12: as pnpm 10, but `add` takes the member without asking the
    /// registry, and a `workspace:` range has to admit it.
    Pnpm12,
}

/// Whether an importer's dependency on a workspace member's name gets the
/// member, rather than the registry's package. `workspace` says the range
/// followed the `workspace:` protocol, and `satisfies` whether the member's
/// version meets a range, `None` for text that is no range.
///
/// The resolver links by this and the project graph orders by it, so what runs
/// first is what was linked.
pub fn range_binds_member(
    range: &str,
    workspace: bool,
    satisfies: impl FnOnce(&str) -> Option<bool>,
) -> bool {
    match range {
        // Even at a placeholder version such as `0.0.0-0`.
        "" | "*" => true,
        // pnpm's "track the local copy" sigils.
        "^" | "~" if workspace => true,
        // `workspace:` never means the registry, so a tail that is no range is
        // the member's directory, as Bun and Yarn 1 write it
        // (`workspace:packages/x`).
        _ => satisfies(range).unwrap_or(workspace),
    }
}

/// The member a `workspace:` spec names, when it names one that the
/// dependency key does not. `None` for the plain and path forms, whose
/// member comes from the key or the directory instead.
pub fn workspace_alias_target(spec: &str) -> Option<&str> {
    match parse_workspace_spec(spec) {
        Some(WorkspaceSpec::Alias { name, .. }) => Some(name),
        _ => None,
    }
}

/// What follows `npm:` in a specifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NpmSpec<'a> {
    /// `npm:<name>[@<range>]`: another package under the dependency's name.
    Alias {
        name: &'a str,
        range: Option<&'a str>,
    },
    /// `npm:<range>`: the package the dependency is named after, as Yarn 2 and later
    /// read and write it, and by now Bun and pnpm.
    Range(&'a str),
}

/// Read the specifier of a dependency, an override's value or the range in its selector
/// as [`NpmSpec`]. `None` without `npm:`.
///
/// `7.5.4` is a valid package name too. A range that starts with a letter (`x`, `v8`)
/// stays a name, since such packages exist.
pub fn parse_npm_spec(spec: &str) -> Option<NpmSpec<'_>> {
    let spec = spec.strip_prefix("npm:")?;
    if !spec.starts_with(|c: char| c.is_ascii_alphabetic())
        && aube_semver::Range::parse(spec).is_some()
    {
        return Some(NpmSpec::Range(spec));
    }
    let (name, range) = split_name_spec(spec);
    Some(NpmSpec::Alias { name, range })
}

pub fn split_name_spec(input: &str) -> (&str, Option<&str>) {
    if let Some(rest) = input.strip_prefix('@') {
        if let Some(slash) = rest.find('/') {
            let after_slash = &rest[slash + 1..];
            if let Some(at) = after_slash.find('@') {
                let name_end = 1 + slash + 1 + at;
                return (&input[..name_end], Some(&input[name_end + 1..]));
            }
        }
        return (input, None);
    }
    if let Some(at) = input.find('@') {
        return (&input[..at], Some(&input[at + 1..]));
    }
    (input, None)
}

/// `String.prototype.localeCompare` under the `en` collation npm and pnpm sort
/// with, for ASCII: punctuation and symbols first, in the collation's order,
/// then digits, then letters case-insensitively, lowercase first on an
/// otherwise equal string.
pub fn locale_compare(left: &str, right: &str) -> std::cmp::Ordering {
    const PUNCTUATION: &[u8] = b"_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    fn collation_key(byte: u8) -> (u8, u8) {
        if let Some(rank) = PUNCTUATION.iter().position(|&mark| mark == byte) {
            return (0, rank as u8);
        }
        match byte {
            b'0'..=b'9' => (1, byte),
            _ => (2, byte.to_ascii_lowercase()),
        }
    }
    left.bytes()
        .map(collation_key)
        .cmp(right.bytes().map(collation_key))
        .then_with(|| right.cmp(left))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_catalog_detect() {
        assert!(is_workspace_spec("workspace:*"));
        assert!(is_workspace_spec("workspace:^"));
        assert!(!is_workspace_spec("^1.0.0"));
        assert!(is_catalog_spec("catalog:"));
        assert!(is_catalog_spec("catalog:default"));
        assert!(!is_catalog_spec("cat:foo"));
        assert_eq!(catalog_name("catalog:"), Some("default"));
        assert_eq!(catalog_name("catalog:old"), Some("old"));
        assert_eq!(catalog_name("cat:foo"), None);
    }

    #[test]
    fn a_range_behind_npm_is_told_from_the_name_of_a_package() {
        for range in ["7.5.4", "^7.5.3", "7", "7.x", ">=7 <8", "^6 || ^7", "*"] {
            let spec = format!("npm:{range}");
            assert_eq!(parse_npm_spec(&spec), Some(NpmSpec::Range(range)));
        }
        for (spec, name, range) in [
            ("npm:tool", "tool", None),
            ("npm:tool@^1.0.0", "tool", Some("^1.0.0")),
            ("npm:@acme/tool", "@acme/tool", None),
            ("npm:@acme/tool@next", "@acme/tool", Some("next")),
            ("npm:latest", "latest", None),
            ("npm:x", "x", None),
            ("npm:v8", "v8", None),
        ] {
            assert_eq!(parse_npm_spec(spec), Some(NpmSpec::Alias { name, range }));
        }
        assert_eq!(parse_npm_spec("^7.5.3"), None);
    }

    #[test]
    fn a_bare_path_is_told_from_a_range_a_tag_and_an_alias() {
        for path in [
            ".",
            "..",
            "./lib",
            "../lib",
            "/lib",
            "~/lib",
            ".\\lib",
            "C:\\lib",
            "c:/lib",
            "./lib.tgz",
            "lib.tgz",
            "lib-1.0.0.TAR.GZ",
            "vendor/deep/lib.tar",
            "vendor/deep/lib",
            "vendor/@acme/lib",
        ] {
            assert!(is_path_spec(path), "{path}");
        }
        for other in [
            "",
            "*",
            "1.0.0",
            "^1.0.0",
            ".5",
            "latest",
            "acme/lib",
            "@acme/lib",
            "1.0.0(@acme/a@1.0.0(@acme/b@1.0.0))",
            "a:1.0.0",
            "npm:lib@1",
            "file:./lib",
            "link:../lib",
            "workspace:./lib",
            "https://example.com/lib.tgz",
        ] {
            assert!(!is_path_spec(other), "{other}");
        }
    }

    fn alias(name: &'static str, range: &'static str) -> WorkspaceSpec<'static> {
        WorkspaceSpec::Alias { name, range }
    }

    #[test]
    fn classifies_every_workspace_tail_shape() {
        let cases: &[(&str, WorkspaceSpec<'_>)] = &[
            // The alias form needs the `@`; the split is the FIRST `@`
            // at index >= 1.
            ("workspace:pkg2@*", alias("pkg2", "*")),
            ("workspace:pkg2@^1.0.0", alias("pkg2", "^1.0.0")),
            ("workspace:@acme/x@*", alias("@acme/x", "*")),
            ("workspace:pkg2@", alias("pkg2", "")),
            // No `@` means the tail is a version, even when it looks like
            // a package name — the case real pnpm rejects when the key is
            // not a member.
            ("workspace:pkg2", WorkspaceSpec::Range("pkg2")),
            (
                "workspace:packages/pkg2",
                WorkspaceSpec::Range("packages/pkg2"),
            ),
            ("workspace:*", WorkspaceSpec::Range("*")),
            ("workspace:^", WorkspaceSpec::Range("^")),
            ("workspace:", WorkspaceSpec::Range("")),
            ("workspace:^2.0.0", WorkspaceSpec::Range("^2.0.0")),
            // A leading `.` is the whole path test.
            ("workspace:../pkg2", WorkspaceSpec::Path("../pkg2")),
            ("workspace:./pkg2", WorkspaceSpec::Path("./pkg2")),
            // The excluded first-character set cannot open an alias.
            ("workspace:_priv@1", WorkspaceSpec::Range("_priv@1")),
            ("workspace:/abs@1", WorkspaceSpec::Range("/abs@1")),
        ];
        for (spec, want) in cases {
            assert_eq!(
                parse_workspace_spec(spec).as_ref(),
                Some(want),
                "{spec} classified wrongly"
            );
        }
        assert!(
            parse_workspace_spec("^1.0.0").is_none(),
            "a spec without the protocol prefix is not a workspace spec"
        );
        assert_eq!(workspace_alias_target("workspace:pkg2@*"), Some("pkg2"));
        assert_eq!(workspace_alias_target("workspace:*"), None);
        assert_eq!(workspace_alias_target("workspace:../pkg2"), None);
    }

    #[test]
    fn a_range_binds_a_member_by_the_sigils_then_by_version() {
        let binds = |range: &str, workspace: bool| {
            range_binds_member(range, workspace, |range| match range {
                "^1.0.0" => Some(true),
                "^2.0.0" => Some(false),
                _ => None,
            })
        };
        for sigil in ["", "*", "^", "~"] {
            assert!(
                binds(sigil, true),
                "workspace:{sigil} must track the local member"
            );
        }
        assert!(binds("*", false) && binds("", false) && !binds("^", false));
        for workspace in [true, false] {
            assert!(binds("^1.0.0", workspace));
            assert!(!binds("^2.0.0", workspace));
        }
        assert!(binds("packages/plugin", true));
        assert!(!binds("latest", false));
    }

    #[test]
    fn split_plain_name() {
        assert_eq!(split_name_spec("lodash"), ("lodash", None));
        assert_eq!(split_name_spec("lodash@4.17.0"), ("lodash", Some("4.17.0")));
    }

    #[test]
    fn split_scoped_name() {
        assert_eq!(split_name_spec("@babel/core"), ("@babel/core", None));
        assert_eq!(
            split_name_spec("@babel/core@7.0.0"),
            ("@babel/core", Some("7.0.0"))
        );
    }

    #[test]
    fn split_empty_version_kept_as_some() {
        assert_eq!(split_name_spec("lodash@"), ("lodash", Some("")));
    }

    #[test]
    fn locale_compare_orders_ascii_as_node_does() {
        // Every printable ASCII character, sorted with `localeCompare(b, "en")`
        // under Node 26.
        let node = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789aAbBcCdDeEfFgGhHiIjJkKlLmMnNoOpPqQrRsStTuUvVwWxXyYzZ";
        let mut chars: Vec<String> = (33u8..127).map(|byte| (byte as char).to_string()).collect();
        chars.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(chars.concat(), node);
    }

    #[test]
    fn locale_compare_matches_node() {
        // `Array.prototype.sort` with `localeCompare`, run under Node 26.
        let sorted = [
            "_x",
            "-x",
            ".x",
            "@a/b",
            "@x",
            "/x",
            "0x",
            "7zip",
            "a_b",
            "a-b",
            "a.b",
            "a@b",
            "a/b",
            "a1",
            "A1",
            "ab",
            "ax",
            "Ax",
            "foo",
            "foo_bar",
            "foo-bar",
            "foo.bar",
            "foo1",
            "foobar",
            "jsonstream",
            "JSONStream",
        ];
        for pair in sorted.windows(2) {
            assert!(
                locale_compare(pair[0], pair[1]).is_lt(),
                "{} must sort before {}",
                pair[0],
                pair[1]
            );
        }
    }
}
