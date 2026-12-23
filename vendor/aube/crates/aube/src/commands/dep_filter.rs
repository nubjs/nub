use aube_lockfile::{DepType, DirectDep, LockfileGraph};

/// Dep-type filter derived from `--prod` / `--dev` on list-style commands
/// (`list`, `why`). Both commands take the same two flags with the same
/// semantics — this enum is the shared derivation.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DepFilter {
    /// Include every dep type.
    All,
    /// `--prod`: include `Production` and `Optional`, drop `Dev`.
    ProdOnly,
    /// `--dev`: include only `Dev`.
    DevOnly,
}

impl DepFilter {
    /// Collapse the two boolean flags into a filter. `prod` wins, as in pnpm.
    pub(crate) fn from_flags(prod: bool, dev: bool) -> Self {
        match (prod, dev) {
            (true, _) => Self::ProdOnly,
            (_, true) => Self::DevOnly,
            _ => Self::All,
        }
    }

    /// Does this filter keep `dep`, a direct dependency of `importer`?
    pub(crate) fn keeps(self, graph: &LockfileGraph, importer: &str, dep: &DirectDep) -> bool {
        graph.is_in_sections(importer, dep, |section| self.wants(section))
    }

    /// `graph` with only the direct dependencies this filter keeps.
    pub(crate) fn select(self, graph: &LockfileGraph) -> LockfileGraph {
        graph.filter_sections(|section| self.wants(section))
    }

    pub(crate) fn wants(self, dep_type: DepType) -> bool {
        matches!(
            (self, dep_type),
            (Self::All, _)
                | (Self::ProdOnly, DepType::Production | DepType::Optional)
                | (Self::DevOnly, DepType::Dev)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_keeps_everything() {
        let f = DepFilter::from_flags(false, false);
        assert!(f.wants(DepType::Production));
        assert!(f.wants(DepType::Dev));
        assert!(f.wants(DepType::Optional));
    }

    #[test]
    fn prod_keeps_production_and_optional() {
        let f = DepFilter::from_flags(true, false);
        assert!(f.wants(DepType::Production));
        assert!(f.wants(DepType::Optional));
        assert!(!f.wants(DepType::Dev));
    }

    #[test]
    fn dev_keeps_only_dev() {
        let f = DepFilter::from_flags(false, true);
        assert!(!f.wants(DepType::Production));
        assert!(!f.wants(DepType::Optional));
        assert!(f.wants(DepType::Dev));
    }

    #[test]
    fn prod_wins_over_dev_when_both_set() {
        // clap should prevent this combination via conflicts_with, but we
        // still want deterministic behavior if it ever gets through.
        let f = DepFilter::from_flags(true, true);
        assert!(f.wants(DepType::Production));
        assert!(!f.wants(DepType::Dev));
    }
}
