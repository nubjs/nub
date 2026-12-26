use std::path::Path;

use aube_util::CheckoutSettings;
use miette::Context;

use super::FileSources;

/// Whether a command may run lifecycle scripts: a project's own hooks, a
/// dependency's build, a git dependency's `prepare`.
///
/// Every runner takes one, and [`Self::resolve`] is the only reader of
/// `ignoreScripts`, so a command cannot start a script without asking the
/// setting. `--ignore-scripts[=false]` is that setting's command-line source
/// ([`ignore_scripts_flag`]), not a second switch beside it.
///
/// It also carries whether the run is inside one of its project's own scripts,
/// decided once per run. Every runner of a project hook asks
/// [`Self::project_hooks`], so no command runs those hooks a second time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LifecycleScripts {
    ignored: bool,
    /// The command line's own answer, when it gave one.
    flag: Option<bool>,
    in_project_script: bool,
}

impl LifecycleScripts {
    /// For work that never runs scripts, whatever the configuration says.
    pub(crate) const OFF: Self = Self {
        ignored: true,
        flag: None,
        in_project_script: false,
    };

    /// For `rebuild`, which is itself the request to run them: pnpm's does
    /// not read the setting.
    pub(crate) const REQUESTED: Self = Self {
        ignored: false,
        flag: None,
        in_project_script: false,
    };

    pub(crate) fn resolve(ctx: &aube_settings::ResolveCtx<'_>) -> Self {
        Self {
            ignored: aube_settings::resolved::ignore_scripts(ctx),
            flag: aube_settings::values::bool_from_cli("ignoreScripts", ctx.cli),
            in_project_script: false,
        }
    }

    /// For a command that runs hooks outside the install pipeline, given its
    /// `--ignore-scripts`.
    pub(crate) fn for_cwd(cwd: &Path, flag: Option<bool>) -> Self {
        let files = FileSources::load(cwd);
        let raw_workspace = super::workspace_yaml_settings(cwd);
        let cli: Vec<_> = ignore_scripts_flag(flag).into_iter().collect();
        Self::resolve(&files.ctx(&raw_workspace, aube_settings::values::process_env(), &cli))
            .inside_project_script(super::project_lock::inside_project_script(cwd))
    }

    /// Mark the run as one inside a script of the run that holds its project.
    pub(crate) fn inside_project_script(self, inside: bool) -> Self {
        Self {
            in_project_script: inside,
            ..self
        }
    }

    pub(crate) fn ignored(self) -> bool {
        self.ignored
    }

    /// The `--ignore-scripts` for a nested install of a dependency's own
    /// checkout, which resolves the setting again from its own files and the
    /// environment. A run with scripts off keeps them off, and the command
    /// line's `false` outranks those sources as it does here; otherwise the
    /// checkout decides.
    pub(crate) fn nested_flag(self) -> Option<bool> {
        if self.ignored { Some(true) } else { self.flag }
    }

    /// What [`Self::nested_flag`] was asked of, in the nested run.
    pub(crate) fn from_nested_flag(flag: Option<bool>) -> Self {
        Self {
            ignored: flag == Some(true),
            flag,
            in_project_script: false,
        }
    }

    /// Whether the project's own hooks run: the root's and each member's,
    /// `pnpm:devPreinstall`, the uninstall hooks. The run that holds the
    /// project runs them, so a run inside one of its scripts does not. A
    /// linked directory's are decided per directory, in the link pass.
    pub(crate) fn project_hooks(self) -> bool {
        !self.ignored && !self.in_project_script
    }

    pub(crate) fn in_project_script(self) -> bool {
        self.in_project_script
    }
}

/// Whether an install run in `cwd` with `flag` runs no lifecycle scripts, for an
/// embedder that hands the command to a release which reads only the flag. A
/// global install takes no project's settings.
pub fn lifecycle_scripts_off(cwd: &Path, global: bool, flag: Option<bool>) -> bool {
    if global {
        let files = FileSources::load_user(cwd);
        let no_workspace = std::collections::BTreeMap::new();
        let cli: Vec<_> = ignore_scripts_flag(flag).into_iter().collect();
        let env = aube_settings::values::process_env();
        return LifecycleScripts::resolve(&files.ctx(&no_workspace, env, &cli)).ignored();
    }
    let root = crate::dirs::find_install_root(cwd);
    LifecycleScripts::for_cwd(root.as_deref().unwrap_or(cwd), flag).ignored()
}

/// `--ignore-scripts[=bool]` as an entry of the CLI bag settings resolve from.
/// `None` when the flag was not given, so the other sources decide.
pub fn ignore_scripts_flag(flag: Option<bool>) -> Option<(String, String)> {
    flag.map(|ignore| ("ignore-scripts".to_string(), ignore.to_string()))
}

pub(crate) fn configure_script_settings(
    cwd: &Path,
    ctx: &aube_settings::ResolveCtx<'_>,
    command: Option<&str>,
) {
    // Fold an embedder's `NODE_OPTIONS` contribution over the resolved
    // `nodeOptions` setting (append by default, so a wrapper's `--import`
    // preload adds to the user's value rather than replacing it).
    let node_options = crate::runtime::merge_node_options(
        aube_settings::resolved::node_options(ctx).and_then(non_empty_string),
    );
    let script_shell = aube_settings::resolved::script_shell(ctx)
        .and_then(|s| non_empty_string(s).map(Into::into));
    let unsafe_perm = aube_settings::resolved::unsafe_perm(ctx);
    let shell_emulator = aube_settings::resolved::shell_emulator(ctx);
    // Runtime switching: `crate::runtime::ensure` must have run before
    // this for lifecycle scripts to see the pinned node — the install
    // driver resolves the runtime early, then configures script
    // settings. When no context exists (or no switching is active)
    // `node_bin_dir` stays `None` (PATH untouched); `node_program` /
    // `node_execpath` still fall back to the ambient `node` on PATH so
    // `NODE` / `npm_node_execpath` are populated for lifecycle scripts
    // the way pnpm/npm do.
    let runtime = crate::runtime::current();
    // Resolve the proxy the same way the registry client does, so a
    // dependency's install script honors it too. `httpProxy` inherits
    // from the resolved `httpsProxy` (npm/pnpm parity: a lone
    // `https-proxy=` line configures both schemes) — replicate that
    // fallback here, since the generated accessors only walk each
    // setting's own sources. `noProxy` has no cross-setting inheritance.
    let https_proxy = aube_settings::resolved::https_proxy(ctx).and_then(non_empty_string);
    let http_proxy = aube_settings::resolved::http_proxy(ctx)
        .and_then(non_empty_string)
        .or_else(|| https_proxy.clone());
    let no_proxy = aube_settings::resolved::no_proxy(ctx).and_then(non_empty_string);
    // Source the embedder-owned overlay from the engine context: an embedder
    // (e.g. nub) populates `env_overlay` / `path_prepends` /
    // `default_script_shell` on the context, and this settings pass copies them
    // into `ScriptSettings` for the spawn path to apply. Reading from the
    // context (not a prior `ScriptSettings` snapshot) means this pass can't
    // wipe them no matter when it runs. The `.npmrc`/workspace-derived fields
    // above are the only ones this function owns. Default-empty on the context
    // ⇒ behavior-preserving.
    let overlay = aube_util::engine_context();
    let npm_config = super::load_npm_config(cwd);
    let checkout_env = checkout_env(overlay.checkout_settings, cwd, &npm_config, ctx);
    aube_scripts::set_script_settings_with_path_order(
        aube_scripts::ScriptSettings {
            node_options,
            script_shell,
            default_shell: overlay.default_script_shell.clone(),
            unsafe_perm,
            shell_emulator,
            node_bin_dir: runtime.as_ref().and_then(|r| r.bin_dir.clone()),
            node_program: runtime
                .as_ref()
                .and_then(|r| r.node_program.clone())
                .or_else(aube_runtime::node_on_path),
            // Falls back to `node_program`: an embedder that wraps the runtime
            // without naming a separate real binary means "the same one".
            node_execpath: runtime
                .as_ref()
                .and_then(|r| r.node_execpath.clone().or_else(|| r.node_program.clone()))
                .or_else(aube_runtime::node_on_path),
            extra_env: crate::runtime::embedder_extra_env(),
            env_overlay: overlay.env_overlay.clone(),
            dep_env: overlay.dep_env.clone(),
            path_prepends: overlay.path_prepends.clone(),
            command: command.map(str::to_string),
            // `npm_config_node_gyp` parity: hand every lifecycle script a
            // runnable node-gyp stand-in. The shim is written once into
            // aube's cache; a write failure here is non-fatal (the var just
            // stays unset, matching pre-parity behavior).
            node_gyp_js: super::install::node_gyp_bootstrap::lazy_js_shim_path().ok(),
            node_gyp_project_dir: Some(cwd.to_path_buf()),
            // `npm_config_registry` parity: export the resolved default
            // registry so dependency postinstalls (and `aube run` scripts)
            // see the same registry aube resolved from `--registry` / `.npmrc`
            // / env. Defaults to `https://registry.npmjs.org/` when nothing
            // overrides it.
            registry: (!npm_config.registry.is_empty()).then_some(npm_config.registry),
            checkout_env,
            http_proxy,
            https_proxy,
            no_proxy,
        },
        runtime
            .as_ref()
            .is_some_and(|r| r.bin_dir_precedes_project_bins),
    );
}

/// What the install of a git dependency's checkout takes from the project at `cwd`,
/// in the variables npm and pnpm 10 export it in, which outrank the checkout's files.
/// As there, a scope's registry and credentials stay behind. Of all they export, these
/// are the settings that change what the checkout's `prepare` finds.
fn checkout_env(
    goes_along: CheckoutSettings,
    cwd: &Path,
    npm_config: &aube_registry::config::NpmConfig,
    ctx: &aube_settings::ResolveCtx<'_>,
) -> Vec<(String, String)> {
    use aube_settings::resolved;
    if goes_along == CheckoutSettings::None {
        return Vec::new();
    }
    let registry = &npm_config.registry;
    let registry_is_set = registry != "https://registry.npmjs.org/";
    let cafile = npm_config.cafile.as_ref();
    // The checkout's own session supplies the defaults.
    let set = aube_settings::ResolveCtx {
        embedder_defaults: &[],
        ..*ctx
    };
    [
        (
            "registry",
            (registry_is_set || goes_along == CheckoutSettings::SetAndRegistry)
                .then(|| registry.clone()),
        ),
        (
            "cafile",
            cafile.map(|file| cwd.join(file).to_string_lossy().into_owned()),
        ),
        (
            "minimum_release_age",
            // In Nub's words, because the checkout can be another package manager's.
            // The install itself refuses a limit that can't be read.
            (super::release_age::set_by_somebody(&set).ok().flatten())
                .map(|limit| limit.minutes().to_string()),
        ),
        (
            "minimum_release_age_exclude",
            resolved::minimum_release_age_exclude(&set).map(|names| names.join(",")),
        ),
        (
            "minimum_release_age_strict",
            resolved::minimum_release_age_strict_explicit(&set).map(|on| on.to_string()),
        ),
        (
            "node_linker",
            resolved::node_linker_explicit(&set).map(|linker| linker.as_str().to_string()),
        ),
        (
            "resolution_mode",
            resolved::resolution_mode_explicit(&set).map(|mode| mode.as_str().to_string()),
        ),
        (
            "shamefully_hoist",
            resolved::shamefully_hoist_explicit(&set).map(|on| on.to_string()),
        ),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some((format!("npm_config_{name}"), value?)))
    .collect()
}

/// Load `.npmrc` + workspace settings for `cwd` and push them into the
/// process-wide script settings snapshot. Used by commands that run
/// lifecycle hooks (pack/publish/version) outside the install path,
/// which already does this via `configure_script_settings` directly.
/// `command` is the npm-compat command label exported as
/// `npm_command` (e.g. `"pack"`).
pub(crate) fn configure_script_settings_for_cwd(
    cwd: &Path,
    command: Option<&str>,
) -> miette::Result<()> {
    let files = FileSources::load(cwd);
    let root = crate::dirs::find_workspace_yaml_root(cwd);
    let (_, raw_workspace) = aube_manifest::workspace::load_both(root.as_deref().unwrap_or(cwd))
        .map_err(miette::Report::new)
        .wrap_err("failed to load workspace config")?;
    let env_snapshot = aube_settings::values::capture_env();
    let ctx = files.ctx(&raw_workspace, &env_snapshot, &[]);
    configure_script_settings(cwd, &ctx, command);
    Ok(())
}

/// Give the scripts of `cwd`'s project its Node and its settings, for those that an
/// install does not run itself: ones ahead of it, or after it has returned.
pub(crate) async fn ready_project_scripts(cwd: &Path, command: &str) -> miette::Result<()> {
    crate::runtime::ensure_for_cwd(cwd).await?;
    configure_script_settings_for_cwd(cwd, Some(command))
}

fn non_empty_string(value: String) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_registry_nobody_set_goes_along_as_from_pnpm_10_alone() {
        let ctx =
            aube_settings::ResolveCtx::files_only(&[], aube_settings::values::empty_yaml_map());
        let along = |goes_along, registry: &str| {
            let npm_config = aube_registry::config::NpmConfig {
                registry: registry.to_string(),
                ..Default::default()
            };
            let env = checkout_env(goes_along, Path::new("/app"), &npm_config, &ctx);
            env.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>()
        };
        let [nobody, somebody] = ["https://registry.npmjs.org/", "https://npm.example.com/"];
        for (goes_along, unset, set) in [
            (CheckoutSettings::None, false, false),
            (CheckoutSettings::Set, false, true),
            (CheckoutSettings::SetAndRegistry, true, true),
        ] {
            for (registry, expected) in [(nobody, unset), (somebody, set)] {
                let along = along(goes_along, registry);
                let expected: &[&str] = if expected {
                    &["npm_config_registry"]
                } else {
                    &[]
                };
                assert_eq!(along, expected, "{goes_along:?} {registry}");
            }
        }
    }
}
