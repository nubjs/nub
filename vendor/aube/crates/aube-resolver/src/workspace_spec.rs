//! The resolver's reading of a dependency on a workspace member: the shared
//! rule ([`aube_util::pkg::range_binds_member`]) over this crate's semver cache.

use crate::semver_util::{is_semver_range, version_satisfies};

pub(crate) fn range_binds_member(version: &str, range: &str, workspace: bool) -> bool {
    aube_util::pkg::range_binds_member(range, workspace, |range| {
        is_semver_range(range).then(|| version_satisfies(version, range))
    })
}
