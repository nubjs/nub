use aube_lockfile::{DepType, DirectDep, LockfileGraph};

/// Which dependency sections to include in the materialized
/// `node_modules` tree. Collapses the `--prod` / `--dev` /
/// `--no-optional` CLI flags into a single, total enum — no invalid combos.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DepSelection {
    /// Everything: prod + dev + optional. Default.
    #[default]
    All,
    /// Prod + dev, skip optional (`--no-optional`).
    NoOptional,
    /// Prod + optional, skip dev (`--prod`).
    Prod,
    /// Prod only (`--prod --no-optional`).
    ProdNoOptional,
    /// Dev only (`--dev`).
    Dev,
    /// Dev only, also skip optionals reachable via dev transitives
    /// (`--dev --no-optional`).
    DevNoOptional,
}

impl DepSelection {
    /// `prod` wins over `dev`, as pnpm 10 and 11 let `production` win
    /// (`--prod --dev` installs production dependencies only), and as
    /// [`crate::commands::dep_filter::DepFilter`] already reads the pair.
    pub fn from_flags(prod: bool, dev: bool, no_optional: bool) -> Self {
        match (prod, dev, no_optional) {
            (true, _, false) => Self::Prod,
            (true, _, true) => Self::ProdNoOptional,
            (false, true, false) => Self::Dev,
            (false, true, true) => Self::DevNoOptional,
            (false, false, false) => Self::All,
            (false, false, true) => Self::NoOptional,
        }
    }

    /// Only keep `Dev` dep edges.
    pub fn dev_only(self) -> bool {
        matches!(self, Self::Dev | Self::DevNoOptional)
    }

    /// Drop `Dev` dep edges.
    pub fn prod_only(self) -> bool {
        matches!(self, Self::Prod | Self::ProdNoOptional)
    }

    /// Whether `dep`, a direct dependency of `importer`, is in the selection.
    pub fn keeps(self, graph: &LockfileGraph, importer: &str, dep: &DirectDep) -> bool {
        graph.is_in_sections(importer, dep, |section| self.wants(section))
    }

    /// `graph` with only the direct dependencies in the selection.
    pub fn select(self, graph: &LockfileGraph) -> LockfileGraph {
        graph.filter_sections(|section| self.wants(section))
    }

    fn wants(self, section: DepType) -> bool {
        match section {
            DepType::Dev => !self.prod_only(),
            DepType::Optional if self.skip_optional() => false,
            _ => !self.dev_only(),
        }
    }

    /// Drop `Optional` dep edges.
    pub fn skip_optional(self) -> bool {
        matches!(
            self,
            Self::NoOptional | Self::ProdNoOptional | Self::DevNoOptional
        )
    }

    /// True when any section filter applies and the resolved graph
    /// must be pruned before linking.
    pub fn is_filtered(self) -> bool {
        !matches!(self, Self::All)
    }

    /// True when the install omitted dep sections on the prod/dev
    /// axis. `--no-optional` alone does not count — matches the old
    /// `opts.prod || opts.dev` bool recorded in the state file.
    pub fn prod_or_dev_axis(self) -> bool {
        self.prod_only() || self.dev_only()
    }

    /// Human-readable flag echo for tracing output.
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "",
            Self::NoOptional => "--no-optional",
            Self::Prod => "--prod",
            Self::ProdNoOptional => "--prod --no-optional",
            Self::Dev => "--dev",
            Self::DevNoOptional => "--dev --no-optional",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DepSelection;

    #[test]
    fn prod_wins_over_dev_as_in_pnpm() {
        assert_eq!(
            DepSelection::from_flags(true, true, false),
            DepSelection::Prod
        );
        assert_eq!(
            DepSelection::from_flags(true, true, true),
            DepSelection::ProdNoOptional
        );
    }
}
