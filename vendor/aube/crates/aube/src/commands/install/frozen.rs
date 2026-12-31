/// How `aube install` should treat an existing lockfile relative to the manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrozenMode {
    /// Hard-fail if the lockfile drifts from the manifest. Default in CI.
    Frozen,
    /// Use the lockfile when it's fresh, re-resolve when it's stale. Default outside CI.
    Prefer,
    /// Always re-resolve, from a resolver that holds the existing lockfile:
    /// a spec that still fits its locked version keeps it. A lockfile that
    /// can't be read is left aside with a warning, and an entry without an
    /// integrity gets one. `--no-frozen-lockfile`, `--force` and
    /// `preferFrozenLockfile: false`, which upgrade nothing in pnpm either and
    /// mostly don't resolve there (`resolve::Reuse`).
    No,
    /// Re-resolve as `No` does, but stop on a lockfile that can't be read
    /// and leave its entries as they are. `--fix-lockfile`, `add`, `remove`.
    Fix,
}

/// CLI override for `--frozen-lockfile` / `--no-frozen-lockfile` /
/// `--prefer-frozen-lockfile` and its negation. The parser lets only one of
/// them through — `None` on the enclosing `Option` means none was supplied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrozenOverride {
    Frozen,
    No,
    Prefer,
    /// `--prefer-frozen-lockfile=false`, for which pnpm resolves whatever the lockfile says.
    NoPrefer,
}

impl FrozenOverride {
    /// The long-form flag name that produced this override, for user-facing messages.
    pub fn cli_flag(self) -> &'static str {
        match self {
            Self::Frozen => "--frozen-lockfile",
            Self::No => "--no-frozen-lockfile",
            Self::Prefer => "--prefer-frozen-lockfile",
            Self::NoPrefer => "--no-prefer-frozen-lockfile",
        }
    }

    /// What the project's settings ask for where no flag does: `frozenLockfile`,
    /// or else `preferFrozenLockfile`. The first is pnpm's, and npm, Yarn and Bun
    /// don't read it from an `.npmrc`.
    pub fn configured(ctx: &aube_settings::ResolveCtx<'_>) -> Option<Self> {
        let pnpm = aube_util::engine_context().read_branded_pnpm_config;
        let frozen = pnpm.then(|| aube_settings::resolved::frozen_lockfile(ctx));
        match frozen.flatten() {
            Some(true) => Some(Self::Frozen),
            Some(false) => Some(Self::No),
            None => {
                let prefer = aube_settings::resolved::prefer_frozen_lockfile(ctx)?;
                Some(if prefer { Self::Prefer } else { Self::NoPrefer })
            }
        }
    }

    /// What an install goes by, from its flag and what is [`configured`](Self::configured).
    /// `None` is the default for the environment.
    ///
    /// A preference gives way to pnpm's `frozenLockfile: true`. It is the default in
    /// pnpm 11 and 12, so there CI freezes the lockfile with it as well, unless a
    /// setting says no.
    pub fn chosen(flag: Option<Self>, configured: Option<Self>) -> Option<Self> {
        let chosen = match (flag, configured) {
            (Some(Self::Prefer | Self::NoPrefer), Some(Self::Frozen)) => configured,
            _ => flag.or(configured),
        };
        let is_default = aube_util::engine_context().ci_freezes_preferred_lockfile
            && !matches!(configured, Some(Self::No | Self::NoPrefer));
        chosen.filter(|it| !(is_default && *it == Self::Prefer))
    }

    /// `(setting_name, "true"|"false")` entry to thread this override
    /// into the `ResolveCtx::cli` bag. `--no-frozen-lockfile` is the
    /// `frozen-lockfile=false` side of the same setting.
    pub fn cli_flag_bag_entry(self) -> (&'static str, &'static str) {
        match self {
            Self::Frozen => ("frozen-lockfile", "true"),
            Self::No => ("frozen-lockfile", "false"),
            Self::Prefer => ("prefer-frozen-lockfile", "true"),
            Self::NoPrefer => ("prefer-frozen-lockfile", "false"),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GlobalVirtualStoreFlags {
    pub enable: bool,
    pub disable: bool,
}

impl GlobalVirtualStoreFlags {
    /// Serialize the two global flags into CLI bag entries for the
    /// `enableGlobalVirtualStore` setting. The bag's *value* is what the
    /// bool setting should resolve to — `bool_from_cli` reads the raw
    /// string as-is without inverting on flag name. Both
    /// `enable-global-virtual-store` and `disable-global-virtual-store`
    /// appear in `settings.toml`'s `sources.cli` for the same setting,
    /// so pushing either key with the appropriate value resolves it:
    /// `--enable-...` ⇒ `true`, `--disable-...` ⇒ `false`.
    pub fn to_cli_flag_bag(self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if self.enable {
            out.push((
                "enable-global-virtual-store".to_string(),
                "true".to_string(),
            ));
        }
        if self.disable {
            out.push((
                "disable-global-virtual-store".to_string(),
                "false".to_string(),
            ));
        }
        out
    }

    pub fn is_set(self) -> bool {
        self.enable || self.disable
    }
}

impl FrozenMode {
    /// The mode a flag or a setting ([`FrozenOverride::chosen`]) asks for,
    /// or the env-aware default.
    ///
    /// `lockfile_only` gates only the CI-auto-frozen default (see
    /// [`Self::default_for_env`]), so callers that always pass an override
    /// may pass `false`.
    pub fn from_override(chosen: Option<FrozenOverride>, lockfile_only: bool) -> Self {
        match chosen {
            Some(FrozenOverride::Frozen) => Self::Frozen,
            Some(FrozenOverride::No | FrozenOverride::NoPrefer) => Self::No,
            Some(FrozenOverride::Prefer) => Self::Prefer,
            None => Self::default_for_env(lockfile_only),
        }
    }

    /// pnpm's default: `frozen-lockfile=true` in CI, `prefer-frozen-lockfile=true` otherwise.
    ///
    /// A lockfile-only run is exempt from the CI-frozen default: it
    /// exists to regenerate the lock, so rejecting manifest drift would
    /// defeat its purpose. Mirrors pnpm's `opts.ci && !opts.lockfileOnly`
    /// (installing/commands/src/install.ts).
    fn default_for_env(lockfile_only: bool) -> Self {
        if aube_util::env::is_ci() && !lockfile_only {
            Self::Frozen
        } else {
            Self::Prefer
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setting_stands_in_for_the_flags() {
        for (frozen, prefer, expected) in [
            (Some("true"), Some("false"), Some(FrozenOverride::Frozen)),
            (Some("false"), Some("true"), Some(FrozenOverride::No)),
            (None, Some("true"), Some(FrozenOverride::Prefer)),
            (None, Some("false"), Some(FrozenOverride::NoPrefer)),
            (None, None, None),
        ] {
            let set = |key: &str, value: Option<&str>| {
                value.map(|value| (key.to_string(), value.to_string()))
            };
            let npmrc: Vec<_> = set("frozen-lockfile", frozen)
                .into_iter()
                .chain(set("prefer-frozen-lockfile", prefer))
                .collect();
            let workspace = Default::default();
            let ctx = aube_settings::ResolveCtx::files_only(&npmrc, &workspace);
            assert_eq!(FrozenOverride::configured(&ctx), expected);
        }
    }

    // `default_for_env` reads the ambient `CI` env var live, so the
    // false→Frozen branch is env-coupled and can't be pinned here without
    // mutating a process global under the parallel runner. Assert only the
    // env-independent invariant; the CI=true contrast is covered by the
    // integration test that spawns the binary with a hermetic env.
    #[test]
    fn lockfile_only_never_ci_frozen() {
        // pnpm's `opts.ci && !opts.lockfileOnly`: a lockfile-only run must
        // never hard-select Frozen regardless of CI — it regenerates the lock.
        assert!(matches!(
            FrozenMode::default_for_env(true),
            FrozenMode::Prefer
        ));
        assert!(matches!(
            FrozenMode::from_override(None, true),
            FrozenMode::Prefer
        ));
    }
}
