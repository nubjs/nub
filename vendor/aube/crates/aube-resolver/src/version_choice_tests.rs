//! Which version a range takes in a pnpm project, with the weights of each release.
//! Every expectation is what `pnpm install` and `pnpm dedupe` of that release write.

use super::optional_peer_tests::{as_pnpm_locks, copies, manifest, pkg, required_peer, resolver};
use super::*;
use crate::tests::make_packument;
use aube_lockfile::LockfileGraph;
use aube_registry::{Packument, VersionMetadata};
use aube_util::{EngineContext, VersionWeights};
use std::collections::BTreeMap;

const RELEASES: [&str; 8] = [
    "10.34.10", "11.0.0", "11.27.1", "11.28.0", "11.29.1", "12.0.0", "12.7.0", "12.30.1",
];

pub(super) type Projects = &'static [(&'static str, &'static [(&'static str, &'static str)])];

/// What is installed when the lockfile is written, if there is one, then what the projects
/// ask for now, and the minor version of `util` that `wants` (or else the project `b`)
/// gets for its `^1.0.0` in each of [`RELEASES`], by an install and by `dedupe`.
type Row = (&'static str, Projects, Projects, &'static str);

const WANTS: (&str, &str) = ("wants", "1.0.0");

const FRESH: &[Row] = &[
    (
        "a sibling pins it, and comes first",
        &[],
        &[(".", &[("pins-0", "1.0.0"), WANTS])],
        "2 2 2 2 2 2 2 2",
    ),
    (
        "a sibling pins it, and comes after",
        &[],
        &[(".", &[WANTS, ("zero", "1.0.0")])],
        "2 2 2 2 2 2 2 2",
    ),
    (
        "a sibling has a narrower range",
        &[],
        &[(".", &[("pins-1x", "1.0.0"), WANTS])],
        "2 2 2 2 2 2 2 2",
    ),
    (
        "a cousin pins it",
        &[],
        &[(".", &[("cousins", "1.0.0")])],
        "2 2 2 2 2 2 2 2",
    ),
    (
        "the project pins it",
        &[],
        &[(".", &[WANTS, ("util", "1.0.0")])],
        "0 0 0 0 0 0 0 0",
    ),
    (
        "the project has a narrower range",
        &[],
        &[(".", &[("nests", "1.0.0"), ("util", "~1.1.0")])],
        "1 1 1 1 1 1 1 1",
    ),
    (
        "its parent pins it",
        &[],
        &[(".", &[("parent-0", "1.0.0")])],
        "0 0 0 0 0 0 0 0",
    ),
    (
        "a package further above pins it",
        &[],
        &[(".", &[("above-0", "1.0.0")])],
        "0 0 0 0 0 0 0 0",
    ),
    (
        "its parent pins it, and the project another version",
        &[],
        &[(".", &[("parent-0", "1.0.0"), ("util", "1.1.0")])],
        "1 1 1 1 1 1 1 1",
    ),
    (
        "a parent pins it, and the project depends on it too",
        &[],
        &[(".", &[("parent-0", "1.0.0"), WANTS])],
        "2 2 2 2 2 2 2 2",
    ),
    (
        "a parent pins it, and a sibling that comes first doesn't",
        &[],
        &[(".", &[("nests", "1.0.0"), ("parent-0", "1.0.0")])],
        "2 2 2 2 2 2 2 2",
    ),
    (
        "another project pins it",
        &[],
        &[("a", &[("util", "1.0.0")]), ("b", &[WANTS])],
        "0 0 0 0 0 0 0 2",
    ),
    (
        "another project has a narrower range",
        &[],
        &[("a", &[("util", "~1.1.0")]), ("b", &[WANTS])],
        "1 1 1 1 1 1 1 2",
    ),
    (
        "the root pins it",
        &[],
        &[(".", &[("util", "1.0.0")]), ("b", &[WANTS])],
        "0 0 0 0 0 0 0 2",
    ),
    (
        "a package of another project pins it",
        &[],
        &[("a", &[("pins-0", "1.0.0")]), ("b", &[WANTS])],
        "2 2 2 2 2 2 2 2",
    ),
    // pnpm 12 resolves one project after another, so the first one that reaches a package
    // decides. The others take the shortest way to it, then the first project.
    (
        "a project reaches it below its parent, and a later one directly",
        &[],
        &[("a", &[("above-0", "1.0.0")]), ("b", &[WANTS])],
        "2 2 2 2 2 0 0 0",
    ),
    (
        "a project has it directly, and a later one below its parent",
        &[],
        &[("a", &[WANTS]), ("b", &[("above-0", "1.0.0")])],
        "2 2 2 2 2 2 2 2",
    ),
    (
        "two projects reach it below two parents",
        &[],
        &[
            ("a", &[("parent-1", "1.0.0")]),
            ("b", &[("parent-0", "1.0.0")]),
        ],
        "1 1 1 1 1 1 1 1",
    ),
    (
        "a project's own range, and another one pins it",
        &[],
        &[("a", &[("util", "1.0.0")]), ("b", &[("util", "^1.0.0")])],
        "0 0 0 0 0 0 0 2",
    ),
    (
        "a project's own range, and a package of another one pins it",
        &[],
        &[("a", &[("pins-0", "1.0.0")]), ("b", &[("util", "^1.0.0")])],
        "2 2 2 2 2 2 2 2",
    ),
    (
        "a project's peer, and another one pins it",
        &[],
        &[
            (".", &[("util", "1.0.0")]),
            ("b", &[("peer:util", "^1.0.0")]),
        ],
        "0 0 0 0 0 0 0 0",
    ),
    (
        "below a project with the peer, and another one pins it",
        &[],
        &[
            (".", &[("util", "1.0.0")]),
            ("b", &[("peer:util", ">=1"), WANTS]),
        ],
        "0 0 0 0 0 0 0 0",
    ),
    (
        "a project's own range beside the peer, and another one pins it",
        &[],
        &[
            (".", &[("util", "1.0.0")]),
            ("b", &[("peer:util", "*"), ("util", "^1.0.0")]),
        ],
        "0 0 0 0 0 0 0 2",
    ),
];

const LOCKED: &[Row] = &[
    (
        "added, the lockfile has a version",
        &[(".", &[("pins-0", "1.0.0")])],
        &[(".", &[("pins-0", "1.0.0"), WANTS])],
        "0/0 0/0 0/0 0/0 0/0 0/0 0/0 0/0",
    ),
    (
        "added, the lockfile has two versions",
        &[(".", &[("pins-0", "1.0.0"), ("pins-1", "1.0.0")])],
        &[(".", &[("pins-0", "1.0.0"), ("pins-1", "1.0.0"), WANTS])],
        "1/1 1/1 1/1 1/1 1/1 1/1 1/1 1/1",
    ),
    (
        "added, the project has the higher one of two",
        &[(".", &[("pins-0", "1.0.0"), ("util", "1.1.0")])],
        &[(".", &[("pins-0", "1.0.0"), ("util", "1.1.0"), WANTS])],
        "1/1 1/1 1/1 1/1 1/1 1/1 1/1 1/1",
    ),
    (
        "added, the project has the lower one of two",
        &[(".", &[("pins-1", "1.0.0"), ("util", "1.0.0")])],
        &[(".", &[("pins-1", "1.0.0"), ("util", "1.0.0"), WANTS])],
        "0/0 0/0 0/0 0/0 0/0 0/0 0/0 0/0",
    ),
    (
        "added with its parent, which pins a lower version than the lockfile has",
        &[(".", &[("pins-1", "1.0.0")])],
        &[(".", &[("pins-1", "1.0.0"), ("parent-0", "1.0.0")])],
        "1/1 1/1 1/1 1/1 0/0 1/1 1/1 0/0",
    ),
    (
        "added with its parent, which pins a higher version than the lockfile has",
        &[(".", &[("pins-0", "1.0.0")])],
        &[(".", &[("pins-0", "1.0.0"), ("parent-1", "1.0.0")])],
        "1/1 0/0 0/1 0/1 1/1 0/0 0/0 1/1",
    ),
    (
        "added to a project beside another that pins it",
        &[("a", &[("util", "1.0.0")]), ("b", &[("other", "1.0.0")])],
        &[
            ("a", &[("util", "1.0.0")]),
            ("b", &[("other", "1.0.0"), WANTS]),
        ],
        "0/0 0/0 0/0 0/0 0/0 0/0 0/0 0/0",
    ),
    (
        "a project's own range, added beside another that pins it",
        &[("a", &[("util", "1.0.0")]), ("b", &[("other", "1.0.0")])],
        &[
            ("a", &[("util", "1.0.0")]),
            ("b", &[("other", "1.0.0"), ("util", "^1.0.0")]),
        ],
        "0/0 0/0 0/0 0/0 0/0 0/0 0/0 0/0",
    ),
    (
        "locked, the project's own goes up",
        &[(".", &[WANTS, ("util", "1.0.0")])],
        &[(".", &[WANTS, ("util", "1.1.0")])],
        "1/1 0/0 1/1 1/1 1/1 1/1 1/0 1/1",
    ),
    (
        "locked, the project's own goes up, and a package stays on the old one",
        &[(".", &[("pins-0", "1.0.0"), ("util", "1.0.0"), WANTS])],
        &[(".", &[("pins-0", "1.0.0"), ("util", "1.2.0"), WANTS])],
        "2/2 0/0 2/2 2/2 2/2 2/2 2/0 2/2",
    ),
    (
        "locked, the project's own goes down",
        &[(".", &[WANTS, ("util", "1.1.0")])],
        &[(".", &[WANTS, ("util", "1.0.0")])],
        "0/0 1/1 1/0 1/0 0/0 1/1 1/1 1/0",
    ),
    (
        "locked, the project's own is gone",
        &[(".", &[WANTS, ("util", "1.0.0")])],
        &[(".", &[WANTS])],
        "0/0 0/0 0/0 0/0 0/0 0/0 0/0 0/0",
    ),
    (
        "a project's own range, wider than before",
        &[("b", &[("pins-1", "1.0.0"), ("util", "1.0.0")])],
        &[(
            "b",
            &[("pins-1", "1.0.0"), ("util", "^1.0.0"), ("other", "1.0.0")],
        )],
        "1/1 1/1 1/1 1/1 1/1 0/1 0/1 0/1",
    ),
    (
        "updated with the project's own",
        &[(".", &[WANTS, ("util", "1.0.0")])],
        &[(".", &[("wants", "1.1.0"), ("util", "1.1.0")])],
        "1/1 0/0 0/1 0/1 1/1 0/0 0/0 1/1",
    ),
    (
        "locked, another project's goes up",
        &[("a", &[("util", "1.0.0")]), ("b", &[WANTS])],
        &[("a", &[("util", "1.1.0")]), ("b", &[WANTS])],
        "1/1 0/0 1/1 1/1 1/1 0/0 0/0 2/1",
    ),
];

const WHOLE_RELEASES: [&str; 8] = [
    "10.34.10", "11.0.0", "11.27.1", "11.29.1", "12.0.0", "12.14.0", "12.15.0", "12.30.1",
];

/// A package that the lockfile has, reached in another way than there, by an install and by
/// `dedupe` in each of [`WHOLE_RELEASES`]. pnpm 12 takes some packages from the lockfile
/// with everything below them, and `wants` keeps its `util` where it is in one of those.
const WHOLE: &[Row] = &[
    (
        "a parent that pins it comes to lead there",
        &[(".", &[("deep", "1.0.0")])],
        &[(".", &[("deep", "1.0.0"), ("parent-0", "1.0.0")])],
        "2/2 2/2 2/2 2/0 2/2 2/2 2/0 2/0",
    ),
    (
        "another project comes to depend on it",
        &[("a", &[("other", "1.0.0")]), ("b", &[("nests", "1.0.0")])],
        &[
            ("a", &[("other", "1.0.0"), WANTS]),
            ("b", &[("nests", "1.0.0"), ("util", "1.0.0")]),
        ],
        "0/0 2/2 2/0 2/0 2/2 2/2 0/0 2/0",
    ),
    (
        "the project comes to pin it",
        &[(".", &[("nests", "1.0.0")])],
        &[(".", &[("nests", "1.0.0"), ("util", "1.0.0")])],
        "0/0 2/2 2/0 0/0 2/2 2/2 2/0 2/0",
    ),
    (
        "the project comes to pin it, and to depend on the package",
        &[(".", &[("deep", "1.0.0")])],
        &[(".", &[("deep", "1.0.0"), WANTS, ("util", "1.0.0")])],
        "0/0 2/2 2/0 2/0 2/2 2/2 2/0 2/0",
    ),
    (
        "the same, right below a package that isn't whole for it",
        &[(".", &[("nests", "1.0.0")])],
        &[(".", &[("nests", "1.0.0"), WANTS, ("util", "1.0.0")])],
        "0/0 2/2 2/0 2/0 2/2 2/2 0/0 0/0",
    ),
    (
        "a parent that pins it comes to a project before that one",
        &[("a", &[("other", "1.0.0")]), ("b", &[("nests", "1.0.0")])],
        &[
            ("a", &[("parent-0", "1.0.0")]),
            ("b", &[("nests", "1.0.0")]),
        ],
        "2/2 2/2 2/2 2/0 2/2 2/2 0/0 0/0",
    ),
    (
        "the same, further down than in the other project",
        &[("a", &[("other", "1.0.0")]), ("b", &[("nests", "1.0.0")])],
        &[("a", &[("upper", "1.0.0")]), ("b", &[("nests", "1.0.0")])],
        "2/2 2/2 2/2 2/2 2/2 2/2 2/0 2/0",
    ),
    (
        "a parent that pins it comes to a project after that one",
        &[("a", &[("nests", "1.0.0")]), ("b", &[("other", "1.0.0")])],
        &[
            ("a", &[("nests", "1.0.0")]),
            ("b", &[("parent-0", "1.0.0")]),
        ],
        "2/2 2/2 2/2 2/2 2/2 2/2 2/2 2/2",
    ),
    (
        "the project's own goes up, far above",
        &[(".", &[("deep", "1.0.0"), ("util", "1.0.0")])],
        &[(".", &[("deep", "1.0.0"), ("util", "1.1.0")])],
        "1/1 0/0 1/1 1/1 0/1 0/0 1/1 1/1",
    ),
    (
        "the project's own goes up, and it has the package twice",
        &[(".", &[("deep", "1.0.0"), WANTS, ("util", "1.0.0")])],
        &[(".", &[("deep", "1.0.0"), WANTS, ("util", "1.1.0")])],
        "1/1 0/0 1/1 1/1 0/1 0/0 1/1 1/1",
    ),
    (
        "the project comes to pin it, and asks for the package in another way",
        &[(".", &[("wants", "^1.0.0")])],
        &[(".", &[("wants", "~1.1.0"), ("util", "1.0.0")])],
        "0/0 2/2 2/0 2/0 2/2 2/2 2/0 2/0",
    ),
    (
        "the project comes to pin it, and asks for the package as before",
        &[(".", &[("wants", "^1.0.0")])],
        &[(".", &[("wants", "^1.0.0"), ("util", "1.0.0")])],
        "0/0 2/2 2/0 0/0 2/2 2/2 2/0 2/0",
    ),
];

const RAISED_RELEASES: [&str; 9] = [
    "10.34.10", "11.27.1", "11.29.1", "12.0.0", "12.14.0", "12.15.0", "12.16.0", "12.16.1",
    "12.30.1",
];

/// The project has a higher `util` than the package at the end of the way, as where the
/// lockfile was changed without a resolve. The minor version that the package gets once
/// something else comes, in each of [`RAISED_RELEASES`]. `themed` has a peer.
const RAISED: &[(&[&str], &str)] = &[
    (&["wants", "util"], "0 0 1 0 0 0 0 0 0"),
    (&["themed", "util"], "0 0 1 0 0 0 0 1 1"),
    (&["themed-parent", "util"], "0 0 1 0 0 0 0 1 1"),
    (&["themed-parent", "themed", "util"], "0 0 1 0 0 0 0 1 1"),
    (&["themed-parent", "wants", "util"], "0 0 1 0 0 0 0 0 0"),
];

const AGAIN_RELEASES: [&str; 7] = [
    "10.34.10", "11.27.1", "11.29.1", "12.7.0", "12.16.0", "12.16.1", "12.30.1",
];

/// A project, and how many packages are above the one that a row is about.
type Place = (&'static str, usize);

/// A package, the places where it is locked, the one where it comes to be, the project that
/// has `util` 1.1.0 itself, and the minor version of the package's `util` in each of
/// [`AGAIN_RELEASES`]: 0 is the locked one, 2 the highest, and nobody measured "-". Without a
/// new place something else comes.
type AgainRow = (
    &'static str,
    &'static [Place],
    Option<Place>,
    &'static str,
    &'static str,
);

/// `themed` has a peer, and so has `themed-nests`, which depends on it.
const AGAIN: &[AgainRow] = &[
    ("wants", &[("b", 0)], Some(("a", 1)), "", "0 0 0 0 0 0 0"),
    ("wants", &[("b", 1)], Some(("a", 1)), "", "2 2 0 2 2 2 2"),
    ("wants", &[("b", 1)], Some(("a", 2)), "", "0 0 0 0 0 0 0"),
    ("wants", &[("b", 2)], Some(("a", 1)), "", "2 2 0 2 2 2 2"),
    ("themed", &[("b", 0)], Some(("a", 0)), "", "2 2 0 2 2 2 2"),
    ("themed", &[("b", 0)], Some(("a", 1)), "", "0 0 0 0 0 0 0"),
    ("themed", &[("b", 0)], Some(("a", 3)), "", "0 0 0 0 0 0 0"),
    ("themed", &[("b", 1)], Some(("a", 1)), "", "2 2 0 2 2 2 2"),
    ("themed", &[("b", 1)], Some(("a", 2)), "", "0 0 0 0 0 0 0"),
    ("themed", &[("b", 2)], Some(("a", 1)), "", "2 2 0 2 2 2 2"),
    ("themed", &[("b", 2)], Some(("a", 3)), "", "0 0 0 0 0 0 0"),
    (
        "wants below a peer",
        &[("b", 1)],
        Some(("a", 1)),
        "",
        "2 2 0 2 2 2 2",
    ),
    (
        "wants below a peer",
        &[("b", 1)],
        Some(("a", 2)),
        "",
        "0 0 0 0 0 0 0",
    ),
    // The first project was finished before.
    ("themed", &[("a", 1)], Some(("b", 0)), "", "2 2 0 0 0 0 0"),
    ("themed", &[("a", 2)], Some(("b", 0)), "", "2 2 0 0 0 0 0"),
    // The version of the project that had the package counts.
    ("themed", &[("a", 1)], Some(("b", 2)), "a", "0 0 1 0 0 1 1"),
    ("themed", &[("a", 1)], Some(("b", 2)), "b", "0 0 0 0 0 0 0"),
    ("themed", &[("b", 1)], Some(("a", 2)), "a", "0 0 0 0 0 0 0"),
    ("themed", &[("b", 1)], Some(("a", 2)), "b", "0 0 1 0 0 1 1"),
    (
        "themed-nests",
        &[("b", 1)],
        Some(("a", 2)),
        "a",
        "- - 0 0 - 0 0",
    ),
    (
        "themed-nests",
        &[("b", 1)],
        Some(("a", 2)),
        "b",
        "- - 1 0 - 1 1",
    ),
    // If both had it, that is the first one, or the one that has it higher up if each has
    // another version of its peer.
    ("themed", &[("a", 2), ("b", 1)], None, "a", "0 0 0 0 0 1 1"),
    ("themed", &[("a", 2), ("b", 1)], None, "b", "0 0 1 0 0 0 0"),
    (
        "themed with two peers",
        &[("a", 2), ("b", 1)],
        None,
        "a",
        "0 0 0 0 0 0 0",
    ),
    (
        "themed with two peers",
        &[("a", 2), ("b", 1)],
        None,
        "b",
        "0 0 1 0 0 1 1",
    ),
    (
        "themed with two peers",
        &[("a", 1), ("b", 2)],
        None,
        "a",
        "0 0 1 0 0 1 1",
    ),
    (
        "themed with two peers",
        &[("a", 1), ("b", 2)],
        None,
        "b",
        "0 0 0 0 0 0 0",
    ),
];

/// The project of the first column goes from `util` 1.0.0 to 1.1.0, and something else comes
/// in `b`, which has `util` 1.0.0 at the end of the way. The minor version it has there then,
/// in each of [`RAISED_RELEASES`].
const RAISED_BY_ANOTHER: &[(&str, &[&str], &str)] = &[
    ("a", &["wants", "util"], "1 1 1 0 0 1 1 1 1"),
    ("a", &["nests", "wants", "util"], "1 1 1 0 0 1 1 1 1"),
    ("d", &["wants", "util"], "0 0 0 0 0 1 1 1 1"),
    ("d", &["nests", "wants", "util"], "1 1 1 0 0 1 1 1 1"),
];

const PEER_RELEASES: [&str; 8] = [
    "10.34.10", "11.0.0", "11.27.1", "11.28.0", "11.28.13", "12.0.0", "12.12.0", "12.30.1",
];

/// The minor version of `util` that `hosts` has as its optional peer in each of
/// [`PEER_RELEASES`], after an install, and after a dedupe where that differs. A version
/// that nothing but the lockfile has counts as much as the others, or last, or not at all.
const PEERS: &[Row] = &[
    (
        "the project drops it",
        &[(".", &[("hosts", "1.0.0"), ("util", "1.0.0")])],
        &[(".", &[("hosts", "1.0.0")])],
        "0 - 0 0 0 0 0 -",
    ),
    (
        "the package that had it is gone",
        &[(".", &[("hosts", "1.0.0"), ("pins-0", "1.0.0")])],
        &[(".", &[("hosts", "1.0.0"), ("other", "1.0.0")])],
        "0 - 0 0 0 0 0 -",
    ),
    (
        "the package that has it stays",
        &[(".", &[("hosts", "1.0.0"), ("pins-0", "1.0.0")])],
        &[(
            ".",
            &[("hosts", "1.0.0"), ("pins-0", "1.0.0"), ("other", "1.0.0")],
        )],
        "0 0 0 0 0 0 0 0",
    ),
    (
        "the project drops it, and a package has a lower one",
        &[(
            ".",
            &[("hosts", "1.0.0"), ("pins-0", "1.0.0"), ("util", "1.1.0")],
        )],
        &[(".", &[("hosts", "1.0.0"), ("pins-0", "1.0.0")])],
        "1 0 1 1 0 1 0 0",
    ),
    (
        "the project drops it, and another has a lower one",
        &[
            ("a", &[("hosts", "1.0.0"), ("util", "1.1.0")]),
            ("b", &[("util", "1.0.0")]),
        ],
        &[("a", &[("hosts", "1.0.0")]), ("b", &[("util", "1.0.0")])],
        "1 0 1 1 0 1 0 0",
    ),
    (
        "the project drops it, and the package with the peer is updated",
        &[(".", &[("hosts", "1.0.0"), ("util", "1.0.0")])],
        &[(".", &[("hosts", "1.1.0")])],
        "0 - 0 0 0 0 0 -",
    ),
    (
        "a package with a higher one is added",
        &[(".", &[("hosts", "1.0.0"), ("pins-0", "1.0.0")])],
        &[(
            ".",
            &[("hosts", "1.0.0"), ("pins-0", "1.0.0"), ("pins-1", "1.0.0")],
        )],
        "1 1 0/1 0/1 0/1 0 0 0",
    ),
    (
        "a package with a lower one is added",
        &[(".", &[("hosts", "1.0.0"), ("pins-1", "1.0.0")])],
        &[(
            ".",
            &[("hosts", "1.0.0"), ("pins-0", "1.0.0"), ("pins-1", "1.0.0")],
        )],
        "1 1 1 1 1 1 1 1",
    ),
];

const PROJECT_RELEASES: [&str; 7] = [
    "10.34.10", "11.5.2", "11.29.1", "12.0.0", "12.12.0", "12.24.0", "12.30.1",
];

const PINS: &[(&str, &str)] = &[("pins-0", "1.0.0"), ("pins-1", "1.0.0")];
const MORE_PINS: &[(&str, &str)] = &[PINS[0], PINS[1], ("pins-2", "1.0.0")];

/// What the projects `a` and `b` have as the optional peer of `hosts`, by an install and by
/// `dedupe` in each of [`PROJECT_RELEASES`]. They had `util` 1.0.0 and 1.1.0 themselves,
/// and `c` has packages that pin them.
const PROJECT_PEERS: &[(&str, Projects, &str)] = &[
    (
        "both drop it",
        &[
            ("a", &[("hosts", "1.0.0")]),
            ("b", &[("hosts", "1.0.0")]),
            ("c", PINS),
        ],
        "11/11 01/11 01/11 01/01 01/01 01/01 01/01",
    ),
    (
        "both drop it, and one version is gone",
        &[
            ("a", &[("hosts", "1.0.0")]),
            ("b", &[("hosts", "1.0.0")]),
            ("c", &[("pins-0", "1.0.0")]),
        ],
        "11/11 01/11 00/00 01/01 00/00 00/00 00/00",
    ),
    (
        "both drop it, and there is a higher one",
        &[
            ("a", &[("hosts", "1.0.0")]),
            ("b", &[("hosts", "1.0.0")]),
            ("c", MORE_PINS),
        ],
        "22/22 01/22 01/22 01/01 01/01 01/01 01/01",
    ),
    (
        "the same, and one asks for the package in another way",
        &[
            ("a", &[("hosts", "~1.0.0")]),
            ("b", &[("hosts", "1.0.0")]),
            ("c", MORE_PINS),
        ],
        "22/22 21/22 21/22 01/01 01/01 01/21 01/21",
    ),
    (
        "the same, and one updates the package",
        &[
            ("a", &[("hosts", "1.1.0")]),
            ("b", &[("hosts", "1.0.0")]),
            ("c", MORE_PINS),
        ],
        "22/22 21/22 21/22 01/01 01/01 21/21 21/21",
    ),
];

const REQUIRED_RELEASES: [&str; 10] = [
    "10.34.10", "11.5.0", "11.5.2", "11.28.5", "11.29.1", "12.0.0", "12.10.0", "12.20.0",
    "12.21.0", "12.30.1",
];

/// What the project `b` installs, first and then, and the minor version of `util` that the
/// required peer of `needs` gets in the project `a`, which has none itself, by an install and
/// by `dedupe` in each of [`REQUIRED_RELEASES`]: once where `util` depends on nothing, once
/// where it does.
type RequiredRow = (&'static str, Pins, Pins, [&'static str; 2]);
type Pins = &'static [(&'static str, &'static str)];

const REQUIRED: &[RequiredRow] = &[
    (
        "a higher one is added",
        &[("pins-1", "1.0.0")],
        &[("pins-1", "1.0.0"), ("pins-2", "1.0.0")],
        [
            "2/2 2/2 1/2 1/2 1/2 2/2 2/2 2/2 1/2 1/2",
            "2/2 2/2 1/2 1/2 2/2 2/2 2/2 2/2 2/2 2/2",
        ],
    ),
    (
        "a higher one replaces it",
        &[("pins-1", "1.0.0")],
        &[("pins-2", "1.0.0")],
        ["2/2 2/2 2/2 2/2 2/2 2/2 2/2 2/2 2/2 2/2"; 2],
    ),
    (
        "a lower one replaces it",
        &[("pins-2", "1.0.0")],
        &[("pins-1", "1.0.0")],
        ["2/2 2/2 2/2 1/1 1/1 2/2 1/1 1/1 1/1 1/1"; 2],
    ),
    (
        "a lower one stays",
        &[("pins-1", "1.0.0"), ("pins-2", "1.0.0")],
        // Up to 11.28.11 and 12.19, pnpm takes this out of the lockfile without a resolve.
        &[("pins-1", "1.0.0")],
        ["2/2 2/2 2/2 1/1 1/1 2/2 1/1 1/1 1/1 1/1"; 2],
    ),
    (
        "a lower one stays and is asked for again",
        &[("pins-1", "1.0.0"), ("pins-2", "1.0.0")],
        &[("pins-1", "1.0.0"), ("pins-1x", "1.0.0")],
        ["2/2 2/2 2/2 1/1 1/1 2/2 1/1 1/1 1/1 1/1"; 2],
    ),
    (
        "a package has a lower one of its own",
        &[("brings", "1.0.0"), ("pins-1", "1.0.0")],
        // As above.
        &[("brings", "1.0.0")],
        ["1/1 1/1 1/1 0/0 0/0 1/1 0/0 0/0 0/0 0/0"; 2],
    ),
];

/// What `a` and `b` install, one install after another, where the workspace root asks for
/// `util ^1.0.0` and has the given version, and the minor version that the required peer of
/// `needs` has in `a` in the end, in each of [`RELEASES`].
type BesideTheRoot = (
    &'static str,
    &'static str,
    &'static [(Pins, Pins)],
    &'static str,
);

const HIGHER: Pins = &[("util", "1.2.0")];
const NEEDS: Pins = &[("needs", "1.0.0")];

const BESIDE_THE_ROOT: &[BesideTheRoot] = &[
    (
        "a project has a higher one",
        "1.1.0",
        &[(&[], HIGHER), (NEEDS, HIGHER)],
        "2 2 2 2 2 2 2 2",
    ),
    (
        "a project gets a higher one with it",
        "1.1.0",
        &[(NEEDS, HIGHER)],
        "2 1 1 1 2 1 1 1",
    ),
    (
        "a project gets a higher one after it",
        "1.1.0",
        &[(NEEDS, &[]), (NEEDS, HIGHER)],
        "2 1 1 1 1 1 1 1",
    ),
    (
        "something else comes after that",
        "1.1.0",
        &[
            (NEEDS, &[]),
            (NEEDS, HIGHER),
            (NEEDS, &[HIGHER[0], ("other", "1.0.0")]),
        ],
        "2 2 1 1 1 2 2 1",
    ),
    (
        "it has a higher one, and a package brings yet another",
        "1.0.0",
        &[(&[], &[PINS[1]]), (NEEDS, &[PINS[1]]), (NEEDS, MORE_PINS)],
        "1 1 1 1 1 1 1 1",
    ),
    (
        "another package that misses it comes after that",
        "1.0.0",
        &[
            (&[], &[PINS[1]]),
            (NEEDS, &[PINS[1]]),
            (NEEDS, MORE_PINS),
            (&[NEEDS[0], ("needs-2", "1.0.0")], MORE_PINS),
        ],
        "2 2 1 1 2 2 2 1",
    ),
    (
        "it has a higher one, which goes",
        "1.0.0",
        &[(&[], &[PINS[1]]), (NEEDS, &[PINS[1]]), (NEEDS, &[])],
        "1 1 1 1 1 1 1 1",
    ),
];

const PINNED_RELEASES: [&str; 7] = [
    "10.34.10", "11.5.2", "11.28.6", "11.29.1", "12.20.0", "12.21.0", "12.30.1",
];

const NESTED_RELEASES: [&str; 6] = [
    "10.34.10", "11.29.1", "12.0.0", "12.7.0", "12.12.0", "12.30.1",
];

/// The same for the optional peers `util` and `needs` of `forms`, which both come from `b`:
/// `util`, then the one of `needs`, by an install and by `dedupe` in each of
/// [`NESTED_RELEASES`]. The second is missed only once `needs` is there, so it is the one
/// that `forms` had. Without `util` among the peers of `forms`, it is the highest.
const NESTED: &[(&str, Pins, &str)] = &[
    (
        "a higher one is added",
        &[("pins-1", "1.0.0"), ("pins-2", "1.0.0")],
        "22/22 11/22 11/11 11/11 11/11 11/11",
    ),
    (
        "a higher one replaces it",
        &[("pins-2", "1.0.0")],
        "22/22 22/22 11/11 11/11 22/22 22/22",
    ),
];

const CHANGED_RELEASES: [&str; 6] = [
    "11.27.1", "11.28.0", "11.29.1", "12.0.0", "12.7.0", "12.30.1",
];

/// What the projects are configured with when the lockfile is written, and now.
struct Changed {
    name: &'static str,
    /// What the project depends on beside `util` and `wants`.
    also: &'static [(&'static str, &'static str)],
    overrides: [&'static [(&'static str, &'static str)]; 2],
    /// The entry of the default catalog.
    leaf: [&'static str; 2],
    reads: LockedReads,
    expected: &'static str,
}

const UNCHANGED: Changed = Changed {
    name: "nothing changes",
    also: &[],
    overrides: [&[], &[]],
    leaf: ["1.0.0", "1.0.0"],
    reads: LockedReads::None,
    expected: "0 1 1 0 0 0",
};

const KEPT_BELOW: &[(&str, &str)] = &[("wants>util", "~1.0.0")];
const RANGE: &[(&str, &str)] = &[("util", "^1.0.0")];
const RANGE_BELOW: &[(&str, &str)] = &[("wants>util", "^1.0.0")];

/// The version that `wants` gets where the lockfile has 1.0.0 for it and 1.1.0 for the
/// project itself, in each of [`CHANGED_RELEASES`]. pnpm leaves such a state when it only
/// edits the lockfile. `-` is where it would do that again.
const BESIDE_A_HIGHER_ONE: &[Changed] = &[
    UNCHANGED,
    Changed {
        name: "an override for one package goes",
        overrides: [&[("nests>util", "1.0.0")], &[]],
        expected: "0 1 1 1 1 1",
        ..UNCHANGED
    },
    Changed {
        name: "an override comes that the lockfile can take",
        also: &[("leaf", "^1.0.0")],
        overrides: [&[], &[("leaf", "1.0.0")]],
        ..UNCHANGED
    },
    Changed {
        name: "an override comes that a pattern in its name keeps out of the lockfile",
        also: &[("leaf", "^1.0.0")],
        overrides: [&[], &[("le*", "1.0.0")]],
        expected: "0 1 1 1 1 1",
        ..UNCHANGED
    },
    Changed {
        name: "an override comes that a pattern in its parent keeps out",
        also: &[("leaf", "^1.0.0")],
        overrides: [&[], &[("else*>leaf", "1.0.0")]],
        expected: "0 1 1 1 1 1",
        ..UNCHANGED
    },
    Changed {
        name: "an override comes that its section keeps out",
        also: &[("leaf", "^1.0.0")],
        overrides: [&[], &[("leaf:prod", "1.0.0")]],
        expected: "0 1 1 1 1 1",
        ..UNCHANGED
    },
    Changed {
        name: "a catalog goes to a version that another package has",
        also: &[("leaf", "catalog:"), ("has-leaf", "1.0.0")],
        leaf: ["1.0.0", "1.1.0"],
        expected: "0 1 1 1 1 1",
        ..UNCHANGED
    },
    Changed {
        name: "a catalog goes to a version that nothing has",
        also: &[("leaf", "catalog:")],
        leaf: ["1.0.0", "1.1.0"],
        expected: "0 - - 0 0 0",
        ..UNCHANGED
    },
    Changed {
        name: "a hook or an extension reaches the manifests",
        reads: LockedReads::All,
        expected: "0 1 1 1 1 1",
        ..UNCHANGED
    },
    Changed {
        name: "an override gives a range",
        overrides: [&[], RANGE],
        expected: "1 1 1 1 1 1",
        ..UNCHANGED
    },
    Changed {
        name: "an override gives this package a range",
        overrides: [&[], RANGE_BELOW],
        expected: "0 1 1 1 1 1",
        ..UNCHANGED
    },
    Changed {
        name: "an override gives another package a range",
        overrides: [&[], &[("elsewhere>util", "^1.0.0")]],
        ..UNCHANGED
    },
    Changed {
        name: "an override gives a range as before",
        overrides: [RANGE_BELOW, RANGE_BELOW],
        ..UNCHANGED
    },
    Changed {
        name: "it does, and a hook or an extension reaches the manifests",
        overrides: [RANGE_BELOW, RANGE_BELOW],
        reads: LockedReads::All,
        expected: "0 1 1 1 1 1",
        ..UNCHANGED
    },
    Changed {
        name: "an override keeps it below the project's",
        overrides: [KEPT_BELOW, KEPT_BELOW],
        expected: "0 0 0 0 0 0",
        ..UNCHANGED
    },
    Changed {
        name: "and a hook or an extension reaches the manifests",
        overrides: [KEPT_BELOW, KEPT_BELOW],
        reads: LockedReads::All,
        expected: "0 0 0 0 0 0",
        ..UNCHANGED
    },
];

/// The same in each of [`RELEASES`] where the lockfile has 1.0.0 alone, for a dedupe too.
const ALONE: &[Changed] = &[
    Changed {
        name: "the override that gave it goes",
        overrides: [&[("util", "1.0.0")], &[]],
        expected: "0 0 0 2 2 0 2 2",
        ..UNCHANGED
    },
    Changed {
        name: "the override that gave it to this package goes",
        overrides: [&[("wants>util", "1.0.0")], &[]],
        expected: "0 0 0 0 0 0 0 0",
        ..UNCHANGED
    },
    Changed {
        name: "a hook or an extension reaches the manifests",
        overrides: [&[("wants>util", "1.0.0")], &[]],
        reads: LockedReads::All,
        expected: "0 0 0 0 0 0 0 0",
        ..UNCHANGED
    },
];

fn registry() -> Vec<(String, Packument)> {
    let one = |name: &str, deps: &[(&str, &str)]| pkg(name, "1.0.0", &[], deps);
    let mut wants = make_packument("wants", &["1.0.0", "1.1.0"], "1.1.0");
    for meta in wants.versions.values_mut() {
        meta.dependencies.insert("util".into(), "^1.0.0".into());
    }
    let util = make_packument("util", &["1.0.0", "1.1.0", "1.2.0"], "1.2.0");
    let mut hosts = make_packument("hosts", &["1.0.0", "1.1.0"], "1.1.0");
    for meta in hosts.versions.values_mut() {
        let peers = &mut meta.peer_dependencies;
        peers.insert("util".into(), "^1.0.0".into());
        let optional = aube_registry::PeerDepMeta { optional: true };
        meta.peer_dependencies_meta.insert("util".into(), optional);
    }
    vec![
        ("hosts".to_string(), hosts),
        ("util".to_string(), util),
        ("wants".to_string(), wants),
        one("nests", &[WANTS]),
        one("deep", &[("nests", "1.0.0")]),
        one("upper", &[("lower", "1.0.0")]),
        one("lower", &[("parent-0", "1.0.0")]),
        one("pins-0", &[("util", "1.0.0")]),
        one("pins-1", &[("util", "1.1.0")]),
        one("pins-2", &[("util", "1.2.0")]),
        one("pins-1x", &[("util", "~1.1.0")]),
        one("zero", &[("util", "1.0.0")]),
        one("cousins", &[("pins-0", "1.0.0"), WANTS]),
        one("parent-0", &[("util", "1.0.0"), WANTS]),
        one("parent-1", &[("util", "1.1.0"), WANTS]),
        one("above-0", &[("util", "1.0.0"), ("nests", "1.0.0")]),
        one("other", &[]),
        one("has-leaf", &[("leaf", "1.1.0")]),
        (
            "leaf".to_string(),
            make_packument("leaf", &["1.0.0", "1.1.0"], "1.1.0"),
        ),
        (
            "needs".to_string(),
            required_peer("needs", "util", "^1.0.0"),
        ),
        (
            "needs-2".to_string(),
            required_peer("needs-2", "util", "^1.0.0"),
        ),
        pkg("hosts-2", "1.0.0", &[("util", "^1.0.0")], &[]),
        one("nests-needs", &[("needs", "1.0.0")]),
        one("brings", &[("util", "1.0.0"), ("needs", "1.0.0")]),
        pkg("forms", "1.0.0", &[("util", "^1.0.0"), ("needs", "*")], &[]),
        pkg("forms-needs", "1.0.0", &[("needs", "*")], &[]),
        pkg("themed", "1.0.0", &[("other", "*")], &[("util", "^1.0.0")]),
        one(
            "themed-parent",
            &[("themed", "1.0.0"), ("util", "^1.0.0"), WANTS],
        ),
    ]
}

/// [`registry`], where `util` can depend on another package.
fn registry_where_util(depends: bool) -> Vec<(String, Packument)> {
    let mut packuments = registry();
    let util = packuments.iter_mut().find(|(name, _)| name == "util");
    for meta in util.unwrap().1.versions.values_mut() {
        let deps = [("other".to_string(), "1.0.0".to_string())];
        meta.dependencies
            .extend(deps.into_iter().filter(|_| depends));
    }
    packuments
}

/// The resolver of a project with this `pnpm`, for an install or a dedupe.
pub(super) fn resolver_of(
    pnpm: &str,
    dedupe: bool,
    registry: impl IntoIterator<Item = (String, Packument)>,
) -> Resolver {
    let context = EngineContext {
        declared_pnpm: aube_semver::Range::parse(pnpm),
        ..EngineContext::default()
    };
    let hoisting = match context.pnpm_reaches((11, 0, 0)) {
        true if context.pnpm_reaches((11, 18, 0)) => PeerHoisting::Pnpm11,
        true => PeerHoisting::EarlyPnpm11,
        false => PeerHoisting::Pnpm10,
    };
    let weights: VersionWeights = context.version_weights(dedupe);
    resolver(registry)
        .with_peer_hoisting(hoisting)
        .with_version_weights(Some(weights))
}

pub(super) async fn resolve(
    resolver: Resolver,
    projects: &[(&str, Vec<(&str, &str)>)],
    locked: Option<&LockfileGraph>,
) -> LockfileGraph {
    try_resolve(resolver, projects, locked).await.unwrap()
}

pub(super) async fn try_resolve(
    mut resolver: Resolver,
    projects: &[(&str, Vec<(&str, &str)>)],
    locked: Option<&LockfileGraph>,
) -> Result<LockfileGraph, Error> {
    let mut manifests = Vec::new();
    if projects.iter().all(|(path, _)| *path != ".") {
        manifests.push((".".to_string(), manifest(&[])));
    }
    for (path, deps) in projects {
        let (own, peers): (Vec<_>, Vec<_>) = deps
            .iter()
            .partition(|(name, _)| !name.starts_with("peer:"));
        let mut project = manifest(&own);
        for (name, range) in peers {
            let name = name.trim_start_matches("peer:");
            project.peer_dependencies.insert(name.into(), range.into());
        }
        manifests.push((path.to_string(), project));
    }
    let locked = locked.cloned().map(as_pnpm_locks);
    resolver
        .resolve_workspace(
            &manifests,
            locked.as_ref(),
            &aube_workspace::Members::default(),
        )
        .await
}

async fn install(
    pnpm: &str,
    projects: &[(&str, Vec<(&str, &str)>)],
    locked: Option<&LockfileGraph>,
) -> LockfileGraph {
    resolve(resolver_of(pnpm, false, registry()), projects, locked).await
}

/// What `aube dedupe` starts from: the lockfile gives versions, and no edges.
pub(super) fn lockfile_gives_versions(resolver: Resolver, locked: &LockfileGraph) -> Resolver {
    resolver
        .with_preferred_versions(locked)
        .with_recorded_lockfile(Arc::new(locked.clone()))
}

async fn dedupe(
    pnpm: &str,
    projects: &[(&str, Vec<(&str, &str)>)],
    locked: &LockfileGraph,
) -> LockfileGraph {
    let resolver = lockfile_gives_versions(resolver_of(pnpm, true, registry()), locked);
    resolve(resolver, projects, None).await
}

pub(super) fn owned(projects: Projects) -> Vec<(&'static str, Vec<(&'static str, &'static str)>)> {
    let projects = projects.iter();
    projects
        .map(|(path, deps)| (*path, deps.to_vec()))
        .collect()
}

/// The version of `util` that each project and package got.
fn utils(graph: &LockfileGraph) -> BTreeMap<String, String> {
    let projects = graph.importers.iter().flat_map(|(path, deps)| {
        let own = deps.iter().filter(|dep| dep.name == "util");
        own.map(move |dep| (path.clone(), graph.packages[&dep.dep_path].version.clone()))
    });
    let packages = graph.packages.values().filter_map(|pkg| {
        let version = pkg.dependencies.get("util")?;
        Some((pkg.name.clone(), version.clone()))
    });
    projects.chain(packages).collect()
}

/// The minor version of `util` that the row is about.
fn taken(graph: &LockfileGraph) -> String {
    let utils = utils(graph);
    let version = utils.get("wants").unwrap_or_else(|| &utils["b"]);
    version.split('.').nth(1).unwrap().to_string()
}

/// The minor version of the package at the end of `way`, which starts at a dependency of
/// `project`.
fn minor_at(graph: &LockfileGraph, project: &str, way: &[&str]) -> String {
    let mut deps = graph.importers[project].iter();
    let first = deps.find(|dep| dep.name == way[0]).unwrap();
    let mut pkg = &graph.packages[&first.dep_path];
    for name in &way[1..] {
        let edge = &pkg.dependencies[*name];
        pkg = &graph.packages[&graph.edge_target(name, edge).unwrap()];
    }
    pkg.version.split('.').nth(1).unwrap().to_string()
}

#[tokio::test]
async fn a_range_takes_the_version_that_the_projects_pnpm_gives_it() {
    for (name, _, projects, expected) in FRESH {
        let mut got = Vec::new();
        for pnpm in RELEASES {
            got.push(taken(&install(pnpm, &owned(projects), None).await));
        }
        assert_eq!(got.join(" "), *expected, "{name}, for {RELEASES:?}");
    }
    for (releases, rows) in [(RELEASES, LOCKED), (WHOLE_RELEASES, WHOLE)] {
        for (name, before, after, expected) in rows {
            let mut got = Vec::new();
            for pnpm in releases {
                let locked = install(pnpm, &owned(before), None).await;
                let installed = install(pnpm, &owned(after), Some(&locked)).await;
                let deduped = dedupe(pnpm, &owned(after), &locked).await;
                got.push(format!("{}/{}", taken(&installed), taken(&deduped)));
            }
            assert_eq!(got.join(" "), *expected, "{name}, for {releases:?}");
        }
    }
}

/// Two versions that the lockfile has weigh the same. The one tagged `latest` comes first, then
/// one that isn't deprecated, for which the older releases don't look, then the highest.
#[tokio::test]
async fn among_versions_of_the_same_weight_the_tag_and_the_deprecated_ones_count() {
    let highest = "1 1 1 1 1 1 1 1";
    let lowest = "0 0 0 0 0 0 0 0";
    for (latest, deprecated, expected) in [
        ("1.2.0", None, highest),
        ("1.0.0", None, lowest),
        ("1.2.0", Some("1.1.0"), "1 1 1 0 0 1 0 0"),
        ("1.0.0", Some("1.0.0"), "0 0 0 1 1 0 1 1"),
    ] {
        let registry = || {
            let mut packuments = registry();
            let util = packuments.iter_mut().find(|(name, _)| name == "util");
            let util = &mut util.unwrap().1;
            util.dist_tags.insert("latest".into(), latest.into());
            if let Some(meta) = deprecated.and_then(|it| util.versions.get_mut(it)) {
                meta.deprecated = Some("use another".into());
            }
            packuments
        };
        let pins = vec![("pins-0", "1.0.0"), ("pins-1", "1.0.0")];
        let before = [("a", pins.clone())];
        let after = [("a", [pins, vec![WANTS]].concat())];
        let (mut installed, mut deduped) = (Vec::new(), Vec::new());
        for pnpm in RELEASES {
            let locked = resolve(resolver_of(pnpm, false, registry()), &before, None).await;
            let install = resolver_of(pnpm, false, registry());
            installed.push(taken(&resolve(install, &after, Some(&locked)).await));
            let dedupe = lockfile_gives_versions(resolver_of(pnpm, true, registry()), &locked);
            deduped.push(taken(&resolve(dedupe, &after, None).await));
        }
        for got in [installed, deduped] {
            assert_eq!(
                got.join(" "),
                expected,
                "{latest}, {deprecated:?}, {RELEASES:?}"
            );
        }
    }
}

/// A version that the lockfile holds is only the first choice of a dedupe, and of an install
/// that reads the manifests again. The limit for new versions and the trust policy hold for
/// it, and where they refuse it, the range takes another one. So it does for one that is
/// gone from the registry. Under a limit that isn't strict an install keeps it, and a dedupe
/// where every other version is new, too.
#[tokio::test]
async fn a_locked_version_that_a_policy_refuses_gives_way_to_another_in_range() {
    // 1.2.0 is new, and the first of its line without evidence.
    let registry = |policy: &str| {
        let mut packuments = registry();
        let util = packuments.iter_mut().find(|(name, _)| name == "util");
        let util = &mut util.unwrap().1;
        for (version, meta) in &mut util.versions {
            let is_refused = version == "1.2.0";
            let year = match is_refused || policy.starts_with("all new") {
                true => "2999",
                false => "2020",
            };
            let time = format!("{year}-01-01T00:00:00.000Z");
            util.time.insert(version.clone(), time);
            if !is_refused {
                meta.npm_user.get_or_insert_default().approver =
                    Some(serde_json::json!({ "name": "release-manager" }));
            }
        }
        if policy == "gone" {
            util.versions.remove("1.2.0");
            util.dist_tags.insert("latest".into(), "1.1.0".into());
        }
        for (name, packument) in &mut packuments {
            for version in packument.versions.keys().filter(|_| name != "util") {
                let time = "2020-01-01T00:00:00.000Z".to_string();
                packument.time.insert(version.clone(), time);
            }
        }
        packuments.retain(|(name, _)| name != "util" || policy != "unread, limit");
        packuments
    };
    let resolver = |pnpm, dedupe, policy: &str| {
        let limit = |strict| MinimumReleaseAge {
            limit: AgeLimit::Minutes(1440),
            strict,
            ..Default::default()
        };
        let policies = DependencyPolicy {
            trust_check: (policy == "trust").then(TrustCheck::default),
            ..Default::default()
        };
        let limit = policy
            .ends_with("limit")
            .then(|| limit(policy == "strict limit"));
        resolver_of(pnpm, dedupe, registry(policy))
            .with_minimum_release_age(limit)
            .with_dependency_policy(policies)
    };
    let own = ("util", "^1.0.0");
    let ways = [
        (vec![WANTS], vec!["wants", "util"]),
        (vec![WANTS, own], vec!["wants", "util"]),
        (vec![own], vec!["util"]),
        (vec![("needs", "1.0.0")], vec!["needs", "util"]),
        (vec![("hosts", "1.0.0"), WANTS], vec!["hosts", "util"]),
    ];
    let releases = [
        "10.34.10", "11.5.2", "11.28.6", "11.29.1", "12.0.0", "12.30.1",
    ];
    for (policy, expected) in [
        ("strict limit", "1/1"),
        ("limit", "2/1"),
        ("all new, limit", "2/2"),
        ("trust", "1/1"),
        ("gone", "1/1"),
    ] {
        // Some releases keep an optional peer's version where nothing refuses it.
        let is_strict = !policy.ends_with("limit") || policy == "strict limit";
        for (project, way) in ways
            .iter()
            .filter(|(_, way)| is_strict || way[0] != "hosts")
        {
            for pnpm in releases {
                let projects = [("a", project.clone())];
                let locked = resolve(resolver(pnpm, false, ""), &projects, None).await;
                assert_eq!(minor_at(&locked, "a", way), "2", "{way:?}, {pnpm}");
                let installed = resolver(pnpm, false, policy).with_locked_reads(LockedReads::All);
                let installed = resolve(installed, &projects, Some(&locked)).await;
                let deduped = lockfile_gives_versions(resolver(pnpm, true, policy), &locked);
                let deduped = resolve(deduped, &projects, None).await;
                let got = [installed, deduped].map(|graph| minor_at(&graph, "a", way));
                assert_eq!(got.join("/"), expected, "{policy}, {way:?}, {pnpm}");
            }
        }
    }
    // Not even where the project itself keeps it.
    let own = [("a", vec![("util", "1.2.0"), WANTS])];
    for pnpm in releases {
        let locked = resolve(resolver(pnpm, false, ""), &own, None).await;
        let deduped = lockfile_gives_versions(resolver(pnpm, true, "limit"), &locked);
        let deduped = resolve(deduped, &own, None).await;
        let ways = [&["util"][..], &["wants", "util"]].map(|way| minor_at(&deduped, "a", way));
        assert_eq!(ways, ["2", "1"], "{pnpm}");
    }
    // One that the tree has under another name is there, however new it is.
    let aliased = [
        ("a", vec![("needs", "1.0.0")]),
        ("b", vec![("old", "npm:util@1.2.0")]),
    ];
    for pnpm in releases {
        let fresh = resolve(resolver(pnpm, false, "limit"), &aliased, None).await;
        let deduped = lockfile_gives_versions(resolver(pnpm, true, "limit"), &fresh);
        let deduped = resolve(deduped, &aliased, None).await;
        let got = [fresh, deduped].map(|graph| minor_at(&graph, "a", &["needs", "util"]));
        assert_eq!(got, ["2", "2"], "{pnpm}");
    }
    // An install takes what the lockfile has, however new it is, and reads nothing about it.
    for pnpm in releases {
        let locked = resolve(resolver(pnpm, false, ""), &own, None).await;
        let installed = resolver(pnpm, false, "unread, limit");
        let installed = resolve(installed, &[("a", vec![("needs", "1.0.0")])], Some(&locked)).await;
        let got = minor_at(&installed, "a", &["needs", "util"]);
        assert_eq!(got, "2", "{pnpm}");
    }
    // In these releases a missing peer goes to the lockfile's version if that is higher than
    // what the tree has.
    let projects = [("a", vec![("needs", "1.0.0"), ("pins-0", "1.0.0")])];
    for pnpm in ["10.34.10", "11.5.2", "12.0.0"] {
        let locked = resolve(resolver(pnpm, false, ""), &own, None).await;
        for (policy, expected) in [
            ("", "2"),
            ("strict limit", "1"),
            ("trust", "1"),
            ("gone", "1"),
        ] {
            let installed = resolver(pnpm, false, policy).with_locked_reads(LockedReads::All);
            let installed = resolve(installed, &projects, Some(&locked)).await;
            let got = minor_at(&installed, "a", &["needs", "util"]);
            assert_eq!(got, expected, "{policy}, {pnpm}");
        }
    }
    // Where the locked version is refused, the one of a package above counts.
    for pnpm in releases {
        let locked = resolve(resolver(pnpm, false, ""), &[("a", vec![WANTS])], None).await;
        let deduped = lockfile_gives_versions(resolver(pnpm, true, "strict limit"), &locked);
        let projects = [("a", vec![("parent-0", "1.0.0")])];
        let deduped = resolve(deduped, &projects, None).await;
        let got = minor_at(&deduped, "a", &["parent-0", "wants", "util"]);
        assert_eq!(got, "0", "{pnpm}");
    }
}

/// A package is looked at once, whatever leads to its version. `wants` comes to the one that
/// `pins-2` has, and what goes for its own dependency alone still holds.
#[tokio::test]
async fn a_version_that_another_package_has_is_not_right_for_every_dependency() {
    let projects = [("a", vec![("pins-2", "1.0.0"), WANTS])];
    let change = |change: &dyn Fn(&str, &mut VersionMetadata)| {
        let mut packuments = registry();
        for (name, packument) in &mut packuments {
            for (version, meta) in &mut packument.versions {
                // Each one is a year newer than the one below it.
                let time = format!("202{}-01-01T00:00:00.000Z", &version[2..3]);
                packument.time.insert(version.clone(), time);
                change(name, meta);
            }
        }
        packuments
    };
    let edges = |graph: &LockfileGraph| {
        ["pins-2", "wants"].map(|name| {
            let mut packages = graph.packages.values();
            let package = packages.find(|package| package.name == name).unwrap();
            package
                .dependencies
                .get("util")
                .cloned()
                .unwrap_or_default()
        })
    };
    for pnpm in RELEASES {
        let fresh =
            async |registry| resolve(resolver_of(pnpm, false, registry), &projects, None).await;
        assert_eq!(edges(&fresh(registry()).await), ["1.2.0"; 2], "{pnpm}");

        // An optional dependency is left out where its package is for another system.
        let elsewhere = change(&|name, meta| match name {
            "util" => meta.os = vec!["aix".to_string()].into(),
            "wants" => meta.optional_dependencies = std::mem::take(&mut meta.dependencies),
            _ => {}
        });
        assert_eq!(edges(&fresh(elsewhere).await), ["1.2.0", ""], "{pnpm}");

        // A project of the workspace that is newer than what the registry has comes first.
        let util = PackageJson {
            name: Some("util".into()),
            version: Some("1.3.0".into()),
            ..PackageJson::default()
        };
        let manifests = [
            (".".to_string(), manifest(&projects[0].1)),
            ("util".to_string(), util),
        ];
        let deep = resolver_of(pnpm, false, registry())
            .with_plain_ranges(aube_util::pkg::PlainRanges::ProjectsDeep)
            .with_member_pick(aube_util::pkg::MemberPick::Pnpm11)
            .resolve_workspace(
                &manifests,
                None,
                &aube_workspace::Members::new(&manifests, "."),
            )
            .await
            .unwrap();
        let [pinned, own] = edges(&deep);
        assert_eq!(pinned, "1.2.0", "{pnpm}");
        assert!(own.starts_with("link+"), "{pnpm}: {own}");

        // A nested override goes for all that is below its package.
        let depends = change(&|name, meta| {
            if name == "util" {
                meta.dependencies.insert("other".into(), "1.0.0".into());
            }
        });
        let below = [("wants>**>other".to_string(), "-".to_string())];
        let below = resolver_of(pnpm, false, depends).with_overrides(below.into_iter().collect());
        let below = resolve(below, &projects, None).await;
        assert_eq!(edges(&below), ["1.2.0"; 2], "{pnpm}");
        assert!(!below.packages.contains_key("other@1.0.0"), "{pnpm}");

        // What the lockfile has can be a version that the policy refuses.
        if pnpm == "10.34.10" {
            continue;
        }
        let refused = change(&|name, meta| {
            if name == "util" && meta.version != "1.2.0" {
                meta.npm_user.get_or_insert_default().approver =
                    Some(serde_json::json!({ "name": "release-manager" }));
            }
        });
        let locked = fresh(registry()).await;
        let update = resolver_of(pnpm, false, refused).with_unlocked(
            "a".into(),
            Arc::new(|_, above| above.iter().any(|(it, _)| it == "wants")),
        );
        let updated = resolve(update, &projects, Some(&locked)).await;
        assert_eq!(edges(&updated), ["1.2.0", "1.1.0"], "{pnpm}");
    }
}

#[tokio::test]
async fn an_optional_peer_stays_at_what_its_project_had() {
    let before: Projects = &[
        ("a", &[("hosts", "1.0.0"), ("util", "1.0.0")]),
        ("b", &[("hosts", "1.0.0"), ("util", "1.1.0")]),
        ("c", PINS),
    ];
    for (name, after, expected) in PROJECT_PEERS {
        let mut got = Vec::new();
        for pnpm in PROJECT_RELEASES {
            let locked = install(pnpm, &owned(before), None).await;
            let installed = install(pnpm, &owned(after), Some(&locked)).await;
            let deduped = dedupe(pnpm, &owned(after), &locked).await;
            let bound = |graph, project| minor_at(graph, project, &["hosts", "util"]);
            let both = |graph| bound(graph, "a") + &bound(graph, "b");
            got.push(format!("{}/{}", both(&installed), both(&deduped)));
        }
        assert_eq!(got.join(" "), *expected, "{name}, for {PROJECT_RELEASES:?}");
    }
}

/// In the project `a` a package has its peer at one version. Then another package misses the
/// peer too, or the same one does at another place, and there is a second version. What
/// the first and then the second have now, where the peer's package has no dependencies and
/// where it has some, for the releases [`PINNED_RELEASES`].
///
/// Two answers of pnpm are not copied. 11.8 to 11.29 lose the place of a provider without
/// dependencies when they hoist that version again, which gives `00` in the first case, and
/// `22` in the fourth in 11.29.1. And 11.5.2 gives what is new the version that the project
/// had.
#[tokio::test]
async fn a_package_goes_on_with_its_peer_beside_one_that_gets_another_version() {
    let way = |way: &'static [&'static str]| way;
    let [hosts, hosts_2] = [way(&["hosts"]), way(&["hosts-2"])];
    let [needs, needs_2] = [way(&["needs"]), way(&["needs-2"])];
    let nested = way(&["nests-needs", "needs"]);
    // What holds the version in `b`, what brings the other one, and what comes of it.
    let lower = ["00 10 10 10 00 10 10", "00 10 10 00 00 00 00"];
    let lower = ("pins-1", ("a", "brings"), lower);
    let higher = ["22 02 02 02 22 02 02", "22 02 02 22 22 22 22"];
    let higher = ("pins-0", ("b", "pins-2"), higher);
    let cases = [
        (hosts, ("a", hosts_2), lower),
        (needs, ("a", needs_2), higher),
        (needs, ("a", nested), higher),
        (nested, ("a", needs), higher),
        (nested, ("b", nested), higher),
    ];
    let one = |name| (name, "1.0.0");
    for (first, second, (holds, brings, expected)) in cases {
        for (depends, expected) in [false, true].into_iter().zip(expected) {
            let mut got = Vec::new();
            for pnpm in PINNED_RELEASES {
                let before = [("a", vec![one(first[0])]), ("b", vec![one(holds)])];
                let mut after = before.clone();
                for (project, name) in [(second.0, second.1[0]), brings] {
                    let project = after.iter_mut().find(|(path, _)| *path == project);
                    project.unwrap().1.push(one(name));
                }
                let mut later = after.clone();
                later[0].1.push(one("other"));

                let resolver = |dedupe| resolver_of(pnpm, dedupe, registry_where_util(depends));
                let taken = |graph: &LockfileGraph| {
                    [("a", first), second]
                        .map(|(project, way)| minor_at(graph, project, &[way, &["util"]].concat()))
                };
                let locked = resolve(resolver(false), &before, None).await;
                let installed = resolve(resolver(false), &after, Some(&locked)).await;
                let again = resolve(resolver(false), &later, Some(&installed)).await;
                let case = format!("{first:?} and {second:?}, {pnpm}");
                assert_eq!(taken(&installed), taken(&again), "{case}, installed again");
                got.push(taken(&installed).concat());

                let deduped = lockfile_gives_versions(resolver(true), &installed);
                let deduped = taken(&resolve(deduped, &after, None).await);
                assert_eq!(deduped[0], deduped[1], "{case}, deduped");
            }
            let case = format!("{first:?} and {second:?}, depends: {depends}");
            assert_eq!(got.join(" "), expected, "{case}, {PINNED_RELEASES:?}");
        }
    }
}

/// `a` has `hosts` with a peer that is no longer the highest. A project that is new to
/// `hosts` gets the highest, and `a` keeps what it has.
#[tokio::test]
async fn a_package_that_is_new_in_a_project_takes_no_other_projects_optional_peer() {
    for (pnpm, expected) in [
        ("10.34.10", "22"),
        ("11.5.2", "02"),
        ("11.28.6", "02"),
        ("11.29.1", "02"),
        ("12.16.0", "02"),
        ("12.30.1", "02"),
    ] {
        let one = |name| (name, "1.0.0");
        let mut projects = [("a", vec![one("hosts")]), ("b", vec![one("pins-0")])];
        let mut locked = install(pnpm, &projects, None).await;
        for name in ["pins-2", "hosts"] {
            projects[1].1.push(one(name));
            locked = install(pnpm, &projects, Some(&locked)).await;
        }
        let taken = ["a", "b"].map(|project| minor_at(&locked, project, &["hosts", "util"]));
        assert_eq!(taken.concat(), expected, "{pnpm}");
    }
}

/// Nor does a package go on with its peer once its project or the workspace root asks for
/// another version.
#[tokio::test]
async fn a_peer_goes_to_another_version_that_is_asked_for() {
    let one = |name| (name, "1.0.0");
    for name in ["hosts", "needs"] {
        for pnpm in ["11.28.6", "11.29.1", "12.21.0", "12.30.1"] {
            let util = |graph: &LockfileGraph| minor_at(graph, "a", &[name, "util"]);
            let before = [("a", vec![one(name)]), ("b", vec![one("pins-1")])];
            let locked = install(pnpm, &before, None).await;
            assert_eq!(util(&locked), "1", "{name}, {pnpm}");
            for asks in [".", "a"] {
                let mut after = [vec![(".", vec![])], before.to_vec()].concat();
                let project = after.iter_mut().find(|(path, _)| *path == asks);
                project.unwrap().1.push(one("util"));
                let installed = install(pnpm, &after, Some(&locked)).await;
                assert_eq!(util(&installed), "0", "{name}, {pnpm}, asked by {asks}");
            }
        }
    }
}

/// Or once the workspace root drops one that was out of the package's range.
#[tokio::test]
async fn a_peer_out_of_range_goes_with_the_root_that_gave_it() {
    let one = |name| (name, "1.0.0");
    let range = ">=1.1.0";
    let packuments = || {
        let mut packuments = registry();
        packuments.push(pkg("hosts-1", "1.0.0", &[("util", range)], &[]));
        let needs = required_peer("needs-1", "util", range);
        packuments.push(("needs-1".to_string(), needs));
        packuments
    };
    for name in ["hosts-1", "needs-1"] {
        for pnpm in ["11.5.2", "11.28.6", "11.29.1", "12.21.0", "12.30.1"] {
            let util = |graph: &LockfileGraph| minor_at(graph, "a", &[name, "util"]);
            let resolver = || resolver_of(pnpm, false, packuments());
            let [a, b] = [("a", vec![one(name)]), ("b", vec![one("pins-0")])];
            let before = [(".", vec![one("util")]), a.clone(), b];
            let locked = resolve(resolver(), &before, None).await;
            assert_eq!(util(&locked), "0", "{name}, {pnpm}");
            let after = [a, ("b", vec![one("pins-0"), one("pins-2")])];
            let installed = resolve(resolver(), &after, Some(&locked)).await;
            assert_eq!(util(&installed), "2", "{name}, {pnpm}");
        }
    }
}

#[tokio::test]
async fn an_optional_peer_takes_what_only_the_lockfile_has_where_pnpm_does() {
    for (name, before, after, expected) in PEERS {
        let mut got = Vec::new();
        for pnpm in PEER_RELEASES {
            let locked = install(pnpm, &owned(before), None).await;
            let installed = install(pnpm, &owned(after), Some(&locked)).await;
            let again = install(pnpm, &owned(after), Some(&installed)).await;
            let deduped = dedupe(pnpm, &owned(after), &locked).await;
            let [installed, again, deduped] = [installed, again, deduped].map(|graph| {
                let utils = utils(&graph);
                let bound = utils.get("hosts");
                bound.map_or("-".to_string(), |it| {
                    it.split('.').nth(1).unwrap().to_string()
                })
            });
            assert_eq!(installed, again, "{name}, installed twice by {pnpm}");
            got.push(match installed == deduped {
                true => installed,
                false => format!("{installed}/{deduped}"),
            });
        }
        assert_eq!(got.join(" "), *expected, "{name}, for {PEER_RELEASES:?}");
    }
}

/// To pnpm, the version of a project that another one links is one of the tree's. A registry
/// copy of the same version then stays, though only the lockfile has it.
#[tokio::test]
async fn an_optional_peer_stays_at_the_version_that_a_linked_project_has() {
    let resolve = async |pnpm: &str, own: &[&str], locked: Option<&LockfileGraph>| {
        let project = |name: &str, version: &str, deps: &[(&str, &str)]| PackageJson {
            name: Some(name.into()),
            version: Some(version.into()),
            ..manifest(deps)
        };
        let own: Vec<_> = own.iter().map(|it| it.rsplit_once('@').unwrap()).collect();
        let user = project("user", "1.0.0", &[("util", "workspace:*")]);
        let manifests = [
            (".".to_string(), manifest(&own)),
            ("user".to_string(), user),
            ("util".to_string(), project("util", "1.1.0", &[])),
        ];
        let members = aube_workspace::Members::new(&manifests, ".");
        let mut resolver = resolver_of(pnpm, false, registry())
            .with_plain_ranges(aube_util::pkg::PlainRanges::Registry);
        let locked = locked.cloned().map(as_pnpm_locks);
        let graph = resolver.resolve_workspace(&manifests, locked.as_ref(), &members);
        let graph = graph.await.unwrap();
        let hosts = graph.packages.values().find(|pkg| pkg.name == "hosts");
        let util = hosts.unwrap().dependencies.get("util").cloned();
        (graph, util.unwrap_or_else(|| "-".to_string()))
    };
    // A release that keeps the peer when `util` leaves the project.
    let (locked, _) = resolve("12.24.0", &["hosts@1.0.0", "util@1.1.0"], None).await;
    let (locked, kept) = resolve("12.24.0", &["hosts@1.0.0"], Some(&locked)).await;
    assert_eq!(kept, "1.1.0");
    for pnpm in [
        "10.34.10", "11.0.0", "11.29.1", "12.0.0", "12.24.0", "12.30.1",
    ] {
        let own = ["hosts@1.0.0", "other@1.0.0"];
        let (_, util) = resolve(pnpm, &own, Some(&locked)).await;
        assert_eq!(util, "1.1.0", "{pnpm}");
    }
}

/// What an alias provides for a peer is another package, and its version says nothing about
/// the one that the peer names.
#[tokio::test]
async fn a_peer_that_an_alias_provides_is_not_looked_for_in_the_registry() {
    let util = make_packument("util", &["1.0.0", "1.1.0"], "1.1.0");
    let alt = make_packument("alt", &["1.1.0"], "1.1.0");
    let (alias, hosts) = (("util", "npm:alt@1.1.0"), ("hosts", "1.0.0"));
    let known = || {
        let others = registry().into_iter().filter(|(name, _)| name != "util");
        others.chain([("alt".to_string(), alt.clone())])
    };
    for pnpm in PEER_RELEASES {
        let locked = resolver_of(pnpm, false, known());
        let locked = resolve(locked, &[(".", vec![alias, hosts])], None).await;
        for after in [vec![alias, hosts, ("other", "1.0.0")], vec![hosts]] {
            for dedupe in [false, true] {
                let (registry, requests, server) =
                    crate::tests::serve(std::slice::from_ref(&util)).await;
                let mut resolver = resolver_of(pnpm, dedupe, known());
                resolver.client = Arc::new(aube_registry::client::RegistryClient::new(&registry));
                let (resolver, existing) = match dedupe {
                    true => (lockfile_gives_versions(resolver, &locked), None),
                    false => (resolver, Some(&locked)),
                };
                let graph = resolve(resolver, &[(".", after.clone())], existing).await;
                let case = format!("{after:?}, dedupe {dedupe}, pnpm {pnpm}");
                assert_eq!(*requests.lock().unwrap(), [""; 0], "{case}");
                let own = |pkg: &LockedPackage| pkg.name == "util" && pkg.alias_of.is_none();
                assert!(!graph.packages.values().any(own), "{case}");
                server.abort();
            }
        }
    }
}

/// Without `auto-install-peers`, only pnpm 12 looks at the lockfile for a missing peer, and
/// from 12.21 on not for a required one.
#[tokio::test]
async fn a_peer_that_is_not_installed_takes_what_only_the_lockfile_has_where_pnpm_does() {
    const RELEASES: [&str; 6] = [
        "10.34.10", "11.29.1", "12.0.0", "12.20.0", "12.21.0", "12.30.1",
    ];
    for (package, expected) in [("hosts", "- - 0 0 0 -"), ("needs", "- - 0 0 - -")] {
        let mut got = Vec::new();
        for pnpm in RELEASES {
            let resolver = |dedupe, installs| {
                resolver_of(pnpm, dedupe, registry()).with_auto_install_peers(installs)
            };
            let before = [(".", vec![(package, "1.0.0"), ("util", "1.0.0")])];
            let locked = resolve(resolver(false, false), &before, None).await;
            let after = [(".", vec![(package, "1.0.0")])];
            let resolver = lockfile_gives_versions(resolver(true, false), &locked);
            let deduped = resolve(resolver, &after, None).await;
            let bound = utils(&deduped).remove(package);
            got.push(bound.map_or("-".to_string(), |it| {
                it.split('.').nth(1).unwrap().to_string()
            }));
        }
        assert_eq!(got.join(" "), expected, "{package}, for {RELEASES:?}");
    }
}

/// With a lockfile for each project, such a peer stays as it does in a shared one, and only
/// in the project whose lockfile has it.
#[tokio::test]
async fn a_peer_that_only_a_projects_own_lockfile_has_stays_in_that_project() {
    let hosts = ("hosts", "1.0.0");
    for pnpm in RELEASES {
        let kept = async |per_project: bool, dedupes: bool| {
            let resolver = |dedupe| {
                resolver_of(pnpm, dedupe, registry()).with_lockfile_per_project(per_project)
            };
            // A shared lockfile gives the version to both of them.
            let projects = |own: Pins| {
                let mut projects = vec![("a", [&[hosts], own].concat())];
                projects.extend(per_project.then(|| ("b", vec![hosts])));
                projects
            };
            let before = projects(&[("util", "1.0.0")]);
            let locked = resolve(resolver(false), &before, None).await;
            let graph = if dedupes {
                let resolver = lockfile_gives_versions(resolver(true), &locked);
                resolve(resolver, &projects(&[]), None).await
            } else {
                resolve(resolver(false), &projects(&[]), Some(&locked)).await
            };
            // The root is there too, without dependencies.
            let mut deps = graph.importers.iter().filter_map(|(importer, deps)| {
                let hosts = &graph.packages[&deps.first()?.dep_path];
                Some((importer.clone(), hosts.dependencies.contains_key("util")))
            });
            (deps.next().unwrap().1, deps.next())
        };
        for dedupes in [false, true] {
            let (stays, _) = kept(false, dedupes).await;
            let drops = ["11.0.0", "12.30.1"].contains(&pnpm);
            assert_eq!(stays, !drops, "{pnpm}, dedupe: {dedupes}");
            let own = kept(true, dedupes).await;
            let expected = (stays, Some(("b".to_string(), false)));
            assert_eq!(own, expected, "{pnpm}, dedupe: {dedupes}");
        }
    }
}

#[tokio::test]
async fn a_required_peer_goes_on_with_what_it_had_where_pnpm_does() {
    let ways: [&[&str]; 2] = [&["needs", "util"], &["nests-needs", "needs", "util"]];
    // With `brings`, the lockfile has a second copy of `needs`.
    let others: [Pins; 2] = [&[], &[("brings", "1.0.0")]];
    for (name, before, after, expected) in REQUIRED {
        for (depends, expected) in [false, true].into_iter().zip(expected) {
            for (way, other) in ways.into_iter().flat_map(|way| others.map(|it| (way, it))) {
                let projects = |pins: Pins| {
                    let a = vec![(way[0], "1.0.0")];
                    [("a", a), ("b", [other, pins].concat())]
                };
                let mut got = Vec::new();
                for pnpm in REQUIRED_RELEASES {
                    let (before, after) = (projects(before), projects(after));
                    let resolver = |dedupe| resolver_of(pnpm, dedupe, registry_where_util(depends));
                    let locked = resolve(resolver(false), &before, None).await;
                    let installed = resolve(resolver(false), &after, Some(&locked)).await;
                    let deduped = resolver(true)
                        .with_preferred_versions(&locked)
                        .with_recorded_lockfile(Arc::new(locked.clone()));
                    let deduped = resolve(deduped, &after, None).await;
                    let [installed, deduped] =
                        [installed, deduped].map(|graph| minor_at(&graph, "a", way));
                    got.push(format!("{installed}/{deduped}"));
                }
                let case = format!("{name}, {way:?} beside {other:?}, depends: {depends}");
                assert_eq!(got.join(" "), *expected, "{case}, {REQUIRED_RELEASES:?}");
            }
        }
    }
}

/// `prints` depends on the old `util`, and comes only with a peer that `tests` misses.
#[tokio::test]
async fn a_required_peer_takes_no_version_that_another_missing_peer_brings() {
    for pnpm in RELEASES {
        let registry = || {
            let peer_of =
                |name: &str, peer| (name.to_string(), required_peer(name, peer, ">=1.0.0"));
            [
                peer_of("needs", "util"),
                peer_of("tests", "prints"),
                pkg("prints", "1.0.0", &[], &[("util", "1.0.0")]),
                pkg("added", "1.0.0", &[], &[]),
                (
                    "util".to_string(),
                    make_packument("util", &["1.0.0", "1.1.0"], "1.1.0"),
                ),
            ]
        };
        let mut deps = vec![("needs", "1.0.0"), ("tests", "1.0.0")];
        let mut graph = None;
        for round in ["fresh", "relocked"] {
            let resolver = resolver_of(pnpm, false, registry());
            let resolved = resolve(resolver, &[("a", deps.clone())], graph.as_ref()).await;
            let got = minor_at(&resolved, "a", &["needs", "util"]);
            assert_eq!(got, "1", "{round}, for {pnpm}");
            assert_eq!(minor_at(&resolved, "a", &["tests", "prints", "util"]), "0");
            graph = Some(resolved);
            deps.push(("added", "1.0.0"));
        }
    }
}

/// The peer isn't tied to the root's own version, which would move it with each change.
#[tokio::test]
async fn a_required_peer_is_picked_in_the_range_that_the_root_asks_for() {
    for nested in [false, true] {
        for (name, root, states, expected) in BESIDE_THE_ROOT {
            let mut got = Vec::new();
            for pnpm in RELEASES {
                // Where the root is the lowest, it goes the same way without any pins.
                let registry = || registry_where_util(*root == "1.0.0");
                let first = [(&[][..], &[][..], *root), (&[], &[], "^1.0.0")];
                let states = states.iter().map(|(a, b)| (*a, *b, "^1.0.0"));
                let mut graph: Option<LockfileGraph> = None;
                for (a, b, root) in first.into_iter().chain(states) {
                    let nest = |(name, version): &(&'static str, _)| match *name {
                        "needs" if nested => ("nests-needs", *version),
                        name => (name, *version),
                    };
                    let projects = [
                        (".", vec![("util", root)]),
                        ("a", a.iter().map(nest).collect()),
                        ("b", b.to_vec()),
                    ];
                    let resolver = resolver_of(pnpm, false, registry());
                    graph = Some(resolve(resolver, &projects, graph.as_ref()).await);
                }
                let way = ["nests-needs", "needs", "util"];
                let way = &way[usize::from(!nested)..];
                got.push(minor_at(&graph.unwrap(), "a", way));
            }
            let case = format!("{name}, nested: {nested}");
            assert_eq!(got.join(" "), *expected, "{case}, for {RELEASES:?}");
        }
    }
}

/// `brings` depends on `util` 1.0.0 and has the required peer of `needs` from there, so that
/// the project misses only the optional one. The root's range is locked at 1.0.0.
#[tokio::test]
async fn a_required_peer_that_a_package_provides_is_not_picked_for_the_project() {
    const HOSTS: (&str, &str) = ("hosts", "1.0.0");
    let mut got = Vec::new();
    for pnpm in RELEASES {
        let mut graph: Option<LockfileGraph> = None;
        for (a, b, root) in [
            (&[][..], &[][..], "1.0.0"),
            (&[], &[PINS[1]], "^1.0.0"),
            (&[HOSTS], &[PINS[1]], "^1.0.0"),
            (&[HOSTS, ("brings", "1.0.0")], MORE_PINS, "^1.0.0"),
        ] {
            let projects = [
                (".", vec![("util", root)]),
                ("a", a.to_vec()),
                ("b", b.to_vec()),
            ];
            let resolver = resolver_of(pnpm, false, registry_where_util(true));
            graph = Some(resolve(resolver, &projects, graph.as_ref()).await);
        }
        got.push(minor_at(&graph.unwrap(), "a", &["hosts", "util"]));
    }
    assert_eq!(got.join(" "), "0 0 1 1 0 0 0 0", "for {RELEASES:?}");
}

#[tokio::test]
async fn a_peer_of_an_optional_peer_is_missed_once_that_one_is_there() {
    let projects = |forms, pins: Pins| {
        let b = [&[("brings", "1.0.0")], pins].concat();
        [("a", vec![(forms, "1.0.0")]), ("b", b)]
    };
    for (name, after, expected) in NESTED {
        let mut got = Vec::new();
        for pnpm in NESTED_RELEASES {
            let mut taken = Vec::new();
            for forms in ["forms", "forms-needs"] {
                let before = projects(forms, &[("pins-1", "1.0.0")]);
                let locked = install(pnpm, &before, None).await;
                let after = projects(forms, after);
                for graph in [
                    install(pnpm, &after, Some(&locked)).await,
                    dedupe(pnpm, &after, &locked).await,
                ] {
                    let nested = minor_at(&graph, "a", &[forms, "needs", "util"]);
                    match forms {
                        "forms" => taken.push(minor_at(&graph, "a", &[forms, "util"]) + &nested),
                        _ => assert_eq!(nested, "2", "{name}, for {pnpm}"),
                    }
                }
            }
            got.push(taken.join("/"));
        }
        assert_eq!(got.join(" "), *expected, "{name}, for {NESTED_RELEASES:?}");
    }
}

impl Changed {
    fn resolver(&self, pnpm: &str, dedupe: bool, now: usize) -> Resolver {
        let leaf = BTreeMap::from([("leaf".to_string(), self.leaf[now].to_string())]);
        resolver_of(pnpm, dedupe, registry())
            .with_overrides(overrides(self.overrides[now]))
            .with_catalogs(BTreeMap::from([("default".to_string(), leaf)]))
    }

    async fn write_lockfile(
        &self,
        pnpm: &str,
        deps: &[(&'static str, &'static str)],
    ) -> LockfileGraph {
        let projects = [(".", [self.also, deps].concat())];
        let mut locked = resolve(self.resolver(pnpm, false, 0), &projects, None).await;
        locked.overrides = overrides(self.overrides[0]);
        locked
    }

    async fn taken(
        &self,
        pnpm: &str,
        deps: &[(&'static str, &'static str)],
        locked: &LockfileGraph,
    ) -> String {
        assert_eq!(utils(locked)["wants"], "1.0.0", "{}", self.name);
        let resolver = self.resolver(pnpm, false, 1);
        let resolver = resolver.with_locked_reads(self.reads);
        let projects = [(".", [self.also, deps].concat())];
        taken(&resolve(resolver, &projects, Some(locked)).await)
    }

    async fn deduped(
        &self,
        pnpm: &str,
        deps: &[(&'static str, &'static str)],
        locked: &LockfileGraph,
    ) -> String {
        let resolver = lockfile_gives_versions(self.resolver(pnpm, true, 1), locked);
        let projects = [(".", [self.also, deps].concat())];
        taken(&resolve(resolver, &projects, None).await)
    }
}

pub(super) fn overrides(rules: &[(&str, &str)]) -> aube_util::overrides::OverrideMap {
    let rules = rules.iter();
    rules
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

/// What an override gave stays once the override goes, as long as the range that a package
/// declares admits it. Some releases of pnpm ask for the dependency anew if the override named
/// it and nothing else.
#[tokio::test]
async fn an_override_that_goes_frees_what_its_plain_name_gave_as_in_pnpm() {
    let releases = ["10.34.10", "11.29.1", "12.0.0", "12.16.1", "12.30.1"];
    let projects = [("a", vec![WANTS])];
    for (key, expected) in [
        ("util", "1 2 1 2 2"),
        ("util@", "1 1 1 1 1"),
        ("util@^1.0.0", "1 1 1 1 1"),
        ("util:prod", "1 1 1 1 1"),
        ("ut*", "1 1 1 1 1"),
        ("*", "1 1 1 1 1"),
        ("wants>util", "1 1 1 1 1"),
        ("wa*>util", "1 1 1 1 1"),
    ] {
        let over = overrides(&[(key, "1.1.0")]);
        let mut got = Vec::new();
        for pnpm in releases {
            let resolver = resolver_of(pnpm, false, registry()).with_overrides(over.clone());
            let mut locked = resolve(resolver, &projects, None).await;
            locked.overrides = over.clone();
            assert_eq!(
                minor_at(&locked, "a", &["wants", "util"]),
                "1",
                "{key}, {pnpm}"
            );
            let installed = install(pnpm, &projects, Some(&locked)).await;
            got.push(minor_at(&installed, "a", &["wants", "util"]));
        }
        assert_eq!(got.join(" "), expected, "{key}, for {releases:?}");
    }
}

/// What an override gives to a dependency, an optional one, a required peer, an optional peer,
/// a dependency that is a required peer too, and a peer of a project: the minor versions of a
/// fresh install, and those where the lockfile has 1.1.0 for all of them and the override
/// comes. Once one that removes something goes, everything is back.
#[tokio::test]
async fn an_override_reaches_the_dependencies_that_its_key_names_as_in_pnpm() {
    const PACKAGES: [&str; 5] = ["wants", "may-want", "needs", "hosts", "both"];
    let mut packuments = registry();
    let mut may_want = make_packument("may-want", &["1.0.0"], "1.0.0");
    let meta = may_want.versions.get_mut("1.0.0").unwrap();
    let on_util = ("util".to_string(), "^1.0.0".to_string());
    meta.optional_dependencies.extend([on_util.clone()]);
    let mut both = required_peer("both", "util", "^1.0.0");
    let meta = both.versions.get_mut("1.0.0").unwrap();
    meta.dependencies.extend([on_util]);
    packuments.extend([("may-want".into(), may_want), ("both".into(), both)]);

    let all = PACKAGES.map(|name| (name, "1.0.0"));
    let projects = [("a", all.to_vec()), ("b", vec![("peer:util", "^1.0.0")])];
    let util = ("util", "1.1.0");
    let with_util = [("a", [&all[..], &[util]].concat()), ("b", vec![util])];
    let package = |graph: &LockfileGraph, name: &str| {
        let mut packages = graph.packages.values().filter(|pkg| pkg.name == name);
        packages.next().unwrap().clone()
    };
    let minors = |graph: &LockfileGraph| {
        let of_package = |name| package(graph, name).dependencies.get("util").cloned();
        let mut own = graph.importers["b"].iter();
        let own = own.find(|dep| dep.name == "util");
        let own = own.map(|dep| graph.packages[&dep.dep_path].version.clone());
        let versions = PACKAGES.into_iter().map(of_package).chain([own]);
        let minors = versions.map(|version| {
            let minor = version.map(|version| version.split('.').nth(1).unwrap().to_string());
            minor.unwrap_or("-".to_string())
        });
        minors.collect::<Vec<_>>().join(" ")
    };
    for (key, value, fresh, late) in [
        ("util", "1.0.0", "0 0 0 0 0 0", "0 0 0 0 0 0"),
        ("util@", "1.0.0", "0 0 0 0 0 0", "0 0 0 0 0 0"),
        ("util@^1.0.0", "1.0.0", "0 0 0 0 0 0", "0 0 0 0 0 0"),
        ("ut*", "1.0.0", "0 0 0 0 0 0", "0 0 0 0 0 0"),
        ("util:prod", "1.0.0", "0 2 2 2 2 2", "0 1 1 1 1 1"),
        ("util:optional", "1.0.0", "2 0 2 2 2 2", "1 0 1 1 1 1"),
        ("util:peer", "1.0.0", "2 2 0 0 0 0", "1 1 0 0 0 0"),
        ("wants>util", "1.0.0", "0 2 2 2 2 2", "0 1 1 1 1 1"),
        ("wants>ut*", "1.0.0", "0 2 2 2 2 2", "0 1 1 1 1 1"),
        ("wa*>util", "1.0.0", "0 2 2 2 2 2", "0 1 1 1 1 1"),
        (
            "may-want>util:optional",
            "1.0.0",
            "2 0 2 2 2 2",
            "1 0 1 1 1 1",
        ),
        ("may-want>util:prod", "1.0.0", "2 2 2 2 2 2", "1 1 1 1 1 1"),
        ("util", "-", "- - - - - -", "- - - - - -"),
        ("ut*", "-", "- - - - - -", "- - - - - -"),
        ("util:prod", "-", "- 2 2 2 2 2", "- 1 1 1 1 1"),
        ("util:optional", "-", "2 - 2 2 2 2", "1 - 1 1 1 1"),
        ("util:peer", "-", "2 2 - - 2 -", "1 1 - - 1 -"),
    ] {
        for pnpm in ["11.13.0", "11.29.1", "12.0.0", "12.16.1", "12.30.1"] {
            // An optional peer kept its place there without a range.
            if (key, value, pnpm) == ("util", "-", "12.0.0") {
                continue;
            }
            let resolver = || resolver_of(pnpm, false, packuments.clone());
            let overridden = || resolver().with_overrides(overrides(&[(key, value)]));
            let mut given = resolve(overridden(), &projects, None).await;
            // The last one is a project's own peer, which no key for a section is for yet.
            let seen = |all: &str| match key.starts_with("util:") {
                true => all.rsplit_once(' ').unwrap().0.to_string(),
                false => all.to_string(),
            };
            let case = format!("{key}: {value}, {pnpm}");
            assert_eq!(seen(&minors(&given)), seen(fresh), "{case}");
            let range = package(&given, "needs").peer_dependencies;
            let locked = resolve(resolver(), &with_util, None).await;
            let locked = resolve(resolver(), &projects, Some(&locked)).await;
            assert_eq!(minors(&locked), "1 1 1 1 1 1", "{pnpm}");
            let changed = resolve(overridden(), &projects, Some(&locked)).await;
            let case = format!("{key}: {value} comes, {pnpm}");
            assert_eq!(seen(&minors(&changed)), seen(late), "{case}");
            assert_eq!(
                package(&changed, "needs").peer_dependencies,
                range,
                "{case}"
            );
            if value == "-" {
                given.overrides = overrides(&[(key, value)]);
                let restored = resolve(resolver(), &projects, Some(&given)).await;
                let case = format!("{key}: {value} goes, {pnpm}");
                assert_eq!(minors(&restored), "2 2 2 2 2 2", "{case}");
            }
        }
    }
}

/// What an override takes away is missing. The project that had it installs it for the packages
/// that need it, and a folder with a dependency that is a peer, too, goes on with the first.
#[tokio::test]
async fn an_override_that_removes_one_section_leaves_the_others_to_be_installed() {
    let removes = |key| overrides(&[(key, "-")]);
    let util = ("util", "^1.0.0");
    let folder = tempfile::tempdir().unwrap();
    let manifest = r#"{
        "name": "kit",
        "version": "1.0.0",
        "dependencies": { "util": "^1.0.0" },
        "peerDependencies": { "util": "^1.0.0" }
    }"#;
    std::fs::create_dir(folder.path().join("kit")).unwrap();
    std::fs::write(folder.path().join("kit/package.json"), manifest).unwrap();
    for pnpm in ["12.17.0", "12.30.1"] {
        let resolver = resolver_of(pnpm, false, registry()).with_overrides(removes("util:prod"));
        let projects = [("a", vec![util, ("needs", "1.0.0")])];
        let graph = resolve(resolver, &projects, None).await;
        let own: Vec<&str> = graph.importers["a"].iter().map(|dep| &*dep.name).collect();
        assert_eq!(own, ["needs"], "{pnpm}");
        assert_eq!(minor_at(&graph, "a", &["needs", "util"]), "2", "{pnpm}");

        let resolver = resolver_of(pnpm, false, registry()).with_overrides(removes("util:peer"));
        let resolver = resolver.with_project_root(folder.path().to_path_buf());
        let graph = resolve(resolver, &[(".", vec![("kit", "file:./kit")])], None).await;
        assert_eq!(minor_at(&graph, ".", &["kit", "util"]), "2", "{pnpm}");
        let kit = graph
            .packages
            .values()
            .find(|package| package.name == "kit");
        assert!(kit.unwrap().peer_dependencies.is_empty(), "{pnpm}");

        // One that is named in `peerDependenciesMeta` alone is a peer, too.
        for (key, is_left) in [
            ("util:peer", false),
            ("ut*:peer", false),
            ("util:prod", true),
        ] {
            let mut names_util = required_peer("names-util", "util", "*");
            let meta = names_util.versions.get_mut("1.0.0").unwrap();
            meta.peer_dependencies.clear();
            let optional = aube_registry::PeerDepMeta { optional: true };
            meta.peer_dependencies_meta.insert("util".into(), optional);
            let registry = [("names-util".to_string(), names_util)];
            let resolver = resolver_of(pnpm, false, registry).with_overrides(removes(key));
            let projects = [("a", vec![("names-util", "1.0.0")])];
            let graph = resolve(resolver, &projects, None).await;
            let listed = &graph.packages["names-util@1.0.0"].peer_dependencies;
            assert_eq!(listed.contains_key("util"), is_left, "{key}, {pnpm}");
        }
    }
}

/// pnpm installs something for a missing peer that no manifest declares. An override for the
/// package with the peer, or for peers, changes the range alone. One for the name gives what is
/// installed, whatever the tree and the lockfile have.
#[tokio::test]
async fn an_override_for_a_name_alone_gives_what_is_installed_for_a_missing_peer() {
    let installed = |graph: &LockfileGraph| {
        let needs = graph.packages.values().find(|pkg| pkg.name == "needs");
        let Some(tail) = needs.unwrap().dependencies.get("util") else {
            return "nothing".to_string();
        };
        let util = &graph.packages[&format!("util@{tail}")];
        format!("{}@{}", util.registry_name(), util.version)
    };
    // While `wants` keeps the locked version alive, only some releases leave it.
    const VARIES: &str = "";
    for (rules, fresh, late) in [
        (&[("needs>util", "1.0.0")][..], "util@1.0.0", "util@1.0.0"),
        (
            &[("needs>util", "npm:leaf@1.0.0")],
            "util@1.2.0",
            "util@1.1.0",
        ),
        (
            &[("util:peer", "npm:leaf@1.0.0")],
            "util@1.2.0",
            "util@1.1.0",
        ),
        (&[("util", "npm:leaf@1.0.0")], "leaf@1.0.0", "leaf@1.0.0"),
        (
            &[("util", "1.1.0"), ("needs>util", "1.0.0")],
            "util@1.1.0",
            "util@1.1.0",
        ),
        (
            &[("util@", "1.1.0"), ("needs>util", ">=1.0.0")],
            "util@1.1.0",
            "util@1.1.0",
        ),
        (
            &[("util", "npm:leaf@1.0.0"), ("wants>util", "1.1.0")],
            "leaf@1.0.0",
            VARIES,
        ),
        (
            &[("util", "-"), ("needs>util", "1.0.0")],
            "nothing",
            "nothing",
        ),
    ] {
        for pnpm in ["11.29.1", "12.16.1", "12.30.1"] {
            for others in [&[][..], &[WANTS]] {
                let all = [&[("needs", "1.0.0")], others].concat();
                let projects = [("a", all.clone())];
                let with_util = [("a", [&all[..], &[("util", "1.1.0")]].concat())];
                let resolver = || resolver_of(pnpm, false, registry());
                let overridden = || resolver().with_overrides(overrides(rules));
                let case = format!("{rules:?} beside {others:?}, {pnpm}");
                let given = resolve(overridden(), &projects, None).await;
                assert_eq!(installed(&given), fresh, "{case}");
                let locked = resolve(resolver(), &with_util, None).await;
                let locked = resolve(resolver(), &projects, Some(&locked)).await;
                assert_eq!(installed(&locked), "util@1.1.0", "{pnpm}");
                let given = resolve(overridden(), &projects, Some(&locked)).await;
                if late != VARIES {
                    assert_eq!(installed(&given), late, "{case}, over a lockfile");
                }
            }
        }
    }
}

/// `hook` keeps both peers, so neither is hoisted anew for it. `both` would get the `util` of
/// `low` then.
#[tokio::test]
async fn a_peer_stays_with_the_peer_that_it_has_itself() {
    let util = &[("util", "^1.0.0")][..];
    let brings = |name, version| pkg(name, "1.0.0", &[], &[("util", version), ("both", "1.0.0")]);
    let mut packages = registry();
    packages.extend([
        pkg("hook", "1.0.0", &[("util", "*"), ("both", "*")], &[]),
        pkg("both", "1.0.0", util, util),
        brings("low", "1.0.0"),
        brings("high", "1.2.0"),
    ]);
    let hook = "hook@1.0.0(both@1.0.0(util@1.2.0))(util@1.2.0)";
    for pnpm in ["12.24.0", "12.30.1"] {
        let a = vec![("hook", "1.0.0"), ("low", "1.0.0")];
        let b = vec![("high", "1.0.0")];
        // pnpm gives `hook` this `util` without one of the project, too.
        let with_util = [a.clone(), vec![("util", "1.2.0")]].concat();
        let projects = [("packages/a", with_util), ("packages/b", b.clone())];
        let resolver = resolver_of(pnpm, false, packages.clone());
        let mut locked = resolve(resolver, &projects, None).await;
        let rows = locked.importers.get_mut("packages/a").unwrap();
        rows.retain(|dep| dep.name != "util");
        assert_eq!(copies(&locked, "hook"), [hook], "pnpm {pnpm}");

        let b = [b, vec![("other", "1.0.0")]].concat();
        let projects = [("packages/a", a), ("packages/b", b)];
        let resolver = resolver_of(pnpm, false, packages.clone());
        let graph = resolve(resolver, &projects, Some(&locked)).await;

        assert_eq!(copies(&graph, "hook"), [hook], "pnpm {pnpm}");
    }
}

#[tokio::test]
async fn a_changed_configuration_moves_what_it_moves_in_pnpm() {
    for row in BESIDE_A_HIGHER_ONE {
        let mut got = Vec::new();
        for (pnpm, expected) in CHANGED_RELEASES.iter().zip(row.expected.split(' ')) {
            let before = [("util", "1.0.0"), ("pins-1", "1.0.0"), WANTS];
            let mut locked = row.write_lockfile(pnpm, &before).await;
            let mut own = locked.importers.values_mut().flatten();
            let own = own.find(|dep| dep.name == "util").unwrap();
            own.dep_path = "util@1.1.0".to_string();
            own.specifier = Some("1.1.0".to_string());
            let after = [("util", "1.1.0"), ("pins-1", "1.0.0"), WANTS];
            let taken = row.taken(pnpm, &after, &locked).await;
            got.push(if expected == "-" {
                "-".to_string()
            } else {
                taken
            });
        }
        let name = row.name;
        assert_eq!(
            got.join(" "),
            row.expected,
            "{name}, for {CHANGED_RELEASES:?}"
        );
    }
    for row in ALONE {
        let mut got = Vec::new();
        for pnpm in RELEASES {
            let locked = row.write_lockfile(pnpm, &[WANTS]).await;
            let taken = row.taken(pnpm, &[WANTS], &locked).await;
            let deduped = row.deduped(pnpm, &[WANTS], &locked).await;
            assert_eq!(deduped, taken, "{}, a dedupe for {pnpm}", row.name);
            got.push(taken);
        }
        let name = row.name;
        assert_eq!(got.join(" "), row.expected, "{name}, for {RELEASES:?}");
    }
}

/// A catalog with the entry `util`, or the alias `other-util` of it.
fn util_catalog(entry: &str, range: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let range = match entry {
        "util" => range.to_string(),
        _ => format!("npm:util@{range}"),
    };
    let entries = BTreeMap::from([(entry.to_string(), range)]);
    BTreeMap::from([("default".to_string(), entries)])
}

/// What has 1.1.0 there: a package of `b`, or `b` itself.
const BELOW: (&str, &str) = ("pins-1", "1.0.0");
const ITSELF: (&str, &str) = ("util", "1.1.0");

/// `a` uses the entry, which was recorded at 1.0.0 and admits every version. `b` has 1.1.0 by
/// `other`, and `c` has it too if it `had` the entry.
async fn recorded_entry(
    resolver: impl Fn() -> Resolver,
    entry: &'static str,
    other: (&'static str, &'static str),
    had: bool,
) -> LockfileGraph {
    let alias = (entry, "npm:util@1.1.0");
    let c = had.then_some(if entry == "util" { ITSELF } else { alias });
    let projects = [
        ("a", vec![(entry, "catalog:")]),
        ("b", vec![other]),
        ("c", c.into_iter().collect()),
    ];
    let exact = resolver().with_catalogs(util_catalog(entry, "1.0.0"));
    let mut locked = resolve(exact, &projects, None).await;
    let recorded = locked.catalogs.get_mut("default").unwrap();
    recorded.get_mut(entry).unwrap().specifier =
        util_catalog(entry, "^1.0.0")["default"][entry].clone();
    for dep in locked.importers.get_mut("c").unwrap() {
        dep.specifier = Some("catalog:".to_string());
    }
    locked
}

/// The same projects, once `c` uses the entry and has something new.
fn users_of(
    entry: &'static str,
    other: (&'static str, &'static str),
) -> [(&'static str, Vec<(&'static str, &'static str)>); 3] {
    [
        ("a", vec![(entry, "catalog:")]),
        ("b", vec![other]),
        ("c", vec![(entry, "catalog:"), ("other", "1.0.0")]),
    ]
}

/// A new user of an entry of which something changed: its range, still with 1.0.0 in it or
/// without it, and the version that the projects have, by an override. And one beside a project
/// that has 1.1.0 itself, where only the record speaks for the lower version.
#[tokio::test]
async fn what_a_catalogs_entry_records_counts_as_long_as_it_does_in_pnpm() {
    const WIDER: &str = ">=1.0.0 <2";
    for (range, overridden, other, expected) in [
        ("^1.0.0", false, ITSELF, "0 0 0 0 1 1 0 0"),
        (WIDER, false, BELOW, "1 1 1 1 1 1 0 0"),
        (">=1.1.0 <2", false, BELOW, "1 1 1 1 1 1 1 1"),
        ("^1.0.0", true, BELOW, "1 1 1 1 1 1 1 1"),
    ] {
        let mut got = Vec::new();
        for pnpm in [
            "10.13.1", "10.34.10", "11.21.0", "11.29.1", "12.0.0", "12.28.0", "12.29.0", "12.30.1",
        ] {
            let plain = || resolver_of(pnpm, false, registry());
            let locked = recorded_entry(plain, "util", other, false).await;
            let mut resolver = plain().with_catalogs(util_catalog("util", range));
            if overridden {
                resolver = resolver.with_overrides(overrides(RANGE));
            }
            let graph = resolve(resolver, &users_of("util", other), Some(&locked)).await;
            got.push(minor_at(&graph, "c", &["util"]));
        }
        assert_eq!(
            got.join(" "),
            expected,
            "{range}, {other:?}, override: {overridden}"
        );
    }
}

/// The minor version of `util` that a project gets which comes to use the entry, and one that
/// the lockfile has at another version than the entry, after an install and after a dedupe.
#[tokio::test]
async fn a_catalogs_entry_gives_the_version_that_is_recorded_for_it_where_it_does_in_pnpm() {
    for (pnpm, of_range, of_alias) in [
        ("10.13.1", "0/0 1/0", "0/0 1/0"),
        ("10.14.0", "0/1 1/1", "0/1 1/1"),
        ("11.17.0", "0/1 1/1", "0/1 1/1"),
        ("11.18.0", "0/0 1/0", "0/0 1/0"),
        ("11.21.0", "0/0 1/0", "0/0 1/0"),
        ("11.22.0", "0/0 0/0", "0/0 1/0"),
        ("11.29.1", "0/0 0/0", "0/0 1/0"),
        ("12.0.0", "1/1 1/1", "1/1 1/1"),
        ("12.28.0", "1/1 1/1", "1/1 1/1"),
        ("12.29.0", "0/1 0/1", "1/1 1/1"),
        ("12.30.1", "0/1 0/1", "1/1 1/1"),
    ] {
        for (entry, expected) in [("util", of_range), ("other-util", of_alias)] {
            let mut got = Vec::new();
            for had in [false, true] {
                let locked =
                    recorded_entry(|| resolver_of(pnpm, false, registry()), entry, BELOW, had);
                let locked = locked.await;
                let resolver = |dedupe| {
                    let catalog = util_catalog(entry, "^1.0.0");
                    resolver_of(pnpm, dedupe, registry()).with_catalogs(catalog)
                };
                let after = users_of(entry, BELOW);
                let installed = resolve(resolver(false), &after, Some(&locked)).await;
                let deduping = lockfile_gives_versions(resolver(true), &locked);
                let deduped = resolve(deduping, &after, None).await;
                assert_eq!(minor_at(&installed, "a", &[entry]), "0", "{pnpm} {entry}");
                let taken = [installed, deduped].map(|graph| minor_at(&graph, "c", &[entry]));
                got.push(taken.join("/"));
            }
            assert_eq!(got.join(" "), expected, "{pnpm} {entry}");
        }
    }
}

/// A project that comes to use the entry gets that version in Nub's own projects, too. An
/// update takes the newest one, and what a project has stays.
#[tokio::test]
async fn a_catalogs_entry_gives_the_version_that_is_recorded_for_it_in_nubs_own_projects() {
    let own = || resolver(registry()).with_peer_hoisting(PeerHoisting::Pnpm11);
    let updates: Unlocked = Arc::new(|name, _| name == "util");
    for (had, update, expected) in [
        (false, false, "0"),
        (true, false, "1"),
        (false, true, "2"),
        (true, true, "2"),
    ] {
        let locked = recorded_entry(own, "util", BELOW, had).await;
        let mut resolver = own().with_catalogs(util_catalog("util", "^1.0.0"));
        if update {
            resolver = resolver.with_unlocked("c".into(), updates.clone());
        }
        let graph = resolve(resolver, &users_of("util", BELOW), Some(&locked)).await;
        let got = minor_at(&graph, "c", &["util"]);
        assert_eq!(got, expected, "had {had}, update {update}");
    }
}

/// The project asks for 1.0.0, and another package for 1.1.0.
#[tokio::test]
async fn an_override_changes_what_a_project_asks_for() {
    let projects = [(".", vec![("util", "1.0.0"), ("pins-1", "1.0.0"), WANTS])];
    for pnpm in RELEASES {
        let overridden = || resolver_of(pnpm, false, registry()).with_overrides(overrides(RANGE));
        let fresh = resolve(overridden(), &projects, None).await;
        let locked = install(pnpm, &projects, None).await;
        assert_eq!(utils(&locked)["wants"], "1.0.0", "pnpm {pnpm}");
        let moved = resolve(overridden(), &projects, Some(&locked)).await;
        for (graph, expected) in [(fresh, "1.2.0"), (moved, "1.1.0")] {
            let utils = utils(&graph);
            let got = (utils["."].as_str(), utils["wants"].as_str());
            assert_eq!(got, (expected, expected), "pnpm {pnpm}");
        }
    }
}

/// An override gave the peer, only the lockfile still has it, and the override goes.
/// The lockfile has 1.1.0 for the project, and 1.2.0 for another package.
#[tokio::test]
async fn a_projects_own_dependency_moves_only_with_an_override_of_its_own() {
    const APART: Pins = &[("util", "^1.0.0"), ("pins-2>util", "1.2.0")];
    const ELSEWHERE: Pins = &[("elsewhere>util", "^1.0.0")];
    let deps: [Pins; 4] = [
        &[("util", "1.1.0")],
        &[("util", "^1.0.0")],
        &[("util", "^1.0.0"), ("pins-2", "1.0.0")],
        &[("util", "^1.0.0"), ("pins-2", "1.0.0"), ("other", "1.0.0")],
    ];
    for (name, before, after, expected) in [
        ("there is none", &[][..], &[][..], "1 1 1 1 1 1 1 1"),
        ("it has one all along", APART, APART, "1 1 1 1 1 1 1 1"),
        ("one for another comes", &[], ELSEWHERE, "1 1 1 1 1 1 1 1"),
        ("one for it comes", &[], RANGE, "1 1 1 1 1 2 2 2"),
    ] {
        let mut got = Vec::new();
        for pnpm in RELEASES {
            let mut graph: Option<LockfileGraph> = None;
            for (deps, rules) in deps.iter().zip([&[][..], &[], before, after]) {
                let resolver = resolver_of(pnpm, false, registry());
                let resolver = resolver.with_overrides(overrides(rules));
                let mut now = resolve(resolver, &[(".", deps.to_vec())], graph.as_ref()).await;
                now.overrides = overrides(rules);
                graph = Some(now);
            }
            got.push(minor_at(&graph.unwrap(), ".", &["util"]));
        }
        assert_eq!(got.join(" "), expected, "{name}, for {RELEASES:?}");
    }
}

#[tokio::test]
async fn a_peer_loses_its_version_with_the_override_where_it_does_in_pnpm() {
    let over = overrides(&[("util", "1.1.0")]);
    let beside = |b| [("a", vec![b]), ("b", vec![("other", "1.0.0")])];
    for (host, expected) in [("hosts", "1 - 1 1 1 1 - -"), ("needs", "1 1 1 1 1 1 2 2")] {
        let mut got = Vec::new();
        for pnpm in RELEASES {
            let mut locked = None;
            let provided = [("a", vec![(host, "1.0.0")]), ("b", vec![("util", "1.1.0")])];
            for projects in [provided, beside((host, "1.0.0"))] {
                let resolver = resolver_of(pnpm, false, registry()).with_overrides(over.clone());
                let mut graph = resolve(resolver, &projects, locked.as_ref()).await;
                graph.overrides = over.clone();
                locked = Some(graph);
            }
            let (locked, projects) = (locked.unwrap(), beside((host, "1.0.0")));
            let installed = install(pnpm, &projects, Some(&locked)).await;
            let deduped = dedupe(pnpm, &projects, &locked).await;
            let [installed, deduped] = [installed, deduped].map(|graph| {
                let utils = utils(&graph);
                let bound = utils.get(host);
                bound.map_or("-".to_string(), |it| {
                    it.split('.').nth(1).unwrap().to_string()
                })
            });
            assert_eq!(installed, deduped, "{host}, a dedupe for {pnpm}");
            got.push(installed);
        }
        assert_eq!(got.join(" "), expected, "{host}, for {RELEASES:?}");
    }
}

/// One for another package, and one that gives the range that the package declares.
#[tokio::test]
async fn an_override_that_changes_no_range_moves_nothing() {
    for rules in [&[("elsewhere>util", "1.1.0")], RANGE_BELOW] {
        let over = overrides(rules);
        for (name, before, after, expected) in LOCKED {
            let mut got = Vec::new();
            for (pnpm, expected) in RELEASES.iter().zip(expected.split(' ')) {
                let resolver = || resolver_of(pnpm, false, registry()).with_overrides(over.clone());
                let mut locked = resolve(resolver(), &owned(before), None).await;
                locked.overrides = over.clone();
                let installed = resolve(resolver(), &owned(after), Some(&locked)).await;
                let (_, dedupe) = expected.split_once('/').unwrap();
                got.push(format!("{}/{dedupe}", taken(&installed)));
            }
            let case = format!("{name}, with {rules:?}");
            assert_eq!(got.join(" "), *expected, "{case}, for {RELEASES:?}");
        }
    }
}

/// Which of two versions of the same weight comes first is up to the package's metadata.
/// Without a network the cache has it.
#[tokio::test]
async fn cached_metadata_tells_equals_apart_without_a_network() {
    let util = make_packument("util", &["1.0.0", "1.1.0"], "1.0.0");
    let project = |importer, range| (importer, vec![("util", range)]);
    let before = [project("b", "1.0.0"), project("c", "1.1.0")];
    let after = [&before[..], &[project("a", "^1.0.0")]].concat();
    let online = [("util".to_string(), util.clone())];
    let locked = resolve(resolver_of("12.30.1", false, online), &before, None).await;

    let cache = tempfile::tempdir().unwrap();
    let client = aube_registry::client::RegistryClient::new("http://127.0.0.1:1/")
        .with_network_mode(aube_registry::NetworkMode::Offline);
    client.replace_packument_cache(&RegistryPackage::configured("util"), cache.path(), &util);
    let policy = DependencyPolicy {
        trust_check: None,
        ..Default::default()
    };
    let mut offline = resolver_of("12.30.1", true, []);
    offline.client = Arc::new(client);
    let offline = offline
        .with_packument_cache(cache.path().to_path_buf())
        .with_dependency_policy(policy);
    let deduped = resolve(lockfile_gives_versions(offline, &locked), &after, None).await;
    assert_eq!(utils(&deduped)["a"], "1.0.0");
}

/// The metadata that `--prefer-offline` finds in the cache can be older than the version.
#[tokio::test]
async fn a_dedupe_keeps_a_version_that_the_cached_metadata_lacks() {
    let util = |versions: &[&str]| {
        let mut packument = make_packument("util", versions, versions[versions.len() - 1]);
        for version in versions {
            let time = "2020-01-01T00:00:00.000Z".to_string();
            packument.time.insert(version.to_string(), time);
        }
        packument
    };
    let (registry, _, server) = crate::tests::serve(&[util(&["1.0.0", "1.1.0"])]).await;
    let client = aube_registry::client::RegistryClient::new(&registry)
        .with_network_mode(aube_registry::NetworkMode::PreferOffline);
    let cache = tempfile::tempdir().unwrap();
    let package = RegistryPackage::configured("util");
    client.replace_full_packument_cache(&package, cache.path(), &util(&["1.0.0"]));

    let locked = install("12.30.1", &[("a", vec![("util", "1.1.0")])], None).await;
    let mut resolver = resolver_of("12.30.1", true, []);
    resolver.client = Arc::new(client);
    let limit = MinimumReleaseAge {
        limit: AgeLimit::Minutes(1440),
        strict: true,
        ..Default::default()
    };
    let resolver = lockfile_gives_versions(resolver, &locked)
        .with_packument_full_cache(cache.path().to_path_buf())
        .with_minimum_release_age(Some(limit));
    let deduped = resolve(resolver, &[("a", vec![("util", "^1.0.0")])], None).await;
    assert_eq!(utils(&deduped)["a"], "1.1.0");
    server.abort();
}

/// From every state of the table: an install without a change, one that adds something
/// else, and one that only takes a package away.
#[tokio::test]
async fn nothing_moves_that_the_projects_did_not_change() {
    let states = FRESH.iter().map(|row| row.2);
    let locked = LOCKED.iter().chain(WHOLE);
    let states = states.chain(locked.flat_map(|row| [row.1, row.2]));
    for state in states {
        for pnpm in RELEASES {
            let mut projects = owned(state);
            let locked = install(pnpm, &projects, None).await;
            let before = utils(&locked);
            let again = install(pnpm, &projects, Some(&locked)).await;
            assert_eq!(utils(&again), before, "pnpm {pnpm}, {state:?}");

            let first = projects.len() - 1;
            projects[first].1.push(("other", "1.0.0"));
            let added = install(pnpm, &projects, Some(&locked)).await;
            assert!(added.packages.contains_key("other@1.0.0"));
            assert_eq!(utils(&added), before, "pnpm {pnpm}, added to {state:?}");
        }
    }
}

#[tokio::test]
async fn a_locked_version_goes_up_to_the_projects_own_where_it_does_in_pnpm() {
    for (way, expected) in RAISED {
        let mut got = Vec::new();
        for pnpm in RAISED_RELEASES {
            let deps = |util| vec![(way[0], "1.0.0"), ("other", "1.0.0"), ("util", util)];
            let other = ("b", vec![("util", "1.1.0")]);
            let before = [("a", deps("1.0.0")), other.clone()];
            let mut locked = install(pnpm, &before, None).await;
            let higher = locked.importers["b"][0].clone();
            let mut own = locked.importers.get_mut("a").unwrap().iter_mut();
            *own.find(|dep| dep.name == "util").unwrap() = higher;
            for package in locked.packages.values_mut() {
                let edge = package.dependencies.get_mut("util");
                edge.into_iter().for_each(|edge| *edge = "1.0.0".into());
            }
            assert_eq!(minor_at(&locked, "a", way), "0", "{way:?}, {pnpm}");

            let mut after = deps("1.1.0");
            after.push(("leaf", "1.0.0"));
            let installed = install(pnpm, &[("a", after), other], Some(&locked)).await;
            got.push(minor_at(&installed, "a", way));
        }
        assert_eq!(got.join(" "), *expected, "{way:?}, for {RAISED_RELEASES:?}");
    }
}

#[tokio::test]
async fn a_locked_version_goes_up_with_another_projects_where_it_does_in_pnpm() {
    for (project, way, expected) in RAISED_BY_ANOTHER {
        let mut got = Vec::new();
        for pnpm in RAISED_RELEASES {
            let mut before = vec![
                (*project, vec![("util", "1.0.0")]),
                ("b", vec![(way[0], "1.0.0")]),
                ("c", vec![("pins-0", "1.0.0"), ("pins-1", "1.0.0")]),
            ];
            before.sort_by_key(|(path, _)| *path);
            let mut locked = install(pnpm, &before, None).await;
            let wants = locked.packages.values_mut().find(|pkg| pkg.name == "wants");
            wants
                .unwrap()
                .dependencies
                .insert("util".into(), "1.0.0".into());
            let mut after = before;
            for (path, deps) in &mut after {
                if path == project {
                    deps[0].1 = "1.1.0";
                } else if *path == "b" {
                    deps.push(("leaf", "1.0.0"));
                }
            }
            got.push(minor_at(
                &install(pnpm, &after, Some(&locked)).await,
                "b",
                way,
            ));
        }
        assert_eq!(
            got.join(" "),
            *expected,
            "{project}, {way:?}, for {RAISED_RELEASES:?}"
        );
    }
}

/// pnpm 12 finishes the first project before the next one, which then walks a package again if
/// it has it higher up and in its old place.
#[tokio::test]
async fn a_package_reached_by_a_new_way_first_keeps_what_is_locked_where_it_does_in_pnpm() {
    for (row, had, comes, owner, expected) in AGAIN {
        let package = row.split(' ').next().unwrap();
        let asks = match package {
            "themed-nests" => "themed",
            _ => package,
        };
        let peers = match row.ends_with("below a peer") {
            true => &[("other", "*")][..],
            false => &[],
        };
        // `old-2` depends on `old-1`, and that one on the package.
        let name = |kind: &str, above: usize| match above {
            0 => package.to_string(),
            _ => format!("{kind}-{above}"),
        };
        let packuments = || {
            let mut packuments = registry();
            let other = make_packument("other", &["1.0.0", "1.1.0"], "1.1.0");
            packuments.push(("other".to_string(), other));
            let themed = [("themed", "1.0.0")];
            packuments.push(pkg("themed-nests", "1.0.0", &[("other", "*")], &themed));
            for (kind, peers) in [("old", peers), ("new", &[])] {
                for above in 1..=3 {
                    let below = name(kind, above - 1);
                    let deps = [(below.as_str(), "1.0.0")];
                    packuments.push(pkg(&name(kind, above), "1.0.0", peers, &deps));
                }
            }
            packuments
        };
        let [old, new] = ["old", "new"].map(|kind| [0, 1, 2, 3].map(|above| name(kind, above)));
        let projects = |is_changed: bool| {
            let mut projects = vec![("c", vec![("pins-0", "1.0.0"), ("pins-1", "1.0.0")])];
            for path in ["b", "a"] {
                let has_another_peer = path == "b" && row.ends_with("two peers");
                let mut deps = vec![("other", if has_another_peer { "1.1.0" } else { "1.0.0" })];
                deps.extend((path == *owner).then_some(("util", "1.1.0")));
                let places = had.iter().filter(|(project, _)| *project == path);
                deps.extend(places.map(|(_, above)| (old[*above].as_str(), "1.0.0")));
                match comes.filter(|_| is_changed) {
                    Some((project, above)) if project == path => {
                        deps.push((new[above].as_str(), "1.0.0"));
                    }
                    None if is_changed && path == "a" => deps.push(("leaf", "1.0.0")),
                    _ => {}
                }
                projects.insert(0, (path, deps));
            }
            projects
        };
        let mut got = Vec::new();
        for (pnpm, expected) in AGAIN_RELEASES.into_iter().zip(expected.split(' ')) {
            if expected == "-" {
                got.push(expected.to_string());
                continue;
            }
            let resolver = || resolver_of(pnpm, false, packuments());
            let mut locked = resolve(resolver(), &projects(false), None).await;
            for pkg in locked.packages.values_mut() {
                if pkg.name == asks {
                    pkg.dependencies.insert("util".into(), "1.0.0".into());
                }
            }
            let mut minors = Vec::new();
            // Where every manifest is read again, pnpm 12 takes nothing whole.
            let reads = [LockedReads::None, LockedReads::All];
            let reads_all = pnpm.starts_with("12.") && owner.is_empty();
            for reads in reads.into_iter().take(1 + usize::from(reads_all)) {
                let resolver = resolver().with_locked_reads(reads);
                let graph = resolve(resolver, &projects(true), Some(&locked)).await;
                let found = graph.packages.values().filter(|pkg| pkg.name == asks);
                for pkg in found {
                    let version = &pkg.dependencies["util"];
                    minors.push(version.split('.').nth(1).unwrap().to_string());
                }
            }
            minors.dedup();
            got.push(minors.join("/"));
        }
        let case = format!("{row}: {had:?} and {comes:?}, {owner} has 1.1.0");
        assert_eq!(got.join(" "), *expected, "{case}, for {AGAIN_RELEASES:?}");
    }
}

/// The client of these resolvers reaches no registry, so a fetch would fail.
#[tokio::test]
async fn a_version_that_the_lockfile_settles_needs_no_metadata() {
    for pnpm in RELEASES {
        let before = [(".", vec![("pins-0", "1.0.0"), ("util", "1.0.0")])];
        let locked = install(pnpm, &before, None).await;
        let known = registry().into_iter().filter(|(name, _)| name != "util");
        let resolver = resolver_of(pnpm, false, known);
        let after = [(
            ".",
            vec![("pins-0", "1.0.0"), ("util", "1.0.0"), ("wants", "1.0.0")],
        )];
        let graph = resolve(resolver, &after, Some(&locked)).await;
        assert_eq!(taken(&graph), "0", "pnpm {pnpm}");
    }
}
