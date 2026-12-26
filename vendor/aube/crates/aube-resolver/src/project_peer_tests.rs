//! Required peers that a project misses, where other packages have the peer as an optional one
//! or the lockfile has a version of its own for the project. Every expectation without a note
//! is what `pnpm install` and `pnpm dedupe` of that release write.

use super::optional_peer_tests::{pkg, required_peer};
use super::version_choice_tests::{
    Projects, lockfile_gives_versions, overrides, owned, resolve, resolver_of, try_resolve,
};
use crate::tests::make_packument;
use crate::{AgeLimit, MinimumReleaseAge, Resolver};
use aube_lockfile::{LocalSource, LockfileGraph};
use aube_manifest::PackageJson;
use aube_registry::Packument;
use aube_util::pkg::PlainRanges;
use aube_util::{PeerHoisting, RootPathPeers};
use aube_workspace::Members;
use std::collections::BTreeSet;
use std::sync::Arc;

const RELEASES: [&str; 5] = ["10.34.10", "11.5.2", "11.18.0", "11.29.1", "12.30.1"];

/// What the lockfile was written for and what the projects ask for now, then the version of
/// `core` that the packages with that peer get in each of the projects, in each of
/// [`RELEASES`].
type Row = (&'static str, Projects, Projects, &'static str);

const BOTH: &[(&str, &str)] = &[NEEDS_ANY, HAS_1];
const NEEDS_ANY: (&str, &str) = ("needs-any", "1.0.0");
const NEEDS_1: (&str, &str) = ("needs-1", "1.0.0");
const NEEDS_1_1: (&str, &str) = ("needs-1.1", "1.0.0");
const NEEDS_2: (&str, &str) = ("needs-2", "1.0.0");
const HAS_ANY: (&str, &str) = ("has-any", "1.0.0");
const HAS_1: (&str, &str) = ("has-1", "1.0.0");
const HAS_1_1: (&str, &str) = ("has-1.1", "1.0.0");
const HAS_2: (&str, &str) = ("has-2", "1.0.0");
/// `core` as `old`, below a project or a package.
const ALIAS: (&str, &str) = ("old", "npm:core@1.2.0");
const LOW_ALIAS: (&str, &str) = ("old", "npm:core@1.1.0");
const NESTS_ALIAS: (&str, &str) = ("nests-alias", "1.0.0");
/// A dedupe gives what an install does.
const SAME: &str = "";

const ROWS: &[Row] = &[
    (
        "nothing narrows it",
        &[],
        &[("a", &[NEEDS_ANY])],
        "2.0 2.0 2.0 2.0 2.0",
    ),
    ("one narrows it", &[], &[("a", BOTH)], "1.2 1.2 1.2 1.2 2.0"),
    (
        "one narrows it in the root",
        &[],
        &[(".", BOTH)],
        "1.2 1.2 1.2 1.2 2.0",
    ),
    (
        "one narrows a narrow one",
        &[],
        &[("a", &[NEEDS_1, HAS_1_1])],
        "1.1 1.1 1.1 1.1 1.2",
    ),
    (
        "two narrow it",
        &[],
        &[("a", &[NEEDS_ANY, HAS_1, HAS_1_1])],
        "1.1 1.1 1.1 1.1 2.0",
    ),
    (
        "one narrows it for two",
        &[],
        &[("a", &[NEEDS_ANY, NEEDS_1, HAS_1_1])],
        "1.1 1.1 1.1 1.1 1.2",
    ),
    (
        "one of two ranges is left",
        &[],
        &[("a", &[("needs-1-or-2", "1.0.0"), HAS_1])],
        "1.2 1.2 1.2 1.2 2.0",
    ),
    (
        "one of the two that narrow it is left",
        &[],
        &[("a", &[NEEDS_1, ("has-1.1-or-2", "1.0.0")])],
        "1.1 1.1 1.1 1.1 1.2",
    ),
    (
        "one narrows it from further down",
        &[],
        &[("a", &[NEEDS_ANY, ("nests-has-1", "1.0.0")])],
        "1.2 1.2 1.2 1.2 2.0",
    ),
    (
        "one narrows it for one further down",
        &[],
        &[("a", &[("nests-needs-any", "1.0.0"), HAS_1])],
        "1.2 1.2 1.2 1.2 2.0",
    ),
    (
        "both are below one package",
        &[],
        &[("a", &[("nests-both", "1.0.0")])],
        "1.2 1.2 1.2 1.2 2.0",
    ),
    (
        "they are in two projects",
        &[],
        &[("a", &[NEEDS_ANY]), ("b", &[HAS_1])],
        "2.0/- 2.0/- 2.0/- 2.0/- 2.0/-",
    ),
    (
        "one is in the root",
        &[],
        &[(".", &[HAS_1]), ("a", &[NEEDS_ANY])],
        "-/2.0 -/2.0 -/2.0 -/2.0 -/2.0",
    ),
    (
        "the root needs it",
        &[],
        &[(".", &[NEEDS_ANY]), ("a", &[HAS_1])],
        "2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0",
    ),
    (
        "nothing narrows it in a later project",
        &[],
        &[("a", BOTH), ("b", &[NEEDS_ANY])],
        "1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 2.0/2.0",
    ),
    (
        "nothing narrows it in an earlier project",
        &[],
        &[("a", &[NEEDS_ANY]), ("b", BOTH)],
        "2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2 2.0/2.0",
    ),
    (
        "one narrows it in two projects",
        &[],
        &[("a", BOTH), ("b", BOTH)],
        "1.2/1.2 1.2/1.2 1.2/1.2 1.2/1.2 2.0/2.0",
    ),
    (
        "it is narrower in a later project",
        &[],
        &[("a", BOTH), ("b", &[NEEDS_ANY, HAS_1_1])],
        "1.2/1.1 1.2/1.1 1.2/1.1 1.2/1.1 2.0/2.0",
    ),
    (
        "one narrows it in the root alone",
        &[],
        &[(".", BOTH), ("a", &[NEEDS_ANY])],
        "1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 2.0/2.0",
    ),
    (
        "one narrows it below the root alone",
        &[],
        &[(".", &[NEEDS_ANY]), ("a", BOTH)],
        "2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2 2.0/2.0",
    ),
    (
        "one that narrows it comes with another peer",
        &[],
        &[("a", &[NEEDS_ANY, ("needs-gem-1", "1.0.0")])],
        "2.0 2.0 2.0 2.0 2.0",
    ),
    (
        "the one that needs it comes with another peer",
        &[],
        &[("a", &[HAS_1, ("needs-gem-2", "1.0.0")])],
        "2.0 2.0 2.0 2.0 2.0",
    ),
    // pnpm installs nothing here before 11.28.
    (
        "no range is left",
        &[],
        &[("a", &[NEEDS_1, HAS_2])],
        "1.2 1.2 1.2 1.2 1.2",
    ),
    (
        "two leave no range",
        &[],
        &[("a", &[NEEDS_ANY, HAS_1, HAS_2])],
        "2.0 2.0 2.0 2.0 2.0",
    ),
    // pnpm 10 and 11 fail here.
    (
        "no version is in the range that is left",
        &[],
        &[("a", &[NEEDS_1, ("has-1.3", "1.0.0")])],
        "1.2 1.2 1.2 1.2 1.2",
    ),
    (
        "one that narrows it comes",
        &[("a", &[NEEDS_ANY])],
        &[("a", BOTH)],
        "2.0 2.0 1.2 1.2 2.0",
    ),
    (
        "one that narrows it comes, and another project has a higher one",
        &[("a", &[NEEDS_ANY]), ("b", &[("core", "2.0.0")])],
        &[("a", BOTH), ("b", &[("core", "2.0.0")])],
        "2.0/- 2.0/- 1.2+2.0/- 1.2+2.0/- 2.0/-",
    ),
    (
        "one that narrows it comes, and another project has a lower one",
        &[("a", &[NEEDS_ANY]), ("b", &[("core", "1.0.0")])],
        &[("a", BOTH), ("b", &[("core", "1.0.0")])],
        "1.0/- 1.0/- 1.0/- 1.0/- 1.0/-",
    ),
    (
        "both come as another project loses a lower one",
        &[("a", &[]), ("b", &[("core", "1.1.0")])],
        &[("a", BOTH), ("b", &[])],
        "1.1/- 1.1/- 1.1/- 1.1/- 1.1/-",
    ),
    (
        "both come as another project loses a higher one",
        &[("a", &[]), ("b", &[("core", "2.0.0")])],
        &[("a", BOTH), ("b", &[])],
        "2.0/- 2.0/- 1.2/- 1.2/- 2.0/-",
    ),
    (
        "both stay as another project loses a higher one",
        &[("a", BOTH), ("b", &[("core", "2.0.0")])],
        &[("a", BOTH), ("b", &[])],
        "2.0/- 2.0/- 1.2/- 1.2/- 2.0/-",
    ),
    (
        "the one that needs it comes",
        &[("a", &[HAS_1])],
        &[("a", BOTH)],
        "1.2 1.2 1.2 1.2 2.0",
    ),
    (
        "the one that narrowed it goes",
        &[("a", BOTH)],
        &[("a", &[NEEDS_ANY])],
        "1.2 1.2 1.2 1.2 2.0",
    ),
    (
        "something else comes",
        &[("a", BOTH)],
        &[("a", &[NEEDS_ANY, HAS_1, ("other", "1.0.0")])],
        "1.2 1.2 1.2 1.2 2.0",
    ),
    (
        "one that narrows it comes in another project",
        &[("a", &[NEEDS_ANY])],
        &[("a", &[NEEDS_ANY]), ("b", &[HAS_1])],
        "2.0/- 2.0/- 2.0/- 2.0/- 2.0/-",
    ),
    (
        "the root has a range for it",
        &[],
        &[(".", &[("core", ">=1.0.0")]), ("a", BOTH)],
        "-/2.0 -/2.0 -/2.0 -/2.0 -/2.0",
    ),
    (
        "the project has it as a peer too",
        &[],
        &[("a", &[NEEDS_ANY, HAS_1, ("peer:core", "^2.0.0")])],
        "2.0 2.0 2.0 2.0 2.0",
    ),
    (
        "another project has a higher one",
        &[],
        &[("a", BOTH), ("b", &[("core", "2.0.0")])],
        "2.0/- 2.0/- 1.2/- 1.2/- 2.0/-",
    ),
    (
        "another project has a lower one",
        &[],
        &[("a", BOTH), ("b", &[("core", "1.0.0")])],
        "1.0/- 1.0/- 1.0/- 1.0/- 1.0/-",
    ),
    (
        "packages of another project have both",
        &[],
        &[
            ("a", BOTH),
            ("b", &[("pins-1.0", "1.0.0"), ("pins-2", "1.0.0")]),
        ],
        "2.0/- 2.0/- 1.0/- 1.0/- 2.0/-",
    ),
    (
        "another package has a higher one",
        &[],
        &[("a", &[NEEDS_ANY, HAS_1, ("pins-2", "1.0.0")])],
        "2.0 2.0 1.2 1.2 2.0",
    ),
    (
        "another package has a lower one",
        &[],
        &[("a", &[NEEDS_ANY, HAS_1, ("pins-1.0", "1.0.0")])],
        "1.0 1.0 1.0 1.0 1.0",
    ),
];

/// The projects, and what they get in each of [`RELEASES`].
const APART: &[(&str, Projects, &str)] = &[
    (
        "a later project needs a lower one",
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_1])],
        "2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2",
    ),
    (
        "an earlier project needs a lower one",
        &[("a", &[NEEDS_1]), ("b", &[NEEDS_ANY])],
        "1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 1.2/1.2",
    ),
    (
        "a project below the root needs a lower one",
        &[(".", &[NEEDS_ANY]), ("a", &[NEEDS_1])],
        "2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2",
    ),
    (
        "the root needs a lower one",
        &[(".", &[NEEDS_1]), ("a", &[NEEDS_ANY])],
        "1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 1.2/1.2",
    ),
    (
        "a third one needs a higher one",
        &[("a", &[NEEDS_1]), ("b", &[NEEDS_ANY]), ("c", &[NEEDS_2])],
        "1.2/2.0/2.0 1.2/2.0/2.0 1.2/2.0/2.0 1.2/2.0/2.0 1.2/1.2/2.0",
    ),
    (
        "each one needs a lower one than the project before it",
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_1]), ("c", &[NEEDS_1_1])],
        "2.0/1.2/1.1 2.0/1.2/1.1 2.0/1.2/1.1 2.0/1.2/1.1 2.0/1.2/1.1",
    ),
    (
        "each one needs a lower one than the project after it",
        &[("a", &[NEEDS_1_1]), ("b", &[NEEDS_1]), ("c", &[NEEDS_ANY])],
        "1.1/1.2/2.0 1.1/1.2/2.0 1.1/1.2/2.0 1.1/1.2/2.0 1.1/1.1/1.1",
    ),
    (
        "two packages of an earlier project agree on a lower one",
        &[("a", &[NEEDS_ANY, NEEDS_1]), ("b", &[NEEDS_ANY])],
        "1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 1.2/1.2",
    ),
    (
        "two packages of a later project agree on a lower one",
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_ANY, NEEDS_1])],
        "2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2",
    ),
    (
        "a later project needs it further down",
        &[("a", &[NEEDS_1]), ("b", &[("nests-needs-any", "1.0.0")])],
        "1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 1.2/1.2",
    ),
    (
        "a third one has a version for both",
        &[
            ("a", &[NEEDS_ANY]),
            ("b", &[NEEDS_1]),
            ("c", &[("core", "1.1.0")]),
        ],
        "1.1/1.1/- 1.1/1.1/- 1.1/1.1/- 1.1/1.1/- 1.1/1.1/-",
    ),
    // Up to 11.5, pnpm gives 2.0.0 to the first one, too, out of its range.
    (
        "a third one has a version for one of them",
        &[
            ("a", &[NEEDS_1]),
            ("b", &[NEEDS_ANY]),
            ("c", &[("core", "2.0.0")]),
        ],
        "1.2/2.0/- 1.2/2.0/- 1.2/2.0/- 1.2/2.0/- 1.2/2.0/-",
    ),
    // pnpm installs none for the first one.
    (
        "two packages of a project agree on none",
        &[("a", &[NEEDS_1, NEEDS_2]), ("b", &[NEEDS_ANY])],
        "1.2+2.0/2.0 1.2+2.0/2.0 1.2+2.0/2.0 1.2+2.0/2.0 1.2+2.0/2.0",
    ),
];

/// As [`Row`], where a package comes to a project whose peer the lockfile has. Up to 11.5,
/// pnpm binds the highest version that the lockfile has for all, out of range too. Nub goes
/// by the ranges there, in pnpm 10 with one version for a project whose first package admits it.
const ALIGNED: &[Row] = &[
    (
        "a second package of the project needs a lower one",
        &[("a", &[NEEDS_ANY])],
        &[("a", &[NEEDS_ANY, NEEDS_1])],
        "1.2 1.2+2.0 1.2 1.2 1.2",
    ),
    (
        "a second package of the project needs a lower one than was there",
        &[("a", &[NEEDS_1])],
        &[("a", &[NEEDS_1, NEEDS_1_1])],
        "1.1+1.2 1.1+1.2 1.1 1.1 1.1",
    ),
    (
        "a second package of the project admits a higher one",
        &[("a", &[NEEDS_1])],
        &[("a", &[NEEDS_1, NEEDS_ANY])],
        "1.2 1.2 1.2 1.2 1.2",
    ),
    (
        "a package of another project needs a lower one",
        &[("a", &[NEEDS_ANY]), ("b", &[])],
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_1])],
        "2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2",
    ),
    (
        "a package of an earlier project needs a lower one",
        &[("a", &[]), ("b", &[NEEDS_ANY])],
        &[("a", &[NEEDS_1]), ("b", &[NEEDS_ANY])],
        "1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 1.2/1.2",
    ),
    (
        "a second package needs a lower one than was there, beside another project",
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_1])],
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_1, NEEDS_1_1])],
        "2.0/1.1+1.2 2.0/1.1+1.2 2.0/1.1 2.0/1.1 2.0/1.1",
    ),
    (
        "a second package that another project has",
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_1])],
        &[("a", &[NEEDS_ANY, NEEDS_1]), ("b", &[NEEDS_1])],
        "1.2/1.2 1.2+2.0/1.2 1.2/1.2 1.2/1.2 1.2/1.2",
    ),
    (
        "a second package beside a project with the first one",
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_ANY])],
        &[("a", &[NEEDS_ANY, NEEDS_1]), ("b", &[NEEDS_ANY])],
        "1.2/2.0 1.2+2.0/2.0 1.2/2.0 1.2/2.0 1.2/1.2",
    ),
    (
        "an optional one beside a project with the first one",
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_ANY])],
        &[("a", BOTH), ("b", &[NEEDS_ANY])],
        "2.0/2.0 2.0/2.0 1.2/2.0 1.2/2.0 2.0/2.0",
    ),
    (
        "a second package needs a lower one than another project has itself",
        &[("a", &[NEEDS_ANY]), ("b", &[("core", "2.0.0")])],
        &[("a", &[NEEDS_ANY, NEEDS_1]), ("b", &[("core", "2.0.0")])],
        "1.2/- 1.2+2.0/- 1.2+2.0/- 1.2+2.0/- 1.2+2.0/-",
    ),
    (
        "a second package needs a higher one than another project has itself",
        &[("a", &[NEEDS_ANY]), ("b", &[("core", "1.1.0")])],
        &[("a", &[NEEDS_ANY, NEEDS_2]), ("b", &[("core", "1.1.0")])],
        "2.0/- 1.1+2.0/- 1.1+2.0/- 1.1+2.0/- 1.1+2.0/-",
    ),
    (
        "a third project comes to have a higher one itself",
        &[("a", &[NEEDS_1]), ("b", &[NEEDS_ANY]), ("c", &[])],
        &[
            ("a", &[NEEDS_1]),
            ("b", &[NEEDS_ANY]),
            ("c", &[("core", "2.0.0")]),
        ],
        "2.0/2.0/- 1.2/2.0/- 1.2/2.0/- 1.2/2.0/- 1.2/2.0/-",
    ),
    (
        "a second package needs a higher one than another project had itself",
        &[("a", &[NEEDS_ANY]), ("b", &[("core", "1.1.0")])],
        &[("a", &[NEEDS_ANY, NEEDS_2]), ("b", &[])],
        "2.0/- 1.1+2.0/- 2.0/- 2.0/- 2.0/-",
    ),
    (
        "the project loses its own, and others have lower ones",
        &[
            ("a", &[NEEDS_ANY, NEEDS_1, ("core", "2.0.0")]),
            ("b", &[("core", "1.1.0")]),
            ("c", &[("core", "1.2.0")]),
        ],
        &[
            ("a", &[NEEDS_ANY, NEEDS_1]),
            ("b", &[("core", "1.1.0")]),
            ("c", &[("core", "1.2.0")]),
        ],
        "2.0/-/- 1.2+2.0/-/- 1.2/-/- 1.2/-/- 1.2/-/-",
    ),
];

/// The lockfile has 1.2.0 for one project and 2.0.0 for another, which had it themselves.
const LOWER_IN_A: Projects = &[
    ("a", &[NEEDS_ANY, ("core", "1.2.0")]),
    ("b", &[NEEDS_ANY, ("core", "2.0.0")]),
];
const LOWER_IN_B: Projects = &[
    ("a", &[NEEDS_ANY, ("core", "2.0.0")]),
    ("b", &[NEEDS_ANY, ("core", "1.2.0")]),
];

const RECALLING: [&str; 6] = [
    "11.18.0", "11.28.12", "11.29.1", "12.20.0", "12.21.0", "12.30.1",
];

/// As [`Row`] in each of [`RECALLING`], with what a dedupe gives.
type Recalled = (
    &'static str,
    Projects,
    Projects,
    (&'static str, &'static str),
);

const RECALLED: &[Recalled] = &[
    (
        "both lose their own",
        LOWER_IN_A,
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_ANY])],
        (
            "2.0/2.0 1.2/2.0 1.2/2.0 2.0/2.0 1.2/1.2 1.2/1.2",
            "2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0 1.2/1.2 1.2/1.2",
        ),
    ),
    (
        "both lose their own, and the first one had the higher",
        LOWER_IN_B,
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_ANY])],
        (
            "2.0/2.0 2.0/1.2 2.0/1.2 2.0/2.0 2.0/2.0 2.0/2.0",
            "2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0",
        ),
    ),
    (
        "one keeps the higher",
        LOWER_IN_A,
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_ANY, ("core", "2.0.0")])],
        (
            "2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0",
            "2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0",
        ),
    ),
    (
        "the root comes to need it",
        LOWER_IN_A,
        &[
            (".", &[NEEDS_ANY]),
            ("a", &[NEEDS_ANY]),
            ("b", &[NEEDS_ANY]),
        ],
        (
            "2.0/2.0/2.0 2.0/1.2/2.0 2.0/1.2/2.0 2.0/2.0/2.0 2.0/2.0/2.0 2.0/2.0/2.0",
            "2.0/2.0/2.0 2.0/2.0/2.0 2.0/2.0/2.0 2.0/2.0/2.0 2.0/2.0/2.0 2.0/2.0/2.0",
        ),
    ),
    (
        "it is needed further down",
        &[
            ("a", &[("nests-needs-any", "1.0.0"), ("core", "1.2.0")]),
            ("b", &[("nests-needs-any", "1.0.0"), ("core", "2.0.0")]),
        ],
        &[
            ("a", &[("nests-needs-any", "1.0.0")]),
            ("b", &[("nests-needs-any", "1.0.0")]),
        ],
        (
            "2.0/2.0 1.2/2.0 1.2/2.0 2.0/2.0 1.2/1.2 1.2/1.2",
            "2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0 1.2/1.2 1.2/1.2",
        ),
    ),
    (
        "the one that narrowed it goes",
        &[("a", BOTH), ("b", &[NEEDS_ANY])],
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_ANY])],
        (
            "2.0/2.0 1.2/2.0 1.2/2.0 2.0/2.0 2.0/2.0 2.0/2.0",
            "2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0 2.0/2.0",
        ),
    ),
    (
        "an earlier project comes to need a lower one",
        &[("a", &[]), ("b", &[NEEDS_ANY])],
        &[("a", &[NEEDS_1]), ("b", &[NEEDS_ANY])],
        (
            "1.2/2.0 1.2/2.0 1.2/2.0 1.2/1.2 1.2/1.2 1.2/1.2",
            "1.2/2.0 1.2/2.0 1.2/2.0 1.2/1.2 1.2/1.2 1.2/1.2",
        ),
    ),
    (
        "an earlier project loses its own and needs a lower one",
        &[
            ("a", &[NEEDS_ANY, NEEDS_1, ("core", "2.0.0")]),
            ("b", &[NEEDS_ANY]),
        ],
        &[("a", &[NEEDS_ANY, NEEDS_1]), ("b", &[NEEDS_ANY])],
        (
            "1.2/2.0 1.2/2.0 1.2/2.0 1.2/1.2 1.2/1.2 1.2/1.2",
            "1.2/2.0 1.2/2.0 1.2/2.0 1.2/1.2 1.2/1.2 1.2/1.2",
        ),
    ),
];

/// `core` is there under another name. As [`Recalled`], in each of [`RELEASES`].
const ALIASED: &[Recalled] = &[
    (
        "another project had one so",
        &[("a", &[]), ("b", &[ALIAS])],
        &[("a", &[NEEDS_ANY]), ("b", &[])],
        ("1.2/- 1.2/- 1.2/- 1.2/- 1.2/-", SAME),
    ),
    (
        "an optional one takes it where another project had one so",
        &[("a", &[]), ("b", &[ALIAS])],
        &[("a", &[HAS_1]), ("b", &[])],
        ("1.2/- 1.2/- 1.2/- 1.2/- -/-", SAME),
    ),
    (
        "another project has a lower one so",
        &[],
        &[("a", &[NEEDS_ANY]), ("b", &[ALIAS])],
        ("1.2/- 1.2/- 1.2/- 1.2/- 1.2/-", SAME),
    ),
    (
        "a package of another project has a lower one so",
        &[],
        &[("a", &[NEEDS_ANY]), ("b", &[NESTS_ALIAS])],
        ("1.2/- 1.2/- 1.2/- 1.2/- 1.2/-", SAME),
    ),
    (
        "the project has a lower one so",
        &[],
        &[("a", &[NEEDS_ANY, ALIAS])],
        ("1.2 1.2 1.2 1.2 1.2", SAME),
    ),
    (
        "it is higher than the one that has its own name",
        &[],
        &[("a", &[NEEDS_ANY]), ("b", &[("core", "1.1.0"), ALIAS])],
        ("1.2/- 1.2/- 1.2/- 1.2/- 1.2/-", SAME),
    ),
    (
        "it is lower than the one that has its own name",
        &[],
        &[("a", &[NEEDS_ANY]), ("b", &[("core", "1.2.0"), LOW_ALIAS])],
        ("1.2/- 1.2/- 1.2/- 1.2/- 1.2/-", SAME),
    ),
    (
        "two projects need it in different ranges",
        &[],
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_1]), ("c", &[LOW_ALIAS])],
        ("1.1/1.1/- 1.1/1.1/- 1.1/1.1/- 1.1/1.1/- 1.1/1.1/-", SAME),
    ),
    (
        "an optional one takes it",
        &[],
        &[("a", &[HAS_1]), ("b", &[ALIAS])],
        ("1.2/- 1.2/- 1.2/- 1.2/- 1.2/-", SAME),
    ),
    (
        "an optional one takes it below another package",
        &[],
        &[("a", &[HAS_1]), ("b", &[NESTS_ALIAS])],
        ("1.2/- 1.2/- 1.2/- 1.2/- 1.2/-", SAME),
    ),
    (
        "an optional one takes the higher one",
        &[],
        &[("a", &[HAS_1]), ("b", &[("core", "1.1.0"), ALIAS])],
        ("1.2/- 1.2/- 1.2/- 1.2/- 1.2/-", SAME),
    ),
    (
        "the lockfile has it so",
        &[("a", &[]), ("b", &[ALIAS])],
        &[("a", &[NEEDS_ANY]), ("b", &[ALIAS])],
        ("1.2/- 1.2/- 1.2/- 1.2/- 1.2/-", SAME),
    ),
    (
        "the lockfile has it so for an optional one",
        &[("a", &[]), ("b", &[ALIAS])],
        &[("a", &[HAS_1]), ("b", &[ALIAS])],
        ("1.2/- 1.2/- 1.2/- 1.2/- 1.2/-", SAME),
    ),
    (
        "a lower one comes",
        &[("a", &[NEEDS_ANY]), ("b", &[])],
        &[("a", &[NEEDS_ANY]), ("b", &[ALIAS])],
        ("2.0/- 2.0/- 2.0/- 1.2/- 1.2/-", SAME),
    ),
    (
        "a higher one comes",
        &[("a", &[NEEDS_1]), ("b", &[("core", "1.1.0")])],
        &[("a", &[NEEDS_1]), ("b", &[("core", "1.1.0"), ALIAS])],
        (
            "1.2/- 1.1/- 1.1/- 1.1/- 1.1/-",
            "1.2/- 1.2/- 1.2/- 1.2/- 1.2/-",
        ),
    ),
    (
        "it goes",
        &[("a", &[NEEDS_ANY]), ("b", &[ALIAS])],
        &[("a", &[NEEDS_ANY]), ("b", &[])],
        ("1.2/- 1.2/- 1.2/- 1.2/- 1.2/-", SAME),
    ),
    (
        "the project loses its own, and a third one keeps it",
        &[
            ("a", &[NEEDS_ANY, NEEDS_1, ("core", "2.0.0")]),
            ("b", &[("core", "1.1.0"), ALIAS]),
            ("c", &[("core", "2.0.0")]),
        ],
        &[
            ("a", &[NEEDS_ANY, NEEDS_1]),
            ("b", &[("core", "1.1.0"), ALIAS]),
            ("c", &[("core", "2.0.0")]),
        ],
        // pnpm 10 and 11.5 leave both at 2.0.0, out of the range of one.
        (
            "2.0/-/- 1.2+2.0/-/- 1.2+2.0/-/- 1.2+2.0/-/- 1.2+2.0/-/-",
            "1.2/-/- 1.2/-/- 1.2/-/- 1.2/-/- 1.2/-/-",
        ),
    ),
    (
        "the project loses its own",
        &[
            ("a", &[NEEDS_ANY, NEEDS_1, ("core", "2.0.0")]),
            ("b", &[("core", "1.1.0")]),
            ("c", &[NESTS_ALIAS]),
        ],
        &[
            ("a", &[NEEDS_ANY, NEEDS_1]),
            ("b", &[("core", "1.1.0")]),
            ("c", &[NESTS_ALIAS]),
        ],
        // As above.
        (
            "2.0/-/- 1.2+2.0/-/- 1.2/-/- 1.2/-/- 1.2/-/-",
            "1.2/-/- 1.2/-/- 1.2/-/- 1.2/-/- 1.2/-/-",
        ),
    ),
];

/// `has-needs-1` has `needs-1` as an optional peer, which project `b` has with the `core` that it
/// needs. The root's isn't one.
const PEER_OF_A_PEER: Recalled = (
    "a package whose own peer the root has at another version is no peer",
    &[],
    &[
        (".", &[NEEDS_2]),
        ("a", &[("has-needs-1", "1.0.0")]),
        ("b", &[NEEDS_1, ("core", "1.2.0")]),
    ],
    ("2.0/-/1.2 2.0/-/1.2", SAME),
);

/// A package of the root needs one itself. As [`Recalled`], in the last three of [`RELEASES`].
const IN_THE_ROOT: &[Recalled] = &[
    (
        "a second package of the root needs a lower one",
        &[(".", &[NEEDS_ANY]), ("a", &[("core", "2.0.0")])],
        &[(".", &[NEEDS_ANY, NEEDS_1]), ("a", &[("core", "2.0.0")])],
        ("1.2+2.0/- 1.2+2.0/- 1.2+2.0/-", "1.2/- 1.2/- 1.2/-"),
    ),
    (
        "one beside an optional peer needs a lower one",
        &[(".", &[HAS_ANY]), ("a", &[("core", "2.0.0")])],
        &[(".", &[HAS_ANY, NEEDS_1]), ("a", &[("core", "2.0.0")])],
        ("1.2+2.0/- 1.2+2.0/- 1.2+2.0/-", "1.2/- 1.2/- 1.2/-"),
    ),
    (
        "one beside an optional peer needs a higher one",
        &[(".", &[HAS_ANY]), ("a", &[("core", "1.1.0")])],
        &[(".", &[HAS_ANY, NEEDS_2]), ("a", &[("core", "1.1.0")])],
        ("1.1+2.0/- 1.1+2.0/- 1.1+2.0/-", "2.0/- 2.0/- 2.0/-"),
    ),
    (
        "an optional peer beside another has a lower range",
        &[
            (".", &[HAS_ANY]),
            ("a", &[("core", "1.2.0")]),
            ("b", &[("core", "2.0.0")]),
        ],
        &[
            (".", &[HAS_ANY, HAS_1]),
            ("a", &[("core", "1.2.0")]),
            ("b", &[("core", "2.0.0")]),
        ],
        (
            "1.2+2.0/-/- 1.2+2.0/-/- 1.2+2.0/-/-",
            "1.2/-/- 1.2/-/- 1.2/-/-",
        ),
    ),
    (
        "another project's optional peer is lower than the root's",
        &[("a", &[HAS_ANY]), ("b", &[("core", "1.1.0")])],
        &[
            (".", &[HAS_2]),
            ("a", &[HAS_ANY]),
            ("b", &[("core", "1.1.0")]),
            ("c", &[("core", "2.0.0")]),
        ],
        (
            "2.0/1.1/-/- 2.0/1.1/-/- 2.0/1.1/-/-",
            "2.0/2.0/-/- 2.0/2.0/-/- 2.0/1.1/-/-",
        ),
    ),
    (
        "another project's optional peer is higher than the root's",
        &[("a", &[HAS_ANY]), ("b", &[("core", "2.0.0")])],
        &[
            (".", &[HAS_1]),
            ("a", &[HAS_ANY]),
            ("b", &[("core", "2.0.0")]),
            ("c", &[("core", "1.2.0")]),
        ],
        ("1.2/2.0/-/- 1.2/2.0/-/- 1.2/2.0/-/-", SAME),
    ),
    (
        "the peer of another project is there",
        &[("a", &[NEEDS_ANY]), ("b", &[("core", "2.0.0")])],
        &[
            (".", &[NEEDS_1]),
            ("a", &[NEEDS_ANY]),
            ("b", &[("core", "2.0.0")]),
        ],
        ("1.2/2.0/- 1.2/2.0/- 1.2/2.0/-", SAME),
    ),
    (
        "the optional peer of another project is there",
        &[("a", &[HAS_ANY]), ("b", &[("core", "2.0.0")])],
        &[
            (".", &[NEEDS_1]),
            ("a", &[HAS_ANY]),
            ("b", &[("core", "2.0.0")]),
        ],
        ("1.2/2.0/- 1.2/2.0/- 1.2/2.0/-", SAME),
    ),
    (
        "the optional peer of another project has a lower one",
        &[("a", &[HAS_ANY]), ("b", &[("core", "1.1.0")])],
        &[
            (".", &[NEEDS_2]),
            ("a", &[HAS_ANY]),
            ("b", &[("core", "1.1.0")]),
        ],
        (
            "2.0/1.1/- 2.0/1.1/- 2.0/1.1/-",
            "2.0/2.0/- 2.0/2.0/- 2.0/1.1/-",
        ),
    ),
    (
        "the optional peer of another project comes with it",
        &[],
        &[
            (".", &[NEEDS_1]),
            ("a", &[HAS_ANY]),
            ("b", &[("core", "2.0.0")]),
        ],
        ("1.2/2.0/- 1.2/2.0/- 1.2/2.0/-", SAME),
    ),
    (
        "an optional peer comes that takes a lower one",
        &[
            ("a", &[HAS_ANY]),
            ("b", &[("core", "1.2.0")]),
            ("c", &[("core", "2.0.0")]),
        ],
        &[
            (".", &[HAS_1]),
            ("a", &[HAS_ANY]),
            ("b", &[("core", "1.2.0")]),
            ("c", &[("core", "2.0.0")]),
        ],
        ("1.2/2.0/-/- 1.2/2.0/-/- 1.2/2.0/-/-", SAME),
    ),
    (
        "the other projects need a higher one, one of them later",
        &[],
        &[
            (".", &[NEEDS_1]),
            ("a", &[("needs-gem-2", "1.0.0")]),
            ("b", &[NEEDS_ANY]),
        ],
        ("1.2/2.0/2.0 1.2/2.0/2.0 1.2/1.2/1.2", SAME),
    ),
];

/// Where the project of the peer that is there gets no pick of its own.
const BESIDE_THE_ROOT: &[Recalled] = &[(
    "the peer of another project is there",
    &[("a", &[NEEDS_ANY]), ("b", &[("core", "2.0.0")])],
    &[
        (".", &[NEEDS_1]),
        ("a", &[NEEDS_ANY]),
        ("b", &[("core", "2.0.0")]),
    ],
    ("1.2/2.0/- 1.2/2.0/- 1.2/2.0/-", SAME),
)];

const SHARING: [&str; 5] = ["11.28.0", "11.28.7", "11.29.1", "12.16.0", "12.30.1"];

/// Which packages of a project are looked at together. As [`Recalled`], in each of
/// [`SHARING`].
const TOGETHER: &[Recalled] = &[
    (
        "two peers bring packages that need it",
        &[],
        &[("a", TWO_GEMS)],
        ("1.2 1.2 1.2 1.2 1.2", SAME),
    ),
    (
        "two peers bring packages that need it, and the project loses its own",
        &[("a", &[TWO_GEMS[0], TWO_GEMS[1], ("core", "2.0.0")])],
        &[("a", TWO_GEMS)],
        ("1.2 1.2 1.2 1.2 1.2", SAME),
    ),
    (
        "one needs it in place of a dependency",
        &[("a", &[NEEDS_ANY])],
        &[("a", &[NEEDS_ANY, NEEDS_OR_BRINGS_1_1])],
        ("1.1 1.1 1.1 1.1 1.1", SAME),
    ),
    (
        "one that another project had before needs it in place of a dependency",
        &[],
        &[
            ("a", &[NEEDS_OR_BRINGS_1_1]),
            ("b", &[NEEDS_2]),
            ("c", &[NEEDS_ANY, NEEDS_OR_BRINGS_1_1]),
        ],
        (
            "1.1/2.0/1.1 1.1/2.0/1.1 1.1/2.0/1.1 1.1/2.0/1.1 1.1/2.0/1.1",
            SAME,
        ),
    ),
    (
        "one has a dependency in place of it",
        &[("a", &[NEEDS_ANY])],
        &[("a", &[NEEDS_ANY, ("has-or-brings-1.1", "1.0.0")])],
        ("1.1+2.0 1.1 1.1 1.1 1.1", SAME),
    ),
    (
        "one that needs any has a narrower dependency in place of it",
        &[],
        &[
            ("a", &[NEEDS_ANY_OR_BRINGS_1_1, HAS_1]),
            ("b", &[NEEDS_ANY]),
        ],
        ("1.2/2.0 1.2/2.0 1.2/2.0 2.0/2.0 2.0/2.0", SAME),
    ),
    (
        "the same, beside one that needs a lower one in another project",
        &[],
        &[("a", &[NEEDS_ANY_OR_BRINGS_1_1]), ("b", &[NEEDS_1])],
        ("2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2", SAME),
    ),
    (
        "two need it, and a peer brings another one",
        &[],
        &[("a", &[NEEDS_1_1, NEEDS_1, TWO_GEMS[1]])],
        ("1.1 1.1 1.1 1.1 1.1", SAME),
    ),
    (
        "two come, and a peer had brought another one",
        &[("a", &[TWO_GEMS[1]])],
        &[("a", &[TWO_GEMS[1], NEEDS_1_1, NEEDS_1])],
        ("1.1 1.1 1.1 1.1 1.1", SAME),
    ),
    (
        "the lockfile alone has the one that was picked, and a lower one is needed",
        &[
            (".", &[TWO_GEMS[1]]),
            ("a", &[("nests-needs-any", "1.0.0")]),
            ("b", &[NEEDS_ANY]),
        ],
        &[
            (".", &[TWO_GEMS[1]]),
            ("a", &[("nests-needs-any", "1.0.0")]),
            ("b", &[NEEDS_ANY, NEEDS_1_1]),
        ],
        (
            "2.0/2.0/1.1 1.1/2.0/1.1 1.1/2.0/1.1 2.0/2.0/1.1 2.0/2.0/1.1",
            SAME,
        ),
    ),
    (
        "a peer had brought one, and another peer brings one",
        &[("a", &[TWO_GEMS[1]])],
        &[("a", TWO_GEMS)],
        ("1.2 1.2 1.2 1.2 1.2", SAME),
    ),
];

const NEEDS_OR_BRINGS_1_1: (&str, &str) = ("needs-or-brings-1.1", "1.0.0");
const NEEDS_ANY_OR_BRINGS_1_1: (&str, &str) = ("needs-any-or-brings-1.1", "1.0.0");

const TWO_GEMS: &[(&str, &str)] = &[("needs-gem-0", "1.0.0"), ("needs-gem-2", "1.0.0")];

const COMING_FIRST: [&str; 7] = [
    "11.18.0", "11.28.0", "11.28.7", "11.29.1", "12.0.0", "12.16.0", "12.30.1",
];

/// The tree and the lockfile have different versions. As [`Recalled`], in each of
/// [`COMING_FIRST`].
const BROUGHT: &[Recalled] = &[
    (
        "there is none, and the first project needs a lower one",
        &[],
        &[("a", &[NEEDS_1]), ("b", &[NEEDS_ANY])],
        (
            "1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 1.2/1.2 1.2/1.2 1.2/1.2",
            SAME,
        ),
    ),
    (
        "the tree has a higher one",
        &[("a", &[]), ("b", &[("core", "1.1.0")])],
        &[("a", &[NEEDS_ANY, NEEDS_1]), ("b", &[("core", "1.2.0")])],
        ("1.2/- 1.2/- 1.2/- 1.2/- 1.2/- 1.2/- 1.2/-", SAME),
    ),
    (
        "the tree has a lower one",
        &[("a", &[]), ("b", &[("core", "1.2.0")])],
        &[("a", &[NEEDS_ANY, NEEDS_1]), ("b", &[("core", "1.1.0")])],
        ("1.2/- 1.2/- 1.1/- 1.1/- 1.2/- 1.1/- 1.1/-", SAME),
    ),
    (
        "the tree has one that is out of range",
        &[("a", &[]), ("b", &[("core", "1.1.0")])],
        &[("a", &[NEEDS_ANY, NEEDS_1]), ("b", &[("core", "2.0.0")])],
        ("1.1/- 1.1/- 1.1/- 1.1/- 1.1/- 1.1/- 1.1/-", SAME),
    ),
    (
        "a lower one comes",
        &[("a", &[NEEDS_1]), ("b", &[NEEDS_ANY]), ("c", &[])],
        &[
            ("a", &[NEEDS_1]),
            ("b", &[NEEDS_ANY]),
            ("c", &[("core", "1.1.0")]),
        ],
        (
            "1.2/2.0/- 1.2/2.0/- 1.1/1.1/- 1.1/1.1/- 1.2/1.2/- 1.1/1.1/- 1.1/1.1/-",
            SAME,
        ),
    ),
    (
        "a lower one comes, and the first project needs any",
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_1]), ("c", &[])],
        &[
            ("a", &[NEEDS_ANY]),
            ("b", &[NEEDS_1]),
            ("c", &[("core", "1.1.0")]),
        ],
        (
            "2.0/1.2/- 2.0/1.2/- 1.1/1.1/- 1.1/1.1/- 2.0/1.2/- 1.1/1.1/- 1.1/1.1/-",
            SAME,
        ),
    ),
    (
        "what a later project had from another one goes",
        &[
            ("a", &[NEEDS_1]),
            ("b", &[NEEDS_ANY]),
            ("c", &[("core", "2.0.0")]),
        ],
        &[("a", &[NEEDS_1]), ("b", &[NEEDS_ANY]), ("c", &[])],
        (
            "1.2/2.0/- 1.2/2.0/- 1.2/2.0/- 1.2/2.0/- 1.2/2.0/- 1.2/1.2/- 1.2/1.2/-",
            SAME,
        ),
    ),
    // The first project goes on with the lockfile's version for it, which no package brings.
    (
        "a peer brings one to a project beside one that loses its own",
        &[
            ("a", &[NEEDS_1, ("core", "1.1.0")]),
            ("b", &[]),
            ("c", &[("core", "1.2.0")]),
        ],
        &[("a", &[NEEDS_1]), ("b", &[TWO_GEMS[0]]), ("c", &[])],
        (
            "1.2/1.2/- 1.2/1.2/- 1.2/1.2/- 1.1/1.2/- 1.2/1.2/- 1.2/1.2/- 1.1/1.1/-",
            "1.2/1.2/- 1.2/1.2/- 1.2/1.2/- 1.2/1.2/- 1.2/1.2/- 1.2/1.2/- 1.1/1.1/-",
        ),
    ),
];

const TURNS: [&str; 4] = ["11.29.1", "12.0.0", "12.16.0", "12.30.1"];

/// What a peer of a project brings has the peer, too: at once for the projects after that one
/// in pnpm 12, once all projects have theirs in pnpm 11. As [`Recalled`], in each of
/// [`TURNS`].
const IN_TURN: &[Recalled] = &[
    (
        "the first project's needs any",
        &[],
        &[("a", &[TWO_GEMS[1]]), ("b", &[NEEDS_1])],
        ("1.2/1.2 2.0/1.2 2.0/1.2 2.0/1.2", SAME),
    ),
    (
        "the second one's needs any",
        &[],
        &[("a", &[NEEDS_1]), ("b", &[TWO_GEMS[1]])],
        ("1.2/1.2 1.2/1.2 1.2/1.2 1.2/1.2", SAME),
    ),
    (
        "the second project needs a lower one",
        &[],
        &[("a", &[TWO_GEMS[0]]), ("b", &[NEEDS_1_1])],
        ("1.1/1.1 1.2/1.1 1.2/1.1 1.2/1.1", SAME),
    ),
    (
        "the second project needs any",
        &[],
        &[("a", &[TWO_GEMS[0]]), ("b", &[NEEDS_ANY])],
        ("1.2/2.0 1.2/1.2 1.2/1.2 1.2/1.2", SAME),
    ),
    (
        "the second one needs a lower one, the third any",
        &[],
        &[
            ("a", &[TWO_GEMS[0]]),
            ("b", &[NEEDS_1_1]),
            ("c", &[NEEDS_ANY]),
        ],
        ("1.1/1.1/2.0 1.2/1.1/1.2 1.2/1.1/1.2 1.2/1.1/1.2", SAME),
    ),
    (
        "the third one needs a higher one",
        &[],
        &[("a", &[TWO_GEMS[1]]), ("b", &[NEEDS_1]), ("c", &[NEEDS_2])],
        ("2.0/1.2/2.0 2.0/1.2/2.0 2.0/1.2/2.0 2.0/1.2/2.0", SAME),
    ),
    (
        "something else comes after that",
        &[
            ("a", &[TWO_GEMS[0]]),
            ("b", &[NEEDS_1_1]),
            ("c", &[NEEDS_ANY]),
        ],
        &[
            ("a", &[TWO_GEMS[0]]),
            ("b", &[NEEDS_1_1]),
            ("c", &[NEEDS_ANY, ("other", "1.0.0")]),
        ],
        ("1.1/1.1/2.0 1.2/1.1/1.2 1.2/1.1/1.2 1.2/1.1/1.2", SAME),
    ),
];

/// The project or the root had a version that is out of range, and drops it. As [`Recalled`],
/// in each of [`COMING_FIRST`].
const OUT_OF_RANGE: &[Recalled] = &[
    (
        "the project drops it",
        &[("a", &[NEEDS_1, ("core", "2.0.0")])],
        &[("a", &[NEEDS_1])],
        ("1.2 1.2 1.2 1.2 1.2 1.2 1.2", SAME),
    ),
    (
        "the root drops it",
        &[(".", &[("core", "2.0.0")]), ("a", &[NEEDS_1])],
        &[(".", &[]), ("a", &[NEEDS_1])],
        ("-/1.2 -/1.2 -/1.2 -/1.2 -/1.2 -/1.2 -/1.2", SAME),
    ),
    (
        "another project goes on with it",
        &[
            ("a", &[NEEDS_1, ("core", "2.0.0")]),
            ("b", &[NEEDS_1, ("core", "2.0.0")]),
        ],
        &[("a", &[NEEDS_1]), ("b", &[NEEDS_1, ("core", "2.0.0")])],
        (
            "1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0",
            SAME,
        ),
    ),
    (
        "another project has a lower one",
        &[
            ("a", &[NEEDS_1, ("core", "2.0.0")]),
            ("b", &[("core", "1.1.0")]),
        ],
        &[("a", &[NEEDS_1]), ("b", &[("core", "1.1.0")])],
        ("1.1/- 1.1/- 1.1/- 1.1/- 1.1/- 1.1/- 1.1/-", SAME),
    ),
    (
        "a package that needs any had it as well",
        &[("a", &[NEEDS_1, NEEDS_ANY, ("core", "2.0.0")])],
        &[("a", &[NEEDS_1, NEEDS_ANY])],
        ("1.2 1.2 1.2 1.2 1.2 1.2 1.2", SAME),
    ),
    (
        "a package that needs any comes in the next project",
        &[("a", &[NEEDS_1, ("core", "2.0.0")]), ("b", &[])],
        &[("a", &[NEEDS_1]), ("b", &[NEEDS_ANY])],
        (
            "1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 1.2/1.2 1.2/1.2",
            SAME,
        ),
    ),
    (
        "the same, and a third one has a lower one now",
        &[("a", &[NEEDS_1, ("core", "2.0.0")]), ("b", &[]), ("c", &[])],
        &[
            ("a", &[NEEDS_1]),
            ("b", &[NEEDS_ANY]),
            ("c", &[("core", "1.1.0")]),
        ],
        (
            "1.1/2.0/- 1.1/2.0/- 1.1/1.1/- 1.1/1.1/- 1.1/2.0/- 1.1/1.1/- 1.1/1.1/-",
            SAME,
        ),
    ),
    (
        "so had one in the next project",
        &[
            ("a", &[NEEDS_1, ("core", "2.0.0")]),
            ("b", &[NEEDS_ANY, ("core", "2.0.0")]),
        ],
        &[("a", &[NEEDS_1]), ("b", &[NEEDS_ANY])],
        (
            "1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 1.2/2.0 1.2/1.2 1.2/1.2",
            SAME,
        ),
    ),
    (
        "so had one in the project before",
        &[
            ("a", &[NEEDS_ANY, ("core", "2.0.0")]),
            ("b", &[NEEDS_1, ("core", "2.0.0")]),
        ],
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_1])],
        (
            "2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2 2.0/1.2",
            SAME,
        ),
    ),
];

/// More of [`ALIASED`], in each of [`COMING_FIRST`].
const ALIASED_BESIDE: &[Recalled] = &[
    (
        "the alias is out of range for one of two",
        &[],
        &[("a", &[NEEDS_ANY, NEEDS_1]), ("b", &[HIGH_ALIAS])],
        ("1.2/- 1.2/- 1.2/- 1.2/- 1.2/- 1.2/- 1.2/-", SAME),
    ),
    (
        "the alias is out of range for the second project",
        &[],
        &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_1]), ("c", &[HIGH_ALIAS])],
        (
            "2.0/1.2/- 2.0/1.2/- 2.0/1.2/- 2.0/1.2/- 2.0/1.2/- 2.0/1.2/- 2.0/1.2/-",
            SAME,
        ),
    ),
    (
        "the alias is out of range for the first project",
        &[],
        &[("a", &[NEEDS_1]), ("b", &[NEEDS_ANY]), ("c", &[HIGH_ALIAS])],
        (
            "1.2/2.0/- 1.2/2.0/- 1.2/2.0/- 1.2/2.0/- 1.2/2.0/- 1.2/2.0/- 1.2/2.0/-",
            SAME,
        ),
    ),
    (
        "the alias is another package elsewhere",
        &[],
        &[
            ("a", &[NEEDS_ANY]),
            ("b", &[ALIAS]),
            ("c", &[("old", "npm:another@3.0.0")]),
        ],
        (
            "1.2/-/- 1.2/-/- 1.2/-/- 1.2/-/- 1.2/-/- 1.2/-/- 1.2/-/-",
            SAME,
        ),
    ),
    (
        "a higher one goes as an optional peer comes",
        &[("a", &[]), ("b", &[LOW_ALIAS]), ("c", &[("core", "1.2.0")])],
        &[("a", &[HAS_1]), ("b", &[LOW_ALIAS]), ("c", &[])],
        (
            "1.2/-/- 1.2/-/- 1.1/-/- 1.1/-/- 1.2/-/- 1.1/-/- 1.1/-/-",
            SAME,
        ),
    ),
    (
        "a higher one goes that an optional peer had",
        &[
            ("a", &[HAS_1]),
            ("b", &[LOW_ALIAS]),
            ("c", &[("core", "1.2.0")]),
        ],
        &[("a", &[HAS_1]), ("b", &[LOW_ALIAS]), ("c", &[])],
        (
            "1.2/-/- 1.2/-/- 1.1/-/- 1.1/-/- 1.2/-/- 1.1/-/- 1.1/-/-",
            SAME,
        ),
    ),
    (
        "a higher one goes as a needed peer comes",
        &[("a", &[]), ("b", &[LOW_ALIAS]), ("c", &[("core", "1.2.0")])],
        &[("a", &[NEEDS_ANY]), ("b", &[LOW_ALIAS]), ("c", &[])],
        (
            "1.2/-/- 1.2/-/- 1.1/-/- 1.1/-/- 1.2/-/- 1.1/-/- 1.1/-/-",
            SAME,
        ),
    ),
    (
        "the project had another package under the peer's name",
        &[("a", &[NEEDS_1, NAMESAKE]), ("b", &[("core", "1.1.0")])],
        &[("a", &[NEEDS_1]), ("b", &[])],
        ("1.1/- 1.1/- 1.1/- 1.1/- 1.1/- 1.1/- 1.1/-", SAME),
    ),
];

const HIGH_ALIAS: (&str, &str) = ("old", "npm:core@2.0.0");
const NAMESAKE: (&str, &str) = ("core", "npm:other@1.0.0");
/// Projects with another package as `core`, at its versions.
const NAMESAKES: Projects = &[
    ("0", &[("core", "npm:other@1.1.0")]),
    ("1", &[("core", "npm:other@1.2.0")]),
    ("2", &[("core", "npm:other@2.0.0")]),
];

fn registry() -> Vec<(String, Packument)> {
    let needs = |name: &str, range| (name.to_string(), required_peer(name, "core", range));
    let has = |name, range| pkg(name, "1.0.0", &[("core", range)], &[]);
    let depends = |name, on: &[(&str, &str)]| pkg(name, "1.0.0", &[], on);
    let versions = ["1.0.0", "1.1.0", "1.2.0", "2.0.0"];
    let mut needs_or_brings = required_peer("needs-or-brings-1.1", "core", "~1.1.0");
    let mut needs_any_or_brings = required_peer("needs-any-or-brings-1.1", "core", ">=1.0.0");
    let packuments = [&mut needs_or_brings, &mut needs_any_or_brings];
    for meta in packuments
        .into_iter()
        .flat_map(|it| it.versions.values_mut())
    {
        meta.dependencies.insert("core".into(), "~1.1.0".into());
    }
    vec![
        ("core".into(), make_packument("core", &versions, "2.0.0")),
        needs("needs-any", ">=1.0.0"),
        needs("needs-1", "^1.0.0"),
        needs("needs-1.1", "~1.1.0"),
        needs("needs-2", "^2.0.0"),
        needs("needs-1-or-2", "^1.0.0 || ^2.0.0"),
        has("has-any", ">=1.0.0"),
        has("has-1", "^1.0.0"),
        has("has-1.1", "~1.1.0"),
        has("has-1.3", "~1.3.0"),
        has("has-2", "^2.0.0"),
        has("has-1.1-or-2", "~1.1.0 || ^2.0.0"),
        (
            "needs-gem-1".into(),
            required_peer("needs-gem-1", "gem-1", "^1.0.0"),
        ),
        (
            "needs-gem-2".into(),
            required_peer("needs-gem-2", "gem-2", "^1.0.0"),
        ),
        (
            "needs-gem-0".into(),
            required_peer("needs-gem-0", "gem-0", "^1.0.0"),
        ),
        ("needs-or-brings-1.1".into(), needs_or_brings),
        ("needs-any-or-brings-1.1".into(), needs_any_or_brings),
        (
            "another".into(),
            make_packument("another", &["3.0.0"], "3.0.0"),
        ),
        pkg(
            "has-or-brings-1.1",
            "1.0.0",
            &[("core", "~1.1.0")],
            &[("core", "~1.1.0")],
        ),
        pkg("has-needs-1", "1.0.0", &[("needs-1", "^1.0.0")], &[]),
        depends("gem-0", &[NEEDS_1]),
        depends("gem-1", &[HAS_1]),
        depends("gem-2", &[NEEDS_ANY]),
        depends("nests-has-1", &[HAS_1]),
        depends("nests-needs-any", &[NEEDS_ANY]),
        depends("nests-both", BOTH),
        depends("pins-1.0", &[("core", "1.0.0")]),
        depends("pins-2", &[("core", "2.0.0")]),
        depends("nests-alias", &[ALIAS]),
        ("other".into(), make_packument("other", &versions, "2.0.0")),
    ]
}

/// The versions of `core` that the packages of `project` have for their peer.
fn peers_of(graph: &LockfileGraph, project: &str) -> String {
    let mut open: Vec<&str> = Vec::new();
    open.extend(graph.importers[project].iter().map(|dep| &*dep.dep_path));
    let mut versions = BTreeSet::new();
    while let Some(package) = open.pop().map(|key| &graph.packages[key]) {
        let core = package.dependencies.get("core");
        if package.peer_dependencies.contains_key("core") {
            versions.insert(core.map_or("-", |version| version.strip_suffix(".0").unwrap()));
        }
        let below = package.dependencies.iter();
        open.extend(below.map(|(name, tail)| {
            let (key, _) = (graph.packages)
                .get_key_value(&graph.edge_target(name, tail).unwrap())
                .unwrap();
            key.as_str()
        }));
    }
    let versions: Vec<&str> = versions.into_iter().collect();
    match versions.is_empty() {
        true => "-".to_string(),
        false => versions.join("+"),
    }
}

/// [`peers_of`] each of `projects`.
fn peers_of_all(graph: &LockfileGraph, projects: &[(&str, Vec<(&str, &str)>)]) -> String {
    let projects = projects.iter().map(|(project, _)| peers_of(graph, project));
    projects.collect::<Vec<_>>().join("/")
}

#[tokio::test]
async fn each_project_gets_a_missing_peer_in_the_range_of_its_own_packages_as_in_pnpm() {
    for (name, projects, expected) in APART {
        let projects = owned(projects);
        let mut got = Vec::new();
        for pnpm in RELEASES {
            let resolver = |dedupe| resolver_of(pnpm, dedupe, registry());
            let fresh = resolve(resolver(false), &projects, None).await;
            let taken = peers_of_all(&fresh, &projects);
            let again = resolve(resolver(false), &projects, Some(&fresh)).await;
            let deduped = lockfile_gives_versions(resolver(true), &fresh);
            let deduped = resolve(deduped, &projects, None).await;
            // pnpm 10 then binds what another project depends on, whatever the range.
            let has_its_own = expected.ends_with('-') && pnpm == "10.34.10";
            for (graph, by) in [(again, "an install"), (deduped, "a dedupe")] {
                if has_its_own && by == "an install" {
                    continue;
                }
                let kept = peers_of_all(&graph, &projects);
                assert_eq!(kept, taken, "{name}, {pnpm}, after {by}");
            }
            got.push(taken);
        }
        assert_eq!(got.join(" "), *expected, "{name}, for {RELEASES:?}");
    }
}

#[tokio::test]
async fn the_packages_of_a_project_share_a_version_that_the_lockfile_has_as_in_pnpm() {
    for (name, before, after, expected) in ALIGNED {
        let (before, after) = (owned(before), owned(after));
        let mut got = Vec::new();
        for pnpm in RELEASES {
            let resolver = || resolver_of(pnpm, false, registry());
            let locked = resolve(resolver(), &before, None).await;
            let installed = resolve(resolver(), &after, Some(&locked)).await;
            let taken = peers_of_all(&installed, &after);
            // pnpm 10 then binds what another project depends on, whatever the range.
            if !(expected.ends_with('-') && pnpm == "10.34.10") {
                let again = resolve(resolver(), &after, Some(&installed)).await;
                assert_eq!(peers_of_all(&again, &after), taken, "{name}, {pnpm}, again");
            }
            got.push(taken);
        }
        assert_eq!(got.join(" "), *expected, "{name}, for {RELEASES:?}");
    }
}

#[tokio::test]
async fn a_required_peer_is_in_the_range_of_the_optional_ones_where_it_is_in_pnpm() {
    for (name, before, after, expected) in ROWS {
        let (before, after) = (owned(before), owned(after));
        let peers = |graph: &LockfileGraph| peers_of_all(graph, &after);
        let mut got = Vec::new();
        for pnpm in RELEASES {
            let resolver = |dedupe| resolver_of(pnpm, dedupe, registry());
            let locked = resolve(resolver(false), &before, None).await;
            let installed = resolve(resolver(false), &after, Some(&locked)).await;
            let again = resolve(resolver(false), &after, Some(&installed)).await;
            let deduped = lockfile_gives_versions(resolver(true), &locked);
            let deduped = resolve(deduped, &after, None).await;
            let taken = peers(&installed);
            let mut kept = taken.clone();
            // pnpm 10 gives every project the highest one that the lockfile has.
            if let ("10.34.10", Some(highest)) = (pnpm, taken.split('/').max()) {
                let kept_by = |peer| if peer == "-" { peer } else { highest };
                kept = taken.split('/').map(kept_by).collect::<Vec<_>>().join("/");
            }
            assert_eq!(peers(&again), kept, "{name}, {pnpm}, installed again");
            // It doesn't leave one of them on another version.
            let shared = taken.replace("1.2+2.0", "1.2");
            assert_eq!(peers(&deduped), shared, "{name}, {pnpm}, by a dedupe");
            if before.is_empty() {
                let fresh = resolve(resolver(false), &after, None).await;
                assert_eq!(peers(&fresh), taken, "{name}, {pnpm}, without a lockfile");
            }
            got.push(taken);
        }
        assert_eq!(got.join(" "), *expected, "{name}, for {RELEASES:?}");
    }
}

#[tokio::test]
async fn a_missing_peer_stays_where_the_lockfile_has_it_for_the_project_as_in_pnpm() {
    // A version without dependencies can stay for another reason, too.
    for core_depends in [false, true] {
        for (name, before, after, (installs, dedupes)) in RECALLED {
            let (before, after) = (owned(before), owned(after));
            let peers = |graph: &LockfileGraph| peers_of_all(graph, &after);
            let (mut installed, mut deduped) = (Vec::new(), Vec::new());
            for pnpm in RECALLING {
                let resolver = |dedupe| {
                    let mut packuments = registry();
                    let core = packuments.iter_mut().find(|(name, _)| name == "core");
                    for version in core
                        .unwrap()
                        .1
                        .versions
                        .values_mut()
                        .filter(|_| core_depends)
                    {
                        let on = ("other".to_string(), "1.0.0".to_string());
                        version.dependencies.insert(on.0, on.1);
                    }
                    resolver_of(pnpm, dedupe, packuments)
                };
                let locked = resolve(resolver(false), &before, None).await;
                let taken = resolve(resolver(false), &after, Some(&locked)).await;
                let again = resolve(resolver(false), &after, Some(&taken)).await;
                assert_eq!(
                    peers(&again),
                    peers(&taken),
                    "{name}, {pnpm}, installed again"
                );
                installed.push(peers(&taken));
                let resolver = lockfile_gives_versions(resolver(true), &locked);
                deduped.push(peers(&resolve(resolver, &after, None).await));
            }
            let case = format!("{name}, core depends: {core_depends}, for {RECALLING:?}");
            assert_eq!(installed.join(" "), *installs, "{case}");
            assert_eq!(deduped.join(" "), *dedupes, "{case}, by a dedupe");
        }
    }
}

/// Check what an install and a dedupe give in each of `releases`.
async fn check(table: &[Recalled], releases: &[&str]) {
    check_beside([&[], &[]], table, releases).await;
}

/// As [`check`], in a workspace that also had and has these `others`.
async fn check_beside(others: [Projects; 2], table: &[Recalled], releases: &[&str]) {
    let mut wrong = Vec::new();
    for (name, before, after, (installs, dedupes)) in table {
        let is_new = before.is_empty();
        let [had, has] = others.map(owned);
        let (before, all) = ([had, owned(before)].concat(), [has, owned(after)].concat());
        let after = owned(after);
        let mut got = [Vec::new(), Vec::new()];
        for pnpm in releases {
            let resolver = |dedupe| resolver_of(pnpm, dedupe, registry());
            let locked = resolve(resolver(false), &before, None).await;
            let installed = resolve(resolver(false), &all, Some(&locked)).await;
            let deduped = lockfile_gives_versions(resolver(true), &locked);
            let deduped = resolve(deduped, &all, None).await;
            let taken = peers_of_all(&installed, &after);
            let fresh = resolve(resolver(false), &all, None).await;
            if is_new {
                assert_eq!(peers_of_all(&fresh, &after), taken, "{name}, {pnpm}, fresh");
            }
            // Only an alias ever says in a key what it is.
            for key in [&installed, &deduped, &fresh].map(|it| it.packages.keys()) {
                let mut key = key.filter(|key| key.contains("core@npm:core@"));
                assert_eq!(key.next(), None, "{name}, {pnpm}");
            }
            got[0].push(taken);
            got[1].push(peers_of_all(&deduped, &after));
        }
        let dedupes = if dedupes.is_empty() {
            installs
        } else {
            dedupes
        };
        for (got, expected) in got.iter().zip([installs, dedupes]) {
            if got.join(" ") != *expected {
                wrong.push(format!("{name}:\n  {}\n  {expected}", got.join(" ")));
            }
        }
    }
    assert!(wrong.is_empty(), "for {releases:?}:\n{}", wrong.join("\n"));
}

#[tokio::test]
async fn a_missing_peer_takes_a_version_that_is_installed_under_another_name_as_in_pnpm() {
    check(ALIASED, &RELEASES).await;
    check(ALIASED_BESIDE, &COMING_FIRST).await;
}

#[tokio::test]
async fn a_peer_of_a_peer_comes_with_its_project_or_after_all_projects_as_in_pnpm() {
    check(IN_TURN, &TURNS).await;
}

/// For what the root has from a folder, the package of that version is installed, and with it
/// comes a peer.
#[tokio::test]
async fn a_peer_of_what_the_root_has_from_a_folder_comes_with_its_project_as_in_pnpm() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("gem")).unwrap();
    let gem = r#"{ "name": "gem-0", "version": "1.0.0" }"#;
    std::fs::write(root.path().join("gem/package.json"), gem).unwrap();
    let projects = owned(&[
        (".", &[("gem-0", "link:./gem")]),
        ("a", &[("needs-gem-0", "1.0.0")]),
        ("b", &[NEEDS_ANY]),
    ]);
    for (pnpm, rule, expected) in [
        ("11.29.1", RootPathPeers::Version, "1.2/2.0"),
        ("12.0.0", RootPathPeers::FolderVersion, "1.2/1.2"),
        ("12.30.1", RootPathPeers::FolderVersion, "1.2/1.2"),
    ] {
        let resolver = resolver_of(pnpm, false, registry())
            .with_project_root(root.path().to_path_buf())
            .with_root_path_peers(rule);
        let graph = resolve(resolver, &projects, None).await;
        assert_eq!(peers_of_all(&graph, &projects[1..]), expected, "{pnpm}");
    }
}

#[tokio::test]
async fn a_peer_that_was_out_of_range_gets_a_version_in_range_as_in_pnpm() {
    check(OUT_OF_RANGE, &COMING_FIRST).await;
}

#[tokio::test]
async fn a_peer_that_is_installed_for_the_root_moves_no_other_one_as_in_pnpm() {
    check(IN_THE_ROOT, &RELEASES[2..]).await;
    check(&[PEER_OF_A_PEER], &["11.29.1", "12.30.1"]).await;
    // pnpm 10 and 11.5 give both the locked version, out of the range of the new one.
    check(BESIDE_THE_ROOT, &["10.34.10", "11.5.2", "12.0.0"]).await;
}

/// npm puts it into the `node_modules` of the root, where every project finds it.
#[tokio::test]
async fn a_peer_that_is_installed_for_the_root_is_there_for_all_projects_in_npm() {
    let core = ("core", "2.0.0");
    let projects = [
        (".", vec![NEEDS_1]),
        ("a", vec![HAS_ANY]),
        ("b", vec![core]),
    ];
    let resolver = resolver_of("12.30.1", false, registry());
    let resolver = resolver
        .with_version_weights(None)
        .with_peer_hoisting(PeerHoisting::Npm);
    let graph = resolve(resolver, &projects, None).await;
    assert_eq!(peers_of_all(&graph, &projects), "1.2/1.2/-");
}

/// The lockfile has all there is to know about that version, so its packument isn't read.
#[tokio::test]
async fn a_missing_peer_reads_nothing_about_a_version_that_the_lockfile_has_under_another_name() {
    let before = resolver_of("12.30.1", false, registry());
    let projects = [("a", vec![]), ("b", vec![ALIAS])];
    let locked = resolve(before, &projects, None).await;
    let others = registry().into_iter().filter(|(name, _)| name != "core");
    let projects = [("a", vec![NEEDS_ANY]), ("b", vec![ALIAS])];
    let graph = resolve(
        resolver_of("12.30.1", false, others),
        &projects,
        Some(&locked),
    )
    .await;
    assert_eq!(peers_of_all(&graph, &projects), "1.2/-");
}

/// `audit --fix` gives no peer a version that has a vulnerability, wherever one is.
#[tokio::test]
async fn a_missing_peer_takes_no_vulnerable_version() {
    let own = |version| ("core", version);
    for (name, before, after, expected) in [
        (
            "the tree has it under another name",
            [vec![], vec![ALIAS]],
            [vec![HAS_1], vec![ALIAS]],
            "-/-",
        ),
        (
            "the lockfile has it under another name",
            [vec![], vec![ALIAS]],
            [vec![HAS_1], vec![]],
            "-/-",
        ),
        (
            "the lockfile has it for the project",
            [vec![NEEDS_1, own("1.2.0")], vec![NEEDS_ANY, own("2.0.0")]],
            [vec![NEEDS_1], vec![NEEDS_ANY]],
            "1.1/2.0",
        ),
    ] {
        let of = |[a, b]: [Vec<_>; 2]| [("a", a), ("b", b)];
        let (before, after) = (of(before), of(after));
        let resolver = || resolver_of("11.28.12", false, registry());
        let locked = resolve(resolver(), &before, None).await;
        let vulnerable = [("core".to_string(), vec!["1.2.0".to_string()])].into();
        let audits = resolver().with_vulnerable_ranges(vulnerable);
        let graph = resolve(audits, &after, Some(&locked)).await;
        assert_eq!(peers_of_all(&graph, &after), expected, "{name}");
    }
}

/// The lockfile's version can be gone from the registry, with no other one in range. A dedupe
/// says so, as it does for a dependency.
#[tokio::test]
async fn a_dedupe_fails_where_the_registry_has_no_version_for_a_missing_peer() {
    let projects = owned(&[("a", &[NEEDS_1_1])]);
    for pnpm in &RELEASES[2..] {
        let locked = resolve(resolver_of(pnpm, false, registry()), &projects, None).await;
        assert_eq!(peers_of(&locked, "a"), "1.1", "{pnpm}");
        let mut packuments = registry();
        let core = packuments.iter_mut().find(|(name, _)| name == "core");
        core.unwrap().1.versions.remove("1.1.0");
        let resolver = lockfile_gives_versions(resolver_of(pnpm, true, packuments), &locked);
        let deduped = try_resolve(resolver, &projects, None).await;
        assert!(deduped.is_err(), "{pnpm}");
    }
}

/// What is resolved is downloaded at once.
#[tokio::test]
async fn a_package_goes_straight_to_the_missing_peer_that_its_project_got() {
    let before = owned(&[("a", &[]), ("b", &[NEEDS_ANY])]);
    let after = owned(&[("a", &[("needs-1-or-2", "1.0.0"), NEEDS_1]), ("b", &[])]);
    for pnpm in RELEASES {
        let locked = resolve(resolver_of(pnpm, false, registry()), &before, None).await;
        assert_eq!(peers_of_all(&locked, &before), "-/2.0", "{pnpm}");
        let (sender, mut resolved) = tokio::sync::mpsc::channel(100);
        let mut resolver = resolver_of(pnpm, false, registry());
        resolver.resolved_tx = Some(sender);
        let graph = resolve(resolver, &after, Some(&locked)).await;
        assert_eq!(peers_of_all(&graph, &after), "1.2/-", "{pnpm}");
        let mut versions = Vec::new();
        while let Ok(package) = resolved.try_recv() {
            versions.extend((package.name == "core").then_some(package.version));
        }
        assert_eq!(versions, ["1.2.0"], "{pnpm}");
    }
}

#[tokio::test]
async fn packages_that_come_together_share_a_missing_peer_as_in_pnpm() {
    check(TOGETHER, &SHARING).await;
}

#[tokio::test]
async fn a_missing_peer_is_the_one_of_the_tree_or_of_the_lockfile_as_in_pnpm() {
    check(BROUGHT, &COMING_FIRST).await;
}

/// The expectations are those without the aliases.
#[tokio::test]
async fn an_alias_of_a_peers_name_and_version_changes_nothing_for_other_projects() {
    for others in [[NAMESAKES, NAMESAKES], [NAMESAKES, &[]], [&[], NAMESAKES]] {
        check_beside(others, BROUGHT, &COMING_FIRST).await;
        check_beside(others, TOGETHER, &SHARING).await;
    }
}

/// pnpm installs none for them.
#[tokio::test]
async fn packages_that_agree_on_no_range_each_get_a_missing_peer_in_their_own() {
    let projects = owned(&[("a", &[NEEDS_1_1, NEEDS_2]), ("b", &[LOW_ALIAS])]);
    for pnpm in RELEASES {
        for there_already in [false, true] {
            let projects = &projects[..1 + usize::from(there_already)];
            let graph = resolve(resolver_of(pnpm, false, registry()), projects, None).await;
            let case = format!("{pnpm}, another name has one: {there_already}");
            assert_eq!(peers_of(&graph, "a"), "1.1+2.0", "{case}");
        }
    }
}

/// pnpm asks the override for a peer's name before it looks at the projects' packages.
#[tokio::test]
async fn an_override_for_a_missing_peer_leaves_the_projects_nothing_to_pick() {
    let together: Projects = &[("a", &[NEEDS_ANY, NEEDS_1])];
    let apart: Projects = &[("a", &[NEEDS_1]), ("b", &[NEEDS_ANY])];
    let shared: Projects = &[("a", &[NEEDS_ANY, NEEDS_1]), ("b", &[NEEDS_ANY])];
    let lower: Projects = &[("a", &[NEEDS_1_1]), ("b", &[NEEDS_ANY])];
    let lower_last: Projects = &[("a", &[NEEDS_ANY]), ("b", &[NEEDS_1_1])];
    for (key, value, projects, expected) in [
        ("core", "npm:other@1.0.0", together, &["other@1.0.0"][..]),
        ("core", "npm:other@1.0.0", apart, &["other@1.0.0"]),
        ("core", "latest", together, &["core@2.0.0"]),
        ("core", "latest", apart, &["core@2.0.0"]),
        // It goes for one of the ranges alone.
        ("core@^2.0.0", "2.0.0", apart, &["core@1.2.0", "core@2.0.0"]),
        ("core@~1.1.0", "1.0.0", lower, &["core@1.0.0"]),
        ("core@~1.1.0", "1.0.0", lower_last, &["core@1.0.0"]),
        (
            "core@^2.0.0",
            "npm:other@1.0.0",
            shared,
            &["other@1.0.0", "core@1.2.0"],
        ),
    ] {
        for pnpm in &RELEASES[2..] {
            let resolver = resolver_of(pnpm, false, registry());
            let resolver = resolver.with_overrides(overrides(&[(key, value)]));
            let graph = resolve(resolver, &owned(projects), None).await;
            let cores = graph.packages.values().filter(|it| it.name == "core");
            let cores = cores.map(|it| format!("{}@{}", it.registry_name(), it.version));
            let case = format!("{key}: {value}, {projects:?}, {pnpm}");
            assert_eq!(cores.collect::<Vec<_>>(), expected, "{case}");
        }
    }
}

/// Without a lockfile the packages would have 1.2.0.
#[tokio::test]
async fn a_missing_peer_leaves_the_lockfile_with_an_override_that_goes_or_an_update_as_in_pnpm() {
    for (pnpm, freed, updated, one_updated) in [
        ("11.28.0", "1.1", "1.2/2.0", "1.1/2.0"),
        ("11.29.1", "1.1", "1.2/2.0", "1.1/2.0"),
        ("12.0.0", "1.1", "1.2/1.2", "1.1/1.1"),
        ("12.16.1", "1.2", "1.2/1.2", "1.1/1.1"),
        ("12.30.1", "1.2", "1.2/1.2", "1.1/1.1"),
    ] {
        let projects = owned(&[("a", &[NEEDS_ANY, NEEDS_1])]);
        let resolver = || resolver_of(pnpm, false, registry());
        let overridden = resolver().with_overrides(overrides(&[("core", "1.1.0")]));
        let locked = resolve(overridden, &projects, None).await;
        assert_eq!(peers_of(&locked, "a"), "1.1", "{pnpm}");
        let installed = resolve(resolver(), &projects, Some(&locked)).await;
        assert_eq!(
            peers_of(&installed, "a"),
            freed,
            "{pnpm}, the override goes"
        );

        let projects = owned(&[("a", &[NEEDS_1]), ("b", &[NEEDS_ANY])]);
        let own = |deps: &[_]| [deps, &[("core", "1.1.0")]].concat();
        let locked: Vec<_> = projects
            .iter()
            .map(|(name, deps)| (*name, own(deps)))
            .collect();
        let locked = resolve(resolver(), &locked, None).await;
        let locked = resolve(resolver(), &projects, Some(&locked)).await;
        assert_eq!(peers_of_all(&locked, &projects), "1.1/1.1", "{pnpm}");
        let frees = |name: &str, above: &[(String, String)]| name == "core" && above.is_empty();
        for (freed, expected) in [(&["a", "b"][..], updated), (&["b"], one_updated)] {
            let update = (freed.iter()).fold(resolver(), |resolver, project| {
                resolver.with_unlocked(project.to_string(), Arc::new(frees))
            });
            let update = resolve(update, &projects, Some(&locked)).await;
            assert_eq!(
                peers_of_all(&update, &projects),
                expected,
                "{pnpm}, an update of {freed:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_missing_peer_leads_to_the_workspace_project_of_its_name() {
    let project = |name: &str, version: &str, deps: &[(&str, &str)]| PackageJson {
        name: Some(name.to_string()),
        version: Some(version.to_string()),
        dependencies: (deps.iter())
            .map(|(name, range)| (name.to_string(), range.to_string()))
            .collect(),
        ..Default::default()
    };
    let manifests = [
        (".".to_string(), project("root", "1.0.0", &[])),
        ("a".to_string(), project("a", "1.0.0", &[NEEDS_1])),
        ("b".to_string(), project("b", "1.0.0", &[NEEDS_ANY])),
        ("core".to_string(), project("core", "1.5.0", &[])),
    ];
    let link = Some(LocalSource::Link("core".into()));
    for (pnpm, ranges, expected) in [
        ("11.29.1", PlainRanges::Projects, &[("1.5.0", &link)][..]),
        ("12.30.1", PlainRanges::Projects, &[("1.5.0", &link)]),
        // Without `linkWorkspacePackages`.
        (
            "11.29.1",
            PlainRanges::Registry,
            &[("1.2.0", &None), ("2.0.0", &None)],
        ),
        ("12.30.1", PlainRanges::Registry, &[("1.2.0", &None)]),
    ] {
        let mut resolver = resolver_of(pnpm, false, registry()).with_plain_ranges(ranges);
        let members = Members::new(&manifests, ".");
        let graph = resolver.resolve_workspace(&manifests, None, &members).await;
        let graph = graph.unwrap();
        let cores = graph.packages.values().filter(|it| it.name == "core");
        let cores: Vec<_> = cores.map(|it| (&*it.version, &it.local_source)).collect();
        assert_eq!(cores, expected, "{pnpm}, {ranges:?}");
    }
}

/// Where a policy refuses every version in the range of them all, the packages that need the
/// peer decide. pnpm fails there.
#[tokio::test]
async fn a_required_peer_keeps_its_range_where_the_narrower_one_has_only_refused_versions() {
    let projects = owned(&[("a", BOTH)]);
    for pnpm in ["10.34.10", "11.29.1"] {
        let resolver = refusing("1.", pnpm, false, true);
        let graph = resolve(resolver, &projects, None).await;
        assert_eq!(peers_of(&graph, "a"), "2.0", "{pnpm}");
    }
}

/// A resolver with a limit that refuses each version of `core` that starts with `young`.
fn refusing(young: &str, pnpm: &str, dedupe: bool, strict: bool) -> Resolver {
    let mut packuments = registry();
    for (name, packument) in &mut packuments {
        for version in packument.versions.keys() {
            let is_young = name == "core" && version.starts_with(young);
            let year = if is_young { 2999 } else { 2020 };
            let time = format!("{year}-01-01T00:00:00.000Z");
            packument.time.insert(version.clone(), time);
        }
    }
    let limit = MinimumReleaseAge {
        limit: AgeLimit::Minutes(1440),
        strict,
        ..Default::default()
    };
    resolver_of(pnpm, dedupe, packuments).with_minimum_release_age(Some(limit))
}

/// An install takes what the lockfile has, also for a peer. A dedupe weighs it again.
#[tokio::test]
async fn a_release_age_limit_leaves_an_install_the_locked_version_of_a_missing_peer() {
    let before = owned(&[("a", &[]), ("b", &[("core", "2.0.0")])]);
    let after = owned(&[("a", &[NEEDS_ANY]), ("b", &[])]);
    for pnpm in RELEASES {
        let locked = resolve(resolver_of(pnpm, false, registry()), &before, None).await;
        let installed = resolve(refusing("2.", pnpm, false, false), &after, Some(&locked)).await;
        assert_eq!(peers_of(&installed, "a"), "2.0", "{pnpm}");
        let deduped = lockfile_gives_versions(refusing("2.", pnpm, true, false), &locked);
        let deduped = resolve(deduped, &after, None).await;
        assert_eq!(peers_of(&deduped, "a"), "1.2", "{pnpm}, a dedupe");
    }
}
